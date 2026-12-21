//! Playback proof against the native blob, VFS and loopback NNTP stack.

use std::io::SeekFrom;
use std::sync::Arc;

use infinidysk_core::{BlobId, ItemId, ItemKind, blob};
use infinidysk_db::{Db, Item};
use infinidysk_stream::Budget;
use infinidysk_testkit::{Corpus, LoopbackServer, placed, post};
use infinidysk_vfs::{Delivery, Origin, Vfs};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::*;
use crate::decypharr::codec::{NzbSegmentMeta, decode_v2};
use crate::probe::loopback_client;

const P: usize = 4096;

fn fixture(bytes: &[u8]) -> NzbFileMeta {
    decode_v2(bytes).unwrap().files.remove(0)
}

fn file(kind: &str, slices: &[(i64, &str, i64, i64)]) -> NzbFileMeta {
    let mut size = 0;
    let mut segments = Vec::new();
    for &(number, id, start, bytes) in slices {
        segments.push(NzbSegmentMeta {
            number,
            message_id: format!("{id}@loopback"),
            start_offset: size,
            end_offset: size + bytes - 1,
            bytes,
            segment_data_start: start,
        });
        size += bytes;
    }
    NzbFileMeta {
        name: "1.mkv".into(),
        internal_path: String::new(),
        size,
        start_offset: 0,
        file_type: kind.into(),
        is_deleted: false,
        is_stored: kind != "media",
        segment_size: 0,
        encryption: crate::decypharr::Encryption::Clear,
        segments,
    }
}

async fn playback(server: &LoopbackServer, meta: &FileMeta, expected: &[u8], seams: &[usize]) {
    let encoded = blob::encode_meta(meta).unwrap();
    let decoded = blob::decode_meta(&encoded).unwrap();
    assert_eq!(decoded.size(), expected.len() as u64);
    assert!(decoded.runs().iter().all(|run| run.proof.is_none()));
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let kind = match decoded {
        FileMeta::Nzb(_) => ItemKind::NzbFile,
        _ => ItemKind::Multipart,
    };
    let mut item = Item::child(&content, "1.mkv", kind).unwrap();
    let id = BlobId::new();
    item.size = Some(decoded.size());
    item.meta_blob = Some(id);
    db.insert(&[item], &[(id, &encoded)]).await.unwrap();
    let vfs = Vfs::new(
        db,
        Arc::new(loopback_client(server)),
        Budget::new(1 << 20),
        1 << 20,
        "/mnt/test",
    );
    vfs.set_gap_tolerance(false);
    let node = vfs.lookup("/content/1.mkv").await.unwrap().unwrap();
    let origin = Origin {
        delivery: Delivery::WebDav,
        client: "test".into(),
        player: None,
    };
    let mut reader = vfs.open(&node, origin).await.unwrap().unwrap();
    let before = server.body_commands();
    let mut got = Vec::new();
    reader.read_to_end(&mut got).await.unwrap();
    assert!(got == expected, "whole read differs");
    let count: usize = decoded.segment_lists().iter().map(|s| s.items.len()).sum();
    assert_eq!(
        server.body_commands() - before,
        count,
        "unexpected playback refetch"
    );
    let mut strict = vfs.open_meta(&decoded).unwrap();
    got.clear();
    strict.read_to_end(&mut got).await.unwrap();
    assert!(got == expected, "strict analysis read differs");

    for start in [expected.len() - 1, 0]
        .into_iter()
        .chain(seams.iter().flat_map(|&seam| [seam - 1, seam, seam + 1]))
    {
        reader.seek(SeekFrom::Start(start as u64)).await.unwrap();
        let end = (start + 37).min(expected.len());
        let mut buf = vec![0; end - start];
        reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, &expected[start..end], "seek to {start}");
    }
}

macro_rules! archive {
    ($file:literal) => {
        include_bytes!(concat!(
            "../../../tests/fixtures/decypharr/playback/",
            $file
        ))
        .as_slice()
    };
}

#[tokio::test]
async fn upstream_stored_archives_play_across_clipped_edges_without_probes() {
    let data = (0..1310)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect::<Vec<_>>();
    let cases = [
        (
            archive!("4.meta"),
            vec![
                ("40", archive!("4.part1.rar")),
                ("41", archive!("4.part2.rar")),
            ],
            &[199, 655, 854][..],
            1310,
        ),
        (
            archive!("5.meta"),
            vec![
                ("50", archive!("5.part1.rar")),
                ("51", archive!("5.part2.rar")),
            ],
            &[219, 655, 873][..],
            1310,
        ),
        (
            archive!("7.meta"),
            vec![("70", archive!("7.7z"))],
            &[224, 1248][..],
            1310,
        ),
        (
            archive!("12.meta"),
            vec![("zip", archive!("1.zip"))],
            &[221, 477][..],
            653,
        ),
    ];
    for (raw, volumes, seams, size) in cases {
        let source = fixture(raw);
        let articles = volumes
            .iter()
            .flat_map(|(id, bytes)| post(id, "1.bin", bytes, 256));
        let server = LoopbackServer::start(articles).await.unwrap();
        let meta = convert(&source, &loopback_client(&server)).await.unwrap();
        assert_eq!(server.body_commands(), 0);
        assert_eq!(meta.file_parts().len(), volumes.len());
        assert_eq!(
            meta::classify(&source),
            meta::Outcome::OfflineUntrustedTail(meta.clone())
        );
        playback(&server, &meta, &data[..size], seams).await;
    }
}

#[tokio::test]
async fn encrypted_rar5_uses_one_chain_across_volumes_and_trims_padding() {
    let data = (0..1310)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect::<Vec<_>>();
    for probes in [0, 4] {
        let mut source = fixture(archive!("13.meta"));
        if probes > 0 {
            // Unknown numbering forces head and tail probes on both volumes.
            for segment in &mut source.segments {
                segment.number += 3;
            }
        }
        let articles = post("130", "1.bin", archive!("13.part1.rar"), 256)
            .into_iter()
            .chain(post("131", "1.bin", archive!("13.part2.rar"), 256));
        let server = LoopbackServer::start(articles).await.unwrap();
        let meta = convert(&source, &loopback_client(&server)).await.unwrap();
        assert_eq!(server.body_commands(), probes);
        assert!(meta.encrypted());
        assert_eq!(meta.file_parts().len(), 2);
        let expected = if probes == 0 {
            meta::Outcome::OfflineUntrustedTail(meta.clone())
        } else {
            meta::Outcome::Probe {
                estimated_probes: 4,
            }
        };
        assert_eq!(meta::classify(&source), expected);
        playback(&server, &meta, &data, &[16, 181, 437, 640, 820, 1076, 1296]).await;
    }
}

#[tokio::test]
async fn incomplete_upstream_nested_map_is_rejected_before_fetching() {
    let source = fixture(archive!("8.meta"));
    let server = LoopbackServer::start([]).await.unwrap();
    assert_eq!(
        convert(&source, &loopback_client(&server)).await,
        Err(Invalid("segment ranges do not add up to the file size"))
    );
    assert_eq!(server.body_commands(), 0);
}

#[tokio::test]
async fn a_shared_article_supplies_two_distinct_nested_archive_slices() {
    let source = fixture(include_bytes!(
        "../../../tests/fixtures/decypharr/v272/usenet/meta/nzo-4.meta"
    ));
    let data = Corpus::generate(3, 1, P).data;
    let server = LoopbackServer::start(post("shared", "3.bin", &data, P))
        .await
        .unwrap();
    let meta = convert(&source, &loopback_client(&server)).await.unwrap();
    assert_eq!(server.body_commands(), 1);
    playback(
        &server,
        &meta,
        &[&data[100..2100], &data[2500..4000]].concat(),
        &[2000],
    )
    .await;
}

#[tokio::test]
async fn plain_estimates_are_replaced_by_posted_sizes_before_seeking() {
    let a = Corpus::generate(4, 5, P).data;
    let b = Corpus::generate(5, 3, P).data;
    let cases = [
        (
            include_bytes!("../../../tests/fixtures/decypharr/v272/usenet/meta/nzo-1.meta")
                .as_slice(),
            "plain",
            &a[..5 * P - 40],
            1,
        ),
        (
            include_bytes!("../../../tests/fixtures/decypharr/v272/usenet/meta/nzo-3.meta")
                .as_slice(),
            "est",
            &b[..2 * P + 2049],
            3,
        ),
    ];
    for (raw, prefix, data, probes) in cases {
        let source = fixture(raw);
        assert_ne!(source.size, i64::try_from(data.len()).unwrap());
        let server = LoopbackServer::start(post(prefix, "4.bin", data, P))
            .await
            .unwrap();
        let meta = convert(&source, &loopback_client(&server)).await.unwrap();
        assert_eq!(server.body_commands(), probes);
        assert!(matches!(&meta, FileMeta::Nzb(n) if n.segments.sizes_trusted));
        playback(&server, &meta, data, &[P, 2 * P]).await;
    }
}

#[tokio::test]
async fn estimated_full_articles_are_corrected_for_short_and_uniform_posts() {
    let data = Corpus::generate(9, 3, P).data;
    for (length, slices) in [
        (P + 1000, &[(1, "a-0", 0, 4083), (2, "a-1", 0, 999)][..]),
        (
            2 * P + 1000,
            &[(1, "a-0", 0, 4083), (2, "a-1", 0, 4083), (3, "a-2", 0, 999)][..],
        ),
    ] {
        let posted = &data[..length];
        let server = LoopbackServer::start(post("a", "1.bin", posted, P))
            .await
            .unwrap();
        let source = file("media", slices);
        let meta = convert(&source, &loopback_client(&server)).await.unwrap();
        assert_eq!(server.body_commands(), slices.len());
        playback(&server, &meta, posted, &[P, length - 1000]).await;
    }
}

#[tokio::test]
async fn variable_articles_play_across_measured_plain_and_archive_boundaries() {
    let data = Corpus::generate(10, 4, P).data;
    let data = &data[..3 * P + 1000];
    let edges = [0, P, 2 * P + 104, 3 * P, data.len()];
    let mut articles: Vec<_> = edges
        .windows(2)
        .enumerate()
        .map(|(i, w)| {
            placed(
                &format!("a-{i}@loopback"),
                i + 1,
                4,
                data.len(),
                w[0],
                &data[w[0]..w[1]],
            )
        })
        .collect();
    for numbered in [false, true] {
        if numbered {
            infinidysk_testkit::omit_ranges(&mut articles);
        }
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        for (kind, start, end, sizes) in [
            ("rar", 100, 401, [4096, 4200, 3992]),
            ("media", 0, 1000, [4096, 4200, 3992]),
            ("media", 0, 1000, [4000; 3]),
        ] {
            let source = file(
                kind,
                &[
                    (1, "a-0", start, sizes[0] - start),
                    (2, "a-1", 0, sizes[1]),
                    (3, "a-2", 0, sizes[2]),
                    (4, "a-3", 0, end),
                ],
            );
            let meta = convert(&source, &loopback_client(&server)).await.unwrap();
            let start = usize::try_from(start).unwrap();
            let end = 3 * P + usize::try_from(end).unwrap();
            playback(&server, &meta, &data[start..end], &[edges[2] - start]).await;
        }
    }
}

#[tokio::test]
async fn inconsistent_middle_sizes_cannot_cancel_out_at_the_tail() {
    let data = Corpus::generate(10, 6, P).data;
    let server = LoopbackServer::start(post("a", "1.bin", &data, P))
        .await
        .unwrap();
    let source = file(
        "rar",
        &[
            (3, "a-2", 100, 3996),
            (4, "a-3", 0, 4072),
            (5, "a-4", 0, 4120),
            (6, "a-5", 0, 401),
        ],
    );
    assert_eq!(
        convert(&source, &loopback_client(&server)).await,
        Err(Invalid(
            "archive slice disagrees with posted article bounds"
        ))
    );
    assert_eq!(server.body_commands(), 3);
}

#[tokio::test]
async fn invalid_later_run_prevents_all_probes() {
    let server = LoopbackServer::start(post("a", "1.bin", &[42; 100], P))
        .await
        .unwrap();
    let source = file(
        "rar",
        &[
            (1, "a-0", 0, 100),
            (1, "b-0", 0, 100),
            (2, "b-1", 0, 100),
            (3, "b-0", 0, 100),
        ],
    );
    assert_eq!(
        convert(&source, &loopback_client(&server)).await,
        Err(Invalid("article repeats within one posted run"))
    );
    assert_eq!(server.body_commands(), 0);
}

#[tokio::test]
async fn a_plain_tail_must_prove_both_its_offset_and_the_end_of_the_post() {
    let server = LoopbackServer::start(post("a", "1.bin", &[5; 250], 100))
        .await
        .unwrap();
    let client = loopback_client(&server);
    for tail in ["a-1", "a-2"] {
        // Part 2 does not end the file. Part 3 does not start at byte 100.
        let source = file("media", &[(1, "a-0", 0, 100), (2, tail, 0, 50)]);
        assert_eq!(
            convert(&source, &client).await,
            Err(Invalid("plain post does not cover the posted file"))
        );
    }
    assert_eq!(server.body_commands(), 3);
}

#[tokio::test]
async fn joined_posts_adjust_each_tail_and_the_following_seek_offsets() {
    let a = Corpus::generate(6, 2, P).data;
    let b = Corpus::generate(7, 1, P).data;
    let server = LoopbackServer::start(
        [
            post("a", "1.bin", &a[..P + 70], P),
            post("b", "2.bin", &b[..90], P),
        ]
        .concat(),
    )
    .await
    .unwrap();
    let source = file(
        "media",
        &[(1, "a-0", 0, 4096), (2, "a-1", 0, 68), (1, "b-0", 0, 91)],
    );
    let meta = convert(&source, &loopback_client(&server)).await.unwrap();
    assert_eq!(server.body_commands(), 3);
    playback(
        &server,
        &meta,
        &[&a[..P + 70], &b[..90]].concat(),
        &[P, P + 70],
    )
    .await;
}

#[tokio::test]
async fn mid_volume_slice_uses_posted_offsets_and_rejects_uncovered_bytes() {
    let data = Corpus::generate(8, 5, P).data;
    let server = LoopbackServer::start(post("c", "3.bin", &data, P))
        .await
        .unwrap();
    let client = loopback_client(&server);
    let source = file("7z", &[(3, "c-2", 100, 3996), (4, "c-3", 0, 401)]);
    let meta = convert(&source, &client).await.unwrap();
    assert_eq!(server.body_commands(), 2);
    assert_eq!(meta.file_parts()[0].offset, 8192);
    playback(&server, &meta, &data[2 * P + 100..3 * P + 401], &[3996]).await;

    let gap = file("7z", &[(3, "c-2", 100, 3996), (4, "c-4", 0, 401)]);
    assert_eq!(
        convert(&gap, &client).await,
        Err(Invalid("archive articles do not cover the saved slice"))
    );
    let short = file("rar", &[(3, "c-2", 100, 3997)]);
    assert_eq!(
        convert(&short, &client).await,
        Err(Invalid(
            "archive slice disagrees with posted article bounds"
        ))
    );
}

#[tokio::test]
async fn provider_failure_can_be_retried_and_a_missing_article_is_distinct() {
    let source = file("media", &[(1, "a-0", 0, 99)]);
    let server = LoopbackServer::start(post("a", "1.bin", &[42; 101], P))
        .await
        .unwrap();
    let down = LoopbackServer::start_limited([], 0).await.unwrap();
    let unavailable = loopback_client(&down);
    assert_eq!(
        convert(&source, &unavailable).await,
        Err(ConversionError::Provider)
    );
    let client = loopback_client(&server);
    let meta = convert(&source, &client).await.unwrap();
    assert_eq!(meta.size(), 101);
    let missing = file("media", &[(1, "b-0", 0, 99)]);
    assert_eq!(
        convert(&missing, &client).await,
        Err(ConversionError::MissingArticle)
    );
}

#[tokio::test]
async fn probe_budget_is_checked_before_the_first_request() {
    let articles = (0..=MAX_PROBES).flat_map(|i| post(&i.to_string(), "1.bin", &[7; 4], P));
    let server = LoopbackServer::start(articles).await.unwrap();
    let mut source = file("rar", &[]);
    for i in 0..=MAX_PROBES {
        source.segments.push(NzbSegmentMeta {
            number: 1,
            message_id: format!("{i}-0@loopback"),
            start_offset: source.size,
            end_offset: source.size,
            bytes: 1,
            segment_data_start: 1,
        });
        source.size += 1;
    }
    assert_eq!(
        meta::classify(&source),
        meta::Outcome::Failed(ConversionError::ProbeLimit.reason())
    );
    assert_eq!(
        convert(&source, &loopback_client(&server)).await,
        Err(ConversionError::ProbeLimit)
    );
    assert_eq!(server.body_commands(), 0);
    source.segments.pop();
    source.size -= 1;
    let meta = convert(&source, &loopback_client(&server)).await.unwrap();
    assert_eq!(meta.size(), MAX_PROBES as u64);
    assert_eq!(server.body_commands(), MAX_PROBES);
}

#[tokio::test]
async fn an_unexpected_head_probe_still_obeys_the_file_limit() {
    let articles = (0..MAX_PROBES - 1)
        .flat_map(|i| post(&i.to_string(), "1.bin", &[7; 4], P))
        .chain(post("a", "2.bin", &[9; 10], 4));
    let server = LoopbackServer::start(articles).await.unwrap();
    let ids = (0..MAX_PROBES - 1)
        .map(|i| format!("{i}-0"))
        .collect::<Vec<_>>();
    let mut slices = ids
        .iter()
        .map(|id| (1, id.as_str(), 0, 4))
        .collect::<Vec<_>>();
    // The final post looks uniform until its tail reports offset 8 instead of 6.
    slices.extend([(1, "a-0", 0, 3), (2, "a-1", 0, 3), (3, "a-2", 0, 2)]);
    let source = file("media", &slices);
    assert_eq!(
        meta::classify(&source),
        meta::Outcome::Probe {
            estimated_probes: MAX_PROBES as u64
        }
    );
    assert_eq!(
        convert(&source, &loopback_client(&server)).await,
        Err(ConversionError::ProbeLimit)
    );
    assert_eq!(server.body_commands(), MAX_PROBES);
    assert!(!server.body_counts().contains_key("a-0@loopback"));
}

#[tokio::test]
async fn encrypted_maps_must_cover_exactly_the_padded_member_before_probing() {
    let mut source = fixture(archive!("13.meta"));
    let server = LoopbackServer::start([]).await.unwrap();
    let client = loopback_client(&server);
    for size in [1296, 1313] {
        source.size = size;
        assert!(matches!(meta::classify(&source), meta::Outcome::Failed(_)));
        assert!(matches!(convert(&source, &client).await, Err(Invalid(_))));
    }
    source.size = 1312;
    assert_eq!(convert(&source, &client).await.unwrap().size(), 1312);
    for (kind, offset) in [("media", 0), ("7z", 0), ("zip", 0), ("rar", 1)] {
        source.file_type = kind.into();
        source.start_offset = offset;
        assert_eq!(
            convert(&source, &client).await,
            Err(ConversionError::Skipped(meta::Skip::Encrypted))
        );
    }
    assert_eq!(server.body_commands(), 0);
}
