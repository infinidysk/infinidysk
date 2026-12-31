//! Which files of a torrent a job publishes, and under which names: what an import of the
//! same category would publish from an NZB.

use std::collections::HashSet;

use infinidysk_core::torrent::{Manifest, ManifestFile};
use infinidysk_core::{media, name::fold};
use infinidysk_debrid::Service;

use crate::handoff::{MAX_SUBTITLE_BYTES, is_subtitle};
use crate::import::{Candidate, filter, name, require};
use crate::names::{self, Kind};

/// Name extensions Real-Debrid serves as files of their own.
const REAL_DEBRID_STREAMS: [&str; 15] = [
    "avi", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpg", "mpeg", "ts", "webm", "wmv", "mp3",
    "flac", "m4a",
];

/// What decides about the files of one job.
pub(super) struct Policy<'a> {
    pub(super) service: Service,
    /// The person's own choice of torrent indexes, instead of the rules.
    pub(super) selection: Option<&'a [u32]>,
    /// Media kinds the Arrs owning the category import.
    pub(super) kinds: &'a [media::Kind],
    /// Extra filename globs to drop.
    pub(super) blocklist: &'a [String],
    /// Names obfuscated files.
    pub(super) release: &'a str,
}

/// A file to publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pick {
    /// Its place in [`Manifest::files`].
    pub(super) at: usize,
    /// Sanitized path components below the job folder.
    pub(super) path: Vec<String>,
    pub(super) size: u64,
}

impl Candidate for Pick {
    fn path(&self) -> &[String] {
        &self.path
    }

    fn path_mut(&mut self) -> &mut [String] {
        &mut self.path
    }

    fn size(&self) -> u64 {
        self.size
    }
}

/// The files of a job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Choice {
    /// What to publish.
    pub(super) picks: Vec<Pick>,
    /// Places in [`Manifest::files`] the service has to fetch. It can be more than what is
    /// published: Real-Debrid's cache depends on the exact selection.
    pub(super) fetch: Vec<usize>,
    /// Wanted subtitles the service cannot deliver.
    pub(super) lost_subtitles: usize,
}

/// Whether the service serves a file of this name by itself. Real-Debrid packs a whole
/// selection into one archive as soon as it holds any other file.
// ponytail: `Service::streams` of the client replaces this and the list above once it is
// there.
pub(super) fn streams(service: Service, name: &str) -> bool {
    match service {
        Service::TorBox => true,
        Service::RealDebrid => name.rsplit_once('.').is_some_and(|(_, e)| {
            REAL_DEBRID_STREAMS
                .iter()
                .any(|s| e.eq_ignore_ascii_case(s))
        }),
    }
}

/// Chooses the files of a torrent. The error is the reason to refuse it, for a person.
pub(super) async fn choose(manifest: &Manifest, policy: &Policy<'_>) -> Result<Choice, String> {
    let files = &manifest.files;
    let wanted = |f: &ManifestFile| policy.selection.is_none_or(|s| s.contains(&f.index));
    if let Some(selection) = policy.selection {
        if !manifest.indexed {
            return Err(
                "The chosen files can only be found with the torrent file. Add it instead of a \
                 magnet link."
                    .to_owned(),
            );
        }
        if selection.is_empty() || files.iter().filter(|f| wanted(f)).count() != selection.len() {
            return Err("The chosen files are not in this torrent.".to_owned());
        }
    }
    let top = has_top_folder(manifest, policy.service);
    let (mut picks, mut archives) = (Vec::new(), false);
    for (at, file) in files.iter().enumerate().filter(|(_, f)| wanted(f)) {
        let leaf = file.path.last().map_or("", String::as_str);
        if is_archive(leaf) {
            archives = true;
            continue;
        }
        let below = &file.path[usize::from(top)..];
        let path: Vec<String> = below.iter().filter_map(|p| names::sanitize(p)).collect();
        if !path.is_empty() {
            let size = file.size;
            picks.push(Pick { at, path, size });
        }
    }
    // Files a person chose are wanted, whatever their names say.
    if policy.selection.is_none() {
        picks = filter(picks, policy.blocklist);
    }
    let is_media = |p: &Pick| p.path.last().is_some_and(|n| media::kind(n).is_some());
    if archives && !picks.iter().any(is_media) {
        return Err(
            "This torrent holds its files in archives, which cannot be streamed.".to_owned(),
        );
    }

    let fetch = match policy.service {
        Service::TorBox => (0..files.len()).collect(),
        Service::RealDebrid => streamable(files),
    };
    let before = picks.len();
    let served: HashSet<usize> = fetch.iter().copied().collect();
    let mut lost_subtitles = 0;
    picks.retain(|p| {
        let kept = served.contains(&p.at);
        let subtitle = p.path.last().is_some_and(|n| is_subtitle(n));
        lost_subtitles += usize::from(!kept && subtitle);
        kept
    });
    if picks.is_empty() && before > 0 {
        return Err(
            "Real-Debrid can only deliver video and audio files, and the wanted files are of \
             another type."
                .to_owned(),
        );
    }
    require(&picks, policy.kinds, None).map_err(|e| e.to_string())?;
    let mut picks = name(picks, policy.release, usize::MAX).await;
    leave_folders(&mut picks);
    Ok(Choice {
        picks,
        fetch,
        lost_subtitles,
    })
}

/// Everything Real-Debrid can be asked for together: every video, or every audio file of a
/// torrent without one.
fn streamable(files: &[ManifestFile]) -> Vec<usize> {
    let of_kind = |video: bool| -> Vec<usize> {
        let is = |f: &ManifestFile| {
            f.path.last().is_some_and(|name| {
                streams(Service::RealDebrid, name) && names::is_video(name) == video
            })
        };
        (0..files.len()).filter(|&at| is(&files[at])).collect()
    };
    let videos = of_kind(true);
    if videos.is_empty() {
        of_kind(false)
    } else {
        videos
    }
}

/// Whether the first name of every path is only the torrent's own folder, which the job
/// folder replaces. Real-Debrid leaves it out of its listings.
fn has_top_folder(manifest: &Manifest, service: Service) -> bool {
    let files = &manifest.files;
    let first = files.first().and_then(|f| f.path.first());
    (manifest.indexed || service == Service::TorBox)
        && files
            .iter()
            .all(|f| f.path.len() > 1 && f.path.first() == first)
}

/// Archives, their volumes and pieces of a split file: nothing in them can be streamed.
fn is_archive(name: &str) -> bool {
    let zip = |(_, e): (&str, &str)| e.eq_ignore_ascii_case("zip");
    !matches!(names::classify(name), Kind::Plain | Kind::Par2)
        || name.rsplit_once('.').is_some_and(zip)
}

/// Cleaning names can give a file the path of a folder. The folder keeps it.
fn leave_folders(picks: &mut [Pick]) {
    let folded = |path: &[String]| fold(&path.join("/"));
    let mut taken: HashSet<String> = HashSet::new();
    for pick in picks.iter() {
        taken.extend((1..pick.path.len()).map(|depth| folded(&pick.path[..depth])));
    }
    if picks.iter().all(|p| !taken.contains(&folded(&p.path))) {
        return;
    }
    let folders = taken.clone();
    taken.extend(picks.iter().map(|p| folded(&p.path)));
    for pick in picks {
        if !folders.contains(&folded(&pick.path)) {
            continue;
        }
        let Some(base) = pick.path.last().cloned() else {
            continue;
        };
        let mut n = 1;
        while taken.contains(&folded(&pick.path)) {
            n += 1;
            if let Some(name) = pick.path.last_mut() {
                *name = match base.rsplit_once('.') {
                    Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
                    _ => format!("{base} ({n})"),
                };
            }
        }
        taken.insert(folded(&pick.path));
    }
}

/// The folder a torrent called `name` is published in. A torrent of one file is called like
/// that file.
pub(super) fn folder(name: &str) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if media::kind(name).is_some() => stem,
        _ => name,
    };
    names::sanitize(stem).unwrap_or_else(|| "job".to_owned())
}

/// Whether a handoff can hold a copy of a subtitle of `size` bytes.
pub(super) const fn fits_copy(size: u64) -> bool {
    size <= MAX_SUBTITLE_BYTES
}

#[cfg(test)]
mod tests {
    use infinidysk_core::InfoHash;

    use super::*;

    fn manifest(indexed: bool, files: &[(&str, u64)]) -> Manifest {
        let split = |p: &str| p.split('/').map(str::to_owned).collect::<Vec<_>>();
        let files = files.iter().map(|&(p, size)| (split(p), size));
        let mut manifest = Manifest::from_listing(InfoHash([1; 20]), "Pack", files).unwrap();
        manifest.indexed = indexed;
        manifest
    }

    fn policy(service: Service, kinds: &[media::Kind]) -> Policy<'_> {
        Policy {
            service,
            selection: None,
            kinds,
            blocklist: &[],
            release: "Release Name",
        }
    }

    async fn paths(manifest: &Manifest, policy: &Policy<'_>) -> Result<Vec<String>, String> {
        let choice = choose(manifest, policy).await?;
        Ok(choice.picks.iter().map(|p| p.path.join("/")).collect())
    }

    const VIDEO: &[media::Kind] = &[media::Kind::Video];

    #[tokio::test]
    async fn a_pack_keeps_its_folders_and_loses_what_an_nzb_import_drops() {
        let pack = manifest(
            true,
            &[
                ("Pack/Season 1/Part One.mkv", 900),
                ("Pack/Season 1/Subs/Part One.srt", 9),
                ("Pack/Season 1/Part One.sample.mkv", 20),
                ("Pack/Sample/Part Two.mkv", 800),
                ("Pack/Season 2/x1.mkv", 900),
                ("Pack/info.nfo", 1),
                ("Pack/run.exe", 1),
                ("Pack/notes.txt", 1),
                ("Pack/Part: Three.mkv", 700),
                ("Pack/Part? Three.mkv", 700),
            ],
        );
        let torbox = policy(Service::TorBox, VIDEO);
        let kept = [
            "Season 1/Part One.mkv",
            "Season 1/Subs/Part One.srt",
            "Season 2/Season 2.mkv",
            "notes.txt",
            "Part_ Three.mkv",
            "Part_ Three (2).mkv",
        ];
        assert_eq!(paths(&pack, &torbox).await.unwrap(), kept);
        let blocked = ["*.txt".to_owned()];
        let strict = Policy {
            blocklist: &blocked,
            ..torbox
        };
        assert!(
            !paths(&pack, &strict)
                .await
                .unwrap()
                .contains(&"notes.txt".to_owned())
        );
    }

    #[tokio::test]
    async fn real_debrid_fetches_every_video_and_nothing_else() {
        let pack = manifest(
            true,
            &[
                ("Pack/one.mkv", 900),
                ("Pack/one.srt", 9),
                ("Pack/song.mp3", 50),
                ("Pack/sample/one.mkv", 20),
            ],
        );
        let choice = choose(&pack, &policy(Service::RealDebrid, VIDEO))
            .await
            .unwrap();
        assert_eq!(choice.fetch, [0, 3], "the sample too: its cache wants all");
        assert_eq!(choice.picks.len(), 1);
        assert_eq!((choice.picks[0].at, choice.lost_subtitles), (0, 1));

        let album = manifest(
            true,
            &[("Pack/a.flac", 5), ("Pack/b.mp3", 5), ("Pack/c.jpg", 1)],
        );
        let choice = choose(&album, &policy(Service::RealDebrid, &[]))
            .await
            .unwrap();
        assert_eq!((choice.fetch.len(), choice.picks.len()), (2, 2));

        let books = manifest(true, &[("Pack/a.epub", 5)]);
        let refused = choose(&books, &policy(Service::RealDebrid, &[])).await;
        assert!(
            refused
                .unwrap_err()
                .contains("only deliver video and audio")
        );
        assert!(choose(&books, &policy(Service::TorBox, &[])).await.is_ok());
    }

    #[tokio::test]
    async fn refuses_what_cannot_be_streamed_or_imported() {
        let volumes = manifest(
            true,
            &[
                ("Pack/a.rar", 9),
                ("Pack/a.r00", 9),
                ("Pack/a.nfo", 1),
                ("Pack/a.txt", 1),
            ],
        );
        for (files, kinds, reason) in [
            (&volumes, VIDEO, "in archives"),
            (&volumes, &[][..], "in archives"),
            (&manifest(true, &[("Pack/a.zip", 9)]), &[], "in archives"),
            (
                &manifest(true, &[("Pack/a.mkv.001", 9)]),
                &[],
                "in archives",
            ),
            (
                &manifest(true, &[("a.nfo", 9)]),
                &[],
                "No importable files found.",
            ),
            (
                &manifest(true, &[("a.mp3", 9)]),
                VIDEO,
                "No video files found.",
            ),
            (
                &manifest(true, &[("Pack/BDMV/STREAM/1.m2ts", 9)]),
                VIDEO,
                "Full disc releases are not supported.",
            ),
        ] {
            let refused = choose(files, &policy(Service::TorBox, kinds)).await;
            let text = refused.unwrap_err();
            assert!(text.contains(reason), "{text}");
        }
    }

    #[tokio::test]
    async fn a_persons_choice_replaces_the_rules() {
        let pack = manifest(
            true,
            &[
                ("Pack/Part One.mkv", 900),
                ("Pack/Part One.nfo", 1),
                ("Pack/Part Two.mkv", 900),
            ],
        );
        let choice = |selection| Policy {
            selection: Some(selection),
            ..policy(Service::TorBox, VIDEO)
        };
        assert_eq!(
            paths(&pack, &choice(&[0, 1])).await.unwrap(),
            ["Part One.mkv", "Part One.nfo"]
        );
        for bad in [&[][..], &[7], &[0, 7]] {
            let refused = paths(&pack, &choice(bad)).await.unwrap_err();
            assert!(refused.contains("not in this torrent"), "{refused}");
        }
        let listed = Manifest {
            indexed: false,
            ..pack
        };
        assert!(
            paths(&listed, &choice(&[0])).await.is_err(),
            "its order is the service's"
        );
    }

    #[tokio::test]
    async fn only_the_torrents_own_folder_goes() {
        let one = manifest(true, &[("Part One.mkv", 9)]);
        let torbox = policy(Service::TorBox, &[]);
        assert_eq!(paths(&one, &torbox).await.unwrap(), ["Part One.mkv"]);
        // Real-Debrid lists the files below that folder, so this one belongs to the layout.
        let listed = manifest(
            false,
            &[("Season 1/Part One.mkv", 9), ("Season 1/Part Two.mkv", 9)],
        );
        let debrid = policy(Service::RealDebrid, &[]);
        assert_eq!(
            paths(&listed, &debrid).await.unwrap(),
            ["Season 1/Part One.mkv", "Season 1/Part Two.mkv"]
        );
        assert_eq!(
            paths(&listed, &torbox).await.unwrap(),
            ["Part One.mkv", "Part Two.mkv"]
        );
    }

    #[tokio::test]
    async fn a_file_never_takes_the_place_of_a_folder() {
        let pack = manifest(
            true,
            &[
                ("Pack/a:b", 9),
                ("Pack/a?b/Part One.mkv", 9),
                ("Pack/a_b (2)", 9),
            ],
        );
        let named = paths(&pack, &policy(Service::TorBox, &[])).await.unwrap();
        assert_eq!(named, ["a_b (3)", "a_b/Part One.mkv", "a_b (2)"]);
    }

    #[test]
    fn a_job_folder_is_called_like_the_release() {
        assert_eq!(folder("Clip.One.mkv"), "Clip.One");
        assert_eq!(folder("Pack.2024.x265"), "Pack.2024.x265");
        assert_eq!(folder("..."), "job");
    }
}
