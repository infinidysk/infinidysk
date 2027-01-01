//! Independent stored archives, with no PAR2 sizes to supply a missing boundary.
use std::io::SeekFrom;

use infinidysk_vfs::Vfs;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::{
    Chunk, FileMeta, ItemId, JobStatus, Rar4Chunk, Submission, crc32, downloads::Budget, fixture,
    import_posted, meta, noisy_mkv, open, post_files, published, rar4_set, rar4_set_named,
    rar4_volume, rar5_set, rar5_volume, run, run_as, setup, vfs_on,
};

/// Two sets hold a member with this path. The second one is published as `RENAMED`.
const SHARED: &str = "Shared.Data.mkv";
const RENAMED: &str = "Shared.Data (2).mkv";

#[tokio::test]
async fn names_member_paths_and_sizes_each_keep_two_sets_apart() {
    let named = ["left", "right"].map(|set| [2, 1].map(|n| format!("{set}.part{n}.rar")));
    let [[a2, a1], [b2, b1]] = &named;
    let unnamed = ["x0", "x1", "x2", "x3"];
    let other = "Other.Data.mkv";
    check_sets([a2, b2, a1, b1], SHARED, RENAMED, 112_025).await;
    check_sets(unnamed, other, other, 112_025).await;
    check_sets(unnamed, SHARED, RENAMED, 108_025).await;
}

// Both sets start at volume 1. Put their final volumes first in the listing.
async fn check_sets(names: [&str; 4], other_name: &str, other_path: &str, other_len: usize) {
    let a = noisy_mkv(1025, 112_025);
    let b = noisy_mkv(1026, other_len);
    let later = noisy_mkv(1027, 1031);
    let split = a.len().div_ceil(2);
    let [head, _]: [_; 2] = rar5_set(SHARED, &a, 2).try_into().unwrap();
    let [first, last]: [_; 2] = rar5_set(other_name, &b, 2).try_into().unwrap();
    let tail = rar5_volume(
        1,
        true,
        &[
            Chunk {
                name: SHARED,
                total: a.len() as u64,
                data: &a[split..],
                split_before: true,
                split_after: false,
                service: 0,
            },
            Chunk {
                name: "Later.Data.mkv",
                total: later.len() as u64,
                data: &later,
                split_before: false,
                split_after: false,
                service: 0,
            },
        ],
    );
    let files = [
        (names[0], tail),
        (names[1], last),
        (names[2], head),
        (names[3], first),
    ];
    let (xml, articles) = post_files(&files, 16_384);
    let mut budget = Budget::default();
    assert_eq!(articles.len(), 16);
    for volume in articles.as_chunks::<4>().0 {
        budget.allow(&volume[0]);
        budget.allow(&volume[3]);
    }
    let bytes = articles.iter().map(|a| a.wire.len()).sum();
    let (server, queue) = setup(articles).await;
    let db = queue.db();
    let history = run(&queue, db, &xml).await;
    budget.check(&format!("{names:?}, {other_len} bytes"), &server, bytes, 5);
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let expected = [("Later.Data.mkv", &later), (other_path, &b), (SHARED, &a)];
    assert_eq!(
        published(db).await,
        expected.map(|(path, data)| (path.to_owned(), data.len() as u64))
    );
    let vfs = vfs_on(&server, db);
    for (path, data) in expected {
        check_reads(&vfs, path, data, data.len().div_ceil(2)).await;
    }
}

/// Reads across `split`, then the end, then everything from the start.
async fn check_reads(vfs: &Vfs, path: &str, data: &[u8], split: usize) {
    let full = format!("/content/tv/job/{path}");
    let (size, mut reader) = open(vfs, &full).await;
    assert_eq!(size, data.len() as u64);
    let mut across = [0; 34];
    reader
        .seek(SeekFrom::Start((split - 17) as u64))
        .await
        .unwrap();
    reader.read_exact(&mut across).await.unwrap();
    assert_eq!(across, data[split - 17..split + 17], "{path}");
    reader.seek(SeekFrom::End(-19)).await.unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, &data[data.len() - 19..], "{path}");
    reader.rewind().await.unwrap();
    bytes.clear();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes == data, "wrong full read for {path}");
}

#[tokio::test]
async fn volume_numbers_or_part_lengths_keep_unidentified_sets_with_one_path_apart() {
    const SPLIT: usize = 20_000;
    let [a, b] = [1025, 1026].map(|seed| noisy_mkv(seed, 2 * SPLIT));
    let volume = |number, data: &[u8], split, last| {
        rar5_volume(
            number,
            last,
            &[Chunk {
                name: SHARED,
                total: data.len() as u64,
                data: if last { &data[split..] } else { &data[..split] },
                split_before: last,
                split_after: !last,
                service: 0,
            }],
        )
    };
    // The members have one size. The second either starts a volume later, listed before
    // the first one's tail, or is split elsewhere, so only its own tail completes it.
    for (start, split, a_path, b_path) in
        [(1, SPLIT, SHARED, RENAMED), (0, 24_000, RENAMED, SHARED)]
    {
        let files = [
            ("x0", volume(start, &b, split, false)),
            ("x1", volume(1, &a, SPLIT, true)),
            ("x2", volume(0, &a, SPLIT, false)),
            ("x3", volume(start + 1, &b, split, true)),
        ];
        let (xml, articles) = post_files(&files, 16_384);
        let (server, queue) = setup(articles).await;
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "second set starts at {start}, split at {split}: {:?}",
            history.fail_message
        );
        let vfs = vfs_on(&server, queue.db());
        check_reads(&vfs, a_path, &a, SPLIT).await;
        check_reads(&vfs, b_path, &b, split).await;
    }
}

// Paths, volume numbers and sizes all agree, so a guess could exchange the tails.
#[tokio::test]
async fn unidentified_sets_must_not_splice_a_different_members_tail() {
    let [a, b] = [1025, 1026].map(|seed| rar5_set("Shared.Data.mkv", &noisy_mkv(seed, 112_025), 2));
    // An unrelated standalone archive: clear the main header's multi-volume flag, so it
    // has no volume number, and fix the header's checksum.
    let mut alone = rar5_set("Alone.Data.mkv", &noisy_mkv(1027, 56_000), 1).remove(0);
    alone[15] = 0;
    let crc = crc32(0, &alone[12..16]);
    alone[8..12].copy_from_slice(&crc.to_le_bytes());
    let four = [&a[1], &b[1], &a[0], &b[0]];
    // In this order, volumes left unsorted would exchange the tails without a trace.
    let five = [&a[0], &b[1], &b[0], &a[1], &alone];
    // PAR2 on shows that the failure does not wait for a repair.
    for (volumes, par2) in [
        (&four[..], false),
        (&four[..], true),
        (&five[..], false),
        (&five[..], true),
    ] {
        let (xml, articles) = post_files(&listed(volumes), 16_384);
        assert_eq!(articles.len(), 4 * volumes.len());
        let bytes = articles.iter().map(|a| a.wire.len()).sum();
        let mut budget = Budget::default();
        for volume in articles.as_chunks::<4>().0 {
            budget.allow(&volume[0]);
            budget.allow(&volume[3]);
        }
        let (server, queue) = setup(articles).await;
        if par2 {
            queue.enable_par2();
        }
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        budget.check("ambiguous sets", &server, bytes, 0);
        assert_eq!(history.status, JobStatus::Failed);
        assert_eq!(
            history.fail_message.as_deref(),
            Some("Shared.Data.mkv: RAR continuation is ambiguous across volumes")
        );
        assert_eq!(history.download_dir, None);
        assert_eq!(db.children(ItemId::CONTENT).await.unwrap().len(), 0);
        assert_eq!(db.par2_pending().await.unwrap(), 0);
    }
}

/// A healthy video, then two sets that hold different sidecars with one path.
fn sidecar_sets() -> [Vec<Vec<u8>>; 3] {
    let [a, b] = [7, 8].map(|fill| rar5_set("sub/notes.bin", &vec![fill; 30_000], 3));
    [rar5_set("Clip.Data.mkv", &noisy_mkv(1025, 40_000), 2), a, b]
}

#[tokio::test]
async fn an_ambiguous_sidecar_is_left_out_unless_it_could_be_complete() {
    let [clip, a, b] = sidecar_sets();
    let volumes = [&clip[0], &clip[1], &a[0], &b[0], &b[1], &b[2]];
    // Two heads without the last volume, then a last volume without any head.
    let no_heads = [&clip[0], &clip[1], &a[1], &b[1], &b[2]];
    for incomplete in [&volumes[..5], &no_heads] {
        let (_server, db, history) = import_posted(&listed(incomplete), 16_384).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        assert_eq!(published(&db).await, [("Clip.Data.mkv".to_owned(), 40_000)]);
    }

    // The last volume completes one of two heads, or two last volumes complete one head,
    // but not which. File names that repeat a part of one set do not tell either.
    let tails = [&clip[0], &clip[1], &a[0], &a[1], &b[2], &a[2]];
    let swapped = [&clip[0], &clip[1], &a[0], &a[1], &a[2], &b[2]];
    for (volumes, named) in [
        (volumes, false),
        (tails, false),
        (swapped, false),
        (tails, true),
    ] {
        let mut files = listed(&volumes);
        if named {
            for ((name, _), part) in files[2..].iter_mut().zip([1, 2, 3, 3]) {
                *name = format!("s.part{part}.rar");
            }
        }
        let (xml, articles) = post_files(&files, 16_384);
        let (server, queue) = setup(articles).await;
        queue.enable_par2();
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        assert_eq!(history.status, JobStatus::Failed, "named: {named}");
        assert_eq!(
            history.fail_message.as_deref(),
            Some("sub/notes.bin: RAR continuation is ambiguous across volumes")
        );
        assert_eq!(db.children(ItemId::CONTENT).await.unwrap().len(), 0);
        assert_eq!(db.par2_pending().await.unwrap(), 0);
        // One read of each posted article at most.
        assert!(server.body_commands() <= 8);
        assert_eq!(server.duplicate_wire_bytes(), 0);
        assert_eq!(server.stat_commands(), 0);
    }
}

#[tokio::test]
async fn an_ambiguous_sidecar_that_the_blocklist_drops_does_not_fail_the_video() {
    let [clip, a, b] = sidecar_sets();
    let volumes = [&clip[0], &clip[1], &a[0], &a[1], &b[2], &a[2]];
    let (xml, articles) = post_files(&listed(&volumes), 16_384);
    let (_server, queue) = setup(articles).await;
    // Patterns match the file name, not the folder in front of it.
    queue.update_rules(|r| r.blocklist = vec!["NOTES*".to_owned()]);
    let db = queue.db();
    let history = run(&queue, db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(published(db).await, [("Clip.Data.mkv".to_owned(), 40_000)]);
}

#[tokio::test]
async fn a_named_unnumbered_rar4_set_imports_or_waits_for_par2() {
    const VOLUMES: usize = 14;
    const CHUNK: usize = 4_000;
    let data = noisy_mkv(1030, VOLUMES * CHUNK);
    let mut files: Vec<(String, Vec<u8>)> = (0..VOLUMES)
        .map(|i| {
            let name = if i == 0 {
                "set.rar".to_owned()
            } else {
                format!("set.r{:02}", i - 1)
            };
            let mut vol = rar4_volume(
                u16::try_from(i).unwrap(),
                i + 1 == VOLUMES,
                &[Rar4Chunk {
                    name: SHARED,
                    total: data.len(),
                    data: &data[i * CHUNK..(i + 1) * CHUNK],
                    split_before: i > 0,
                    split_after: i + 1 < VOLUMES,
                    method: 0x30,
                    encrypted: false,
                }],
            );
            // Strip the 9-byte end-of-archive header so volume numbers come from file names only.
            vol.truncate(vol.len() - 9);
            (name, vol)
        })
        .collect();
    files.reverse();
    let (server, db, history) = import_posted(&files, 16_384).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(
        published(&db).await,
        [(SHARED.to_owned(), data.len() as u64)]
    );
    let vfs = vfs_on(&server, &db);
    check_reads(&vfs, SHARED, &data, (VOLUMES / 2) * CHUNK).await;

    // Drop the last volume (`set.r12`, now at index 0 after reverse): must wait for PAR2 repair.
    let (xml, articles) = post_files(&files[1..], 16_384);
    let (_server, queue) = setup(articles).await;
    queue.enable_par2();
    let db = queue.db();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "job.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &xml,
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert!(db.history_entry(id).await.unwrap().is_none());
    assert_eq!(db.par2_pending().await.unwrap(), 1);
}

// Only one place is free for the volume without a number, however long the set is.
#[tokio::test]
async fn one_unnumbered_volume_does_not_make_a_long_unnamed_set_ambiguous() {
    let data = noisy_mkv(1031, 120_000);
    for unnumbered in [0, 100] {
        let mut volumes = rar4_set(SHARED, &data, 1_000, 0x30, false);
        // The end-of-archive header holds the volume number.
        let end = volumes[unnumbered].len() - 9;
        volumes[unnumbered].truncate(end);
        let files = listed(&volumes.iter().rev().collect::<Vec<_>>());
        let (server, db, history) = import_posted(&files, 16_384).await;
        assert_eq!(history.fail_message, None, "volume {unnumbered}");
        check_reads(&vfs_on(&server, &db), SHARED, &data, 100_000).await;
    }
}

#[tokio::test]
async fn a_plain_rar_continuation_does_not_join_an_encrypted_member() {
    // The encrypted first two volumes, then a plain stored last volume with the name,
    // size and packed length of the real encrypted one.
    let mut files: Vec<(String, Vec<u8>)> = (1..=2)
        .map(|i| {
            let bytes = fixture(&format!("archive/tests/fixtures/aes-4v.part{i}.rar"));
            (format!("p.part{i}.rar"), bytes)
        })
        .collect();
    let plain = Rar4Chunk {
        name: "data.bin",
        total: 9001,
        data: &[0; 1002],
        split_before: true,
        split_after: false,
        method: 0x30,
        encrypted: false,
    };
    files.push(("p.part3.rar".to_owned(), rar4_volume(2, true, &[plain])));
    let (xml, articles) = post_files(&files, 1024);
    let (_server, queue) = setup(articles).await;
    let db = queue.db();
    let history = run_as(&queue, db, "job{{test}}.nzb", &xml).await;
    assert_ne!(history.status, JobStatus::Completed);
    assert!(meta(db, "/content/tv/job/data.bin").await.is_none());
}

/// A stored RAR4 part of `name`, `total` bytes in all.
fn rar4_part<'a>(
    name: &'a str,
    total: usize,
    data: &'a [u8],
    split_before: bool,
    split_after: bool,
) -> Rar4Chunk<'a> {
    Rar4Chunk {
        name,
        total,
        data,
        split_before,
        split_after,
        method: 0x30,
        encrypted: false,
    }
}

// Volume 2 comes twice. One copy closes the video and opens a sidecar; the other holds
// a closing part with the sidecar's name and the video's size, so it could be either.
#[tokio::test]
async fn a_renamed_closer_in_a_repeated_named_volume_fails_without_repair() {
    let [video, other] = [61, 62].map(|seed| noisy_mkv(seed, 40_000));
    let opener = rar4_set("clip.mkv", &video, 20_000, 0x30, false).remove(0);
    let closes = rar4_volume(
        1,
        false,
        &[
            rar4_part("clip.mkv", 40_000, &video[20_000..], true, false),
            rar4_part("notes.txt", 400, &[b'n'; 200], false, true),
        ],
    );
    let renamed = rar4_volume(
        1,
        true,
        &[rar4_part(
            "notes.txt",
            40_000,
            &other[20_000..],
            true,
            false,
        )],
    );
    let sidecar = rar4_volume(
        2,
        true,
        &[rar4_part("notes.txt", 400, &[b'n'; 200], true, false)],
    );
    for copies in [[&closes, &renamed], [&renamed, &closes]] {
        let files = [
            ("set.part01.rar", &opener),
            ("set.part02.rar", copies[0]),
            ("set.part02.rar", copies[1]),
            ("set.part03.rar", &sidecar),
        ]
        .map(|(name, volume)| (name, volume.clone()));
        let (xml, articles) = post_files(&files, 16_384);
        let (_server, queue) = setup(articles).await;
        queue.enable_par2();
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        assert_eq!(history.status, JobStatus::Failed);
        assert_eq!(
            history.fail_message.as_deref(),
            Some("clip.mkv: RAR continuation is ambiguous across volumes")
        );
        assert_eq!(db.children(ItemId::CONTENT).await.unwrap().len(), 0);
        assert_eq!(db.par2_pending().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn a_renamed_video_closer_imports_beside_a_sidecar_that_is_left_out() {
    let video = noisy_mkv(83, 40_000);
    // A sidecar whose headers disagree on its size, before a video renamed in its last
    // volume.
    let retired: Vec<_> = [
        rar4_volume(
            0,
            false,
            &[rar4_part("notes.txt", 999, &[b'n'; 200], false, true)],
        ),
        rar4_volume(
            1,
            false,
            &[
                rar4_part("notes.txt", 400, &[b'n'; 200], true, false),
                rar4_part("clip.mkv", 40_000, &video[..20_000], false, true),
            ],
        ),
        rar4_volume(
            2,
            true,
            &[rar4_part(
                "renamed.mkv",
                40_000,
                &video[20_000..],
                true,
                false,
            )],
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, volume)| (format!("ret.part{:02}.rar", i + 1), volume))
    .collect();
    // A blocked sidecar continued by one copy of volume 2. The other copy is a closer
    // under the video's name that only the sidecar's size fits; the video starts later.
    let blocked: Vec<_> = [
        (1, rar4_part("notes.nfo", 30, &[b'n'; 10], false, true)),
        (2, rar4_part("notes.nfo", 30, &[b'n'; 10], true, true)),
        (2, rar4_part("clip.mkv", 30, &[b'c'; 20], true, false)),
        (
            4,
            rar4_part("clip.mkv", 40_000, &video[..20_000], false, true),
        ),
        (
            5,
            rar4_part("clip.mkv", 40_000, &video[20_000..], true, false),
        ),
    ]
    .into_iter()
    .map(|(n, chunk)| {
        let volume = rar4_volume(u16::try_from(n - 1).unwrap(), n == 5, &[chunk]);
        (format!("set.part{n:02}.rar"), volume)
    })
    .collect();
    for files in [retired, blocked] {
        let (server, db, history) = import_posted(&files, 16_384).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        assert_eq!(published(&db).await, [("job.mkv".to_owned(), 40_000)]);
        check_reads(&vfs_on(&server, &db), "job.mkv", &video, 20_000).await;
    }
}

// File names alone must not choose between two members a renamed part completes, or
// between two parts that fill one gap. Each volume is `(number, name, total, bytes, split
// before, split after)`; without a number, only its file name places it.
#[tokio::test]
async fn file_names_alone_do_not_settle_a_renamed_part() {
    type Volume<'a> = (Option<u16>, &'a str, usize, &'a [u8], bool, bool);
    let video = noisy_mkv(85, 40_000);
    let (head, tail) = video.split_at(20_000);
    let (first, second) = head.split_at(10_000);
    let side = noisy_mkv(86, 20_000);
    let start = |name, total| (None, name, total, &side[..], false, true);
    let clip = (None, "clip.mkv", 40_000, head, false, true);
    let end = |name| (None, name, 40_000, tail, true, false);
    let healthy = [
        (Some(7), "whole.mkv", 40_000, head, false, true),
        (Some(8), "whole.mkv", 40_000, tail, true, false),
    ];
    let middle = |data| (None, "new.bin", 40_000, data, true, true);
    let gap = |spare| {
        vec![
            (Some(0), "clip.mkv", 40_000, first, false, true),
            middle(second),
            (Some(2), "new.bin", 40_000, tail, true, false),
            middle(spare),
        ]
    };
    let cases: [(Vec<Volume<'_>>, Option<&str>); 9] = [
        // A blocked or a required start before the video fits the renamed end too.
        (
            vec![start("a.nfo", 40_000), clip, end("new.mkv")],
            Some("clip.mkv"),
        ),
        (
            vec![start("a.mkv", 40_000), clip, end("new.mkv")],
            Some("a.mkv"),
        ),
        // Two blocked starts must not hide a video's end.
        (
            [
                &[
                    start("a.nfo", 40_000),
                    start("b.nfo", 40_000),
                    end("clip.mkv"),
                ],
                &healthy[..],
            ]
            .concat(),
            Some("clip.mkv"),
        ),
        (gap(&side[..10_000]), Some("clip.mkv")),
        // Nothing comes before the first volume, so the names are wrong about its part.
        (
            vec![
                middle(&side[..10_000]),
                (Some(0), "clip.mkv", 40_000, first, false, true),
                middle(second),
                (Some(2), "new.bin", 40_000, tail, true, false),
            ],
            Some("clip.mkv"),
        ),
        // Another size, length or number rules the other start or part out, and a doubt
        // between blocked members only does not concern the video.
        (vec![start("a.nfo", 40_001), clip, end("new.mkv")], None),
        (gap(&side[..9_000]), None),
        (
            vec![
                (None, "clip.mkv", 40_000, first, false, true),
                (Some(1), "clip.mkv", 40_000, second, true, true),
                (Some(2), "clip.mkv", 40_000, tail, true, false),
                (Some(4), "new.bin", 40_000, &side[..10_000], true, true),
            ],
            None,
        ),
        (
            [
                &[start("a.nfo", 40_000), start("b.nfo", 40_000), end("c.nfo")],
                &healthy[..],
            ]
            .concat(),
            None,
        ),
    ];
    for (case, (volumes, doubtful)) in cases.into_iter().enumerate() {
        let files: Vec<_> = volumes
            .iter()
            .enumerate()
            .map(|(i, &(number, name, total, data, before, after))| {
                let part = rar4_part(name, total, data, before, after);
                let mut volume = rar4_volume(number.unwrap_or(0), !after, &[part]);
                if number.is_none() {
                    // The end-of-archive header holds the volume number.
                    volume.truncate(volume.len() - 9);
                }
                (format!("s.part{:02}.rar", i + 1), volume)
            })
            .collect();
        let (xml, articles) = post_files(&files, 16_384);
        let (server, queue) = setup(articles).await;
        queue.enable_par2();
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        assert_eq!(db.par2_pending().await.unwrap(), 0, "case {case}");
        let message =
            doubtful.map(|name| format!("{name}: RAR continuation is ambiguous across volumes"));
        assert_eq!(history.fail_message, message, "case {case}");
        if message.is_some() {
            assert_eq!(db.children(ItemId::CONTENT).await.unwrap().len(), 0);
        } else {
            assert_eq!(published(db).await, [("job.mkv".to_owned(), 40_000)]);
            check_reads(&vfs_on(&server, db), "job.mkv", &video, 20_000).await;
        }
    }
}

// The file names contradict the header numbers, so only the headers can tell which member
// a renamed part continues. Each volume is `(file number, header number, name, total, bytes,
// split before, split after)`.
#[tokio::test]
async fn headers_alone_join_a_renamed_part_only_to_its_one_possible_owner() {
    type Volume<'a> = (u8, Option<u16>, &'a str, usize, &'a [u8], bool, bool);
    const MISSING: Option<&str> = Some("clip.mkv: RAR volumes are missing");
    let video = noisy_mkv(87, 40_000);
    let other = noisy_mkv(88, 40_000);
    let (first, rest) = video.split_at(10_000);
    let (second, tail) = rest.split_at(10_000);
    let clip = (3, Some(0), "clip.mkv", 40_000, first, false, true);
    let middle = (1, Some(1), "new.mkv", 40_000, second, true, true);
    let end = |number, name| (2, number, name, 40_000, tail, true, false);
    let last = end(Some(2), "new.mkv");
    let cases: [(Vec<Volume<'_>>, Option<&str>); 6] = [
        (vec![clip, middle, last], None),
        // The rest of a sidecar's name does not make the video incomplete.
        (vec![clip, middle, end(Some(2), "new.bin")], None),
        // Without its number, the last part could come from anywhere.
        (vec![clip, middle, end(None, "new.mkv")], MISSING),
        // Another start of that size may have lost the volume before the last part.
        (
            vec![
                clip,
                middle,
                last,
                (4, Some(0), "a.nfo", 40_000, &other[..5_000], false, true),
            ],
            MISSING,
        ),
        // The last part has the name of another member's start.
        (
            vec![
                clip,
                middle,
                last,
                (4, Some(3), "new.mkv", 9_000, &other[..5_000], false, true),
            ],
            MISSING,
        ),
        // Two last parts fit.
        (
            vec![
                clip,
                middle,
                last,
                (4, Some(2), "new.mkv", 40_000, &other[20_000..], true, false),
            ],
            Some("clip.mkv: RAR continuation is ambiguous across volumes"),
        ),
    ];
    for (case, (volumes, failure)) in cases.into_iter().enumerate() {
        let files: Vec<_> = volumes
            .iter()
            .map(|&(file, number, name, total, data, before, after)| {
                let part = rar4_part(name, total, data, before, after);
                let mut volume = rar4_volume(number.unwrap_or(0), !after, &[part]);
                if number.is_none() {
                    // The end-of-archive header holds the volume number.
                    volume.truncate(volume.len() - 9);
                }
                (format!("s.part{file:02}.rar"), volume)
            })
            .collect();
        let (server, db, history) = import_posted(&files, 16_384).await;
        assert_eq!(history.fail_message.as_deref(), failure, "case {case}");
        if failure.is_some() {
            assert_eq!(db.children(ItemId::CONTENT).await.unwrap().len(), 0);
        } else {
            assert_eq!(published(&db).await, [("job.mkv".to_owned(), 40_000)]);
            check_reads(&vfs_on(&server, &db), "job.mkv", &video, 20_000).await;
        }
    }
}

// The sidecar after the video misses a middle volume, or every volume after its first.
#[tokio::test]
async fn a_sidecar_with_a_gap_or_no_closer_leaves_the_video_to_import() {
    let video = noisy_mkv(84, 40_000);
    let notes = [b'n'; 100];
    let volumes = [
        rar4_volume(
            0,
            false,
            &[rar4_part("clip.mkv", 40_000, &video[..20_000], false, true)],
        ),
        rar4_volume(
            1,
            false,
            &[
                rar4_part("clip.mkv", 40_000, &video[20_000..], true, false),
                rar4_part("notes.txt", 300, &notes, false, true),
            ],
        ),
        rar4_volume(2, false, &[rar4_part("notes.txt", 300, &notes, true, true)]),
        rar4_volume(3, true, &[rar4_part("notes.txt", 300, &notes, true, false)]),
    ];
    let named = |kept: &[usize]| -> Vec<_> {
        kept.iter()
            .map(|&i| (format!("s.part{:02}.rar", i + 1), volumes[i].clone()))
            .collect()
    };
    for (files, par2) in [
        (named(&[0, 1, 3]), false),
        (named(&[0, 1, 3]), true),
        (named(&[0, 1]), false),
        (named(&[0, 1]), true),
    ] {
        let (xml, articles) = post_files(&files, 16_384);
        let (_server, queue) = setup(articles).await;
        if par2 {
            queue.enable_par2();
        }
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        assert_eq!(published(db).await, [("job.mkv".to_owned(), 40_000)]);
        assert_eq!(db.par2_pending().await.unwrap(), 0);
    }
}

// One name, but the headers disagree on the size, or RAR4 and RAR5 volumes each hold a part
// of a member with one path and size.
#[tokio::test]
async fn parts_with_one_name_but_another_size_or_format_are_not_joined() {
    const SPLIT: usize = 20_000;
    let [video, other] = [51, 52].map(|seed| noisy_mkv(seed, 3 * SPLIT));
    let sized = |totals: [usize; 3]| rar4_set_named(&video, SPLIT, |_| SHARED, |i| totals[i]);
    let rar5 = |number, data: &[u8], split_before, split_after: bool| {
        rar5_volume(
            number,
            !split_after,
            &[Chunk {
                name: SHARED,
                total: 2 * SPLIT as u64,
                data,
                split_before,
                split_after,
                service: 0,
            }],
        )
    };
    let rar4 = |number, data, split_before, split_after: bool| {
        let chunk = rar4_part(SHARED, 2 * SPLIT, data, split_before, split_after);
        rar4_volume(number, !split_after, &[chunk])
    };
    let (head, tail) = (&video[..SPLIT], &other[SPLIT..2 * SPLIT]);
    for (label, volumes) in [
        ("first larger", sized([4 * SPLIT, 3 * SPLIT, 3 * SPLIT])),
        ("middle differs", sized([3 * SPLIT, 4 * SPLIT, 3 * SPLIT])),
        ("last larger", sized([3 * SPLIT, 3 * SPLIT, 4 * SPLIT])),
        (
            "rar4 then rar5",
            vec![rar4(0, head, false, true), rar5(1, tail, true, false)],
        ),
        (
            "rar5 then rar4",
            vec![rar5(0, head, false, true), rar4(1, tail, true, false)],
        ),
    ] {
        for named in [true, false] {
            let files: Vec<_> = volumes
                .iter()
                .enumerate()
                .map(|(i, volume)| {
                    let name = if named {
                        format!("s.part{}.rar", i + 1)
                    } else {
                        format!("x{i}")
                    };
                    (name, volume.clone())
                })
                .collect();
            let (_server, db, history) = import_posted(&files, 16_384).await;
            assert_eq!(history.status, JobStatus::Failed, "{label}, named {named}");
            let message = history.fail_message.unwrap_or_default();
            assert!(
                message.starts_with(&format!("{SHARED}: RAR volumes are missing")),
                "{label}, named {named}: {message}"
            );
            assert_eq!(db.children(ItemId::CONTENT).await.unwrap().len(), 0);
        }
    }
}

/// `volumes` under names that say nothing about a set.
fn listed(volumes: &[&Vec<u8>]) -> Vec<(String, Vec<u8>)> {
    let named = volumes.iter().enumerate();
    named
        .map(|(i, volume)| (format!("x{i}"), (*volume).clone()))
        .collect()
}

#[tokio::test]
async fn encrypted_rar_volumes_read_back_across_their_boundaries_without_the_padding() {
    let expected: Vec<u8> = (0..9001u32)
        .map(|i| (i * 7 + i / 251).to_le_bytes()[0])
        .collect();
    // RAR4 and RAR5, each with plain and with encrypted headers.
    for set in ["aes-4v", "aes-4hpv", "aes-5v", "aes-5hpv"] {
        let files = [1, 2, 3].map(|i| {
            let bytes = fixture(&format!("archive/tests/fixtures/{set}.part{i}.rar"));
            (format!("p.part{i}.rar"), bytes)
        });
        let (xml, articles) = post_files(&files, 1024);
        let (server, queue) = setup(articles).await;
        let db = queue.db();
        let history = run_as(&queue, db, "job{{test}}.nzb", &xml).await;
        let failure = history.fail_message;
        assert_eq!(history.status, JobStatus::Completed, "{set}: {failure:?}");
        let path = "/content/tv/job/data.bin";
        let Some(FileMeta::Multipart(file)) = meta(db, path).await else {
            panic!("{set}: one member over several volumes");
        };
        assert_eq!(file.parts.len(), 3, "{set}");

        let vfs = vfs_on(&server, db);
        let (size, mut reader) = open(&vfs, path).await;
        assert_eq!(size, 9001, "{set}");
        let mut end = 0;
        for part in &file.parts[..2] {
            end += usize::try_from(part.data.len()).unwrap();
            let mut across = [0; 43];
            let from = end - 19;
            reader.seek(SeekFrom::Start(from as u64)).await.unwrap();
            reader.read_exact(&mut across).await.unwrap();
            assert_eq!(across, expected[from..from + 43], "{set}: boundary {end}");
        }
        // The last block holds seven bytes of padding.
        reader.rewind().await.unwrap();
        let mut whole = Vec::new();
        reader.read_to_end(&mut whole).await.unwrap();
        assert!(whole == expected, "{set}: wrong full read");
    }
}

#[tokio::test]
async fn a_rar4_volume_without_an_end_header_must_hold_its_whole_member() {
    let video = noisy_mkv(71, 24_000);
    let mut volume = rar4_volume(
        0,
        true,
        &[rar4_part("clip.mkv", 24_000, &video, false, false)],
    );
    let end = volume.split_off(volume.len() - 9);
    assert_eq!(end[2], 0x7b, "the end-of-archive header");
    let post = |bytes: &[u8]| [("clip.rar".to_owned(), bytes.to_vec())];

    let (server, db, history) = import_posted(&post(&volume), 8 << 10).await;
    let failure = history.fail_message;
    assert_eq!(history.status, JobStatus::Completed, "{failure:?}");
    let files = published(&db).await;
    let [(path, 24_000)] = &files[..] else {
        panic!("one whole file: {files:?}");
    };
    check_reads(&vfs_on(&server, &db), path, &video, 12_000).await;

    let short = &volume[..volume.len() - 1];
    let (_server, db, history) = import_posted(&post(short), 8 << 10).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert_eq!(
        history.fail_message.unwrap(),
        "clip.rar: archive headers point past the end of the volume"
    );
    assert_eq!(db.children(ItemId::CONTENT).await.unwrap(), []);
}

/// Some indexers list each volume several times, also as one entry with two uploads.
#[tokio::test]
async fn rar_volumes_listed_more_than_once_import_once() {
    const LEN: usize = 120_000;
    let [data, changed] = [1025, 1026].map(|seed| noisy_mkv(seed, LEN));
    // Two uploads of one set, then other content under the same names and sizes.
    let files: Vec<_> = [&data, &data, &changed]
        .into_iter()
        .flat_map(|data| (1..).zip(rar5_set("Clip.Data.mkv", data, 4)))
        .map(|(n, volume)| (format!("clip.part{n}.rar"), volume))
        .collect();
    let (xml, articles) = post_files(&files, 20_000);
    let xml = String::from_utf8(xml).unwrap();
    let entries = xml.lines().filter(|line| line.starts_with("<file"));
    let entries: Vec<_> = entries.collect();
    let [a, b, c] = [0, 4, 8].map(|i| &entries[i..i + 4]);
    // One entry per volume with two uploads. It uses the first article of `a` and the
    // others of `b`.
    let mixed = |a: &[&str], b: &[&str]| -> String {
        let mix = |(a, b): (&&str, &&str)| {
            let (_, b) = b.split_once("<segments>").unwrap();
            let (b, _) = b.split_once("</segments>").unwrap();
            a.replacen("</segment>", &format!("</segment>{b}"), 1)
        };
        a.iter().zip(b).map(mix).collect()
    };
    let (ab, ac) = (mixed(a, b), mixed(a, c));
    let lacking = [a[0], a[1], a[1], a[3]].concat();
    let [a, b, c] = [a, b, c].map(<[_]>::concat);

    for (listing, whole) in [
        ([&a[..], &a].concat(), true),
        ([&a[..], &b].concat(), true),
        ([&ab[..], &a, &b].concat(), true),
        ([&ac[..], &a, &ac].concat(), true),
        // The same names and sizes do not make two uploads one.
        ([&a[..], &c].concat(), false),
        // A set that also lacks a volume fails at once, without a repair.
        (lacking, false),
    ] {
        let (server, queue) = setup(articles.clone()).await;
        queue.enable_par2();
        let xml = format!("<nzb>{listing}</nzb>");
        let history = run(&queue, queue.db(), xml.as_bytes()).await;
        if !whole {
            assert_eq!(
                history.fail_message.as_deref(),
                Some("Clip.Data.mkv: RAR continuation is ambiguous across volumes")
            );
            continue;
        }
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let expected = [("Clip.Data.mkv".to_owned(), LEN as u64)];
        assert_eq!(published(queue.db()).await, expected);
        let vfs = vfs_on(&server, queue.db());
        check_reads(&vfs, "Clip.Data.mkv", &data, LEN / 4).await;
    }
}
