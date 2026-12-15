//! Convert a validated Decypharr file to native playback metadata without writing it.

use std::collections::HashMap;

use infinidysk_core::{ByteRange, FileMeta, FilePart, MultipartFile, NzbFile, Segment, Segments};
use infinidysk_nntp::Client;

use super::codec::NzbFileMeta;
use super::meta::{self, Run, Skip, ValidSeg};
use crate::probe;

/// Bound provider work independently of the number of volumes in the source file.
pub(super) const MAX_PROBES: usize = 64;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.reason())]
pub enum ConversionError {
    Skipped(Skip),
    Invalid(&'static str),
    ProbeLimit,
    MissingArticle,
    /// The provider could not answer. Leave the file pending for a later attempt.
    Provider,
}

impl ConversionError {
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Skipped(skip) => skip.reason(),
            Self::Invalid(reason) => reason,
            Self::ProbeLimit => "file exceeds the article probe limit",
            Self::MissingArticle => "probe article is missing",
            Self::Provider => "provider unavailable during article probe",
        }
    }
}

use ConversionError::Invalid;

/// Keep only geometry, never a file's worth of decoded bodies.
#[derive(Clone, Copy)]
struct Article {
    offset: u64,
    len: u32,
    file_size: u64,
}

struct Probes<'a> {
    client: &'a Client,
    articles: HashMap<&'a str, Article>,
}

impl<'a> Probes<'a> {
    async fn get(&mut self, id: &'a str) -> Result<Article, ConversionError> {
        if let Some(article) = self.articles.get(id) {
            return Ok(*article);
        }
        if self.articles.len() >= MAX_PROBES {
            return Err(ConversionError::ProbeLimit);
        }
        let body = probe::article(self.client, id)
            .await
            .map_err(|error| match error {
                infinidysk_nntp::Error::NotFound => ConversionError::MissingArticle,
                _ if probe::is_provider_error(&error) => ConversionError::Provider,
                _ => Invalid("probe article could not be decoded"),
            })?;
        let len = u32::try_from(body.data.len()).map_err(|_| Invalid("probe article too large"))?;
        if len == 0
            || body.announced != u64::from(len)
            || body
                .offset
                .checked_add(u64::from(len))
                .is_none_or(|end| end > body.file_size)
        {
            return Err(Invalid("probe article disagrees with its yEnc headers"));
        }
        let article = Article {
            offset: body.offset,
            len,
            file_size: body.file_size,
        };
        self.articles.insert(id, article);
        Ok(article)
    }

    /// A whole post must end exactly at the posted file size. Decypharr's saved
    /// plain length can be an estimate, including for a one-article file.
    async fn plain(
        &mut self,
        run: &[ValidSeg<'a>],
        probe_head: bool,
    ) -> Result<FilePart, ConversionError> {
        let (last, body) = run.split_last().expect("validated runs are nonempty");
        let tail = self.get(last.id).await?;
        if tail.offset + u64::from(tail.len) != tail.file_size {
            return Err(Invalid("plain post does not cover the posted file"));
        }
        // Even equal saved sizes can all be estimates. On disagreement, measure
        // the head and require that its stride reaches the verified tail.
        let reaches_tail =
            |stride: u32| (body.len() as u64).checked_mul(u64::from(stride)) == Some(tail.offset);
        let mut stride = run[0].bytes;
        if probe_head || !reaches_tail(stride) {
            let head = self.get(run[0].id).await?;
            if head.offset != 0 || head.file_size != tail.file_size {
                return Err(Invalid("plain post has inconsistent article headers"));
            }
            stride = head.len;
            if !reaches_tail(stride) {
                return Err(Invalid("plain post does not cover the posted file"));
            }
        }
        let mut segments = Segments {
            sizes_trusted: true,
            ..Segments::default()
        };
        segments.items.reserve(run.len());
        for seg in body {
            segments.items.push(segment(seg, stride));
        }
        segments.items.push(segment(last, tail.len));
        Ok(part(segments, 0, 0, tail.file_size))
    }

    /// Restore full article lengths at clipped edges. All coordinates here are
    /// relative to the posted volume, including for a mid-volume first article.
    async fn slice(&mut self, run: &[ValidSeg<'a>]) -> Result<FilePart, ConversionError> {
        let first = &run[0];
        let last = run.last().expect("validated runs are nonempty");
        let head = self.get(first.id).await?;
        let tail = self.get(last.id).await?;
        let head_end = first.data_start + u64::from(first.bytes);
        let tail_end = last.data_start + u64::from(last.bytes);
        if head.file_size != tail.file_size
            || tail_end > u64::from(tail.len)
            || (run.len() > 1 && head_end != u64::from(head.len))
        {
            return Err(Invalid(
                "archive slice disagrees with posted article bounds",
            ));
        }
        let mut segments = Segments {
            sizes_trusted: true,
            ..Segments::default()
        };
        segments.items.reserve(run.len());
        let mut at = head.offset;
        for (i, seg) in run.iter().enumerate() {
            let size = if i + 1 == run.len() {
                if at != tail.offset {
                    return Err(Invalid("archive articles do not cover the saved slice"));
                }
                tail.len
            } else {
                head.len
            };
            at = at
                .checked_add(u64::from(size))
                .ok_or(Invalid("archive offset overflow"))?;
            segments.items.push(segment(seg, size));
        }
        Ok(part(
            segments,
            head.offset,
            head.offset + first.data_start,
            tail.offset + tail_end,
        ))
    }
}

fn segment(seg: &ValidSeg<'_>, size: u32) -> Segment {
    Segment {
        id: seg.id.to_owned(),
        size,
        fallbacks: Vec::new(),
    }
}

fn part(segments: Segments, offset: u64, start: u64, end: u64) -> FilePart {
    FilePart {
        segments,
        offset,
        data: ByteRange { start, end },
        split_after: false,
        proof: None,
    }
}

/// Convert one live file selected from a completed manifest. The caller must use
/// the returned size, which can differ from an estimated plain-media length.
pub async fn convert(file: &NzbFileMeta, client: &Client) -> Result<FileMeta, ConversionError> {
    let segs = meta::validate(file)?;
    let plan = meta::plan(file, &segs)?;
    let count = plan.runs.len();
    let mut probes = Probes {
        client,
        articles: HashMap::new(),
    };
    let mut parts = Vec::with_capacity(count);
    for (index, run) in plan.runs.into_iter().enumerate() {
        let mut part = match run {
            Run::Offline(part) => *part,
            Run::Plain {
                segments,
                probe_head,
            } => {
                let part = probes.plain(segments, probe_head).await?;
                if count == 1 {
                    return Ok(FileMeta::Nzb(NzbFile {
                        segments: part.segments,
                        proof: None,
                    }));
                }
                part
            }
            Run::Slice(segments) => probes.slice(segments).await?,
        };
        part.split_after = index + 1 < count;
        parts.push(part);
    }
    Ok(FileMeta::Multipart(MultipartFile { parts, crypt: None }))
}

#[cfg(test)]
mod tests;
