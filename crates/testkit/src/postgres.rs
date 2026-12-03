//! A PostgreSQL server on `127.0.0.1` that speaks only the start of a login, so tests can
//! make the real driver fail the way a real server makes it fail.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

/// The `SSLRequest` code (`1234 5679`).
const SSL_REQUEST: u32 = 80_877_103;

/// How a [`FakePostgres`] answers a login.
#[derive(Clone, Debug)]
pub enum Login {
    /// Sends an `ErrorResponse` with this SQLSTATE and message.
    Reject { code: String, message: String },
    /// Starts SCRAM-SHA-256 and answers the client's first message, so the driver
    /// prepares the password (`SASLprep`) next.
    Scram,
    /// Accepts TLS with a fresh self-signed certificate, which a client that checks
    /// certificates refuses.
    UntrustedTls,
}

/// Answers every connection with its [`Login`], then hangs up. Refuses TLS, except for
/// [`Login::UntrustedTls`]. Stops accepting and closes open logins when dropped.
pub struct FakePostgres {
    addr: SocketAddr,
    accept: JoinHandle<()>,
}

impl FakePostgres {
    pub async fn start(login: Login) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let login = Arc::new(login);
        let accept = tokio::spawn(async move {
            // Dropped with this task, which aborts every login still open.
            let mut logins = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                while logins.try_join_next().is_some() {}
                let login = Arc::clone(&login);
                // A failed login only affects the test that owns it.
                logins.spawn(async move { serve(stream, &login).await });
            }
        });
        Ok(Self { addr, accept })
    }

    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for FakePostgres {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn serve(mut stream: TcpStream, login: &Login) -> io::Result<()> {
    if untyped(&mut stream).await? == SSL_REQUEST.to_be_bytes() {
        if matches!(login, Login::UntrustedTls) {
            stream.write_all(b"S").await?;
            // The client refuses the certificate, so the handshake fails here.
            let _ = crate::server::self_signed()?.accept(stream).await;
            return Ok(());
        }
        stream.write_all(b"N").await?;
        // The startup message, after the refused SSLRequest.
        untyped(&mut stream).await?;
    }
    match login {
        Login::Reject { code, message } => reject(&mut stream, code, message).await?,
        // Reached only by a client that skipped TLS.
        Login::UntrustedTls => reject(&mut stream, "08P01", "TLS required").await?,
        Login::Scram => {
            let mut body = 10_u32.to_be_bytes().to_vec();
            body.extend_from_slice(b"SCRAM-SHA-256\0\0");
            send(&mut stream, b'R', &body).await?;
            let (_, first) = typed(&mut stream).await?;
            // `SCRAM-SHA-256\0`, a length, then `n,,n=<user>,r=<client nonce>`.
            let text = String::from_utf8_lossy(&first);
            let nonce = text
                .split_once(",r=")
                .map_or("", |(_, nonce)| nonce.trim_end_matches('\0'));
            let mut body = 11_u32.to_be_bytes().to_vec();
            body.extend_from_slice(format!("r={nonce}srv,s=c2FsdA==,i=4096").as_bytes());
            send(&mut stream, b'R', &body).await?;
            // A client that accepts its password sends client-final next; one that
            // refuses it hangs up first.
            if typed(&mut stream).await.is_ok() {
                reject(&mut stream, "28P01", "password authentication failed").await?;
            }
        }
    }
    // Waits for the client to hang up, so it reads everything sent first.
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await?;
    Ok(())
}

async fn reject(stream: &mut TcpStream, code: &str, message: &str) -> io::Result<()> {
    let mut fields = Vec::new();
    for (tag, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', code),
        (b'M', message),
    ] {
        fields.push(tag);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    send(stream, b'E', &fields).await
}

/// A message without a type byte (`SSLRequest`, `StartupMessage`): its body.
async fn untyped(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let len = stream.read_u32().await?;
    body(stream, len).await
}

/// A typed message: its type and body.
async fn typed(stream: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let tag = stream.read_u8().await?;
    let len = stream.read_u32().await?;
    Ok((tag, body(stream, len).await?))
}

async fn body(stream: &mut TcpStream, len: u32) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len.saturating_sub(4))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

async fn send(stream: &mut TcpStream, tag: u8, body: &[u8]) -> io::Result<()> {
    let len =
        u32::try_from(body.len() + 4).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut message = vec![tag];
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(body);
    stream.write_all(&message).await
}
