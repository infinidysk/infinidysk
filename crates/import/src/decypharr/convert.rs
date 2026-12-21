//! Convert a validated Decypharr file to native playback metadata without writing it.

use std::collections::HashMap;

use infinidysk_core::{ByteRange, FileMeta, FilePart, MultipartFile, NzbFile, Segment, Segments};
use infinidysk_nntp::{Client, Error as ReadError, Expect};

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
    offset: Option<u64>,
    part: Option<u32>,
    total: Option<u32>,
    len: u32,
    file_size: u64,
}

struct Probes<'a, 'b> {
    fetched: &'b mut u64,
    client: &'a Client,
    articles: HashMap<&'a str, Article>,
}

impl<'a> Probes<'a, '_> {
    async fn get(&mut self, id: &'a str) -> Result<Article, ConversionError> {
        if let Some(article) = self.articles.get(id) {
            return Ok(*article);
        }
        if self.articles.len() >= MAX_PROBES {
            return Err(ConversionError::ProbeLimit);
        }
        *self.fetched += 1;
        let article = match self
            .client
            .migration_probe(id, Some(Expect::discovery()))
            .await
        {
            Ok(b)
                if b.announced == b.data.len() as u64
                    && b.offset
                        .checked_add(b.announced)
                        .is_some_and(|end| end <= b.file_size) =>
            {
                Article {
                    offset: Some(b.offset),
                    part: b.part,
                    total: b.total,
                    file_size: b.file_size,
                    len: u32::try_from(b.data.len())
                        .map_err(|_| Invalid("probe article too large"))?,
                }
            }
            Err(ReadError::NoRange(p)) => Article {
                offset: None,
                part: Some(p.part),
                total: p.total,
                file_size: p.file_size,
                len: u32::try_from(p.data.len()).map_err(|_| Invalid("probe article too large"))?,
            },
            Err(ReadError::NotFound) => return Err(ConversionError::MissingArticle),
            Err(e) if probe::is_provider_error(&e) => return Err(ConversionError::Provider),
            Err(_) => return Err(Invalid("probe article could not be decoded")),
            Ok(_) => return Err(Invalid("probe article disagrees with its yEnc headers")),
        };
        if article.len == 0 {
            return Err(Invalid("probe article disagrees with its yEnc headers"));
        }
        self.articles.insert(id, article);
        Ok(article)
    }

    /// Plain lengths may be estimates. Archive lengths describe exact slices,
    /// including clipped edges, in the coordinates of the posted volume.
    async fn resolve(
        &mut self,
        run: &[ValidSeg<'a>],
        plain: bool,
        measure_all: bool,
    ) -> Result<FilePart, ConversionError> {
        let first = &run[0];
        let (last, body) = run.split_last().expect("validated runs are nonempty");
        let tail = self.get(last.id).await?;
        let mut numbered = tail.offset.is_none();
        let tail_at = tail
            .offset
            .or_else(|| tail.file_size.checked_sub(u64::from(tail.len)))
            .ok_or(Invalid("invalid tail length"))?;
        let tail_end = if plain {
            if tail_at + u64::from(tail.len) != tail.file_size {
                return Err(Invalid("plain post does not cover the posted file"));
            }
            u64::from(tail.len)
        } else {
            last.data_start + u64::from(last.bytes)
        };
        if tail_end > u64::from(tail.len) {
            return Err(Invalid(
                "archive slice disagrees with posted article bounds",
            ));
        }

        // If the tail disproves a uniform estimate, the measured head alone
        // cannot establish the remaining boundaries.
        let mut measure_all = measure_all
            || numbered
            || (plain && (body.len() as u64).checked_mul(u64::from(first.bytes)) != Some(tail_at));
        if measure_all && run.len() > MAX_PROBES {
            return Err(ConversionError::ProbeLimit);
        }
        let (offset, stride) =
            if plain && !measure_all && body.len() >= 2 && last.bytes <= first.bytes {
                (0, first.bytes)
            } else {
                let head = self.get(first.id).await?;
                if head.offset.is_none() && run.len() > MAX_PROBES {
                    return Err(ConversionError::ProbeLimit);
                }
                measure_all |= head.offset.is_none();
                if head.file_size != tail.file_size
                    || (plain && head.offset.is_some_and(|at| at != 0))
                {
                    return Err(Invalid("inconsistent posted article headers"));
                }
                (head.offset.unwrap_or(0), head.len)
            };
        let mut segments = Segments {
            sizes_trusted: true,
            ..Segments::default()
        };
        segments.items.reserve(run.len());
        let mut at = offset;
        let fits = |a: Article, i: usize| {
            a.part.is_none_or(|p| p as usize == i + 1)
                && a.total.is_none_or(|t| t as usize == run.len())
        };
        let mut ordered = offset == 0
            && tail_at + u64::from(tail.len) == tail.file_size
            && fits(tail, body.len());
        for (i, seg) in body.iter().enumerate() {
            let size = if measure_all {
                let article = self.get(seg.id).await?;
                numbered |= article.offset.is_none();
                ordered &= fits(article, i);
                if article.offset.is_some_and(|start| start != at)
                    || article.file_size != tail.file_size
                {
                    return Err(Invalid("inconsistent posted article headers"));
                }
                article.len
            } else {
                stride
            };
            if !plain && seg.data_start + u64::from(seg.bytes) != u64::from(size) {
                return Err(Invalid(
                    "archive slice disagrees with posted article bounds",
                ));
            }
            at = at
                .checked_add(u64::from(size))
                .ok_or(Invalid("article offset overflow"))?;
            segments.items.push(segment(seg, size));
        }
        if numbered
            && (!ordered
                || run
                    .iter()
                    .map(|s| s.id)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    != run.len())
        {
            return Err(Invalid("inconsistent numbered article headers"));
        }
        if at != tail_at {
            return Err(Invalid(if plain {
                "plain post does not cover the posted file"
            } else {
                "archive articles do not cover the saved slice"
            }));
        }
        segments.items.push(segment(last, tail.len));
        Ok(part(
            segments,
            offset,
            offset + first.data_start,
            tail_at + tail_end,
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
    convert_counted(file, client, &mut 0).await
}

pub(super) async fn convert_counted(
    file: &NzbFileMeta,
    client: &Client,
    fetched: &mut u64,
) -> Result<FileMeta, ConversionError> {
    let (segs, crypt) = meta::validate(file)?;
    let plan = meta::plan(file, &segs)?;
    let count = plan.runs.len();
    let mut probes = Probes {
        fetched,
        client,
        articles: HashMap::new(),
    };
    let mut parts = Vec::with_capacity(count);
    for (index, run) in plan.runs.into_iter().enumerate() {
        let (mut part, plain) = match run {
            Run::Offline(part) => {
                parts.push(*part);
                continue;
            }
            Run::Probe {
                segments,
                plain,
                measure_all,
            } => (probes.resolve(segments, plain, measure_all).await?, plain),
        };
        if plain && count == 1 {
            return Ok(FileMeta::Nzb(NzbFile {
                segments: part.segments,
                proof: None,
            }));
        }
        part.split_after = index + 1 < count;
        parts.push(part);
    }
    Ok(FileMeta::Multipart(MultipartFile { parts, crypt }))
}

#[cfg(test)]
mod tests;
