//! Which files of a torrent a job publishes, and under which names: what an import of the
//! same category would publish from an NZB.

use std::collections::HashSet;

use infinidysk_core::torrent::{Manifest, ManifestFile};
use infinidysk_core::{media, name::fold};
use infinidysk_debrid::Service;

use crate::handoff::is_subtitle;
use crate::import::{
    Candidate, filter, in_sample_folder, is_named_sample, numbered, require, unique,
};
use crate::names::{self, Kind};

/// Why a choice of files is refused while only a service could list them.
pub(super) const NEEDS_FILE: &str = "The chosen files can only be found with the torrent file. \
     Add it instead of a magnet link.";

/// What decides about the files of one job.
pub(super) struct Policy<'a> {
    pub(super) service: Service,
    /// The person's own choice of torrent indexes, instead of the rules.
    pub(super) selection: Option<&'a [u32]>,
    /// Media kinds the Arrs owning the category import.
    pub(super) kinds: &'a [media::Kind],
    /// Extra filename globs to drop.
    pub(super) blocklist: &'a [String],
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
    /// Wanted subtitles, and other wanted media, of a kind the service cannot deliver.
    pub(super) lost_subtitles: usize,
    pub(super) lost_media: usize,
}

/// Chooses the files of a torrent. The error is the reason to refuse it, for a person.
pub(super) async fn choose(manifest: &Manifest, policy: &Policy<'_>) -> Result<Choice, String> {
    let files = &manifest.files;
    let wanted = |f: &ManifestFile| policy.selection.is_none_or(|s| s.contains(&f.index));
    if let Some(selection) = policy.selection {
        if !manifest.indexed {
            return Err(NEEDS_FILE.to_owned());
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
        // Without a name of its own it cannot be published. It must not get its folder's.
        let Some(name) = names::sanitize(leaf) else {
            continue;
        };
        let dirs = &file.path[usize::from(top)..file.path.len() - 1];
        let mut path: Vec<String> = dirs.iter().filter_map(|p| names::sanitize(p)).collect();
        path.push(name);
        let size = file.size;
        picks.push(Pick { at, path, size });
    }
    // Files a person chose are wanted, whatever their names say.
    if policy.selection.is_none() {
        picks = filter(picks, policy.blocklist);
    }
    // Beside archives, a sample is all that could be played, and its size shows nothing.
    let is_release = |p: &Pick| {
        p.path.split_last().is_some_and(|(name, dirs)| {
            media::kind(name).is_some() && !in_sample_folder(dirs) && !is_named_sample(name)
        })
    };
    if archives && !picks.iter().any(is_release) {
        return Err(
            "This torrent holds its files in archives, which cannot be streamed.".to_owned(),
        );
    }

    // Before a service leaves files out, so the reason is about the torrent. What a person
    // chose is wanted, whatever the Arrs of the category import.
    let kinds = if policy.selection.is_none() {
        policy.kinds
    } else {
        &[]
    };
    require(&picks, kinds, None).map_err(|e| e.to_string())?;

    let (fetch, wanted) = match policy.service {
        Service::TorBox => ((0..files.len()).collect(), Vec::new()),
        Service::RealDebrid => streamable(files, &picks, policy),
    };
    let served: HashSet<usize> = fetch.iter().copied().collect();
    let (mut lost_subtitles, mut lost_media, mut lost_audio) = (0, 0, false);
    picks.retain(|p| {
        let kept = served.contains(&p.at);
        if !kept {
            let name = p.path.last().map_or("", String::as_str);
            lost_subtitles += usize::from(is_subtitle(name));
            lost_media += usize::from(wanted.iter().any(|&kind| media::fits(name, kind)));
            lost_audio |= media::fits(name, media::Kind::Audio);
        }
        kept
    });
    // An Arr cannot import a part of an album, and the next release may be complete.
    let album = wants_no_video(policy.kinds) && policy.selection.is_none();
    if (album && lost_audio) || require(&picks, kinds, None).is_err() {
        return Err(
            "Real-Debrid delivers common video files and MP3, FLAC and M4A audio, and wanted \
             files of this torrent are of other kinds."
                .to_owned(),
        );
    }
    let mut picks = unique(picks, usize::MAX).await;
    leave_folders(&mut picks);
    Ok(Choice {
        picks,
        fetch,
        lost_subtitles,
        lost_media,
    })
}

/// Whether the Arrs import audio, and no video.
fn wants_no_video(kinds: &[media::Kind]) -> bool {
    kinds.contains(&media::Kind::Audio) && !kinds.contains(&media::Kind::Video)
}

/// What to ask Real-Debrid for, and which kinds of media that is meant to hold.
///
/// A person gets exactly what they chose. Otherwise it is every video or every audio file of
/// the torrent, because its cache depends on the exact selection.
fn streamable(
    files: &[ManifestFile],
    picks: &[Pick],
    policy: &Policy<'_>,
) -> (Vec<usize>, Vec<media::Kind>) {
    use media::Kind::{Audio, Book, Video};
    let name = |at: usize| files[at].path.last().map_or("", String::as_str);
    let served = |at: &usize| Service::RealDebrid.streams(name(*at));
    if policy.selection.is_some() {
        let chosen = picks.iter().map(|p| p.at).filter(served).collect();
        return (chosen, vec![Video, Audio, Book]);
    }
    let of_kind = |kind| -> Vec<usize> {
        let all = (0..files.len()).filter(|&at| media::fits(name(at), kind));
        all.filter(served).collect()
    };
    let picked = |is: fn(&str) -> bool| picks.iter().filter(|p| is(name(p.at))).count();
    let audio = if wants_no_video(policy.kinds) {
        picked(|name| media::fits(name, Audio)) > 0
    } else {
        // Without an Arr to say otherwise, an `.mp4` is a video.
        let songs = picked(|name| media::kind(name) == Some(Audio));
        let videos = picked(names::is_video);
        songs > 0 && (videos == 0 || (policy.kinds.is_empty() && songs > videos))
    };
    let fetch = of_kind(if audio { Audio } else { Video });
    let kinds = if policy.kinds.is_empty() {
        vec![if audio { Audio } else { Video }]
    } else {
        policy.kinds.to_vec()
    };
    (fetch, kinds)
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
                *name = numbered(&base, n);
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
                ("Pack/Season 2/01.mkv", 900),
                ("Pack/Season 2/02.mkv", 900),
                ("Pack/Season 2/...", 900),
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
            "Season 2/01.mkv",
            "Season 2/02.mkv",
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
        let film = manifest(true, &[("Pack/One.mkv", 900), ("Pack/Booklet.pdf", 5)]);
        let choice = choose(&film, &policy(Service::RealDebrid, VIDEO))
            .await
            .unwrap();
        assert_eq!(
            (choice.picks.len(), choice.lost_media),
            (1, 0),
            "nobody wants it"
        );
        let disc = manifest(true, &[("Pack/VIDEO_TS/VTS_01_1.VOB", 900)]);
        let refused = choose(&disc, &policy(Service::RealDebrid, VIDEO))
            .await
            .unwrap_err();
        assert_eq!(refused, "Full disc releases are not supported.");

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
        assert!(refused.unwrap_err().contains("are of other kinds"));
        assert!(choose(&books, &policy(Service::TorBox, &[])).await.is_ok());
    }

    #[tokio::test]
    async fn real_debrid_fetches_the_audio_when_that_is_wanted() {
        const AUDIO: &[media::Kind] = &[media::Kind::Audio];
        let album = |ext: &str| {
            let (one, two) = (format!("Pack/One.{ext}"), format!("Pack/Two.{ext}"));
            manifest(true, &[(&one, 9), ("Pack/Bonus.mkv", 900), (&two, 9)])
        };
        let flac = album("flac");
        let arr = policy(Service::RealDebrid, AUDIO);
        // Without an Arr, what there is more of.
        let nobody = policy(Service::RealDebrid, &[]);
        for policy in [&arr, &nobody] {
            let choice = choose(&flac, policy).await.unwrap();
            assert_eq!((choice.fetch, choice.picks.len()), (vec![0, 2], 2));
        }
        // A person gets exactly what they chose.
        let person = Policy {
            selection: Some(&[1, 2]),
            ..nobody
        };
        let choice = choose(&flac, &person).await.unwrap();
        assert_eq!((choice.fetch, choice.picks.len()), (vec![1, 2], 2));
        // An audiobook can come as `.mp4`.
        let book = manifest(true, &[("Pack/One.mp4", 9), ("Pack/Two.mp3", 9)]);
        let choice = choose(&book, &arr).await.unwrap();
        assert_eq!((choice.fetch, choice.picks.len()), (vec![0, 1], 2));
        let refused = choose(&album("ogg"), &arr).await.unwrap_err();
        assert!(refused.contains("MP3, FLAC and M4A audio"), "{refused}");
        assert!(
            choose(&album("ogg"), &policy(Service::TorBox, AUDIO))
                .await
                .is_ok()
        );
        let mixed = manifest(true, &[("Pack/One.flac", 9), ("Pack/Two.ogg", 9)]);
        let refused = choose(&mixed, &arr).await.unwrap_err();
        assert!(
            refused.contains("of other kinds"),
            "a part of an album: {refused}"
        );
        let nobody = policy(Service::RealDebrid, &[]);
        let choice = choose(&mixed, &nobody).await.unwrap();
        assert_eq!((choice.picks.len(), choice.lost_media), (1, 1));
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
                &manifest(true, &[("Pack/a.rar", 9), ("Pack/Release sample.mkv", 5)]),
                VIDEO,
                "in archives",
            ),
            (
                &manifest(true, &[("Pack/a.rar", 9), ("Pack/Sample/Release.mkv", 5)]),
                &[],
                "in archives",
            ),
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
        // Also what the Arrs of the category would not import.
        let disc = manifest(true, &[("Pack/BDMV/1.m2ts", 9), ("Pack/One.txt", 9)]);
        for chosen in [&[0][..], &[1]] {
            assert!(choose(&disc, &choice(chosen)).await.is_ok());
        }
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
