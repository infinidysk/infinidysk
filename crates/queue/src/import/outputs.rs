//! The final output list: blocked files and samples dropped, the kinds the Arr imports
//! required, obfuscated names replaced.

use std::collections::{HashMap, HashSet};

use infinidysk_core::{media, name::fold};

use super::{Error, Output, SAMPLE_FRACTION};
use crate::names::{self};

/// A file the rules decide about: one an NZB holds, or one of a torrent. The same rules for
/// both make a category publish the same files whichever it is.
pub(crate) trait Candidate {
    /// Sanitized path components below the job directory, never none.
    fn path(&self) -> &[String];
    fn path_mut(&mut self) -> &mut [String];
    fn size(&self) -> u64;
}

impl Candidate for Output {
    fn path(&self) -> &[String] {
        &self.path
    }

    fn path_mut(&mut self) -> &mut [String] {
        &mut self.path
    }

    fn size(&self) -> u64 {
        self.meta.size()
    }
}

/// Drops files the built-in rules or a `blocklist` glob name, and video samples.
pub(crate) fn filter<T: Candidate>(outputs: Vec<T>, blocklist: &[String]) -> Vec<T> {
    let video_size = |o: &T| {
        o.path()
            .last()
            .filter(|n| names::is_video(n))
            .map(|_| o.size())
    };
    let largest = outputs.iter().filter_map(video_size).max().unwrap_or(0);
    outputs
        .into_iter()
        .filter(|output| {
            let (file, dirs) = output.path().split_last().expect("paths are never empty");
            if names::is_blocked(file, blocklist) {
                return false;
            }
            let Some(size) = video_size(output) else {
                return true;
            };
            let small = size.saturating_mul(SAMPLE_FRACTION) < largest;
            !(in_sample_folder(dirs) || (is_named_sample(file) && small))
        })
        .collect()
}

pub(crate) fn in_sample_folder(dirs: &[String]) -> bool {
    dirs.iter()
        .any(|d| d.eq_ignore_ascii_case("sample") || d.eq_ignore_ascii_case("samples"))
}

pub(crate) fn is_named_sample(file: &str) -> bool {
    names::is_sample(file.rsplit_once('.').map_or(file, |(stem, _)| stem))
}

/// Fails unless some file is of a kind the category's Arr imports; no kinds means any.
/// Video Arrs cannot import full Blu-ray or DVD discs: they pick a stream, often an extra.
/// Otherwise a `dropped` missing file stands in for the failure: it may have been the
/// wanted media under an obfuscated name.
pub(crate) fn require<T: Candidate>(
    outputs: &[T],
    kinds: &[media::Kind],
    dropped: Option<Error>,
) -> Result<(), Error> {
    let disc = |o: &T| {
        o.path().split_last().is_some_and(|(_, dirs)| {
            dirs.iter()
                .any(|d| d.eq_ignore_ascii_case("BDMV") || d.eq_ignore_ascii_case("VIDEO_TS"))
        })
    };
    if kinds.contains(&media::Kind::Video) && outputs.iter().any(disc) {
        return Err(Error::Unrepairable(
            "Full disc releases are not supported.".to_owned(),
        ));
    }
    if outputs.is_empty() {
        return Err(
            dropped.unwrap_or_else(|| Error::Unrepairable("No importable files found.".to_owned()))
        );
    }
    if kinds.is_empty()
        || outputs
            .iter()
            .filter_map(|o| o.path().last())
            .any(|n| kinds.iter().any(|&k| media::fits(n, k)))
    {
        return Ok(());
    }
    if let Some(error) = dropped {
        return Err(error);
    }
    let wanted: Vec<&str> = [
        (media::Kind::Video, "video"),
        (media::Kind::Audio, "audio"),
        (media::Kind::Book, "book"),
    ]
    .into_iter()
    .filter(|(k, _)| kinds.contains(k))
    .map(|(_, word)| word)
    .collect();
    let message = format!("No {} files found.", wanted.join(" or "));
    // A name PAR2 could not resolve may hide the wanted media; damage that kept PAR2 from
    // naming it stays eligible for repair.
    let unresolved = outputs
        .iter()
        .filter_map(|o| o.path().last())
        .any(|n| names::is_obfuscated(n.rsplit_once('.').map_or(n.as_str(), |(stem, _)| stem)));
    Err(if unresolved {
        Error::Failed(message)
    } else {
        Error::Unrepairable(message)
    })
}

/// Renames obfuscated videos and gives duplicate paths a ` (n)` suffix. Deobfuscates the
/// whole list before limiting the output, yielding so inspections can time out.
pub(super) async fn name(outputs: Vec<Output>, release: &str, limit: usize) -> Vec<Output> {
    let mut kept = outputs;
    deobfuscate(&mut kept, release).await;
    unique(kept, limit).await
}

/// The first `limit` of `outputs`, with a ` (n)` suffix for duplicate paths.
pub(crate) async fn unique<T: Candidate>(outputs: Vec<T>, limit: usize) -> Vec<T> {
    let mut taken = HashSet::new();
    // For each path before its suffix, the last number tried: all up to that are taken.
    let mut last: HashMap<String, u32> = HashMap::new();
    let mut out = Vec::new();
    for mut output in outputs.into_iter().take(limit) {
        tokio::task::consume_budget().await;
        let base = output.path().last().cloned().unwrap_or_default();
        let n = last.entry(fold(&output.path().join("/"))).or_insert(1);
        // Case-insensitive, as Windows clients see the tree.
        while !taken.insert(fold(&output.path().join("/"))) {
            tokio::task::consume_budget().await;
            *n += 1;
            if let Some(file) = output.path_mut().last_mut() {
                *file = numbered(&base, *n);
            }
        }
        out.push(output);
    }
    out
}

/// `name` with the number `n` before its extension.
pub(crate) fn numbered(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

/// Names obfuscated videos, and files sharing their stem such as subtitles, after the
/// nearest folder with a readable name, or the release. Videos with an episode tag, and
/// their sidecars, keep their names when their folder has videos of different episodes:
/// one shared name would lose which is which.
async fn deobfuscate(outputs: &mut [Output], release: &str) {
    // Folders that differ only in case are published as one.
    let folder = |dirs: &[String]| fold(&dirs.join("/"));
    let mut episodes: HashMap<String, HashSet<Vec<u16>>> = HashMap::new();
    for output in outputs.iter() {
        tokio::task::consume_budget().await;
        let (file, dirs) = output.path().split_last().expect("paths are never empty");
        if names::is_video(file)
            && let Some(episode) = names::episode(file)
        {
            episodes.entry(folder(dirs)).or_default().insert(episode);
        }
    }
    episodes.retain(|_, found| found.len() > 1);
    // Folded paths without extension of the videos that keep their names.
    let mut kept: HashSet<String> = HashSet::new();
    let mut renames: Vec<(Vec<String>, String, String)> = Vec::new();
    for output in outputs.iter() {
        tokio::task::consume_budget().await;
        let (file, dirs) = output.path().split_last().expect("paths are never empty");
        let Some((stem, _)) = file.rsplit_once('.') else {
            continue;
        };
        if !names::is_video(file) {
            continue;
        }
        // Readable names too: a rename of another video's shorter stem could claim them.
        if names::episode(file).is_some() && episodes.contains_key(&folder(dirs)) {
            kept.insert(format!("{}/{}", folder(dirs), fold(stem)));
            continue;
        }
        if names::is_obfuscated(stem) {
            let name = dirs
                .iter()
                .rev()
                .find(|d| !names::is_obfuscated(d))
                .map_or(release, String::as_str);
            renames.push((dirs.to_vec(), format!("{stem}."), name.to_owned()));
        }
    }
    for output in outputs {
        tokio::task::consume_budget().await;
        let (file, dirs) = output
            .path_mut()
            .split_last_mut()
            .expect("paths are never empty");
        let parent = folder(dirs);
        // Another video's shorter stem, such as `S01`, must not claim the files of `S01.E01`.
        if file
            .match_indices('.')
            .any(|(at, _)| kept.contains(&format!("{parent}/{}", fold(&file[..at]))))
        {
            continue;
        }
        for (dir, prefix, name) in &renames {
            tokio::task::consume_budget().await;
            if dir == dirs && file.starts_with(prefix.as_str()) {
                *file = format!("{name}.{}", &file[prefix.len()..]);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path that counts how often it was changed.
    struct Named([String; 1], usize);

    impl Candidate for Named {
        fn path(&self) -> &[String] {
            &self.0
        }

        fn path_mut(&mut self) -> &mut [String] {
            self.1 += 1;
            &mut self.0
        }

        fn size(&self) -> u64 {
            0
        }
    }

    #[tokio::test]
    async fn equal_names_are_numbered_without_counting_up_each_time() {
        let mut names = vec!["A (3).mkv", "a.mkv", "a (2).mkv", "B"];
        names.extend(["A.mkv", "a.MKV", "a (2).mkv", "b", "a.mkv"]);
        names.resize(1_000, "a.mkv");
        let named = names.iter().map(|&name| Named([name.to_owned()], 0));
        let named = unique(named.collect(), usize::MAX).await;
        let got: Vec<&str> = named.iter().map(|n| n.0[0].as_str()).collect();
        let first = ["A (3).mkv", "a.mkv", "a (2).mkv", "B"];
        let later = ["A (4).mkv", "a (5).MKV", "a (2) (2).mkv", "b (2)"];
        assert_eq!(got[..4], first);
        assert_eq!(got[4..8], later);
        assert_eq!((got[8], got[999]), ("a (6).mkv", "a (997).mkv"));
        let changed: usize = named.iter().map(|n| n.1).sum();
        assert!(changed <= 1_002, "{changed}");
    }
}
