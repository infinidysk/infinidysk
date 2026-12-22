//! Pure sans-I/O NNTP status-line and yEnc BODY reply framing.
//!
//! Callers feed buffered wire bytes into [`BodyFramer::advance`] and consume the
//! returned byte count from their read buffer. No I/O, timers, or async runtime
//! live here, so the same state machine drives both [`crate::Connection`] and
//! deterministic fuzz/unit tests.

use std::sync::Arc;

use simd_yenc::{DecodeEnd, DecoderState, crc32, decode_incremental};

use crate::article::{Body, DecodingBuffer, Expect, MAX_DECODED_LEN, Placement};
pub use crate::article::{crc_field, field};
use crate::connection::{READ_BUFFER_LEN, Sink, Streamed};
use crate::{Error, Workload};

/// Longest header/status line accepted.
pub const MAX_LINE_LEN: usize = 64 * 1024;
/// RFC 3977 caps message-ids at 250 octets.
pub(crate) const MAX_MESSAGE_ID_LEN: usize = 250;
/// Reply text kept on [`Error::Status`] and [`Error::AuthRejected`].
pub(crate) const MAX_REPLY_LEN: usize = 120;
/// Extra decode capacity so `\r\n=yend` is reached without growing the body buffer.
pub(crate) const DECODE_SLACK: usize = 64;
/// Longest rest of a `=y…` control line after the decoder consumed its `=y`.
const CONTROL_LINE_MAX: usize = MAX_LINE_LEN - 2;

/// Which timeout/progress budget applies to the next read for [`BodyFramer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    /// Reading a single protocol line (status, `=ypart`, control, or drain).
    /// `mid_line` is true while part of that line is already buffered.
    Reply { mid_line: bool },
    /// Reading preamble lines before `=ybegin` under one shared reply budget.
    Preamble,
    /// Peeking at the first line after `=ybegin` for `=ypart` under its own reply
    /// budget. A `=ypart` line found there starts a fresh line budget.
    Peek,
    /// Decoding yEnc body bytes under the body read timeout and stall guard.
    Body,
}

/// Result of one [`BodyFramer::advance`] step.
pub struct Advance {
    /// Wire bytes consumed from the input buffer.
    pub consumed: usize,
    /// True on the exact step that parsed the 3-digit NNTP status line.
    pub replied: bool,
    /// True when the step decoded body bytes and hit `DecodeEnd::None`, so a
    /// socket caller should evaluate its slow-body stall check once the read
    /// buffer drains.
    pub body_more: bool,
    /// State transition outcome.
    pub step: FrameStep,
}

/// Outcome of advancing [`BodyFramer`].
pub enum FrameStep {
    /// Feed more bytes after consuming [`Advance::consumed`].
    More,
    /// The reply finished with a decoded body or an error.
    Done(Result<Body, Error>),
}

/// Sans-I/O state machine for one NNTP `BODY` reply and its yEnc payload.
pub struct BodyFramer {
    requested: String,
    expect: Option<Expect>,
    max_decoded_len: usize,
    workload: Workload,
    line: Vec<u8>,
    state: State,
}

#[derive(Clone, Copy)]
struct BeginHeader {
    file_size: u64,
    part: Option<u32>,
    total: Option<u32>,
}

impl BeginHeader {
    /// The number and count of a part after the first, when they can be right.
    fn later_part(&self) -> Option<(u64, u64)> {
        let (part, total) = (self.part?, self.total?);
        (1 < part && part <= total).then(|| (part.into(), total.into()))
    }

    /// Where a later part that posted no `=ypart` starts, from its number and decoded
    /// length. The last part ends the file; one before it counts only when its length
    /// splits the file evenly.
    // ponytail: an uneven split or a missing `total=` has no answer. Those need the lengths
    // of all earlier parts, so a pass over the whole file.
    fn implied_offset(&self, len: usize) -> Option<u64> {
        let (part, total) = self.later_part()?;
        let len = len as u64;
        let last = self.file_size.checked_sub(len)?;
        if len == 0 || last == 0 {
            return None;
        }
        if part == total {
            return Some(last);
        }
        // No overflow: a `u32` times a length within the decoded limit.
        let even = (total - 1) * len < self.file_size && self.file_size <= total * len;
        even.then_some((part - 1) * len)
    }
}

struct BodyState {
    header: BeginHeader,
    /// A later part whose `=ypart` is missing. `offset` is 0 until its length is known and
    /// [`BeginHeader::implied_offset`] can place it. A reader that expects a position gets
    /// nothing before that.
    unplaced: bool,
    offset: u64,
    expected: usize,
    checked: bool,
    wrong: bool,
    sink: Sink,
    len: usize,
    decoder: DecoderState,
    crc: u32,
}

enum State {
    Status,
    Preamble,
    MaybeYpart {
        header: BeginHeader,
    },
    YpartLine {
        header: BeginHeader,
    },
    Body(BodyState),
    ControlLine(BodyState),
    Drain {
        error: Option<Error>,
    },
    DrainEnd {
        body: BodyState,
        posted: Option<u32>,
    },
    Finished,
}

enum LineStep {
    Complete { consumed: usize, buffered: bool },
    Partial(usize),
    TooLong,
}

impl BodyFramer {
    /// Creates a framer using the production [`MAX_DECODED_LEN`] cap.
    #[must_use]
    pub fn new(requested: String, expect: Option<Expect>, workload: Workload) -> Self {
        Self {
            requested,
            expect,
            max_decoded_len: MAX_DECODED_LEN,
            workload,
            line: Vec::new(),
            state: State::Status,
        }
    }

    /// Creates a framer capped at `max_decoded_len` (clamped to [`MAX_DECODED_LEN`]).
    #[must_use]
    pub fn with_limit(requested: String, expect: Option<Expect>, max_decoded_len: usize) -> Self {
        Self {
            requested,
            expect,
            max_decoded_len: max_decoded_len.min(MAX_DECODED_LEN),
            workload: Workload::Stream,
            line: Vec::new(),
            state: State::Status,
        }
    }

    /// Which read budget the caller should use before calling [`Self::advance`].
    #[must_use]
    pub const fn wait_kind(&self) -> WaitKind {
        match self.state {
            State::Preamble => WaitKind::Preamble,
            State::MaybeYpart { .. } => WaitKind::Peek,
            State::Body(_) => WaitKind::Body,
            State::Status
            | State::YpartLine { .. }
            | State::ControlLine(_)
            | State::Drain { .. }
            | State::DrainEnd { .. }
            | State::Finished => WaitKind::Reply {
                mid_line: !self.line.is_empty(),
            },
        }
    }

    /// True once the body has been identified as posted at the wrong offset.
    #[must_use]
    pub const fn is_wrong(&self) -> bool {
        matches!(&self.state, State::Body(body) if body.wrong)
    }

    /// Decoded bytes available to publish to a waiting reader, or `0` when nothing
    /// may be published (misplaced, wrong offset, or not in body decode).
    #[must_use]
    pub fn publishable_len(&self) -> usize {
        let (State::Body(body) | State::ControlLine(body)) = &self.state else {
            return 0;
        };
        let unplaced = body.unplaced && self.expect.is_some();
        if unplaced || body.wrong || self.misplaced(body.offset, body.expected) {
            return 0;
        }
        body.len
    }

    /// Publishes decoded bytes accumulated so far for a streaming reader.
    pub(crate) fn publish(&mut self) -> Option<Arc<Streamed>> {
        let (State::Body(body) | State::ControlLine(body)) = &mut self.state else {
            return None;
        };
        Some(body.sink.publish(body.len))
    }

    /// Reports EOF from the underlying stream.
    ///
    /// Matches [`tokio::io::AsyncBufReadExt::read_until`] under a length cap:
    /// EOF mid-line fails as [`Error::Protocol`], whereas EOF at a line start
    /// or inside the body fails as [`Error::Closed`].
    #[must_use]
    pub fn eof(&mut self) -> Error {
        let mid_line = !self.line.is_empty();
        self.line.clear();
        self.state = State::Finished;
        if mid_line {
            Error::Protocol
        } else {
            Error::Closed
        }
    }

    /// Advances the framing state machine using the currently buffered wire bytes.
    pub fn advance(&mut self, buf: &[u8]) -> Advance {
        if buf.is_empty() {
            return Advance::more(0);
        }
        match &mut self.state {
            State::Status => self.advance_status(buf),
            State::Preamble => self.advance_preamble(buf),
            State::MaybeYpart { .. } => self.advance_maybe_ypart(buf),
            State::YpartLine { .. } => self.advance_ypart_line(buf),
            State::Body(_) => self.advance_body(buf),
            State::ControlLine(_) => self.advance_control_line(buf),
            State::Drain { .. } => self.advance_drain(buf),
            State::DrainEnd { .. } => self.advance_drain_end(buf),
            State::Finished => Advance::done(0, false, Err(Error::Protocol)),
        }
    }

    fn advance_status(&mut self, buf: &[u8]) -> Advance {
        let (consumed, buffered) = match take_line(&mut self.line, buf) {
            LineStep::Complete { consumed, buffered } => (consumed, buffered),
            LineStep::Partial(consumed) => return Advance::more(consumed),
            LineStep::TooLong => {
                self.line.clear();
                self.state = State::Finished;
                return Advance::done(0, false, Err(Error::Protocol));
            }
        };
        let line = if buffered {
            self.line.as_slice()
        } else {
            &buf[..consumed]
        };
        let result = match parse_status(line) {
            Ok(code) => match code {
                222 => match check_reply_id(line, &self.requested) {
                    Ok(()) => Ok(()),
                    Err(err) => Err((true, err)),
                },
                // 451 is a provider-specific "article unavailable".
                423 | 430 | 451 => Err((true, Error::NotFound)),
                code => Err((true, unexpected_status(code, line))),
            },
            Err(err) => Err((false, err)),
        };
        if buffered {
            self.line.clear();
        }
        match result {
            Ok(()) => {
                self.state = State::Preamble;
                Advance {
                    consumed,
                    replied: true,
                    body_more: false,
                    step: FrameStep::More,
                }
            }
            Err((replied, err)) => {
                self.state = State::Finished;
                Advance::done(consumed, replied, Err(err))
            }
        }
    }

    fn advance_preamble(&mut self, buf: &[u8]) -> Advance {
        enum Action {
            Continue,
            MissingYbegin,
            MissingSize,
            Begin(BeginHeader),
        }
        let (consumed, buffered) = match take_line(&mut self.line, buf) {
            LineStep::Complete { consumed, buffered } => (consumed, buffered),
            LineStep::Partial(consumed) => return Advance::more(consumed),
            LineStep::TooLong => {
                self.line.clear();
                self.state = State::Finished;
                return Advance::done(0, false, Err(Error::Protocol));
            }
        };
        let line = if buffered {
            self.line.as_slice()
        } else {
            &buf[..consumed]
        };
        let action = if is_terminator(line) {
            Action::MissingYbegin
        } else if line.starts_with(b"=ybegin ") {
            match field::<u64>(line, b"size") {
                Some(file_size) => Action::Begin(BeginHeader {
                    file_size,
                    part: field::<u32>(line, b"part"),
                    total: field::<u32>(line, b"total"),
                }),
                None => Action::MissingSize,
            }
        } else {
            Action::Continue
        };
        if buffered {
            self.line.clear();
        }
        match action {
            Action::Continue => Advance::more(consumed),
            Action::MissingYbegin => {
                self.state = State::Finished;
                Advance::done(consumed, false, Err(Error::Yenc("missing =ybegin")))
            }
            Action::MissingSize => {
                self.state = State::Drain {
                    error: Some(Error::Yenc("missing =ybegin size")),
                };
                Advance::more(consumed)
            }
            Action::Begin(header) => {
                self.state = State::MaybeYpart { header };
                Advance::more(consumed)
            }
        }
    }

    fn advance_maybe_ypart(&mut self, buf: &[u8]) -> Advance {
        let State::MaybeYpart { header } = self.state else {
            unreachable!("checked by caller");
        };
        if buf.starts_with(b"=ypart ") {
            self.state = State::YpartLine { header };
            return self.advance_ypart_line(buf);
        }
        let expected = usize::try_from(header.file_size).unwrap_or(usize::MAX);
        // Avoid pre-allocating `file_size` (up to 32 MiB) when a multipart `=ypart ` line
        // was split across read boundaries; the control-line handler allocates `fits` once
        // `=ypart` is parsed.
        let initial_cap = if header.part.is_none() {
            expected.min(self.max_decoded_len) + DECODE_SLACK
        } else {
            0
        };
        self.state = State::Body(BodyState {
            header,
            unplaced: header.later_part().is_some(),
            offset: 0,
            expected,
            checked: false,
            wrong: false,
            sink: Sink::Owned(DecodingBuffer::with_capacity(initial_cap, self.workload)),
            len: 0,
            decoder: DecoderState::default(),
            crc: 0,
        });
        // Return `More` with 0 consumed so the caller switches to `WaitKind::Body`
        // (timing decode and applying the body stall guard) on the already-buffered bytes.
        Advance::more(0)
    }

    fn advance_ypart_line(&mut self, buf: &[u8]) -> Advance {
        let State::YpartLine { header } = self.state else {
            unreachable!("checked by caller");
        };
        let (consumed, buffered) = match take_line(&mut self.line, buf) {
            LineStep::Complete { consumed, buffered } => (consumed, buffered),
            LineStep::Partial(consumed) => return Advance::more(consumed),
            LineStep::TooLong => {
                self.line.clear();
                self.state = State::Finished;
                return Advance::done(0, false, Err(Error::Protocol));
            }
        };
        let line = if buffered {
            self.line.as_slice()
        } else {
            &buf[..consumed]
        };
        let parsed = parse_ypart(line);
        if buffered {
            self.line.clear();
        }
        let Some((offset, expected)) = parsed else {
            self.state = State::Drain {
                error: Some(Error::Yenc("invalid =ypart")),
            };
            return Advance::more(consumed);
        };
        if self.wrong_offset(offset) {
            self.state = State::Drain {
                error: Some(placement_error(header, offset, expected, None)),
            };
            return Advance::more(consumed);
        }
        let initial_cap = expected.min(self.max_decoded_len) + DECODE_SLACK;
        self.state = State::Body(BodyState {
            header,
            unplaced: false,
            offset,
            expected,
            checked: true,
            wrong: false,
            sink: Sink::Owned(DecodingBuffer::with_capacity(initial_cap, self.workload)),
            len: 0,
            decoder: DecoderState::default(),
            crc: 0,
        });
        Advance::more(consumed)
    }

    fn advance_body(&mut self, buf: &[u8]) -> Advance {
        let expect = self.expect;
        let max_decoded_len = self.max_decoded_len;
        let State::Body(body) = &mut self.state else {
            unreachable!("checked by caller");
        };
        if body.len > max_decoded_len {
            self.state = State::Finished;
            return Advance::done(0, false, Err(Error::TooLarge));
        }
        let wrong_offset = expect.is_some_and(|e| e.offset != body.offset);
        let (used, end) = body.sink.with(|data| {
            if data.capacity() == data.len() {
                let extra = if !body.checked && body.header.part.is_some() {
                    DECODE_SLACK
                } else {
                    let room = max_decoded_len
                        .saturating_sub(data.len())
                        .saturating_add(DECODE_SLACK);
                    READ_BUFFER_LEN.min(room)
                };
                // `reserve` may double past the limit; grow the same way, but never
                // beyond the limit plus the slack that lets the trailer be recognized.
                let needed = data.len().saturating_add(extra);
                let target = data
                    .capacity()
                    .saturating_mul(2)
                    .min(max_decoded_len.saturating_add(DECODE_SLACK))
                    .max(needed);
                data.reserve_exact(target - data.len());
            }
            let decoded = data.len();
            let (used, end) = decode_incremental(buf, data, &mut body.decoder);
            body.crc = crc32(body.crc, &data[decoded..]);
            if !body.checked && data.len() > decoded {
                body.checked = true;
                body.wrong = wrong_offset && !body.unplaced;
            }
            // Before anything of it is published: `checked` is set by the first
            // decoded byte, and nothing is published before that.
            if body.wrong {
                data.clear();
            }
            body.len = data.len();
            (used, end)
        });
        debug_assert!(
            used > 0 || !matches!(end, DecodeEnd::None),
            "decode_incremental stalled with non-empty spare capacity"
        );
        if body.len > max_decoded_len {
            self.state = State::Finished;
            return Advance::done(used, false, Err(Error::TooLarge));
        }
        match end {
            DecodeEnd::None => Advance {
                consumed: used,
                replied: false,
                body_more: true,
                step: FrameStep::More,
            },
            DecodeEnd::Article => {
                let State::Body(body) = std::mem::replace(&mut self.state, State::Finished) else {
                    unreachable!("checked above");
                };
                let result = self.finish_article(body);
                Advance::done(used, false, result)
            }
            DecodeEnd::Control => {
                let State::Body(body) = std::mem::replace(&mut self.state, State::Finished) else {
                    unreachable!("checked above");
                };
                self.state = State::ControlLine(body);
                Advance::more(used)
            }
        }
    }

    fn finish_article(&self, body: BodyState) -> Result<Body, Error> {
        if body.wrong || (!body.checked && self.wrong_offset(body.offset)) {
            return Err(placement_error(
                body.header,
                body.offset,
                body.expected,
                None,
            ));
        }
        // Without `=yend`, only the length shows the article is whole.
        if body.len < body.expected {
            return Err(Error::Yenc("article ended before its announced size"));
        }
        if self.misplaced(body.offset, body.len) {
            return Err(placement_error(
                body.header,
                body.offset,
                body.expected,
                Some(body.len),
            ));
        }
        Ok(Body {
            data: body.sink.finish(),
            offset: body.offset,
            file_size: body.header.file_size,
            part: body.header.part,
            total: body.header.total,
            announced: body.expected as u64,
        })
    }

    fn advance_control_line(&mut self, buf: &[u8]) -> Advance {
        // The decoder already consumed the line's `=y`, so the wire line stays under
        // the same limit as a `=ypart` line read whole after `=ybegin`.
        let (consumed, buffered) = match take_line_max(&mut self.line, buf, CONTROL_LINE_MAX) {
            LineStep::Complete { consumed, buffered } => (consumed, buffered),
            LineStep::Partial(consumed) => return Advance::more(consumed),
            LineStep::TooLong => {
                self.line.clear();
                self.state = State::Finished;
                return Advance::done(0, false, Err(Error::Protocol));
            }
        };
        let State::ControlLine(mut body) = std::mem::replace(&mut self.state, State::Finished)
        else {
            unreachable!("checked by caller");
        };
        let line = if buffered {
            self.line.as_slice()
        } else {
            &buf[..consumed]
        };
        // Rest of a `=y…` line; data resumes at a line start.
        body.decoder = DecoderState::default();
        // Data before any late range line was posted at 0, and the length proves no position.
        if body.unplaced && body.checked && line.starts_with(b"part") {
            body.unplaced = false;
            body.wrong = self.wrong_offset(body.offset);
        }
        let next = if body.wrong {
            if line.starts_with(b"end") {
                State::Drain {
                    error: Some(placement_error(
                        body.header,
                        body.offset,
                        body.expected,
                        None,
                    )),
                }
            } else {
                State::Body(body)
            }
        } else if line.starts_with(b"part ") {
            match parse_ypart(line) {
                Some((begin, len)) if self.wrong_offset(begin) => State::Drain {
                    error: Some(placement_error(body.header, begin, len, None)),
                },
                Some((begin, len)) => {
                    (body.offset, body.expected) = (begin, len);
                    body.unplaced = false;
                    let fits = len.min(self.max_decoded_len) + DECODE_SLACK;
                    body.sink.with(|data| {
                        if data.is_empty() && data.capacity() != fits {
                            *data = Vec::with_capacity(fits);
                        }
                    });
                    body.checked = true;
                    State::Body(body)
                }
                None if !body.checked => State::Drain {
                    error: Some(Error::Yenc("invalid =ypart")),
                },
                None => State::Body(body),
            }
        } else if line.starts_with(b"end") {
            // Multi-part articles check only `pcrc32` so a whole-file `crc32` on the
            // final part is never compared against one part. Single-part articles (and
            // full-file 1-of-1 parts) check `pcrc32` first and fall back to `crc32`.
            let single_file = body.offset == 0
                && body.expected as u64 == body.header.file_size
                && (body.header.part.is_none()
                    || (body.header.part == Some(1) && body.header.total == Some(1)));
            let posted = if single_file {
                crc_field(line, b"pcrc32").or_else(|| crc_field(line, b"crc32"))
            } else {
                crc_field(line, b"pcrc32")
            };
            State::DrainEnd { body, posted }
        } else {
            State::Body(body)
        };
        if buffered {
            self.line.clear();
        }
        self.state = next;
        Advance::more(consumed)
    }

    fn advance_drain(&mut self, buf: &[u8]) -> Advance {
        let (consumed, buffered) = match take_line(&mut self.line, buf) {
            LineStep::Complete { consumed, buffered } => (consumed, buffered),
            LineStep::Partial(consumed) => return Advance::more(consumed),
            LineStep::TooLong => {
                self.line.clear();
                self.state = State::Finished;
                return Advance::done(0, false, Err(Error::Protocol));
            }
        };
        let line = if buffered {
            self.line.as_slice()
        } else {
            &buf[..consumed]
        };
        let terminated = is_terminator(line);
        if buffered {
            self.line.clear();
        }
        if !terminated {
            return Advance::more(consumed);
        }
        let State::Drain { mut error } = std::mem::replace(&mut self.state, State::Finished) else {
            unreachable!("checked by caller");
        };
        let err = error.take().unwrap_or(Error::Protocol);
        Advance::done(consumed, false, Err(err))
    }

    fn advance_drain_end(&mut self, buf: &[u8]) -> Advance {
        let (consumed, buffered) = match take_line(&mut self.line, buf) {
            LineStep::Complete { consumed, buffered } => (consumed, buffered),
            LineStep::Partial(consumed) => return Advance::more(consumed),
            LineStep::TooLong => {
                self.line.clear();
                self.state = State::Finished;
                return Advance::done(0, false, Err(Error::Protocol));
            }
        };
        let line = if buffered {
            self.line.as_slice()
        } else {
            &buf[..consumed]
        };
        let terminated = is_terminator(line);
        if buffered {
            self.line.clear();
        }
        if !terminated {
            return Advance::more(consumed);
        }
        let State::DrainEnd { mut body, posted } =
            std::mem::replace(&mut self.state, State::Finished)
        else {
            unreachable!("checked by caller");
        };
        if !body.checked && self.wrong_offset(body.offset) {
            return Advance::done(
                consumed,
                false,
                Err(placement_error(
                    body.header,
                    body.offset,
                    body.expected,
                    None,
                )),
            );
        }
        if let Some(expected_crc) = posted
            && expected_crc != body.crc
        {
            return Advance::done(
                consumed,
                false,
                Err(Error::CrcMismatch {
                    expected: expected_crc,
                    actual: body.crc,
                }),
            );
        }
        // A part that cannot be placed stays at 0, as posted. No later segment takes it there, but
        // a migrated file whose sizes are a guess still plays it.
        if body.unplaced
            && let Some(offset) = body.header.implied_offset(body.len)
        {
            (body.offset, body.expected) = (offset, body.len);
        }
        // SABnzbd keeps an article whose decoded length differs from its
        // headers; only a caller's layout makes that length wrong.
        if self.misplaced(body.offset, body.len) {
            return Advance::done(
                consumed,
                false,
                Err(placement_error(
                    body.header,
                    body.offset,
                    body.expected,
                    Some(body.len),
                )),
            );
        }
        Advance::done(
            consumed,
            false,
            Ok(Body {
                data: body.sink.finish(),
                offset: body.offset,
                file_size: body.header.file_size,
                part: body.header.part,
                total: body.header.total,
                announced: body.expected as u64,
            }),
        )
    }

    fn wrong_offset(&self, offset: u64) -> bool {
        self.expect.is_some_and(|expect| expect.offset != offset)
    }

    fn misplaced(&self, offset: u64, len: usize) -> bool {
        self.expect
            .is_some_and(|expect| !expect.admits(offset, len as u64))
    }
}

impl Advance {
    const fn more(consumed: usize) -> Self {
        Self {
            consumed,
            replied: false,
            body_more: false,
            step: FrameStep::More,
        }
    }

    const fn done(consumed: usize, replied: bool, result: Result<Body, Error>) -> Self {
        Self {
            consumed,
            replied,
            body_more: false,
            step: FrameStep::Done(result),
        }
    }
}

fn take_line(line_buf: &mut Vec<u8>, buf: &[u8]) -> LineStep {
    take_line_max(line_buf, buf, MAX_LINE_LEN)
}

/// [`take_line`] with a line limit of `max` bytes, including the `\n`.
fn take_line_max(line_buf: &mut Vec<u8>, buf: &[u8], max: usize) -> LineStep {
    if line_buf.is_empty() {
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            if nl + 1 > max {
                LineStep::TooLong
            } else {
                LineStep::Complete {
                    consumed: nl + 1,
                    buffered: false,
                }
            }
        } else if buf.len() >= max {
            LineStep::TooLong
        } else {
            line_buf.extend_from_slice(buf);
            LineStep::Partial(buf.len())
        }
    } else if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
        if line_buf.len() + nl + 1 > max {
            LineStep::TooLong
        } else {
            line_buf.extend_from_slice(&buf[..=nl]);
            LineStep::Complete {
                consumed: nl + 1,
                buffered: true,
            }
        }
    } else if line_buf.len() + buf.len() >= max {
        LineStep::TooLong
    } else {
        line_buf.extend_from_slice(buf);
        LineStep::Partial(buf.len())
    }
}

fn placement_error(header: BeginHeader, offset: u64, len: usize, decoded: Option<usize>) -> Error {
    Error::Placement(Box::new(Placement {
        offset,
        len: len as u64,
        decoded: decoded.map(|n| n as u64),
        file_size: header.file_size,
        part: header.part,
        total: header.total,
        provider: 0,
        providers: 1,
        agree: true,
    }))
}

fn unexpected_status(code: u16, line: &[u8]) -> Error {
    Error::Status {
        code,
        reply: clean_reply(&String::from_utf8_lossy(line.get(3..).unwrap_or_default())),
    }
}

/// Parses the 3-digit NNTP status code at the start of a reply line.
pub fn parse_status(line: &[u8]) -> Result<u16, Error> {
    line.get(..3)
        .filter(|digits| digits.iter().all(u8::is_ascii_digit))
        .map(|digits| {
            digits
                .iter()
                .fold(0, |code, &d| code * 10 + u16::from(d - b'0'))
        })
        .ok_or(Error::Protocol)
}

/// Reply text without control characters, trimmed and cut to [`MAX_REPLY_LEN`] bytes.
pub fn clean_reply(text: &str) -> Box<str> {
    let reply: String = text.chars().filter(|c| !c.is_control()).collect();
    let reply = reply.trim();
    let mut end = reply.len().min(MAX_REPLY_LEN);
    while !reply.is_char_boundary(end) {
        end -= 1;
    }
    reply[..end].into()
}

/// What a refused greeting or login says about the provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No free connection for this account; the login itself may be fine.
    Limit,
    /// The credentials or the account were refused.
    Login,
    /// Nothing definite: treated like any other failed connect.
    Unexplained,
}

/// A greeting other than 200 or 201: only explicit connection-limit text is definite.
#[must_use]
pub fn greeting_reply(code: u16, reply: &str) -> Refusal {
    if matches!(code, 400 | 481 | 482 | 502) && names_connection_limit(reply) {
        Refusal::Limit
    } else {
        Refusal::Unexplained
    }
}

/// A refused `AUTHINFO USER` or `AUTHINFO PASS`. Connection-limit text comes first:
/// providers send it with 481 too (as SABnzbd and the C# client also treat it).
#[must_use]
pub fn login_reply(code: u16, reply: &str) -> Refusal {
    match code {
        400 | 481 | 482 | 502 if names_connection_limit(reply) => Refusal::Limit,
        // RFC 4643 §2.3.2: 481 rejected, 482 out of sequence; RFC 2980: 452 rejected.
        452 | 481 | 482 => Refusal::Login,
        500 | 502 if names_login_problem(reply) => Refusal::Login,
        _ => Refusal::Unexplained,
    }
}

/// "Too many connections", "connection limit (8) reached", "maximum 20 connections".
/// Byte and download quotas are account problems, not connection limits.
fn names_connection_limit(reply: &str) -> bool {
    let lower = reply.to_ascii_lowercase();
    if ["quota", "byte", "download"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return false;
    }
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let connections = |w: &&str| matches!(*w, "connection" | "connections" | "sessions" | "logins");
    words.iter().enumerate().any(|(i, word)| {
        let ahead = |skip: usize, within: usize| words.iter().skip(i + skip).take(within);
        match *word {
            "connection" | "connections" => words.get(i + 1) == Some(&"limit"),
            "too" if words.get(i + 1) == Some(&"many") => {
                ahead(2, 3).any(|w| connections(w) || *w == "users")
            }
            "max" | "maximum" => ahead(1, 3).any(connections),
            _ => false,
        }
    })
}

/// Words a 500 or 502 to AUTHINFO uses for refused credentials or a closed account.
fn names_login_problem(reply: &str) -> bool {
    let lower = reply.to_ascii_lowercase();
    [
        "username",
        "password",
        "authen",
        "invalid",
        "access denied",
        "account",
        "expired",
        "suspended",
        "disabled",
        "credits",
        "paym",
        "quota",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

pub(crate) fn validate_message_id(message_id: &str) -> Result<(), Error> {
    if !is_message_id(message_id.as_bytes()) {
        return Err(Error::InvalidArgument("message-id"));
    }
    Ok(())
}

/// A message-id without its angle brackets that we would send.
fn is_message_id(id: &[u8]) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MESSAGE_ID_LEN
        && id
            .iter()
            .all(|&b| b.is_ascii_graphic() && b != b'<' && b != b'>')
}

/// Checks the message-id a 222 or 223 status line names against the one requested.
/// The id is the first word after the code, or the second when the first is the article
/// number; later words are free text. A reply without one (`222 body follows`, `223 0`)
/// passes. A named id must match byte for byte: two ids differing only in case are two
/// articles. A word that starts like an id but is not one we could have sent (`<`, `<>`,
/// `<a`, `<a><b>`) fails as [`Error::Protocol`], never as another article.
pub fn check_reply_id(line: &[u8], requested: &str) -> Result<(), Error> {
    let mut words = line
        .get(3..)
        .unwrap_or_default()
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty());
    let mut word = words.next();
    if word.is_some_and(|w| w.iter().all(u8::is_ascii_digit)) {
        word = words.next();
    }
    let Some(word) = word.filter(|w| w.first() == Some(&b'<')) else {
        return Ok(());
    };
    match word.strip_prefix(b"<").and_then(|w| w.strip_suffix(b">")) {
        Some(id) if is_message_id(id) => {
            if id == requested.as_bytes() {
                Ok(())
            } else {
                Err(Error::WrongArticle)
            }
        }
        _ => Err(Error::Protocol),
    }
}

/// True when `line` is the NNTP multi-line dot terminator (`.\r\n` or `.\n`).
#[must_use]
pub fn is_terminator(line: &[u8]) -> bool {
    matches!(line, b".\r\n" | b".\n")
}

/// `(offset, len)` from `=ypart begin=… end=…` (one-based, inclusive).
#[must_use]
pub fn parse_ypart(line: &[u8]) -> Option<(u64, usize)> {
    let begin = field::<u64>(line, b"begin")?;
    let end = field::<u64>(line, b"end")?;
    let len = end.checked_sub(begin)?.checked_add(1)?;
    Some((begin.checked_sub(1)?, usize::try_from(len).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &[u8] = b"223 0 <sentinel@test>\r\n";

    fn drive(
        wire: &[u8],
        chunk_size: usize,
        expect: Option<Expect>,
        limit: usize,
    ) -> (Result<Body, Error>, usize) {
        let mut framer = BodyFramer::with_limit("req@test".to_owned(), expect, limit);
        let mut pos = 0;
        loop {
            if pos >= wire.len() {
                return (Err(framer.eof()), pos);
            }
            let end = (pos + chunk_size).min(wire.len());
            let adv = framer.advance(&wire[pos..end]);
            pos += adv.consumed;
            if let FrameStep::Done(res) = adv.step {
                return (res, pos);
            }
        }
    }

    #[test]
    fn single_chunk_body_past_limit_fails_as_too_large() {
        let payload = vec![b'A'; 40];
        let encoded = vec![b'A'.wrapping_add(42); 40];
        let crc = crc32(0, &payload);
        let mut wire = b"222 0 <req@test>\r\n=ybegin line=128 size=40 name=a.bin\r\n".to_vec();
        wire.extend_from_slice(&encoded);
        wire.extend_from_slice(format!("\r\n=yend size=40 crc32={crc:08x}\r\n.\r\n").as_bytes());

        // Under a 32-byte limit, both single-chunk and 1-byte chunked reads must reject.
        let (whole, _) = drive(&wire, wire.len(), None, 32);
        let (chunked, _) = drive(&wire, 1, None, 32);
        assert!(matches!(whole, Err(Error::TooLarge)), "got {whole:?}");
        assert!(matches!(chunked, Err(Error::TooLarge)), "got {chunked:?}");

        // Under an exact 40-byte limit, both decode identically.
        let (ok, used) = drive(&wire, wire.len(), None, 40);
        assert_eq!(ok.unwrap().data.as_ref(), payload.as_slice());
        assert_eq!(used, wire.len());
    }

    #[test]
    fn ypart_line_limit_is_the_same_whole_and_split() {
        let data = b"abcd";
        for (total, kept) in [(MAX_LINE_LEN, true), (MAX_LINE_LEN + 1, false)] {
            let mut line = b"=ypart begin=1 end=4 pad=".to_vec();
            line.resize(total - 2, b'x');
            line.extend_from_slice(b"\r\n");
            let mut wire =
                b"222 0 <req@test>\r\n=ybegin part=1 line=128 size=4 name=a\r\n".to_vec();
            wire.extend_from_slice(&line);
            wire.extend_from_slice(&simd_yenc::encode(data, 128));
            wire.extend_from_slice(b"\r\n.\r\n");
            // Whole, the peek sees `=ypart `; in two-byte reads the decoder takes `=y`.
            for chunk in [wire.len(), 2] {
                let (res, _) = drive(&wire, chunk, None, 1024);
                if kept {
                    assert_eq!(
                        res.unwrap().data.as_ref(),
                        data,
                        "{total} bytes, chunk {chunk}"
                    );
                } else {
                    assert!(
                        matches!(res, Err(Error::Protocol)),
                        "{total} bytes, chunk {chunk}: {res:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_later_part_without_ypart_is_placed_by_its_number() {
        // Numbers, file size, decoded length and the offset they give, if any.
        let cases = [
            // Three articles of 4, 4 and 2 bytes.
            ("part=2 total=3", 10, 4, Some(4)),
            ("part=3 total=3", 10, 2, Some(8)),
            // Not an even split, no part count, or numbers that cannot be right.
            ("part=2 total=3", 10, 3, None),
            ("part=2 total=3", 10, 5, None),
            ("part=2", 10, 4, None),
            ("part=4 total=3", 10, 4, None),
            // The whole file, whatever its number.
            ("part=2 total=2", 4, 4, None),
        ];
        for (number, size, len, offset) in cases {
            let data = vec![b'a'; len];
            let mut wire =
                format!("222 0 <req@test>\r\n=ybegin {number} line=128 size={size} name=a\r\n")
                    .into_bytes();
            wire.extend_from_slice(&simd_yenc::encode(&data, 128));
            let crc = crc32(0, &data);
            wire.extend_from_slice(
                format!("\r\n=yend size={len} pcrc32={crc:08x}\r\n.\r\n").as_bytes(),
            );
            // A reader at the part's place, or at any other when it has none.
            let expect = Expect::at(offset.unwrap_or(1));
            for (chunk, expect) in [(1, Some(expect)), (wire.len(), Some(expect)), (1, None)] {
                let mut framer = BodyFramer::with_limit("req@test".to_owned(), expect, 1024);
                let mut pos = 0;
                let result = loop {
                    let end = (pos + chunk).min(wire.len());
                    let adv = framer.advance(&wire[pos..end]);
                    pos += adv.consumed;
                    let early = framer.publishable_len();
                    assert!(
                        expect.is_none() || early == 0,
                        "{number}: published unplaced"
                    );
                    if let FrameStep::Done(result) = adv.step {
                        break result;
                    }
                };
                if expect.is_some() && offset.is_none() {
                    assert!(
                        matches!(result, Err(Error::Placement(_))),
                        "{number}: {result:?}"
                    );
                    continue;
                }
                // Without a position the article is read as posted.
                let body = result.unwrap();
                assert_eq!(body.offset, offset.unwrap_or(0), "{number}");
                assert_eq!(&*body.data, &data[..], "{number}");
            }
        }
    }

    #[test]
    fn data_before_a_late_ypart_is_never_placed() {
        for late in [
            "=ypart begin=5 end=8\r\n",
            "=ypart begin=5 end=\r\n",
            "=ypart\r\n",
            "=ypart begin=5 end=\r\n=ypart begin=5 end=8\r\n",
        ] {
            // Four decoded bytes, the length of an even part 2, split by the late range.
            let wire = format!(
                "222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 size=10 name=a\r\n\
                 K\r\n{late}LMN\r\n=yend size=4\r\n.\r\n"
            );
            for chunk in [1, 2, 7, wire.len()] {
                let (result, _) = drive(wire.as_bytes(), chunk, Some(Expect::exact(4, 4)), 1024);
                assert!(
                    matches!(result, Err(Error::Placement(_))),
                    "{late:?} in {chunk}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn body_buffer_never_grows_past_the_limit_and_slack() {
        const LIMIT: usize = 1024;
        let payload = vec![b'A'; 2 * LIMIT];
        let mut wire = format!(
            "222 0 <req@test>\r\n=ybegin line=128 size={} name=a\r\n",
            LIMIT - DECODE_SLACK
        )
        .into_bytes();
        wire.extend_from_slice(&simd_yenc::encode(&payload, 128));
        wire.extend_from_slice(b"\r\n=yend size=2048\r\n.\r\n");
        let mut framer = BodyFramer::with_limit("req@test".to_owned(), None, LIMIT);
        let mut pos = 0;
        let res = loop {
            let end = (pos + 100).min(wire.len());
            let adv = framer.advance(&wire[pos..end]);
            pos += adv.consumed;
            if let State::Body(body) = &mut framer.state {
                let cap = body.sink.with(|data| data.capacity());
                assert!(cap <= LIMIT + DECODE_SLACK, "capacity {cap}");
            }
            if let FrameStep::Done(res) = adv.step {
                break res;
            }
        };
        assert!(matches!(res, Err(Error::TooLarge)), "got {res:?}");
    }

    #[test]
    fn split_independence_across_chunk_sizes_preserves_sentinel() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 512);
        let mut wire = format!("222 0 <{}>\r\n", corpus.articles[0].message_id).into_bytes();
        wire.extend_from_slice(&corpus.articles[0].wire);
        wire.extend_from_slice(SENTINEL);

        for chunk in [1, 2, 7, 64, wire.len()] {
            let mut framer = BodyFramer::with_limit(
                corpus.articles[0].message_id.clone(),
                Some(Expect::exact(0, 512)),
                4096,
            );
            let mut pos = 0;
            let body = loop {
                let end = (pos + chunk).min(wire.len());
                let adv = framer.advance(&wire[pos..end]);
                pos += adv.consumed;
                if let FrameStep::Done(res) = adv.step {
                    break res.expect("valid multipart body");
                }
            };
            assert_eq!(body.data.as_ref(), corpus.data.as_slice());
            assert_eq!(body.offset, 0);
            assert_eq!(body.announced, 512);
            assert_eq!(&wire[pos..], SENTINEL);
        }
    }

    #[test]
    fn eof_mid_line_fails_as_protocol_and_at_line_start_as_closed() {
        let (mid, _) = drive(b"222 0 <req@test>", 4, None, 1024);
        assert!(matches!(mid, Err(Error::Protocol)), "got {mid:?}");

        let (start, _) = drive(b"222 0 <req@test>\r\n", 4, None, 1024);
        assert!(matches!(start, Err(Error::Closed)), "got {start:?}");
    }

    #[test]
    fn reusable_errors_drain_to_terminator_and_leave_sentinel_intact() {
        let cases: &[(&[u8], Option<Expect>)] = &[
            (b"430 no such article\r\n", None),
            (b"222 0 <req@test>\r\npreamble\r\n.\r\n", None),
            (b"222 0 <req@test>\r\n=ybegin part=1 name=a\r\nbody\r\n.\r\n", None),
            (
                b"222 0 <req@test>\r\n=ybegin part=1 size=10 name=a\r\n=ypart bad\r\nbody\r\n.\r\n",
                None,
            ),
            (
                b"222 0 <req@test>\r\n=ybegin part=1 size=10 name=a\r\n=ypart begin=1 end=5\r\nhello\r\n=yend size=5 pcrc32=deadbeef\r\n.\r\n",
                Some(Expect::at(100)),
            ),
            (
                b"222 0 <req@test>\r\n=ybegin line=128 size=4 name=a\r\nkkkk\r\n=yend size=4 crc32=00000000\r\n.\r\n",
                None,
            ),
            (
                b"222 0 <req@test>\r\n=ybegin line=128 size=4 name=a\r\nkkkk\r\n=yend size=4 pcrc32=00000000\r\n.\r\n",
                None,
            ),
            (
                b"222 0 <req@test>\r\n=ybegin part=1 total=2 line=128 size=8 name=a\r\n=ypart begin=1 end=4\r\nkkkk\r\n=yend size=4 part=1 pcrc32=ffffffff00000000\r\n.\r\n",
                None,
            ),
        ];

        for &(reply, expect) in cases {
            let mut wire = reply.to_vec();
            wire.extend_from_slice(SENTINEL);
            for chunk in [2, wire.len()] {
                let (res, used) = drive(&wire, chunk, expect, 1024);
                let err = res.expect_err("case must fail");
                assert!(err.is_connection_reusable(), "expected reusable: {err:?}");
                assert_eq!(&wire[used..], SENTINEL, "pipeline desync on {err:?}");
            }
        }
    }

    #[test]
    fn yend_crc_checks_wide_hex_and_single_part_pcrc32() {
        let payload = b"hello world";
        let len = payload.len();
        let encoded = simd_yenc::encode(payload, 128);
        let good = crc32(0, payload);
        let bad = good ^ 1;

        let mp_head = format!(
            "=ybegin part=1 total=2 line=128 size={} name=a\r\n=ypart begin=1 end={len}\r\n",
            len * 2
        );
        let sp_head = format!("=ybegin line=128 size={len} name=a\r\n");
        let one_of_one = format!(
            "=ybegin part=1 total=1 line=128 size={len} name=a\r\n=ypart begin=1 end={len}\r\n"
        );
        let final_part = format!(
            "=ybegin part=2 total=2 line=128 size={} name=a\r\n=ypart begin={} end={}\r\n",
            len * 2,
            len + 1,
            len * 2
        );
        let partless_slice = format!(
            "=ybegin line=128 size={} name=a\r\n=ypart begin={} end={}\r\n",
            len * 2,
            len + 1,
            len * 2
        );

        // `(label, header, trailer, expected_mismatch_crc)` — `None` expects `Ok`.
        let cases: &[(&str, &str, String, Option<u32>)] = &[
            (
                "wide pcrc32 ok",
                &mp_head,
                format!("=yend size={len} part=1 pcrc32=ffffffff{good:08x}"),
                None,
            ),
            (
                "wide pcrc32 bad",
                &mp_head,
                format!("=yend size={len} part=1 pcrc32=ffffffff{bad:08x}"),
                Some(bad),
            ),
            (
                "single-part pcrc32 ok",
                &sp_head,
                format!("=yend size={len} pcrc32={good:08x}"),
                None,
            ),
            (
                "single-part pcrc32 bad",
                &sp_head,
                format!("=yend size={len} pcrc32={bad:08x}"),
                Some(bad),
            ),
            (
                "1-of-1 crc32 ok",
                &one_of_one,
                format!("=yend size={len} part=1 crc32={good:08x}"),
                None,
            ),
            (
                "1-of-1 crc32 bad",
                &one_of_one,
                format!("=yend size={len} part=1 crc32={bad:08x}"),
                Some(bad),
            ),
            (
                "final part whole-file crc32 skipped",
                &final_part,
                format!("=yend size={len} part=2 crc32={bad:08x}"),
                None,
            ),
            (
                "partless partial ypart crc32 skipped",
                &partless_slice,
                format!("=yend size={len} crc32={bad:08x}"),
                None,
            ),
        ];

        for (label, head, end, want_err) in cases {
            let mut wire = format!("222 0 <req@test>\r\n{head}").into_bytes();
            wire.extend_from_slice(&encoded);
            wire.extend_from_slice(format!("\r\n{end}\r\n.\r\n").as_bytes());
            let (res, _) = drive(&wire, wire.len(), None, 1024);
            match want_err {
                None => assert_eq!(res.expect(label).data.as_ref(), payload, "{label}"),
                Some(want) => assert!(
                    matches!(res, Err(Error::CrcMismatch { expected, actual }) if expected == *want && actual == good),
                    "{label}: got {res:?}"
                ),
            }
        }
    }
}
