//! Unified plain-TCP and unbuffered-TLS transport with single-buffer reads and
//! byte metering.
//!
//! Uses one reusable 128 KiB receive buffer (`rx_buf`) to feed
//! [`UnbufferedClientConnection::process_tls_records`] in place, eliminating the
//! secondary ciphertext read buffer and per-record deframer reallocation/shift churn.
//!
//! ponytail: `rustls 0.23`'s `ReadTraffic::next_record()` still pops an internal
//! `Payload::into_vec()` allocation per record (~2.3% of loopback TLS cycles);
//! upgrading to `rustls 0.24`'s in-place `ReadTraffic` removes that copy on the
//! same unbuffered API.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use infinidysk_core::wait::{Wait, now_ns};
use rustls::HandshakeKind;
use rustls::client::{ClientConnectionData, UnbufferedClientConnection};
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, ReadTraffic,
    UnbufferedStatus,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::Usage;
use crate::connection::{Link, READ_BUFFER_LEN};
use crate::sim::{self, TcpStream};

/// Initial scratch headroom when appending a TLS record into `tx_buf`.
const INITIAL_TX_SCRATCH: usize = 4096;
/// Error text matching `rustls`'s buffered reader on unclean TCP EOF without `close_notify`.
const UNEXPECTED_EOF_MSG: &str = "peer closed connection without sending TLS close_notify";

enum TcpState {
    Async(TcpStream),
    Detached(sim::Detached),
    Empty,
}

/// Wraps `TcpStream` below TLS so incoming ciphertext refreshes socket activity before
/// rustls assembles a complete record. Decrypted byte billing stays above TLS in [`Metered`].
pub(crate) struct TrackedTcp {
    inner: TcpState,
    pub(crate) link: Arc<Link>,
    /// The wait of the request being read, told each time socket bytes arrive.
    pub(crate) wait: Option<Arc<Wait>>,
    /// Track pending socket reads only while serving a diagnostic reply.
    pub(crate) watch: bool,
}

impl TrackedTcp {
    pub(crate) const fn new(inner: TcpStream, link: Arc<Link>) -> Self {
        Self {
            inner: TcpState::Async(inner),
            link,
            wait: None,
            watch: false,
        }
    }

    #[cfg(test)]
    pub(crate) async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.inner {
            TcpState::Async(tcp) => tcp.peek(buf).await,
            TcpState::Detached(_) | TcpState::Empty => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )),
        }
    }

    pub(crate) fn detach(&mut self) -> io::Result<()> {
        match std::mem::replace(&mut self.inner, TcpState::Empty) {
            TcpState::Async(tcp) => {
                let std_tcp = sim::detach(tcp)?;
                self.inner = TcpState::Detached(std_tcp);
                Ok(())
            }
            TcpState::Detached(std_tcp) => {
                self.inner = TcpState::Detached(std_tcp);
                Ok(())
            }
            TcpState::Empty => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )),
        }
    }

    pub(crate) fn attach(&mut self) -> io::Result<()> {
        match std::mem::replace(&mut self.inner, TcpState::Empty) {
            TcpState::Detached(std_tcp) => {
                let tcp = sim::attach(std_tcp)?;
                self.inner = TcpState::Async(tcp);
                Ok(())
            }
            TcpState::Async(tcp) => {
                self.inner = TcpState::Async(tcp);
                Ok(())
            }
            TcpState::Empty => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )),
        }
    }
}

impl AsyncRead for TrackedTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let TcpState::Async(tcp) = &mut self.inner else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )));
        };
        let poll = Pin::new(tcp).poll_read(cx, buf);
        if self.watch {
            self.link.socket_wait(poll.is_pending(), now_ns());
        }
        if buf.filled().len() > before {
            let now = now_ns();
            self.link.record_byte(now);
            if let Some(wait) = &self.wait {
                wait.progressed(now);
            }
        }
        poll
    }
}

impl AsyncWrite for TrackedTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let TcpState::Async(tcp) = &mut self.inner else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )));
        };
        Pin::new(tcp).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let TcpState::Async(tcp) = &mut self.inner else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )));
        };
        Pin::new(tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let TcpState::Async(tcp) = &mut self.inner else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection socket is detached",
            )));
        };
        Pin::new(tcp).poll_shutdown(cx)
    }
}

/// Outcome of draining already-buffered plaintext / complete TLS records without I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainOutcome {
    /// The caller's callback asked to stop (e.g., reply finished).
    Stopped,
    /// Clean EOF (`close_notify` on TLS, or TCP FIN on plain TCP).
    Eof,
    /// TLS control bytes were encoded into `tx_buf` and must be flushed to TCP.
    NeedFlush,
    /// No complete plaintext/TLS record remains; caller must read more bytes from TCP.
    NeedRead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TlsStatus {
    Active,
    PeerClosed,
    /// Local TLS `close_notify` has been queued by [`Metered::shutdown`]. Prevents `Drop`
    /// from re-entering `process_tls_records` after `rustls` marks the alert state closed.
    Closed,
    /// Terminal state once `rustls` returns a fatal error (and queues a fatal alert).
    /// Prevents `Drop`, `write_all_flushed`, `shutdown`, or subsequent reads from
    /// re-entering `process_tls_records` or transmitting application data after an alert.
    Failed,
}

#[derive(Clone, Copy)]
enum FlushMode {
    BeforeRead,
    AlongsideRead,
}

/// Counts the NNTP bytes read (after TLS) into the provider's [`Usage`] and the
/// [`Bandwidth`](crate::Bandwidth) bill, while driving either plain TCP or unbuffered TLS
/// directly over one reusable `rx_buf`.
pub(crate) struct Metered {
    pub(crate) tcp: TrackedTcp,
    tls: Option<Box<UnbufferedClientConnection>>,
    /// Single reusable socket receive buffer.
    /// Plain TCP: unread NNTP bytes at `rx_buf[rx_pos..rx_end]`.
    /// TLS: unread TLS ciphertext at `rx_buf[rx_pos..rx_end]`.
    rx_buf: Vec<u8>,
    rx_pos: usize,
    rx_end: usize,
    /// TLS-only small overflow for:
    /// - trailing bytes of the next pipelined reply sharing a TLS record with `.\r\n`,
    /// - a server-pipelined greeting decrypted during handshake,
    /// - a single record peeked by `hung_up()`.
    ///
    /// Stays empty on steady-state BODY records (`drain_buffered` hands record slices
    /// directly to the caller's callback without copying into `plain`).
    plain: Vec<u8>,
    plain_pos: usize,
    /// TLS flights, alerts and encrypted commands, or one plain pipelined command.
    /// Reused via `.clear()`; `tx_pos` keeps partial writes cancel-safe.
    tx_buf: Vec<u8>,
    tx_pos: usize,
    /// One queued NNTP command can still be writing while earlier replies arrive.
    /// Later TLS control records stay behind it in the same write.
    flush_mode: FlushMode,
    tls_status: TlsStatus,
    tcp_eof: bool,
    /// True after `EncodeTlsData` or `TransmitTlsData` until `process_tls_records` reaches
    /// `WriteTraffic`, `PeerClosed`, `Closed`, or a fatal error. Ensures a pending state
    /// (such as `PeerClosed` preempted by `TransmitTlsData`) is still polled even when
    /// `rx_pos == rx_end`.
    tls_needs_poll: bool,
    /// True only when `ReadTraffic` stopped early with unprocessed bytes still in `rx_buf`.
    /// Cleared before every `process_tls_records` call on `rx_buf`. By RFC 8446 §5.1
    /// (`rustls` enforces `hs_deframer.is_aligned()` before delivering application data),
    /// `hs_deframer` is provably empty whenever this is true, so `write_all_flushed`
    /// may pass `&mut []` without disturbing queued replies.
    rx_has_unprocessed: bool,
    /// Sticky TLS/read error surfaced by `hung_up()`, returned on the next live read or
    /// write without waiting on the socket.
    pub(crate) tls_error: Option<io::Error>,
    pub(crate) usage: Option<Arc<Usage>>,
    pub(crate) unpaid: u64,
    pub(crate) link: Arc<Link>,
    /// The wait of the request being read, told each time bytes arrive.
    pub(crate) wait: Option<Arc<Wait>>,
    /// NNTP bytes handed to the reader so far, so one reply's wire size is exact even
    /// when the buffer already holds bytes of the next one.
    pub(crate) consumed: u64,
    /// Diagnostic reply bytes already metered and consumed for the active reply.
    /// `None` for production traffic.
    pub(crate) diag_progress: Option<Arc<AtomicU64>>,
    pub(crate) diag_base: u64,
}

impl Metered {
    pub(crate) fn new(
        tcp: TcpStream,
        tls: Option<UnbufferedClientConnection>,
        usage: Option<Arc<Usage>>,
        link: Arc<Link>,
    ) -> Self {
        Self::with_tcp(TrackedTcp::new(tcp, link), tls, usage)
    }

    fn with_tcp(
        tcp: TrackedTcp,
        tls: Option<UnbufferedClientConnection>,
        usage: Option<Arc<Usage>>,
    ) -> Self {
        let link = Arc::clone(&tcp.link);
        Self {
            tcp,
            tls: tls.map(Box::new),
            rx_buf: vec![0; READ_BUFFER_LEN],
            rx_pos: 0,
            rx_end: 0,
            plain: Vec::new(),
            plain_pos: 0,
            tx_buf: Vec::new(),
            tx_pos: 0,
            flush_mode: FlushMode::BeforeRead,
            tls_status: TlsStatus::Active,
            tcp_eof: false,
            tls_needs_poll: false,
            rx_has_unprocessed: false,
            tls_error: None,
            usage,
            unpaid: 0,
            link,
            wait: None,
            consumed: 0,
            diag_progress: None,
            diag_base: 0,
        }
    }

    /// Completes the TLS handshake when TLS is enabled. Returns `Some(resumed)` for TLS
    /// and `None` for plain TCP. Preserves any server-pipelined NNTP greeting (including
    /// a refusal followed by `close_notify`) that arrives in the `ServerFinished` flight.
    pub(crate) async fn handshake(&mut self) -> io::Result<Option<bool>> {
        while let Some(tls) = self.tls.as_deref_mut() {
            let UnbufferedStatus { mut discard, state } =
                tls.process_tls_records(&mut self.rx_buf[self.rx_pos..self.rx_end]);
            let state = match state {
                Ok(state) => state,
                Err(err) => {
                    self.tls_status = TlsStatus::Failed;
                    drain_fatal_alert_into_tx(tls, &mut self.tx_buf);
                    self.advance_rx(discard);
                    self.try_flush_alert().await;
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                }
            };
            match state {
                ConnectionState::EncodeTlsData(mut enc) => {
                    encode_into_tx(&mut self.tx_buf, |buf| enc.encode(buf))?;
                    self.rx_pos += discard;
                }
                ConnectionState::TransmitTlsData(transmit) => {
                    self.rx_pos += discard;
                    transmit.done();
                    self.flush_tx().await?;
                }
                ConnectionState::BlockedHandshake => {
                    self.rx_pos += discard;
                    self.prepare_rx_space()?;
                    let n = self.tcp.read(&mut self.rx_buf[self.rx_end..]).await?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "tls handshake eof",
                        ));
                    }
                    self.rx_end += n;
                }
                ConnectionState::ReadTraffic(mut traffic) => {
                    // Server pipelined application data (e.g. NNTP greeting) with its final
                    // handshake flight: preserve & meter it, then keep driving until
                    // `WriteTraffic` (or post-handshake `PeerClosed`) so client Finished is
                    // transmitted too.
                    let (extra_discard, total_plain, err_out) =
                        stash_traffic(&mut traffic, &mut self.plain);
                    discard += extra_discard;
                    drop(traffic);
                    self.advance_rx(discard);
                    self.account(total_plain);
                    if let Some(err) = err_out {
                        self.record_fatal_tls();
                        self.try_flush_alert().await;
                        return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                    }
                }
                ConnectionState::WriteTraffic(_) => {
                    self.advance_rx(discard);
                    return Ok(Some(self.tls_resumed()));
                }
                ConnectionState::PeerClosed => {
                    self.advance_rx(discard);
                    if !self.tls.as_deref().is_some_and(|t| t.is_handshaking()) {
                        // TLS handshake completed, and the server immediately sent `close_notify`
                        // (often right after a pipelined `502` refusal greeting now in `plain`).
                        // Return success so greeting classification sees the buffered reply.
                        self.tls_status = TlsStatus::PeerClosed;
                        return Ok(Some(self.tls_resumed()));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "tls handshake closed by peer",
                    ));
                }
                ConnectionState::Closed => {
                    self.rx_pos += discard;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "tls handshake closed by peer",
                    ));
                }
                ConnectionState::ReadEarlyData(_) | _ => {
                    self.rx_pos += discard;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected TLS handshake state",
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Feeds all currently buffered plaintext (plain TCP) or complete decrypted TLS
    /// records directly into `on_bytes`.
    ///
    /// `on_bytes(slice)` returns `(consumed, stop)`. Any unconsumed tail of a decrypted
    /// TLS record is saved into `self.plain` for the next read.
    pub(crate) fn drain_buffered(
        &mut self,
        mut on_bytes: impl FnMut(&[u8]) -> (usize, bool),
    ) -> io::Result<DrainOutcome> {
        if self.plain_pos < self.plain.len() {
            let slice = &self.plain[self.plain_pos..];
            let (used, stop) = on_bytes(slice);
            debug_assert!(used <= slice.len());
            self.plain_pos += used;
            self.record_consumed(used);
            if self.plain_pos == self.plain.len() {
                self.plain.clear();
                self.plain_pos = 0;
            }
            if stop || self.plain_pos < self.plain.len() {
                return Ok(DrainOutcome::Stopped);
            }
        }

        if let Some(err) = self.tls_error.take() {
            return Err(err);
        }
        if matches!(self.tls_status, TlsStatus::Closed | TlsStatus::Failed) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TLS connection closed",
            ));
        }

        let Some(tls) = self.tls.as_deref_mut() else {
            if self.rx_pos < self.rx_end {
                let slice = &self.rx_buf[self.rx_pos..self.rx_end];
                let (used, stop) = on_bytes(slice);
                debug_assert!(used <= slice.len());
                self.rx_pos += used;
                self.record_consumed(used);
                if self.rx_pos == self.rx_end {
                    self.rx_pos = 0;
                    self.rx_end = 0;
                }
                if stop || self.rx_pos < self.rx_end {
                    return Ok(DrainOutcome::Stopped);
                }
            }
            return Ok(if self.tcp_eof {
                DrainOutcome::Eof
            } else {
                DrainOutcome::NeedRead
            });
        };

        if self.tls_status == TlsStatus::PeerClosed {
            return Ok(DrainOutcome::Eof);
        }

        if matches!(self.flush_mode, FlushMode::BeforeRead) && self.tx_pos < self.tx_buf.len() {
            return Ok(DrainOutcome::NeedFlush);
        }

        while self.rx_pos < self.rx_end || self.tls_needs_poll || tls.wants_write() {
            self.rx_has_unprocessed = false;
            let UnbufferedStatus { mut discard, state } =
                tls.process_tls_records(&mut self.rx_buf[self.rx_pos..self.rx_end]);
            let state = match state {
                Ok(state) => state,
                Err(err) => {
                    self.rx_pos += discard;
                    self.tls_status = TlsStatus::Failed;
                    self.tls_needs_poll = false;
                    drain_fatal_alert_into_tx(tls, &mut self.tx_buf);
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                }
            };
            match state {
                ConnectionState::ReadTraffic(mut traffic) => {
                    let mut stopped = false;
                    let mut err_out = None;
                    let mut consumed_total = 0usize;
                    while let Some(rec) = traffic.next_record() {
                        match rec {
                            Ok(rec) => {
                                discard += rec.discard;
                                let payload = rec.payload;
                                account_bytes(
                                    &self.link,
                                    self.wait.as_ref(),
                                    self.usage.as_ref(),
                                    &mut self.unpaid,
                                    payload.len() as u64,
                                );
                                if stopped {
                                    self.plain.extend_from_slice(payload);
                                } else {
                                    let (used, stop) = on_bytes(payload);
                                    debug_assert!(used <= payload.len());
                                    consumed_total += used;
                                    if used < payload.len() {
                                        self.plain.extend_from_slice(&payload[used..]);
                                    }
                                    if stop || used < payload.len() {
                                        stopped = true;
                                    }
                                }
                            }
                            Err(err) => {
                                err_out = Some(err);
                                break;
                            }
                        }
                    }
                    drop(traffic);
                    self.rx_pos += discard;
                    if self.rx_pos == self.rx_end {
                        self.rx_pos = 0;
                        self.rx_end = 0;
                    }
                    if consumed_total > 0 {
                        self.consumed += consumed_total as u64;
                        if let Some(progress) = &self.diag_progress {
                            progress.store(self.consumed - self.diag_base, Ordering::Release);
                        }
                    }
                    if let Some(err) = err_out {
                        self.tls_status = TlsStatus::Failed;
                        self.tls_needs_poll = false;
                        drain_fatal_alert_into_tx(tls, &mut self.tx_buf);
                        return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                    }
                    if stopped {
                        self.rx_has_unprocessed = self.rx_pos < self.rx_end;
                        return Ok(DrainOutcome::Stopped);
                    }
                }
                ConnectionState::EncodeTlsData(mut enc) => {
                    encode_into_tx(&mut self.tx_buf, |buf| enc.encode(buf))?;
                    self.rx_pos += discard;
                    self.tls_needs_poll = true;
                }
                ConnectionState::TransmitTlsData(transmit) => {
                    self.rx_pos += discard;
                    transmit.done();
                    self.tls_needs_poll = true;
                    // The worker polls the combined write alongside earlier replies.
                    // Waiting here would block reads on a full TCP send buffer.
                    if matches!(self.flush_mode, FlushMode::BeforeRead) {
                        return Ok(DrainOutcome::NeedFlush);
                    }
                }
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    self.rx_pos += discard;
                    self.tls_status = TlsStatus::PeerClosed;
                    self.tls_needs_poll = false;
                    return Ok(DrainOutcome::Eof);
                }
                ConnectionState::WriteTraffic(_) => {
                    self.rx_pos += discard;
                    if self.rx_pos == self.rx_end {
                        self.rx_pos = 0;
                        self.rx_end = 0;
                    }
                    self.tls_needs_poll = false;
                    break;
                }
                ConnectionState::BlockedHandshake | ConnectionState::ReadEarlyData(_) | _ => {
                    self.rx_pos += discard;
                    self.tls_status = TlsStatus::Failed;
                    self.tls_needs_poll = false;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected TLS state after handshake",
                    ));
                }
            }
        }

        if self.tcp_eof {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                UNEXPECTED_EOF_MSG,
            ));
        }
        Ok(DrainOutcome::NeedRead)
    }

    /// Reads more bytes from TCP into `rx_buf`, compacting any leftover partial TLS
    /// record to the front first so every `recv()` uses the full buffer width. On plain
    /// TCP, immediately accounts received bytes.
    pub(crate) async fn read_tcp_more(&mut self) -> io::Result<usize> {
        self.prepare_rx_space()?;
        let n = self.tcp.read(&mut self.rx_buf[self.rx_end..]).await?;
        if n == 0 {
            self.tcp_eof = true;
            return Ok(0);
        }
        self.rx_end += n;
        if self.tls.is_none() {
            self.account(n as u64);
        }
        Ok(n)
    }

    /// Writes `data` (encrypting through TLS when enabled) and flushes to TCP without
    /// reading from the socket. Leaves unread ciphertext buffered in `rx_buf` untouched
    /// when `rx_has_unprocessed` is set; otherwise decrypts any already-buffered records
    /// into `plain` before encrypting `data`.
    pub(crate) async fn write_all_flushed(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some(err) = self.tls_error.take() {
            self.try_flush_alert().await;
            return Err(err);
        }
        if matches!(self.tls_status, TlsStatus::Closed | TlsStatus::Failed) {
            self.try_flush_alert().await;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TLS connection closed",
            ));
        }
        self.flush_tx().await?;
        if self.tls.is_none() {
            self.tcp.write_all(data).await?;
            return self.tcp.flush().await;
        }
        if let Err(err) = self.encrypt_command(data) {
            self.try_flush_alert().await;
            return Err(err);
        }
        self.flush_tx().await
    }

    pub(crate) const fn writing_follower(&self) -> bool {
        matches!(self.flush_mode, FlushMode::AlongsideRead)
    }

    pub(crate) fn control_pending(&self) -> bool {
        !self.writing_follower() && (self.tx_pos < self.tx_buf.len() || self.tls_needs_poll)
    }

    /// Stage exactly once. Only the TCP offset changes when a write is interrupted.
    pub(crate) fn stage_follower(&mut self, data: &[u8]) -> io::Result<()> {
        debug_assert_eq!(self.tx_buf.len(), 0);
        if self.tcp_eof || self.tls_error.is_some() || self.tls_status != TlsStatus::Active {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.tls.is_some() {
            self.encrypt_command(data)?;
        } else {
            self.tx_buf.extend_from_slice(data);
        }
        self.flush_mode = FlushMode::AlongsideRead;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn write_prefix(&mut self) {
        self.tcp.write_all(&self.tx_buf[..1]).await.unwrap();
        self.tx_pos = 1;
    }

    /// Later writes fail while TLS still has a control message to answer.
    #[cfg(test)]
    pub(crate) async fn break_write(&mut self) {
        self.tcp.shutdown().await.unwrap();
        self.tls_needs_poll = true;
    }

    pub(crate) fn clear_tx(&mut self) {
        self.tx_buf.clear();
        self.tx_pos = 0;
        self.flush_mode = FlushMode::BeforeRead;
    }

    fn encrypt_command(&mut self, data: &[u8]) -> io::Result<()> {
        while let Some(tls) = self.tls.as_deref_mut() {
            let pass_rx = !self.rx_has_unprocessed;
            let UnbufferedStatus { mut discard, state } = if pass_rx {
                tls.process_tls_records(&mut self.rx_buf[self.rx_pos..self.rx_end])
            } else {
                tls.process_tls_records(&mut [])
            };
            let state = match state {
                Ok(state) => state,
                Err(err) => {
                    if pass_rx {
                        self.rx_pos += discard;
                    }
                    self.tls_status = TlsStatus::Failed;
                    self.tls_needs_poll = false;
                    drain_fatal_alert_into_tx(tls, &mut self.tx_buf);
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                }
            };
            match state {
                ConnectionState::EncodeTlsData(mut enc) => {
                    if pass_rx {
                        self.rx_pos += discard;
                    }
                    encode_into_tx(&mut self.tx_buf, |buf| enc.encode(buf))?;
                }
                ConnectionState::TransmitTlsData(transmit) => {
                    if pass_rx {
                        self.rx_pos += discard;
                    }
                    transmit.done();
                    // The command follows the control flight in the same TCP write.
                }
                ConnectionState::ReadTraffic(mut traffic) => {
                    // Defensive: `drain_buffered` normally empties `received_plaintext`.
                    let (extra_discard, total_plain, err_out) =
                        stash_traffic(&mut traffic, &mut self.plain);
                    discard += extra_discard;
                    drop(traffic);
                    if pass_rx {
                        self.advance_rx(discard);
                        self.rx_has_unprocessed = self.rx_pos < self.rx_end;
                    }
                    self.account(total_plain);
                    if let Some(err) = err_out {
                        self.record_fatal_tls();
                        return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                    }
                }
                ConnectionState::PeerClosed => {
                    if pass_rx {
                        self.rx_pos += discard;
                    }
                    self.tls_status = TlsStatus::PeerClosed;
                    self.tls_needs_poll = false;
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                ConnectionState::Closed => {
                    if pass_rx {
                        self.rx_pos += discard;
                    }
                    self.tls_status = TlsStatus::Closed;
                    self.tls_needs_poll = false;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "TLS connection closed",
                    ));
                }
                ConnectionState::WriteTraffic(mut wt) => {
                    let encrypted = encrypt_into_tx(&mut self.tx_buf, |buf| wt.encrypt(data, buf));
                    if pass_rx {
                        self.advance_rx(discard);
                    }
                    self.tls_needs_poll = false;
                    match encrypted {
                        Ok(()) => break,
                        Err(err) => {
                            // TLS 1.2 key exhaustion queues `close_notify`; flush best-effort.
                            self.record_fatal_tls();
                            return Err(err);
                        }
                    }
                }
                ConnectionState::BlockedHandshake | ConnectionState::ReadEarlyData(_) | _ => {
                    if pass_rx {
                        self.rx_pos += discard;
                    }
                    self.tls_status = TlsStatus::Failed;
                    self.tls_needs_poll = false;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected TLS state on write",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Sends TLS `close_notify` (when TLS is enabled) and shuts down the TCP write half.
    /// Accounts any complete TLS records still buffered in `rx_buf` before queuing the
    /// local close alert, then marks TLS terminal so `Drop` never re-enters `rustls`.
    pub(crate) async fn shutdown(&mut self) -> io::Result<()> {
        if let Some(err) = self.tls_error.take() {
            self.try_flush_alert().await;
            let _ = self.tcp.shutdown().await;
            return Err(err);
        }
        match self.tls_status {
            TlsStatus::Failed => {
                self.try_flush_alert().await;
                let _ = self.tcp.shutdown().await;
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "TLS connection closed",
                ));
            }
            TlsStatus::Closed => {
                self.flush_tx().await?;
                return self.tcp.shutdown().await;
            }
            TlsStatus::Active | TlsStatus::PeerClosed => {}
        }
        if self.tls.is_some() {
            self.flush_tx().await?;
            while let Some(tls) = self.tls.as_deref_mut() {
                self.rx_has_unprocessed = false;
                let UnbufferedStatus { mut discard, state } =
                    tls.process_tls_records(&mut self.rx_buf[self.rx_pos..self.rx_end]);
                let state = match state {
                    Ok(state) => state,
                    Err(err) => {
                        self.rx_pos += discard;
                        self.tls_status = TlsStatus::Failed;
                        self.tls_needs_poll = false;
                        drain_fatal_alert_into_tx(tls, &mut self.tx_buf);
                        self.try_flush_alert().await;
                        let _ = self.tcp.shutdown().await;
                        return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                    }
                };
                match state {
                    ConnectionState::EncodeTlsData(mut enc) => {
                        self.rx_pos += discard;
                        encode_into_tx(&mut self.tx_buf, |buf| enc.encode(buf))?;
                    }
                    ConnectionState::TransmitTlsData(transmit) => {
                        self.rx_pos += discard;
                        transmit.done();
                        self.flush_tx().await?;
                    }
                    ConnectionState::ReadTraffic(mut traffic) => {
                        let (extra_discard, total_plain, err_out) =
                            stash_traffic(&mut traffic, &mut self.plain);
                        discard += extra_discard;
                        drop(traffic);
                        self.advance_rx(discard);
                        self.account(total_plain);
                        if let Some(err) = err_out {
                            self.record_fatal_tls();
                            self.try_flush_alert().await;
                            let _ = self.tcp.shutdown().await;
                            return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                        }
                    }
                    ConnectionState::PeerClosed => {
                        self.advance_rx(discard);
                        self.tls_status = TlsStatus::PeerClosed;
                        self.tls_needs_poll = false;
                    }
                    ConnectionState::WriteTraffic(mut wt) => {
                        let res =
                            encrypt_into_tx(&mut self.tx_buf, |buf| wt.queue_close_notify(buf));
                        self.advance_rx(discard);
                        self.tls_status = if res.is_ok() {
                            TlsStatus::Closed
                        } else {
                            TlsStatus::Failed
                        };
                        self.tls_needs_poll = false;
                        res?;
                        break;
                    }
                    ConnectionState::Closed
                    | ConnectionState::BlockedHandshake
                    | ConnectionState::ReadEarlyData(_)
                    | _ => {
                        self.tls_status = TlsStatus::Closed;
                        self.tls_needs_poll = false;
                        break;
                    }
                }
            }
            self.flush_tx().await?;
        }
        self.tcp.shutdown().await
    }

    /// Cancel-safe flush of any staged bytes in `tx_buf[tx_pos..]`.
    pub(crate) async fn flush_tx(&mut self) -> io::Result<()> {
        if self.tx_pos >= self.tx_buf.len() {
            self.clear_tx();
            return Ok(());
        }
        while self.tx_pos < self.tx_buf.len() {
            let n = self.tcp.write(&self.tx_buf[self.tx_pos..]).await?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            self.tx_pos += n;
        }
        self.clear_tx();
        self.tcp.flush().await
    }

    /// Single non-blocking best-effort attempt to push a queued fatal TLS alert to TCP
    /// without delaying or masking the primary TLS error.
    pub(crate) async fn try_flush_alert(&mut self) {
        if self.tx_pos >= self.tx_buf.len() {
            self.clear_tx();
            return;
        }
        std::future::poll_fn(|cx| {
            while self.tx_pos < self.tx_buf.len() {
                match Pin::new(&mut self.tcp).poll_write(cx, &self.tx_buf[self.tx_pos..]) {
                    Poll::Ready(Ok(0) | Err(_)) | Poll::Pending => {
                        return Poll::Ready(());
                    }
                    Poll::Ready(Ok(n)) => self.tx_pos += n,
                }
            }
            let _ = Pin::new(&mut self.tcp).poll_flush(cx);
            Poll::Ready(())
        })
        .await;
        if self.tx_pos >= self.tx_buf.len() {
            self.clear_tx();
        }
    }

    /// Waits silently on an idle connection until the peer closes it or sends unasked
    /// application bytes. Consumes 0 bytes; cancel safe.
    pub(crate) async fn hung_up(&mut self) {
        if self.plain_pos < self.plain.len()
            || self.tls_error.is_some()
            || self.tls_status != TlsStatus::Active
            || self.tcp_eof
        {
            return;
        }
        if self.tls.is_none() {
            if self.rx_pos < self.rx_end {
                return;
            }
            if let Err(err) = self.read_tcp_more().await {
                self.tls_error = Some(err);
            }
            return;
        }
        loop {
            if self.tx_pos < self.tx_buf.len()
                && let Err(err) = self.flush_tx().await
            {
                self.tls_error = Some(err);
                return;
            }
            match self.drain_buffered(|chunk| (0, !chunk.is_empty())) {
                Ok(DrainOutcome::Stopped | DrainOutcome::Eof) => return,
                Ok(DrainOutcome::NeedFlush) => {}
                Ok(DrainOutcome::NeedRead) => match self.read_tcp_more().await {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(err) => {
                        self.tls_error = Some(err);
                        return;
                    }
                },
                Err(err) => {
                    self.tls_error = Some(err);
                    return;
                }
            }
        }
    }

    /// Ensures contiguous tail space in `rx_buf` for the next TCP read: resets to 0 for
    /// free when empty, and shifts any remaining partial TLS record (< 18.4 KB, hot in L1)
    /// to the front so every `recv()` receives the full buffer width instead of fragmenting
    /// into smaller syscalls.
    fn prepare_rx_space(&mut self) -> io::Result<()> {
        if self.rx_pos == self.rx_end {
            self.rx_pos = 0;
            self.rx_end = 0;
            return Ok(());
        }
        if self.rx_pos > 0 {
            self.rx_buf.copy_within(self.rx_pos..self.rx_end, 0);
            self.rx_end -= self.rx_pos;
            self.rx_pos = 0;
        }
        if self.rx_end == self.rx_buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS record or handshake message exceeds receive buffer",
            ));
        }
        Ok(())
    }

    fn advance_rx(&mut self, discard: usize) {
        self.rx_pos += discard;
        if self.rx_pos == self.rx_end {
            self.rx_pos = 0;
            self.rx_end = 0;
        }
    }

    fn record_fatal_tls(&mut self) {
        self.tls_status = TlsStatus::Failed;
        self.tls_needs_poll = false;
        if let Some(tls) = self.tls.as_deref_mut() {
            drain_fatal_alert_into_tx(tls, &mut self.tx_buf);
        }
    }

    fn tls_resumed(&self) -> bool {
        self.tls
            .as_ref()
            .is_some_and(|t| t.handshake_kind() == Some(HandshakeKind::Resumed))
    }

    fn account(&mut self, bytes: u64) {
        account_bytes(
            &self.link,
            self.wait.as_ref(),
            self.usage.as_ref(),
            &mut self.unpaid,
            bytes,
        );
    }

    fn record_consumed(&mut self, amt: usize) {
        if amt > 0 {
            self.consumed += amt as u64;
            if let Some(progress) = &self.diag_progress {
                progress.store(self.consumed - self.diag_base, Ordering::Release);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn rx_buffered(&self) -> &[u8] {
        &self.rx_buf[self.rx_pos..self.rx_end]
    }

    #[cfg(test)]
    pub(crate) fn plain_buffered_len(&self) -> usize {
        self.plain.len() - self.plain_pos
    }

    #[cfg(test)]
    pub(crate) fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    #[cfg(test)]
    pub(crate) fn handshake_kind(&self) -> Option<HandshakeKind> {
        self.tls.as_deref().and_then(|t| t.handshake_kind())
    }
}

impl Drop for Metered {
    fn drop(&mut self) {
        let (Some(tls), Some(usage)) = (self.tls.as_deref_mut(), self.usage.as_ref()) else {
            return;
        };
        if self.tls_status != TlsStatus::Active || self.rx_pos >= self.rx_end {
            return;
        }
        // Account for any complete TLS records still buffered in `rx_buf` when closed.
        // Bytes already moved into `self.plain` were accounted when decrypted.
        let mut extra = 0u64;
        while self.rx_pos < self.rx_end {
            let UnbufferedStatus { mut discard, state } =
                tls.process_tls_records(&mut self.rx_buf[self.rx_pos..self.rx_end]);
            let Ok(state) = state else {
                break;
            };
            match state {
                ConnectionState::ReadTraffic(mut traffic) => {
                    let mut failed = false;
                    while let Some(rec) = traffic.next_record() {
                        if let Ok(rec) = rec {
                            discard += rec.discard;
                            extra += rec.payload.len() as u64;
                        } else {
                            failed = true;
                            break;
                        }
                    }
                    drop(traffic);
                    self.rx_pos += discard;
                    if failed {
                        break;
                    }
                }
                ConnectionState::EncodeTlsData(mut enc) => {
                    if encode_into_tx(&mut self.tx_buf, |buf| enc.encode(buf)).is_err() {
                        break;
                    }
                    self.tx_buf.clear();
                    self.rx_pos += discard;
                }
                ConnectionState::TransmitTlsData(transmit) => {
                    self.rx_pos += discard;
                    transmit.done();
                }
                ConnectionState::WriteTraffic(_)
                | ConnectionState::PeerClosed
                | ConnectionState::Closed
                | ConnectionState::BlockedHandshake
                | ConnectionState::ReadEarlyData(_)
                | _ => break,
            }
        }
        if extra > 0 {
            usage.add(extra);
        }
    }
}

/// Drains `ReadTraffic` into `plain`, returning `(additional_discard, plaintext_bytes, error)`.
fn stash_traffic(
    traffic: &mut ReadTraffic<'_, '_, ClientConnectionData>,
    plain: &mut Vec<u8>,
) -> (usize, u64, Option<rustls::Error>) {
    let mut discard = 0usize;
    let mut total_plain = 0u64;
    let mut err_out = None;
    while let Some(rec) = traffic.next_record() {
        match rec {
            Ok(rec) => {
                discard += rec.discard;
                total_plain += rec.payload.len() as u64;
                plain.extend_from_slice(rec.payload);
            }
            Err(err) => {
                err_out = Some(err);
                break;
            }
        }
    }
    (discard, total_plain, err_out)
}

fn account_bytes(
    link: &Link,
    wait: Option<&Arc<Wait>>,
    usage: Option<&Arc<Usage>>,
    unpaid: &mut u64,
    bytes: u64,
) {
    if bytes > 0 {
        let now = now_ns();
        link.record_byte(now);
        if let Some(wait) = wait {
            wait.progressed(now);
        }
        if let Some(usage) = usage {
            usage.add(bytes);
        }
        *unpaid += bytes;
    }
}

fn write_into_tx<E>(
    out: &mut Vec<u8>,
    mut write: impl FnMut(&mut [u8]) -> Result<usize, E>,
    insufficient_size: impl Fn(&E) -> Option<usize>,
    map_err: impl FnOnce(E) -> io::Error,
) -> io::Result<()> {
    let at = out.len();
    let mut room = INITIAL_TX_SCRATCH;
    loop {
        out.resize(at + room, 0);
        match write(&mut out[at..]) {
            Ok(n) => {
                out.truncate(at + n);
                return Ok(());
            }
            Err(err) => match insufficient_size(&err) {
                Some(required) if required > room => room = required,
                _ => {
                    out.truncate(at);
                    return Err(map_err(err));
                }
            },
        }
    }
}

/// Appends bytes produced by `EncodeTlsData::encode` into `out`, resizing on `InsufficientSize`.
fn encode_into_tx(
    out: &mut Vec<u8>,
    write: impl FnMut(&mut [u8]) -> Result<usize, EncodeError>,
) -> io::Result<()> {
    write_into_tx(
        out,
        write,
        |err| match err {
            EncodeError::InsufficientSize(InsufficientSizeError { required_size }) => {
                Some(*required_size)
            }
            EncodeError::AlreadyEncoded => None,
        },
        |err| io::Error::new(io::ErrorKind::InvalidData, err),
    )
}

/// Appends bytes produced by `WriteTraffic::encrypt` / `queue_close_notify` into `out`,
/// resizing on `InsufficientSize`.
fn encrypt_into_tx(
    out: &mut Vec<u8>,
    write: impl FnMut(&mut [u8]) -> Result<usize, EncryptError>,
) -> io::Result<()> {
    write_into_tx(
        out,
        write,
        |err| match err {
            EncryptError::InsufficientSize(InsufficientSizeError { required_size }) => {
                Some(*required_size)
            }
            EncryptError::EncryptExhausted => None,
        },
        |err| io::Error::new(io::ErrorKind::BrokenPipe, err),
    )
}

/// Extracts any fatal alert queued in `rustls` after a protocol error into `out`.
/// Loops only while `tls.wants_write()` (`!sendable_tls.is_empty()`), so `rustls` pops
/// `sendable_tls` (`EncodeTlsData`) before touching `incoming_tls` or `deframe`.
fn drain_fatal_alert_into_tx(tls: &mut UnbufferedClientConnection, out: &mut Vec<u8>) {
    while tls.wants_write() {
        let UnbufferedStatus { state, .. } = tls.process_tls_records(&mut []);
        match state {
            Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                if encode_into_tx(out, |buf| enc.encode(buf)).is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
}

#[cfg(fuzzing)]
mod fuzz;
#[cfg(fuzzing)]
pub use fuzz::fuzz_transport;
