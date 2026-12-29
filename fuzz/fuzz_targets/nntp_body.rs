#![no_main]

use infinidysk_nntp::framing::{self, BodyFramer, FrameStep};
use infinidysk_nntp::{Body, Error, Expect, Placement};
use libfuzzer_sys::fuzz_target;

/// Per-input decoded body ceiling during fuzzing (256 KB; production is 32 MiB).
const FUZZ_DECODED_LIMIT: usize = 256 * 1024;
const REQUESTED_ID: &str = "req@test";
const SENTINEL_ID: &str = "sentinel@test";
const SENTINEL: &[u8] = b"223 0 <sentinel@test>\r\n";

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ok {
        data: Vec<u8>,
        offset: u64,
        file_size: u64,
        part: Option<u32>,
        total: Option<u32>,
        announced: u64,
    },
    Closed,
    Protocol,
    WrongArticle,
    NotFound,
    Status {
        code: u16,
        reply: Box<str>,
    },
    TooLarge,
    Yenc(&'static str),
    CrcMismatch {
        expected: u32,
        actual: u32,
    },
    Placement(Box<Placement>),
    Other(String),
}

impl Outcome {
    fn from_result(res: Result<Body, Error>) -> (Self, bool) {
        match res {
            Ok(body) => (
                Self::Ok {
                    data: body.data.to_vec(),
                    offset: body.offset,
                    file_size: body.file_size,
                    part: body.part,
                    total: body.total,
                    announced: body.announced,
                },
                true,
            ),
            Err(err) => {
                let reusable = err.is_connection_reusable();
                let mapped = match err {
                    Error::Closed => Self::Closed,
                    Error::Protocol => Self::Protocol,
                    Error::WrongArticle => Self::WrongArticle,
                    Error::NotFound => Self::NotFound,
                    Error::Status { code, reply } => Self::Status { code, reply },
                    Error::TooLarge => Self::TooLarge,
                    Error::Yenc(msg) => Self::Yenc(msg),
                    Error::CrcMismatch { expected, actual } => {
                        Self::CrcMismatch { expected, actual }
                    }
                    Error::Placement(p) => Self::Placement(p),
                    other => Self::Other(other.to_string()),
                };
                (mapped, reusable)
            }
        }
    }
}

fn drive(wire: &[u8], chunk_size: usize, expect: Option<Expect>) -> (Outcome, bool, usize, bool) {
    let mut framer = BodyFramer::with_limit(REQUESTED_ID.to_owned(), expect, FUZZ_DECODED_LIMIT);
    let mut pos = 0usize;
    let mut replied = false;
    let max_steps = wire.len().saturating_mul(3).saturating_add(32);

    for _ in 0..max_steps {
        let _ = framer.wait_kind();
        if pos >= wire.len() {
            let (outcome, reusable) = Outcome::from_result(Err(framer.eof()));
            return (outcome, reusable, pos, replied);
        }
        let end = pos.saturating_add(chunk_size).min(wire.len());
        let adv = framer.advance(&wire[pos..end]);
        assert!(
            adv.consumed <= end - pos,
            "consumed {} past window {}",
            adv.consumed,
            end - pos
        );
        pos += adv.consumed;
        replied |= adv.replied;
        let _ = framer.is_wrong();
        let _ = framer.publishable_len();
        if let FrameStep::Done(res) = adv.step {
            if let Ok(body) = &res {
                assert!(
                    body.data.len() <= FUZZ_DECODED_LIMIT,
                    "decoded body exceeded fuzz limit: {}",
                    body.data.len()
                );
                if let Some(exp) = expect {
                    assert!(
                        exp.admits_body(body),
                        "returned body did not satisfy expect {exp:?}"
                    );
                }
            }
            let (outcome, reusable) = Outcome::from_result(res);
            return (outcome, reusable, pos, replied);
        }
    }
    panic!(
        "BodyFramer exceeded {max_steps} steps on {}-byte input (chunk_size={chunk_size})",
        wire.len()
    );
}

fn build_framed_with_sentinel(payload: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(payload.len() + 64);
    let (status_code, body_src) = match payload.iter().position(|&b| b == b'\n') {
        Some(nl) if framing::parse_status(&payload[..=nl]).is_ok() => {
            let line = &payload[..=nl];
            let code = framing::parse_status(line).expect("checked ok");
            framed.extend_from_slice(line);
            (code, &payload[nl + 1..])
        }
        _ => {
            framed.extend_from_slice(b"222 0 <req@test>\r\n");
            (222u16, payload)
        }
    };

    if status_code == 222 {
        for line in body_src.split_inclusive(|&b| b == b'\n') {
            if framing::is_terminator(line) {
                framed.push(b'.');
            }
            framed.extend_from_slice(line);
        }
        if !body_src.ends_with(b"\n") {
            framed.extend_from_slice(b"a\r\n");
        }
        framed.extend_from_slice(b".\r\n");
    }
    framed.extend_from_slice(SENTINEL);
    framed
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        let _ = drive(data, 1, None);
        return;
    }

    let chunk_size = usize::from(data[0]).max(1);
    let expect = match data[1] % 7 {
        0 => None,
        1 => Some(Expect::at(0)),
        2 => Some(Expect::at(512)),
        3 => Some(Expect::exact(0, 64)),
        4 => Some(Expect::at_least(0, 32)),
        5 => Some(Expect::exact(1024, 1024)),
        _ => {
            let mut bounds = Expect::at_least(u64::from(data[2]) * 4, u32::from(data[3]));
            bounds.max_len = bounds.min_len + 64;
            Some(bounds)
        }
    };
    let payload = &data[4..];

    // Exercise pure framing and reply helpers directly.
    let _ = framing::parse_status(payload);
    let _ = framing::check_reply_id(payload, REQUESTED_ID);
    let _ = framing::parse_ypart(payload);
    let _ = framing::is_terminator(payload);
    let _ = framing::field::<u64>(payload, b"size");
    let _ = framing::crc_field(payload, b"pcrc32");
    let text = String::from_utf8_lossy(payload);
    let cleaned = framing::clean_reply(&text);
    assert!(cleaned.len() <= 120);
    assert!(!cleaned.chars().any(char::is_control));
    let code = 200u16 + u16::from(data[0]);
    let _ = framing::greeting_reply(code, &text);
    let _ = framing::login_reply(code, &text);

    // Oracle 1: split-independence on raw arbitrary bytes.
    let (whole, whole_reuse, whole_used, whole_replied) =
        drive(payload, payload.len().max(1), expect);
    let (chunked, chunked_reuse, chunked_used, chunked_replied) =
        drive(payload, chunk_size, expect);
    let (tiny, tiny_reuse, tiny_used, tiny_replied) = drive(payload, 2, expect);

    assert_eq!(whole, chunked, "whole vs chunked({chunk_size}) diverged");
    assert_eq!(whole, tiny, "whole vs chunked(2) diverged");
    assert_eq!(whole_reuse, chunked_reuse);
    assert_eq!(whole_reuse, tiny_reuse);
    assert_eq!(whole_replied, chunked_replied);
    assert_eq!(whole_replied, tiny_replied);
    if whole_reuse {
        assert_eq!(
            whole_used, chunked_used,
            "consumed bytes diverged (chunk_size={chunk_size})"
        );
        assert_eq!(
            whole_used, tiny_used,
            "consumed bytes diverged (chunk_size=2)"
        );
    }

    // Oracle 2: pipeline sync with sentinel reply after a properly dot-stuffed NNTP reply.
    let framed = build_framed_with_sentinel(payload);
    let (f_whole, f_reuse, f_used, _) = drive(&framed, framed.len(), expect);
    let (f_chunked, f_c_reuse, f_c_used, _) = drive(&framed, chunk_size, expect);
    assert_eq!(f_whole, f_chunked, "framed whole vs chunked diverged");
    assert_eq!(f_reuse, f_c_reuse);
    if f_reuse {
        assert_eq!(f_used, f_c_used, "framed consumed bytes diverged");
        let tail = &framed[f_used..];
        assert!(
            tail.starts_with(SENTINEL),
            "reusable outcome {f_whole:?} desynced pipeline; remaining={:?}",
            &tail[..tail.len().min(64)]
        );
        assert!(matches!(framing::parse_status(tail), Ok(223)));
        assert!(framing::check_reply_id(tail, SENTINEL_ID).is_ok());
    }
});
