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
    needs_size: bool,
    line: Vec<u8>,
    state: State,
}

#[derive(Clone, Copy)]
struct BeginHeader {
    file_size: Option<u64>,
    part: Option<u32>,
    total: Option<u32>,
}

impl BeginHeader {
    const fn file_size(self) -> u64 {
        match self.file_size {
            Some(size) => size,
            None => 0,
        }
    }

    /// The number and count of a part after the first, when they can be right.
    fn later_part(&self) -> Option<(u64, u64)> {
        let (part, total) = (self.part?, self.total?);
        (1 < part && part <= total).then(|| (part.into(), total.into()))
    }

    /// Where a later part that posted no `=ypart` starts, from its number and decoded
    /// length. The last part ends the file; one before it counts only when its length
    /// splits the file evenly. Without `size=` there is nothing to place it by.
    // ponytail: an uneven split or a missing `total=` has no answer. Those need the lengths
    // of all earlier parts, so a pass over the whole file.
    fn implied_offset(&self, len: usize) -> Option<u64> {
        let (part, total) = self.later_part()?;
        let len = len as u64;
        let file_size = self.file_size?;
        let last = file_size.checked_sub(len)?;
        if len == 0 || last == 0 {
            return None;
        }
        if part == total {
            return Some(last);
        }
        // No overflow: a `u32` times a length within the decoded limit.
        let even = (total - 1) * len < file_size && file_size <= total * len;
        even.then_some((part - 1) * len)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlacementCheck {
    /// No `=ypart` or decoded body byte has settled placement yet.
    Pending,
    /// Placement offset was checked and accepted (or no `Expect` was set).
    Accepted,
    /// A later part with no `=ypart`. `offset` is 0 until its length is known and
    /// [`BeginHeader::implied_offset`] can place it, or a late range line does. A reader
    /// that expects a position gets nothing before that. Without `=ybegin size=` only a
    /// reader at 0 waits here, and so does any other part without a size: only a late
    /// range line can still move those.
    Unplaced,
    /// Placement offset disagreed with `Expect`; decoded bytes are discarded.
    WrongOffset,
    /// `=ypart` had `end < begin`; withhold publication and confirm `len == expected` at end.
    SwappedYpart,
    /// A `SwappedYpart` body decoded past its span; decoded bytes are discarded and the
    /// article fails as invalid `=ypart` once drained to its terminator.
    SwappedOverrun,
}

struct BodyState {
    header: BeginHeader,
    offset: u64,
    expected: usize,
    /// True once `=ybegin size=` or `=ypart` provided an expected byte count.
    announced_len_known: bool,
    /// A range line followed decoded data, so the length no longer places an `Unplaced` part.
    late_range: bool,
    check: PlacementCheck,
    sink: Sink,
    len: usize,
    decoder: DecoderState,
    crc: u32,
}

impl BodyState {
    fn apply_ypart(&mut self, offset: u64, len: usize, check: PlacementCheck, fits: usize) {
        (self.offset, self.expected, self.check) = (offset, len, check);
        self.announced_len_known = true;
        self.sink.with(|data| {
            if data.is_empty() && data.capacity() != fits {
                *data = Vec::with_capacity(fits);
            }
        });
    }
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
            needs_size: false,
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
            needs_size: false,
            line: Vec::new(),
            state: State::Status,
        }
    }

    /// Fails an article without `=ybegin size=` as a corrupt copy, for a caller that places
    /// or proves it by its file's size.
    #[must_use]
    pub(crate) const fn needs_size(mut self, needs_size: bool) -> Self {
        self.needs_size = needs_size;
        self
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
        matches!(
            &self.state,
            State::Body(body) if matches!(body.check, PlacementCheck::WrongOffset)
        )
    }

    /// Decoded bytes available to publish to a waiting reader, or `0` when nothing
    /// may be published (misplaced, wrong offset, unplaced under an `Expect`, unconfirmed
    /// swapped `=ypart`, or not in body decode).
    #[must_use]
    pub fn publishable_len(&self) -> usize {
        let (State::Body(body) | State::ControlLine(body)) = &self.state else {
            return 0;
        };
        let unplaced = body.check == PlacementCheck::Unplaced
            && self.expect.is_some_and(|e| e.offset.is_some());
        if unplaced
            || self.expect.is_some_and(|e| e.conflicts(body.header.part))
            || matches!(
                body.check,
                PlacementCheck::WrongOffset
                    | PlacementCheck::SwappedYpart
                    | PlacementCheck::SwappedOverrun
            )
            || self.misplaced(body.offset, body.expected)
        {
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
            // Leave `file_size` unset (exposed as 0 on `Body`) when `=ybegin` omits `size=`
            // or has a non-numeric value.
            Action::Begin(BeginHeader {
                file_size: field::<u64>(line, b"size"),
                part: field::<u32>(line, b"part"),
                total: field::<u32>(line, b"total"),
            })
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
            Action::Begin(header) if self.needs_size && header.file_size.is_none() => {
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
        let expected = usize::try_from(header.file_size()).unwrap_or(usize::MAX);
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
            offset: 0,
            expected,
            announced_len_known: header.file_size.is_some(),
            late_range: false,
            check: PlacementCheck::Pending,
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
        let parsed = parse_ypart_kind(line);
        if buffered {
            self.line.clear();
        }
        let (offset, expected, check, initial_cap) = match parsed {
            Some(Ypart::Exact { offset, len }) => {
                if self.wrong_offset(offset) {
                    self.state = State::Drain {
                        error: Some(placement_error(header, offset, len, None)),
                    };
                    return Advance::more(consumed);
                }
                (
                    offset,
                    len,
                    PlacementCheck::Accepted,
                    len.min(self.max_decoded_len) + DECODE_SLACK,
                )
            }
            // Hold off placement checks until the decoded byte count confirms the swap;
            // an unconfirmed swap is an invalid `=ypart`, not a confirmed `Placement`.
            // A swapped span past `max_decoded_len` can never be confirmed, so reject it
            // immediately like any other invalid `=ypart`.
            Some(Ypart::Swapped { offset, len }) if len <= self.max_decoded_len => (
                offset,
                len,
                PlacementCheck::SwappedYpart,
                len.min(READ_BUFFER_LEN) + DECODE_SLACK,
            ),
            Some(Ypart::Swapped { .. }) | None => {
                self.state = State::Drain {
                    error: Some(Error::Yenc("invalid =ypart")),
                };
                return Advance::more(consumed);
            }
        };
        self.state = State::Body(BodyState {
            header,
            offset,
            expected,
            announced_len_known: true,
            late_range: false,
            check,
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
        let wrong_offset = expect
            .and_then(|e| e.offset)
            .is_some_and(|offset| offset != body.offset);
        let (used, end) = body.sink.with(|data| {
            if data.capacity() == data.len() {
                let extra = if body.check == PlacementCheck::Pending && body.header.part.is_some() {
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
            if body.check == PlacementCheck::Pending && data.len() > decoded {
                // A later part without `=ypart` is placed by its length at the end, or by a
                // late range line. Without a file size its length proves nothing, so a
                // reader away from 0 is already wrong, and only a late range line can move
                // any part.
                let sized = body.header.file_size.is_some();
                body.check =
                    if (sized && body.header.later_part().is_some()) || (!sized && !wrong_offset) {
                        PlacementCheck::Unplaced
                    } else if wrong_offset {
                        PlacementCheck::WrongOffset
                    } else {
                        PlacementCheck::Accepted
                    };
            }
            // A swapped span never exceeds `max_decoded_len`, so an overrun is caught
            // here before `TooLarge` and the body still drains to its terminator.
            if body.check == PlacementCheck::SwappedYpart && data.len() > body.expected {
                body.check = PlacementCheck::SwappedOverrun;
            }
            // Before anything of it is published: `check` leaves `Pending` on the first
            // decoded byte, and nothing is published before that.
            if matches!(
                body.check,
                PlacementCheck::WrongOffset | PlacementCheck::SwappedOverrun
            ) {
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
        if body.check == PlacementCheck::SwappedOverrun
            || (body.check == PlacementCheck::SwappedYpart && body.len != body.expected)
        {
            return Err(Error::Yenc("invalid =ypart"));
        }
        if body.check == PlacementCheck::WrongOffset
            || (body.check == PlacementCheck::Pending && self.wrong_offset(body.offset))
        {
            return Err(placement_error(
                body.header,
                body.offset,
                body.expected,
                None,
            ));
        }
        // Without `=yend`, only an announced length shows the article is whole.
        if !body.announced_len_known {
            return Err(Error::Yenc("article ended without =yend or announced size"));
        }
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
            file_size: body.header.file_size(),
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
        // The part stays `Unplaced` past a line that gives no range: a later one can still
        // move it, so a reader at 0 gets nothing yet.
        if body.check == PlacementCheck::Unplaced && line.starts_with(b"part") {
            body.late_range = true;
            if self.wrong_offset(body.offset) {
                body.check = PlacementCheck::WrongOffset;
            }
        }
        let next = if body.check == PlacementCheck::WrongOffset {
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
            match body.check {
                // Keep a tentative swap authoritative until end-of-body confirms it.
                PlacementCheck::SwappedYpart | PlacementCheck::SwappedOverrun => State::Body(body),
                PlacementCheck::Pending => match parse_ypart_kind(line) {
                    Some(Ypart::Exact { offset, len }) if self.wrong_offset(offset) => {
                        State::Drain {
                            error: Some(placement_error(body.header, offset, len, None)),
                        }
                    }
                    Some(Ypart::Exact { offset, len }) => {
                        let fits = len.min(self.max_decoded_len) + DECODE_SLACK;
                        body.apply_ypart(offset, len, PlacementCheck::Accepted, fits);
                        State::Body(body)
                    }
                    Some(Ypart::Swapped { offset, len }) if len <= self.max_decoded_len => {
                        let fits = len.min(READ_BUFFER_LEN) + DECODE_SLACK;
                        body.apply_ypart(offset, len, PlacementCheck::SwappedYpart, fits);
                        State::Body(body)
                    }
                    Some(Ypart::Swapped { .. }) | None => State::Drain {
                        error: Some(Error::Yenc("invalid =ypart")),
                    },
                },
                PlacementCheck::Accepted | PlacementCheck::Unplaced => match parse_ypart_kind(line)
                {
                    Some(Ypart::Exact { offset, len }) if self.wrong_offset(offset) => {
                        State::Drain {
                            error: Some(placement_error(body.header, offset, len, None)),
                        }
                    }
                    Some(Ypart::Exact { offset, len }) => {
                        let fits = len.min(self.max_decoded_len) + DECODE_SLACK;
                        body.apply_ypart(offset, len, PlacementCheck::Accepted, fits);
                        State::Body(body)
                    }
                    Some(Ypart::Swapped { .. }) | None => State::Body(body),
                },
                PlacementCheck::WrongOffset => unreachable!("handled above"),
            }
        } else if line.starts_with(b"end") {
            // Multi-part articles check only `pcrc32` so a whole-file `crc32` on the
            // final part is never compared against one part. Single-part articles (and
            // full-file 1-of-1 parts) check `pcrc32` first and fall back to `crc32`. A 1-of-1
            // part is the whole file even without a posted size to compare its range with.
            let file_size = body.header.file_size();
            let one_of_one = body.header.part == Some(1) && body.header.total == Some(1);
            let full = body.expected as u64 == file_size;
            let single_file = body.offset == 0
                && ((full && body.header.part.is_none())
                    || (one_of_one && (full || file_size == 0)));
            let posted = if single_file {
                crc_field(line, b"pcrc32").or_else(|| crc_field(line, b"crc32"))
            } else {
                crc_field(line, b"pcrc32")
            };
            // With no announced length and no CRC, only this count shows lost bytes.
            let short = !body.announced_len_known
                && posted.is_none()
                && field::<u64>(line, b"size").is_some_and(|size| size != body.len as u64);
            if short {
                State::Drain {
                    error: Some(Error::Yenc("decoded length differs from =yend size")),
                }
            } else {
                State::DrainEnd { body, posted }
            }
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
        if body.check == PlacementCheck::SwappedOverrun
            || (body.check == PlacementCheck::SwappedYpart && body.len != body.expected)
        {
            return Advance::done(consumed, false, Err(Error::Yenc("invalid =ypart")));
        }
        if body.check == PlacementCheck::Pending && self.wrong_offset(body.offset) {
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
        if body.check == PlacementCheck::Unplaced
            && !body.late_range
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
                file_size: body.header.file_size(),
                part: body.header.part,
                total: body.header.total,
                announced: body.expected as u64,
            }),
        )
    }

    fn wrong_offset(&self, offset: u64) -> bool {
        self.expect
            .and_then(|e| e.offset)
            .is_some_and(|start| start != offset)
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
        file_size: header.file_size(),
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

enum Ypart {
    /// Normal `=ypart begin=… end=…` with `1 <= begin <= end`.
    Exact { offset: u64, len: usize },
    /// Swapped `=ypart begin=… end=…` with `1 <= end < begin`, accepted only once the
    /// decoded byte count equals `begin - end + 1`.
    Swapped { offset: u64, len: usize },
}

fn parse_ypart_kind(line: &[u8]) -> Option<Ypart> {
    let begin = field::<u64>(line, b"begin")?;
    let end = field::<u64>(line, b"end")?;
    if begin == 0 || end == 0 {
        return None;
    }
    if end >= begin {
        let len = (end - begin) + 1;
        Some(Ypart::Exact {
            offset: begin - 1,
            len: usize::try_from(len).ok()?,
        })
    } else {
        let len = (begin - end) + 1;
        Some(Ypart::Swapped {
            offset: end - 1,
            len: usize::try_from(len).ok()?,
        })
    }
}

/// `(offset, len)` from `=ypart begin=… end=…` (one-based, inclusive).
#[must_use]
pub fn parse_ypart(line: &[u8]) -> Option<(u64, usize)> {
    match parse_ypart_kind(line)? {
        Ypart::Exact { offset, len } => Some((offset, len)),
        Ypart::Swapped { .. } => None,
    }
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
            (
                b"222 0 <req@test>\r\n=ybegin line=128 name=a\r\nkkkk\r\n.\r\n",
                None,
            ),
            (
                b"222 0 <req@test>\r\n=ybegin part=1 size=10 name=a\r\n=ypart bad\r\nbody\r\n.\r\n",
                None,
            ),
            (
                b"222 0 <req@test>\r\n=ybegin part=1 size=10 name=a\r\n=ypart begin=10 end=1\r\nkkkk\r\n=yend size=4\r\n.\r\n",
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
    fn ybegin_without_size_decodes_single_and_multipart_articles() {
        struct Case<'a> {
            label: &'a str,
            head: &'a [u8],
            payload: &'a [u8],
            tail: &'a [u8],
            expect: Option<Expect>,
            offset: u64,
            announced: u64,
            part: Option<u32>,
            expect_withheld: bool,
        }

        let small = b"0123456789ab";
        let small_crc = crc32(0, small);
        let single_end = format!("\r\n=yend size=12 crc32={small_crc:08x}\r\n.\r\n");
        let part_end = format!("\r\n=yend size=12 part=2 pcrc32={small_crc:08x}\r\n.\r\n");

        // Larger than `DECODE_SLACK` (64) to exercise dynamic decode buffer growth.
        let grown = vec![b'B'; 200];
        let grown_crc = crc32(0, &grown);
        let grown_end = format!("\r\n=yend size=200 crc32={grown_crc:08x}\r\n.\r\n");

        let cases = [
            Case {
                label: "single-part missing size with trailer",
                head: b"222 0 <req@test>\r\n=ybegin line=128 name=a.bin\r\n",
                payload: small,
                tail: single_end.as_bytes(),
                expect: Some(Expect::exact(0, 12)),
                offset: 0,
                announced: 0,
                part: None,
                expect_withheld: true,
            },
            Case {
                label: "single-part missing size grows past decode slack",
                head: b"222 0 <req@test>\r\n=ybegin line=128 name=a.bin\r\n",
                payload: &grown,
                tail: grown_end.as_bytes(),
                expect: Some(Expect::exact(0, 200)),
                offset: 0,
                announced: 0,
                part: None,
                expect_withheld: true,
            },
            Case {
                label: "single-part invalid size treated as 0",
                head: b"222 0 <req@test>\r\n=ybegin line=128 size=bad name=a.bin\r\n",
                payload: small,
                tail: single_end.as_bytes(),
                expect: None,
                offset: 0,
                announced: 0,
                part: None,
                expect_withheld: false,
            },
            Case {
                label: "explicit size=0 trailerless remains accepted",
                head: b"222 0 <req@test>\r\n=ybegin line=128 size=0 name=a.bin\r\n",
                payload: b"",
                tail: b".\r\n",
                expect: Some(Expect::at(0)),
                offset: 0,
                announced: 0,
                part: None,
                expect_withheld: false,
            },
            Case {
                label: "multipart missing size uses ypart span",
                head: b"222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 name=a.bin\r\n=ypart begin=11 end=22\r\n",
                payload: small,
                tail: part_end.as_bytes(),
                expect: Some(Expect::exact(10, 12)),
                offset: 10,
                announced: 12,
                part: Some(2),
                expect_withheld: false,
            },
            Case {
                label: "multipart missing size trailerless uses ypart span",
                head: b"222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 name=a.bin\r\n=ypart begin=11 end=22\r\n",
                payload: small,
                tail: b"\r\n.\r\n",
                expect: Some(Expect::exact(10, 12)),
                offset: 10,
                announced: 12,
                part: Some(2),
                expect_withheld: false,
            },
            Case {
                label: "missing size combined with confirmed swapped ypart",
                head: b"222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 name=a.bin\r\n=ypart begin=22 end=11\r\n",
                payload: small,
                tail: part_end.as_bytes(),
                expect: Some(Expect::exact(10, 12)),
                offset: 10,
                announced: 12,
                part: Some(2),
                expect_withheld: true,
            },
        ];

        for case in cases {
            let encoded = simd_yenc::encode(case.payload, 128);
            let mut wire = Vec::with_capacity(
                case.head.len() + encoded.len() + case.tail.len() + SENTINEL.len(),
            );
            wire.extend_from_slice(case.head);
            wire.extend_from_slice(&encoded);
            wire.extend_from_slice(case.tail);
            wire.extend_from_slice(SENTINEL);

            for chunk in [1, 2, 7, wire.len()] {
                let mut framer = BodyFramer::with_limit("req@test".to_owned(), case.expect, 1024);
                let mut pos = 0;
                let body = loop {
                    let end = (pos + chunk).min(wire.len());
                    let adv = framer.advance(&wire[pos..end]);
                    pos += adv.consumed;
                    match adv.step {
                        FrameStep::More => {
                            if case.expect_withheld {
                                assert_eq!(
                                    framer.publishable_len(),
                                    0,
                                    "{} (chunk {chunk}) published before end",
                                    case.label
                                );
                            }
                        }
                        FrameStep::Done(res) => {
                            break res.unwrap_or_else(|e| {
                                panic!("{} (chunk {chunk}): {e:?}", case.label)
                            });
                        }
                    }
                };
                assert_eq!(
                    body.data.as_ref(),
                    case.payload,
                    "{} (chunk {chunk})",
                    case.label
                );
                assert_eq!(body.offset, case.offset, "{} (chunk {chunk})", case.label);
                assert_eq!(body.file_size, 0, "{} (chunk {chunk})", case.label);
                assert_eq!(
                    body.announced, case.announced,
                    "{} (chunk {chunk})",
                    case.label
                );
                assert_eq!(body.part, case.part, "{} (chunk {chunk})", case.label);
                assert_eq!(&wire[pos..], SENTINEL, "{} (chunk {chunk})", case.label);
            }
        }

        // Without `=yend`, an article lacking both `=ybegin size=` and `=ypart` cannot
        // prove it was not truncated and must fail cleanly as reusable `Error::Yenc`.
        for (label, head) in [
            (
                "single-part missing size trailerless rejected",
                b"222 0 <req@test>\r\n=ybegin line=128 name=a.bin\r\n".as_slice(),
            ),
            (
                "multipart missing size and ypart trailerless rejected",
                b"222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 name=a.bin\r\n".as_slice(),
            ),
        ] {
            let mut wire = head.to_vec();
            wire.extend_from_slice(&simd_yenc::encode(small, 128));
            wire.extend_from_slice(b"\r\n.\r\n");
            wire.extend_from_slice(SENTINEL);
            for chunk in [1, 2, 7, wire.len()] {
                let (res, used) = drive(&wire, chunk, None, 1024);
                assert!(
                    matches!(
                        res,
                        Err(Error::Yenc("article ended without =yend or announced size"))
                    ),
                    "{label} (chunk {chunk}): got {res:?}"
                );
                assert_eq!(&wire[used..], SENTINEL, "{label} (chunk {chunk})");
            }
        }

        // A trailer without a CRC still shows a cut article by its byte count. A matching CRC
        // outweighs a wrong count.
        for (trailer, whole) in [
            (format!("=yend size={}", small.len()), true),
            (format!("=yend size={}", small.len() + 1), false),
            (
                format!("=yend size={} crc32={small_crc:08x}", small.len() + 1),
                true,
            ),
        ] {
            let mut wire = b"222 0 <req@test>\r\n=ybegin line=128 name=a.bin\r\n".to_vec();
            wire.extend_from_slice(&simd_yenc::encode(small, 128));
            wire.extend_from_slice(format!("\r\n{trailer}\r\n.\r\n").as_bytes());
            wire.extend_from_slice(SENTINEL);
            for chunk in [1, 7, wire.len()] {
                let (res, used) = drive(&wire, chunk, None, 1024);
                if whole {
                    assert_eq!(res.unwrap().data, small[..], "{trailer} (chunk {chunk})");
                } else {
                    assert!(
                        matches!(
                            res,
                            Err(Error::Yenc("decoded length differs from =yend size"))
                        ),
                        "{trailer} (chunk {chunk}): got {res:?}"
                    );
                }
                assert_eq!(&wire[used..], SENTINEL, "{trailer} (chunk {chunk})");
            }
        }

        // Missing `=ybegin size=` still enforces `max_decoded_len`.
        let mut oversized = b"222 0 <req@test>\r\n=ybegin line=128 name=a.bin\r\n".to_vec();
        oversized.extend_from_slice(&simd_yenc::encode(&grown, 128));
        oversized.extend_from_slice(grown_end.as_bytes());
        for chunk in [1, 7, oversized.len()] {
            let (res, _) = drive(&oversized, chunk, None, 128);
            assert!(
                matches!(res, Err(Error::TooLarge)),
                "oversized missing-size (chunk {chunk}): got {res:?}"
            );
        }
    }

    #[test]
    fn swapped_ypart_is_settled_only_when_decoded_length_matches() {
        assert_eq!(parse_ypart(b"=ypart begin=1 end=1\r\n"), Some((0, 1)));
        assert_eq!(parse_ypart(b"=ypart begin=11 end=22\r\n"), Some((10, 12)));
        assert_eq!(parse_ypart(b"=ypart begin=2 end=1\r\n"), None);
        assert_eq!(parse_ypart(b"=ypart begin=22 end=11\r\n"), None);
        assert_eq!(
            parse_ypart(format!("=ypart begin={} end=1\r\n", u64::MAX).as_bytes()),
            None
        );

        let payload = b"0123456789ab";
        let crc = crc32(0, payload);
        let good_end = format!("\r\n=yend size=12 part=2 pcrc32={crc:08x}\r\n.\r\n");
        let bad_crc_end = format!("\r\n=yend size=12 part=2 pcrc32={:08x}\r\n.\r\n", crc ^ 1);

        let build = |ypart: &[u8], body: &[u8], tail: &[u8]| {
            let mut wire =
                b"222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 size=100 name=a.bin\r\n"
                    .to_vec();
            wire.extend_from_slice(ypart);
            wire.extend_from_slice(&simd_yenc::encode(body, 128));
            wire.extend_from_slice(tail);
            wire.extend_from_slice(SENTINEL);
            wire
        };

        // Confirmed swaps (with `=yend` and trailerless, including minimum 2-byte swap)
        // settle to `(end - 1, begin - end + 1)` and never expose partial bytes via
        // `publishable_len` before completion.
        let min_payload = b"ab";
        let min_end = format!(
            "\r\n=yend size=2 part=1 pcrc32={:08x}\r\n.\r\n",
            crc32(0, min_payload)
        );
        for (label, ypart, data, tail, expect, exp_offset, exp_len) in [
            (
                "confirmed swap with trailer",
                b"=ypart begin=22 end=11\r\n".as_slice(),
                payload.as_slice(),
                good_end.as_bytes(),
                None,
                10u64,
                12u64,
            ),
            (
                "confirmed swap with matching expect",
                b"=ypart begin=22 end=11\r\n".as_slice(),
                payload.as_slice(),
                good_end.as_bytes(),
                Some(Expect::exact(10, 12)),
                10,
                12,
            ),
            (
                "confirmed swap trailerless",
                b"=ypart begin=22 end=11\r\n".as_slice(),
                payload.as_slice(),
                b"\r\n.\r\n".as_slice(),
                Some(Expect::exact(10, 12)),
                10,
                12,
            ),
            (
                "minimum swapped range begin=2 end=1",
                b"=ypart begin=2 end=1\r\n".as_slice(),
                min_payload.as_slice(),
                min_end.as_bytes(),
                Some(Expect::exact(0, 2)),
                0,
                2,
            ),
        ] {
            let wire = build(ypart, data, tail);
            for chunk in [1, 2, 7, wire.len()] {
                let mut framer = BodyFramer::with_limit("req@test".to_owned(), expect, 1024);
                let mut pos = 0;
                let body = loop {
                    let end = (pos + chunk).min(wire.len());
                    let adv = framer.advance(&wire[pos..end]);
                    pos += adv.consumed;
                    match adv.step {
                        FrameStep::More => {
                            assert_eq!(
                                framer.publishable_len(),
                                0,
                                "{label} (chunk {chunk}) published unconfirmed swapped bytes"
                            );
                        }
                        FrameStep::Done(res) => {
                            break res.unwrap_or_else(|e| panic!("{label} (chunk {chunk}): {e:?}"));
                        }
                    }
                };
                assert_eq!(body.data.as_ref(), data, "{label} (chunk {chunk})");
                assert_eq!(body.offset, exp_offset, "{label} (chunk {chunk})");
                assert_eq!(body.announced, exp_len, "{label} (chunk {chunk})");
                assert_eq!(body.file_size, 100, "{label} (chunk {chunk})");
                assert_eq!(&wire[pos..], SENTINEL, "{label} (chunk {chunk})");
            }
        }

        // Confirmed swap with bad CRC reports CrcMismatch even when Expect disagrees.
        let bad_crc_wire = build(
            b"=ypart begin=22 end=11\r\n",
            payload,
            bad_crc_end.as_bytes(),
        );
        for chunk in [1, 2, 7, bad_crc_wire.len()] {
            let (res, used) = drive(&bad_crc_wire, chunk, Some(Expect::at(999)), 1024);
            assert!(
                matches!(res, Err(Error::CrcMismatch { expected, actual }) if expected == (crc ^ 1) && actual == crc),
                "chunk {chunk}: {res:?}"
            );
            assert_eq!(&bad_crc_wire[used..], SENTINEL);
        }

        // Confirmed swap with good CRC at wrong offset or wrong length reports Placement.
        for (label, tail, expect) in [
            (
                "wrong offset with trailer",
                good_end.as_bytes(),
                Expect::at(0),
            ),
            (
                "wrong length with trailer",
                good_end.as_bytes(),
                Expect::exact(10, 11),
            ),
            (
                "wrong offset trailerless",
                b"\r\n.\r\n".as_slice(),
                Expect::at(0),
            ),
        ] {
            let wire = build(b"=ypart begin=22 end=11\r\n", payload, tail);
            for chunk in [1, 2, 7, wire.len()] {
                let (res, used) = drive(&wire, chunk, Some(expect), 1024);
                let Err(Error::Placement(placement)) = res else {
                    panic!("{label} (chunk {chunk}): expected Placement, got {res:?}");
                };
                assert_eq!(placement.offset, 10, "{label} (chunk {chunk})");
                assert_eq!(placement.len, 12, "{label} (chunk {chunk})");
                assert_eq!(placement.decoded, Some(12), "{label} (chunk {chunk})");
                assert_eq!(&wire[used..], SENTINEL, "{label} (chunk {chunk})");
            }
        }

        // Unconfirmed swaps (length mismatch, end == 0, impossible span past decoded limit,
        // or bad CRC on unconfirmed swap) fail cleanly as reusable `invalid =ypart`.
        let oversized_body = vec![b'C'; 2400];
        let u64_max_ypart = format!("=ypart begin={} end=1\r\n", u64::MAX);
        for (label, ypart, body, tail) in [
            (
                "shorter than swapped span with trailer",
                b"=ypart begin=22 end=11\r\n".as_slice(),
                &payload[..11],
                b"\r\n=yend size=11\r\n.\r\n".as_slice(),
            ),
            (
                "shorter than swapped span trailerless",
                b"=ypart begin=22 end=11\r\n".as_slice(),
                &payload[..11],
                b"\r\n.\r\n".as_slice(),
            ),
            (
                "longer than swapped span with trailer",
                b"=ypart begin=21 end=11\r\n".as_slice(),
                payload.as_slice(),
                good_end.as_bytes(),
            ),
            (
                "longer than swapped span trailerless",
                b"=ypart begin=21 end=11\r\n".as_slice(),
                payload.as_slice(),
                b"\r\n.\r\n".as_slice(),
            ),
            (
                "unconfirmed swap beats bad pcrc32",
                b"=ypart begin=21 end=11\r\n".as_slice(),
                payload.as_slice(),
                bad_crc_end.as_bytes(),
            ),
            (
                "zero end in swapped ypart",
                b"=ypart begin=12 end=0\r\n".as_slice(),
                payload.as_slice(),
                good_end.as_bytes(),
            ),
            (
                "huge swapped span with oversized body drains immediately as invalid =ypart",
                b"=ypart begin=99999 end=1\r\n".as_slice(),
                oversized_body.as_slice(),
                good_end.as_bytes(),
            ),
            (
                "u64::MAX swapped span drains immediately as invalid =ypart",
                u64_max_ypart.as_bytes(),
                payload.as_slice(),
                good_end.as_bytes(),
            ),
        ] {
            let wire = build(ypart, body, tail);
            for chunk in [1, 2, 7, wire.len()] {
                let (res, used) = drive(&wire, chunk, Some(Expect::at(999)), 1024);
                assert!(
                    matches!(res, Err(Error::Yenc("invalid =ypart"))),
                    "{label} (chunk {chunk}): got {res:?}"
                );
                assert_eq!(&wire[used..], SENTINEL, "{label} (chunk {chunk})");
            }
        }

        // A valid-span swapped `=ypart` whose body exceeds `max_decoded_len` drains as a
        // reusable invalid `=ypart`, not `TooLarge`.
        let too_large_wire = build(
            b"=ypart begin=512 end=1\r\n",
            &oversized_body,
            good_end.as_bytes(),
        );
        for chunk in [1, 7, too_large_wire.len()] {
            let (res, used) = drive(&too_large_wire, chunk, None, 1024);
            assert!(
                matches!(res, Err(Error::Yenc("invalid =ypart"))),
                "oversized body under swapped ypart (chunk {chunk}): got {res:?}"
            );
            assert_eq!(&too_large_wire[used..], SENTINEL, "chunk {chunk}");
        }

        // An unconfirmed swapped `=ypart` caps initial pre-allocation to `READ_BUFFER_LEN + DECODE_SLACK`
        // even when `max_decoded_len` is larger.
        let cap_wire = build(
            format!("=ypart begin={} end=1\r\n", 2 * READ_BUFFER_LEN).as_bytes(),
            payload,
            good_end.as_bytes(),
        );
        for chunk in [2, cap_wire.len()] {
            let mut framer =
                BodyFramer::with_limit("req@test".to_owned(), None, 2 * READ_BUFFER_LEN);
            let mut pos = 0;
            let mut max_cap = 0;
            let res = loop {
                let end = (pos + chunk).min(cap_wire.len());
                let adv = framer.advance(&cap_wire[pos..end]);
                pos += adv.consumed;
                if let State::Body(state) = &mut framer.state {
                    max_cap = max_cap.max(state.sink.with(|data| data.capacity()));
                }
                if let FrameStep::Done(res) = adv.step {
                    break res;
                }
            };
            assert!(matches!(res, Err(Error::Yenc("invalid =ypart"))));
            assert_eq!(
                max_cap,
                READ_BUFFER_LEN + DECODE_SLACK,
                "swapped initial cap (chunk {chunk})"
            );
            assert_eq!(&cap_wire[pos..], SENTINEL);
        }

        // A late swapped `=ypart` after an accepted header is ignored, and a tentative
        // swap ignores later `=ypart` lines (swapped or exact, before or after body bytes).
        let late_swap = build(
            b"=ypart begin=11 end=22\r\n=ypart begin=50 end=40\r\n",
            payload,
            good_end.as_bytes(),
        );
        for chunk in [1, 2, 7, late_swap.len()] {
            let (res, used) = drive(&late_swap, chunk, Some(Expect::exact(10, 12)), 1024);
            let body = res.unwrap_or_else(|e| panic!("late swap (chunk {chunk}): {e:?}"));
            assert_eq!(body.data.as_ref(), payload);
            assert_eq!((body.offset, body.announced), (10, 12));
            assert_eq!(&late_swap[used..], SENTINEL);
        }

        for (label, wire) in [
            (
                "exact ypart right after swapped ypart",
                [
                    b"222 0 <req@test>\r\n=ybegin part=1 size=10 name=a\r\n".as_slice(),
                    b"=ypart begin=10 end=1\r\n=ypart begin=1 end=4\r\nkkkk\r\n=yend size=4\r\n.\r\n",
                    SENTINEL,
                ]
                .concat(),
            ),
            (
                "exact ypart mid-body after swapped ypart",
                [
                    b"222 0 <req@test>\r\n=ybegin part=1 size=10 name=a\r\n".as_slice(),
                    b"=ypart begin=10 end=1\r\nkk\r\n=ypart begin=1 end=4\r\nkk\r\n=yend size=4\r\n.\r\n",
                    SENTINEL,
                ]
                .concat(),
            ),
        ] {
            for chunk in [1, 2, 7, wire.len()] {
                let mut framer =
                    BodyFramer::with_limit("req@test".to_owned(), Some(Expect::exact(0, 4)), 1024);
                let mut pos = 0;
                let res = loop {
                    let end = (pos + chunk).min(wire.len());
                    let adv = framer.advance(&wire[pos..end]);
                    pos += adv.consumed;
                    match adv.step {
                        FrameStep::More => {
                            assert_eq!(
                                framer.publishable_len(),
                                0,
                                "{label} (chunk {chunk}) published after late exact ypart"
                            );
                        }
                        FrameStep::Done(res) => break res,
                    }
                };
                assert!(
                    matches!(res, Err(Error::Yenc("invalid =ypart"))),
                    "{label} (chunk {chunk}): got {res:?}"
                );
                assert_eq!(&wire[pos..], SENTINEL, "{label} (chunk {chunk})");
            }
        }

        // A stray line between `=ybegin` and an exact `=ypart` still applies the
        // `=ypart` offset and placement check across chunk sizes.
        let stray_before_ypart = [
            b"222 0 <req@test>\r\n=ybegin part=2 total=3 line=128 size=30 name=a\r\n".as_slice(),
            b"stray\r\n=ypart begin=11 end=22\r\n",
            &simd_yenc::encode(payload, 128),
            b"\r\n=yend size=12\r\n.\r\n",
            SENTINEL,
        ]
        .concat();
        for chunk in [1, 2, 7, stray_before_ypart.len()] {
            let (res, used) = drive(&stray_before_ypart, chunk, Some(Expect::at(0)), 1024);
            assert!(
                matches!(res, Err(Error::Placement(ref p)) if p.offset == 10 && p.len == 12),
                "stray before ypart expect(0) (chunk {chunk}): got {res:?}"
            );
            assert_eq!(&stray_before_ypart[used..], SENTINEL);

            let (res, used) = drive(&stray_before_ypart, chunk, None, 1024);
            let body = res.unwrap_or_else(|e| panic!("stray before ypart (chunk {chunk}): {e:?}"));
            assert_eq!((body.offset, body.announced), (10, 12));
            assert_eq!(&stray_before_ypart[used..], SENTINEL);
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

    /// What one reply settles to, comparable across chunk sizes.
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Body {
            offset: u64,
            announced: u64,
            data: Vec<u8>,
        },
        Placement {
            offset: u64,
            len: u64,
            decoded: Option<u64>,
        },
        Crc {
            expected: u32,
            actual: u32,
        },
        Yenc(&'static str),
    }

    const fn ok(offset: u64, announced: u64, data: Vec<u8>) -> Outcome {
        Outcome::Body {
            offset,
            announced,
            data,
        }
    }

    const fn misplaced(offset: u64, len: u64, decoded: Option<u64>) -> Outcome {
        Outcome::Placement {
            offset,
            len,
            decoded,
        }
    }

    /// Frames `reply` followed by [`SENTINEL`] in chunks of 1, 2, 7 and the whole wire.
    /// Every split must settle the same way, consume exactly the reply, leave an error
    /// reusable and, when `withheld`, never offer a byte to a waiting reader.
    fn frame(
        label: &str,
        reply: &[u8],
        expect: Option<Expect>,
        limit: usize,
        withheld: bool,
    ) -> Outcome {
        let wire = [reply, SENTINEL].concat();
        let mut settled: Option<Outcome> = None;
        for chunk in [1, 2, 7, wire.len()] {
            let mut framer = BodyFramer::with_limit("req@test".to_owned(), expect, limit);
            let mut pos = 0;
            let result = loop {
                assert!(
                    pos < wire.len(),
                    "{label} (chunk {chunk}): ran past the reply"
                );
                let end = (pos + chunk).min(wire.len());
                let adv = framer.advance(&wire[pos..end]);
                pos += adv.consumed;
                if withheld {
                    assert_eq!(
                        framer.publishable_len(),
                        0,
                        "{label} (chunk {chunk}): published early"
                    );
                }
                if let FrameStep::Done(result) = adv.step {
                    break result;
                }
            };
            assert_eq!(&wire[pos..], SENTINEL, "{label} (chunk {chunk}): consumed");
            let outcome = match result {
                Ok(body) => Outcome::Body {
                    offset: body.offset,
                    announced: body.announced,
                    data: body.data.to_vec(),
                },
                Err(err) => {
                    assert!(
                        err.is_connection_reusable(),
                        "{label} (chunk {chunk}): not reusable: {err:?}"
                    );
                    match err {
                        Error::Placement(p) => Outcome::Placement {
                            offset: p.offset,
                            len: p.len,
                            decoded: p.decoded,
                        },
                        Error::CrcMismatch { expected, actual } => {
                            Outcome::Crc { expected, actual }
                        }
                        Error::Yenc(reason) => Outcome::Yenc(reason),
                        err => panic!("{label} (chunk {chunk}): {err:?}"),
                    }
                }
            };
            match &settled {
                Some(first) => assert_eq!(&outcome, first, "{label} (chunk {chunk}): differs"),
                None => settled = Some(outcome),
            }
        }
        settled.expect("four chunk sizes ran")
    }

    /// `222`, `head` lines, `payload` encoded, then `tail`.
    fn reply(head: &str, payload: &[u8], tail: &str) -> Vec<u8> {
        let mut wire = format!("222 0 <req@test>\r\n{head}").into_bytes();
        wire.extend_from_slice(&simd_yenc::encode(payload, 128));
        wire.extend_from_slice(tail.as_bytes());
        wire
    }

    const NO_YEND: Outcome = Outcome::Yenc("article ended without =yend or announced size");
    const CUT_SHORT: Outcome = Outcome::Yenc("article ended before its announced size");
    const INVALID_YPART: Outcome = Outcome::Yenc("invalid =ypart");

    #[test]
    fn a_later_part_without_size_or_ypart_is_read_at_zero() {
        let payload = b"abcd";
        let crc = crc32(0, payload);
        let yend = format!("\r\n=yend size=4 part=2 pcrc32=ffffffff{crc:08x}\r\n.\r\n");
        // No `size=`, or one that does not parse: nothing places the part but its offset 0.
        for size in ["", " size=bad"] {
            let head = format!("=ybegin part=2 total=3 line=128{size} name=a\r\n");
            let body = || ok(0, 0, payload.to_vec());
            for (tail, expect, want, withheld) in [
                (yend.as_str(), None, body(), false),
                // A late range line could still move it, so a reader at 0 waits for the end.
                (yend.as_str(), Some(Expect::at(0)), body(), true),
                (
                    yend.as_str(),
                    Some(Expect::at(4)),
                    misplaced(0, 0, None),
                    true,
                ),
                ("\r\n.\r\n", None, NO_YEND, false),
                ("\r\n.\r\n", Some(Expect::at(0)), NO_YEND, true),
                (
                    "\r\n.\r\n",
                    Some(Expect::at(4)),
                    misplaced(0, 0, None),
                    true,
                ),
            ] {
                let label = format!("{size:?} {expect:?} {tail:?}");
                let wire = reply(&head, payload, tail);
                assert_eq!(
                    frame(&label, &wire, expect, 1024, withheld),
                    want,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn a_later_part_is_placed_by_length_and_its_wide_crc_comes_first() {
        let data = b"0123456789";
        // Part 2 of an even split into 4, 4 and 2 bytes, and the last part.
        for (part, start, len) in [(2, 4usize, 4usize), (3, 8, 2)] {
            let payload = &data[start..start + len];
            let offset = start as u64;
            let head = format!("=ybegin part={part} total=3 line=128 size=10 name=a\r\n");
            let crc = crc32(0, payload);
            let bad = crc ^ 1;
            let good =
                format!("\r\n=yend size={len} part={part} pcrc32=ffffffff{crc:08x}\r\n.\r\n");
            let wrong =
                format!("\r\n=yend size={len} part={part} pcrc32=ffffffff{bad:08x}\r\n.\r\n");
            let placed = || ok(offset, len as u64, payload.to_vec());
            let len32 = u32::try_from(len).expect("a few bytes");
            for (tail, expect, want, withheld) in [
                (&good, None, placed(), false),
                (&good, Some(Expect::at(offset)), placed(), true),
                (&good, Some(Expect::exact(offset, len32)), placed(), true),
                (
                    &good,
                    Some(Expect::at(offset + 1)),
                    misplaced(offset, len as u64, Some(len as u64)),
                    true,
                ),
                (
                    &good,
                    Some(Expect::at(0)),
                    misplaced(offset, len as u64, Some(len as u64)),
                    true,
                ),
                (
                    &wrong,
                    None,
                    Outcome::Crc {
                        expected: bad,
                        actual: crc,
                    },
                    false,
                ),
                // A bad CRC is reported before a position that does not fit.
                (
                    &wrong,
                    Some(Expect::at(999)),
                    Outcome::Crc {
                        expected: bad,
                        actual: crc,
                    },
                    true,
                ),
            ] {
                let label = format!("part {part} {expect:?} {tail:?}");
                let wire = reply(&head, payload, tail);
                assert_eq!(
                    frame(&label, &wire, expect, 1024, withheld),
                    want,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn a_later_part_whose_length_proves_no_position_stays_at_zero() {
        // 3 or 5 bytes cannot be part 2 of an even split of 10 into 3 parts.
        for len in [3usize, 5] {
            let payload = &b"0123456789"[..len];
            let crc = crc32(0, payload);
            let head = "=ybegin part=2 total=3 line=128 size=10 name=a\r\n";
            let tail = format!("\r\n=yend size={len} part=2 pcrc32={crc:08x}\r\n.\r\n");
            let len32 = u32::try_from(len).expect("a few bytes");
            let at_zero = || ok(0, 10, payload.to_vec());
            for (expect, want) in [
                (None, at_zero()),
                // A reader at 0 gets it only once the length showed nothing better.
                (Some(Expect::at(0)), at_zero()),
                (Some(Expect::exact(0, len32)), at_zero()),
                (Some(Expect::at(4)), misplaced(0, 10, Some(len as u64))),
                (Some(Expect::at(3)), misplaced(0, 10, Some(len as u64))),
            ] {
                let label = format!("len {len} {expect:?}");
                let withheld = expect.is_some();
                let wire = reply(head, payload, &tail);
                assert_eq!(
                    frame(&label, &wire, expect, 1024, withheld),
                    want,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn a_later_part_without_yend_is_not_placed_by_its_length() {
        let head = "=ybegin part=2 total=3 line=128 size=10 name=a\r\n";
        let wire = reply(head, b"4567", "\r\n.\r\n");
        for expect in [None, Some(Expect::at(4)), Some(Expect::at(0))] {
            let label = format!("{expect:?}");
            let withheld = expect.is_some();
            assert_eq!(
                frame(&label, &wire, expect, 1024, withheld),
                CUT_SHORT,
                "{label}"
            );
        }
    }

    #[test]
    fn a_late_range_line_cancels_placement_by_length() {
        // Four decoded bytes, the length of an even part 2, split by the late line.
        let data: Vec<u8> = b"KLMN".iter().map(|b| b.wrapping_sub(42)).collect();
        let at_four = || ok(4, 4, data.clone());
        let exact = "=ypart begin=5 end=8\r\n";
        let malformed = "=ypart begin=5 end=\r\n";
        let bare = "=ypart\r\n";
        let swapped = "=ypart begin=8 end=5\r\n";
        let then_exact = "=ypart begin=5 end=\r\n=ypart begin=5 end=8\r\n";
        let bare_then_exact = "=ypart\r\n=ypart begin=5 end=8\r\n";
        let swapped_then_exact = "=ypart begin=8 end=5\r\n=ypart begin=5 end=8\r\n";
        // The length places nothing without a file size, but the late line still does, for a
        // first or partless article too.
        for (head, posted) in [
            ("part=2 total=3 line=128 size=10", 10),
            ("part=2 total=3 line=128", 0),
            ("part=1 total=3 line=128", 0),
            ("line=128", 0),
        ] {
            let at_zero = || ok(0, posted, data.clone());
            // `(late lines, reader, outcome, withheld)`.
            let cases = [
                // A reader at 4: the bytes before the line were posted at 0.
                (exact, Some(Expect::at(4)), misplaced(0, posted, None), true),
                (
                    malformed,
                    Some(Expect::at(4)),
                    misplaced(0, posted, None),
                    true,
                ),
                (bare, Some(Expect::at(4)), misplaced(0, posted, None), true),
                (
                    swapped,
                    Some(Expect::at(4)),
                    misplaced(0, posted, None),
                    true,
                ),
                (
                    then_exact,
                    Some(Expect::at(4)),
                    misplaced(0, posted, None),
                    true,
                ),
                // A reader at 0: a valid range then moves the part away from it.
                (exact, Some(Expect::at(0)), misplaced(4, 4, None), true),
                // Any other line gives no range, but the next one still can, so the reader
                // waits for the end.
                (malformed, Some(Expect::at(0)), at_zero(), true),
                (bare, Some(Expect::at(0)), at_zero(), true),
                (swapped, Some(Expect::at(0)), at_zero(), true),
                (then_exact, Some(Expect::at(0)), misplaced(4, 4, None), true),
                (
                    bare_then_exact,
                    Some(Expect::at(0)),
                    misplaced(4, 4, None),
                    true,
                ),
                (
                    swapped_then_exact,
                    Some(Expect::at(0)),
                    misplaced(4, 4, None),
                    true,
                ),
                // No reader: a valid range places it, anything else leaves it at 0.
                (exact, None, at_four(), false),
                (malformed, None, at_zero(), false),
                (bare, None, at_zero(), false),
                (swapped, None, at_zero(), false),
                (then_exact, None, at_four(), false),
            ];
            for (late, expect, want, withheld) in cases {
                let wire = format!(
                    "222 0 <req@test>\r\n=ybegin {head} name=a\r\n\
                     K\r\n{late}LMN\r\n=yend size=4\r\n.\r\n"
                );
                let label = format!("{head:?} {late:?} {expect:?}");
                assert_eq!(
                    frame(&label, wire.as_bytes(), expect, 1024, withheld),
                    want,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn a_posted_range_beats_placement_by_length() {
        // Length 4 alone would put part 2 at 4; the range says 5.
        let payload = b"5678";
        let crc = crc32(0, payload);
        let tail = format!("\r\n=yend size=4 part=2 pcrc32={crc:08x}\r\n.\r\n");
        for (range, swapped) in [("begin=6 end=9", false), ("begin=9 end=6", true)] {
            let head =
                format!("=ybegin part=2 total=3 line=128 size=10 name=a\r\n=ypart {range}\r\n");
            let wire = reply(&head, payload, &tail);
            let at_five = || ok(5, 4, payload.to_vec());
            // A swapped range is held back until its length confirms it.
            let wrong = misplaced(5, 4, swapped.then_some(4));
            for (expect, want, withheld) in [
                (None, at_five(), swapped),
                (Some(Expect::at(5)), at_five(), swapped),
                (Some(Expect::exact(5, 4)), at_five(), swapped),
                (Some(Expect::at(4)), wrong, true),
            ] {
                let label = format!("{range} {expect:?}");
                assert_eq!(
                    frame(&label, &wire, expect, 1024, withheld),
                    want,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn a_swapped_range_overrun_stays_invalid() {
        // Span 4 at offset 4.
        let head = "=ybegin part=2 total=3 line=128 size=10 name=a\r\n=ypart begin=8 end=5\r\n";
        let five = b"abcde".to_vec();
        let large = vec![b'Z'; 2000];
        let mut wires = Vec::new();
        for body in [&five, &large] {
            let n = body.len();
            let crc = crc32(0, body);
            for tail in [
                format!("\r\n=yend size={n} part=2 pcrc32={crc:08x}\r\n.\r\n"),
                "\r\n.\r\n".to_owned(),
                // A late exact range after the overrun does not settle it.
                format!("\r\n=ypart begin=5 end=8\r\nx\r\n=yend size={n}\r\n.\r\n"),
                "\r\n=ypart begin=5 end=8\r\nx\r\n.\r\n".to_owned(),
            ] {
                wires.push((format!("{n} bytes, {tail:?}"), reply(head, body, &tail)));
            }
        }
        for (label, wire) in &wires {
            for expect in [None, Some(Expect::at(0)), Some(Expect::at(4))] {
                let label = format!("{label} {expect:?}");
                assert_eq!(
                    frame(&label, wire, expect, 1024, true),
                    INVALID_YPART,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn yend_crc_precedence_follows_what_the_headers_prove() {
        let payload = b"hello world";
        let good = crc32(0, payload);
        let bad = good ^ 1;
        // `(label, headers, whole file, offset, announced)`. A whole file also checks
        // `crc32` when `pcrc32` is absent or malformed.
        let kinds = [
            (
                "single without size",
                "=ybegin line=128 name=a\r\n",
                true,
                0,
                0,
            ),
            (
                "full 1 of 1",
                "=ybegin part=1 total=1 line=128 size=11 name=a\r\n=ypart begin=1 end=11\r\n",
                true,
                0,
                11,
            ),
            (
                "swapped 1 of 1",
                "=ybegin part=1 total=1 line=128 size=11 name=a\r\n=ypart begin=11 end=1\r\n",
                true,
                0,
                11,
            ),
            (
                "1 of 1 range without size",
                "=ybegin part=1 total=1 line=128 name=a\r\n=ypart begin=1 end=11\r\n",
                true,
                0,
                11,
            ),
            (
                "1 of 1 range shorter than the size",
                "=ybegin part=1 total=1 line=128 size=22 name=a\r\n=ypart begin=1 end=11\r\n",
                false,
                0,
                11,
            ),
            (
                "1 of 1 later range without size",
                "=ybegin part=1 total=1 line=128 name=a\r\n=ypart begin=12 end=22\r\n",
                false,
                11,
                11,
            ),
            (
                "1 of 2 range without size",
                "=ybegin part=1 total=2 line=128 name=a\r\n=ypart begin=1 end=11\r\n",
                false,
                0,
                11,
            ),
            (
                "partless range without size",
                "=ybegin line=128 name=a\r\n=ypart begin=1 end=11\r\n",
                false,
                0,
                11,
            ),
            (
                "partial range",
                "=ybegin part=1 total=2 line=128 size=22 name=a\r\n=ypart begin=1 end=11\r\n",
                false,
                0,
                11,
            ),
            (
                "later part placed by length",
                "=ybegin part=2 total=2 line=128 size=22 name=a\r\n",
                false,
                11,
                11,
            ),
        ];
        for (kind, head, whole, offset, announced) in kinds {
            let body = || ok(offset, announced, payload.to_vec());
            // A bad `crc32` alone fails only a whole file; a part ignores it.
            let bad_crc32 = || {
                if whole {
                    mismatch_of(bad, good)
                } else {
                    body()
                }
            };
            // `(trailer fields, outcome)`.
            let trailers = [
                (format!("pcrc32=ffffffff{good:08x}"), body()),
                (format!("pcrc32=ffffffff{bad:08x}"), mismatch_of(bad, good)),
                (format!("pcrc32={good:08x}"), body()),
                (format!("crc32={bad:08x}"), bad_crc32()),
                (format!("crc32=ffffffff{bad:08x}"), bad_crc32()),
                (format!("pcrc32={good:08x} crc32={bad:08x}"), body()),
                (
                    format!("pcrc32={bad:08x} crc32={good:08x}"),
                    mismatch_of(bad, good),
                ),
                (format!("pcrc32=zz crc32={bad:08x}"), bad_crc32()),
                (format!("pcrc32=zz crc32={good:08x}"), body()),
                ("pcrc32=zz".to_owned(), body()),
            ];
            for (fields, want) in trailers {
                let tail = format!("\r\n=yend size=11 {fields}\r\n.\r\n");
                let wire = reply(head, payload, &tail);
                let label = format!("{kind}: {fields}");
                assert_eq!(frame(&label, &wire, None, 1024, false), want, "{label}");
            }
        }
    }

    const fn mismatch_of(expected: u32, actual: u32) -> Outcome {
        Outcome::Crc { expected, actual }
    }
}
