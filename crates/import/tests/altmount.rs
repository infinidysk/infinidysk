//! The altmount survey and conversion over fixtures altmount's own writer produced
//! (`tests/fixtures/altmount`), read back through the VFS from a loopback NNTP server.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, JobId, blob};
use infinidysk_db::{Db, HealthState, Item, JobStatus, now_ms};
use infinidysk_import::altmount::{
    DEFAULT_SEEN_AS, File, Format, Outcome, Paths, Skip, Walk, apply, apply_with_queue_dir,
    read_settings, survey,
};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{Budget, Cache};
use infinidysk_testkit::{Corpus, LoopbackServer, post};
use infinidysk_vfs::{Delivery, Node, Origin, Vfs};
use sqlx::ConnectOptions as _;
use sqlx::sqlite::SqliteConnectOptions;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const ARTICLE: usize = 4096;
const SAMPLE_NZB: &[u8] = b"<?xml version=\"1.0\"?><nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"><file poster=\"a\" date=\"1\" subject=\"1.bin\"><groups><group>alt.binaries.test</group></groups><segments><segment bytes=\"4096\" number=\"1\">q-0@loopback</segment></segments></file></nzb>";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/altmount")
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The fixture folder with its database built from `altmount.sql`, as a user mounts it.
async fn install() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("infinidysk-altmount-{}", ItemId::new()));
    copy(&fixtures(), &dir);
    let sql = std::fs::read_to_string(dir.join("altmount.sql")).unwrap();
    let mut db = SqliteConnectOptions::new()
        .filename(dir.join("altmount.db"))
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut db)
        .await
        .unwrap();
    dir
}

fn paths(dir: &Path) -> Paths {
    Paths {
        dir: dir.to_owned(),
        seen_as: PathBuf::from(DEFAULT_SEEN_AS),
    }
}

fn walk(dir: &Path) -> BTreeMap<String, File> {
    Walk::new(dir.join("metadata"), paths(dir))
        .map(|f| (f.path.clone(), f))
        .collect()
}

fn meta(files: &BTreeMap<String, File>, path: &str) -> FileMeta {
    match &files[path].outcome {
        Outcome::File(meta) => meta.clone(),
        other => panic!("{path}: {other:?}"),
    }
}

#[tokio::test]
async fn the_survey_counts_what_an_import_carries_over() {
    let dir = install().await;
    let s = survey(&dir, Path::new(DEFAULT_SEEN_AS), |_| {})
        .await
        .unwrap();
    assert_eq!(s.migration, Some(66));
    assert!(s.supported());
    assert_eq!((s.v1, s.v3), (5, 9));
    assert_eq!((s.plain, s.members, s.probe), (7, 1, 2));
    assert_eq!((s.untrusted, s.damaged, s.patched), (0, 2, 0));
    assert_eq!((s.ids, s.duplicate_ids, s.bad_ids), (1, 0, 0));
    assert_eq!(
        s.skipped.into_iter().collect::<Vec<_>>(),
        [
            (Skip::RcloneCrypt, 1),
            (Skip::Aes, 1),
            (Skip::Nested, 1),
            (Skip::Clips, 1)
        ]
    );
    assert!(s.failures.is_empty(), "{:?}", s.failures);
    assert_eq!(s.collisions, ["content"]);
    assert_eq!(s.strategy, "SYMLINK");
    assert_eq!(s.queue.values().sum::<u64>(), 3);
    assert_eq!((s.history_jobs, s.history_without_id), (1, 1));
    assert_eq!(s.health["healthy"], 1);

    // A repaired article of the plain volume marks every plain file that uses it.
    let patch = sha256_hex("plain-4@loopback");
    let dir_2 = dir.join("metadata/patches").join(&patch[..2]);
    std::fs::create_dir_all(&dir_2).unwrap();
    std::fs::write(dir_2.join(format!("{patch}.patch")), b"x").unwrap();
    let s = survey(&dir, Path::new(DEFAULT_SEEN_AS), |_| {})
        .await
        .unwrap();
    assert_eq!(s.patched, 7);
    let report = s.to_string();
    assert!(
        report.contains("7 plain files, 1 archive members"),
        "{report}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

fn sha256_hex(s: &str) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, b| {
            write!(hex, "{b:02x}").unwrap();
            hex
        })
}

#[tokio::test]
async fn the_survey_refuses_a_folder_altmount_did_not_see() {
    let dir = install().await;
    let error = survey(&dir, Path::new("/data"), |_| {}).await.unwrap_err();
    assert!(error.to_string().contains("not inside /data"), "{error}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn files_keep_ids_formats_and_damage() {
    let dir = install().await;
    let files = walk(&dir);
    assert!(!files.keys().any(|p| p.starts_with("corrupted_metadata")));
    assert_eq!(files["tv/1/3.mkv"].format, Some(Format::V1));
    assert_eq!(files["tv/1/1.mkv"].format, Some(Format::V3));
    assert_eq!(
        files["tv/1/5.mkv"].id.unwrap().to_string(),
        "0190a6f2-0c3e-7d4b-8a1f-2b3c4d5e6f70"
    );
    // altmount's writer keeps such ids only in sidecars: it drops the metadata field.
    assert_eq!(files["tv/1/6.mkv"].id, None);
    // v1 never recorded where an archive member's runs start in their volumes, and
    // raw NZB sizes are not decoded sizes.
    assert!(matches!(files["tv/1/4.mkv"].outcome, Outcome::Probe));
    assert!(matches!(files["tv/3/11.mkv"].outcome, Outcome::Probe));

    let FileMeta::Nzb(gap) = meta(&files, "tv/3/12.mkv") else {
        panic!()
    };
    assert_eq!(gap.segments.missing, [2]);
    assert_eq!(gap.segments.items[2].id, "");
    assert!(gap.segments.sizes_trusted);
    let FileMeta::Nzb(hole) = meta(&files, "tv/3/13.mkv") else {
        panic!()
    };
    assert_eq!(hole.segments.missing, [1]);

    let FileMeta::Multipart(member) = meta(&files, "tv/1/2.mkv") else {
        panic!()
    };
    // The second run starts at the volume's second article.
    let offsets: Vec<_> = member.parts.iter().map(|p| p.offset).collect();
    assert_eq!(offsets, [0, ARTICLE as u64]);
    assert!(member.parts.iter().all(|p| p.segments.sizes_trusted));
    // Every converted file survives the blob encoding.
    for file in files.values() {
        if let Outcome::File(meta) = &file.outcome {
            let bytes = blob::encode_meta(meta).unwrap();
            assert_eq!(&blob::decode_meta(&bytes).unwrap(), meta, "{}", file.path);
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn origin() -> Origin {
    Origin {
        delivery: Delivery::WebDav,
        client: "test".into(),
        player: None,
    }
}

async fn read_from(vfs: &Vfs, node: &Node, start: usize) -> Vec<u8> {
    let mut reader = vfs.open(node, origin()).await.unwrap().unwrap();
    reader.seek(SeekFrom::Start(start as u64)).await.unwrap();
    let mut got = Vec::new();
    for size in [1, 7, 4095, 16, 4097, 33, 15].into_iter().cycle() {
        let mut buf = vec![0; size];
        let n = reader.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    got
}

#[tokio::test]
async fn converted_files_read_the_bytes_altmount_served() {
    let plain = Corpus::generate(1, 5, ARTICLE).data[..5 * ARTICLE - 100].to_vec();
    let vol1 = Corpus::generate(2, 3, ARTICLE).data[..3 * ARTICLE - 10].to_vec();
    let vol2 = Corpus::generate(3, 4, ARTICLE).data[..4 * ARTICLE - 20].to_vec();
    let member = [
        &vol1[37..vol1.len() - 5],
        &vol2[ARTICLE + 5..vol2.len() - 3],
    ]
    .concat();
    let server = LoopbackServer::start(
        [
            post("plain", "1.bin", &plain, ARTICLE),
            post("vol1", "2.bin", &vol1, ARTICLE),
            post("vol2", "3.bin", &vol2, ARTICLE),
        ]
        .concat(),
    )
    .await
    .unwrap();

    let dir = install().await;
    let files = walk(&dir);
    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let job = Item::child(&content, "job", ItemKind::Directory).unwrap();
    let cases = [
        ("tv/1/1.mkv", &plain),
        ("tv/1/2.mkv", &member),
        ("tv/1/3.mkv", &plain),
        ("tv/1/6.mkv", &plain),
    ];
    let mut items = vec![job.clone()];
    let mut blobs = Vec::new();
    for (n, (path, _)) in cases.iter().enumerate() {
        let meta = meta(&files, path);
        let kind = match meta {
            FileMeta::Nzb(_) => ItemKind::NzbFile,
            _ => ItemKind::Multipart,
        };
        let mut item = Item::child(&job, &format!("{n}.mkv"), kind).unwrap();
        let id = BlobId::new();
        item.size = Some(meta.size());
        item.meta_blob = Some(id);
        blobs.push((id, blob::encode_meta(&meta).unwrap()));
        items.push(item);
    }
    let blob_refs: Vec<(BlobId, &[u8])> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    db.insert(&items, &blob_refs).await.unwrap();

    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
    let client = Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    let vfs = Vfs::new(
        db,
        Arc::new(client),
        Budget::new(1 << 20),
        1 << 20,
        "/mnt/dysk/",
    )
    .with_cache(Arc::new(Cache::new(true, 1 << 20)));

    for (n, (path, expected)) in cases.iter().enumerate() {
        let node = vfs
            .lookup(&format!("/content/job/{n}.mkv"))
            .await
            .unwrap()
            .unwrap();
        for start in [0, 1, ARTICLE - 1, ARTICLE + 3, expected.len() - 1] {
            let got = read_from(&vfs, &node, start).await;
            assert!(got == expected[start..], "{path} from {start}");
        }
    }
    // Trusted layouts fetch each article where they expect it: no article is asked
    // for twice because a copy sat somewhere else.
    let counts = server.body_counts();
    assert_eq!(counts.len(), 11, "{counts:?}");
    assert!(
        counts.values().all(|&n| n == 1),
        "repeated BODY request: {counts:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn containment_sidecar_caps_and_single_counting_hold() {
    use std::os::unix::fs::symlink;

    let dir = install().await;
    let outside = std::env::temp_dir().join(format!("infinidysk-altmount-out-{}", ItemId::new()));
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("1-1.nzbz"), b"x").unwrap();

    // Symlinked store folder escaping the install is refused.
    let nzbs = dir.join(".nzbs");
    std::fs::remove_dir_all(&nzbs).unwrap();
    symlink(&outside, &nzbs).unwrap();
    assert!(paths(&dir).local("/config/.nzbs/1-1.nzbz").is_none());

    // A v3 file whose store cannot be read counts once in files(), not twice,
    // and its valid sidecar UUID does not count as carried over.
    let s = survey(&dir, Path::new(DEFAULT_SEEN_AS), |_| {})
        .await
        .unwrap();
    assert_eq!(s.v1 + s.v3, 14);
    assert_eq!(s.files(), 14);
    assert_eq!(s.ids, 0);
    assert!(!s.failures.is_empty());

    // Oversized .meta.id sidecar marks bad_id instead of loading unbounded bytes.
    let sidecar = dir.join("metadata/tv/1/5.mkv.meta.id");
    std::fs::write(&sidecar, vec![b'a'; 1024]).unwrap();
    let files = walk(&dir);
    assert!(files["tv/1/5.mkv"].id.is_none());
    assert!(files["tv/1/5.mkv"].bad_id);

    // Symlinked metadata root escaping the install is refused.
    let meta_dir = dir.join("metadata");
    std::fs::remove_dir_all(&meta_dir).unwrap();
    symlink(&outside, &meta_dir).unwrap();
    let err = survey(&dir, Path::new(DEFAULT_SEEN_AS), |_| {})
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not inside"), "{err}");

    std::fs::remove_dir_all(outside).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

fn loopback_client(server: &LoopbackServer) -> Arc<Client> {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
    Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]))
}

#[tokio::test]
async fn apply_imports_offline_files_with_zero_nntp_calls_and_resumes_cleanly() {
    let plain = Corpus::generate(1, 5, ARTICLE).data[..5 * ARTICLE - 100].to_vec();
    let vol1 = Corpus::generate(2, 3, ARTICLE).data[..3 * ARTICLE - 10].to_vec();
    let vol2 = Corpus::generate(3, 4, ARTICLE).data[..4 * ARTICLE - 20].to_vec();
    let member = [
        &vol1[37..vol1.len() - 5],
        &vol2[ARTICLE + 5..vol2.len() - 3],
    ]
    .concat();
    let server = LoopbackServer::start(
        [
            post("plain", "1.bin", &plain, ARTICLE),
            post("vol1", "2.bin", &vol1, ARTICLE),
            post("vol2", "3.bin", &vol2, ARTICLE),
        ]
        .concat(),
    )
    .await
    .unwrap();
    let client = loopback_client(&server);

    let dir = install().await;
    // Remove the two Probe fixtures so every remaining eligible file is purely offline.
    std::fs::remove_file(dir.join("metadata/tv/1/4.mkv.meta")).unwrap();
    std::fs::remove_file(dir.join("metadata/tv/3/11.mkv.meta")).unwrap();

    // Add a readable pending NZB for queued job 3.
    std::fs::write(dir.join(".nzbs/tv/3.nzb"), SAMPLE_NZB).unwrap();

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();

    let before = now_ms();
    let imported = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    let after = now_ms();
    assert_eq!(
        server.body_commands(),
        0,
        "offline apply must fetch 0 articles"
    );
    assert_eq!(imported.fetched, 0);
    assert_eq!(imported.files, 8);
    assert_eq!(imported.skipped_count, 4);
    assert_eq!(imported.nzbs, 1);
    assert_eq!(imported.history, 1);
    assert_eq!(imported.queued, 1);
    assert_eq!(imported.queue_omitted, Vec::<(String, String)>::new());
    assert_eq!(imported.retryable_failures, 0);

    // Preserved nzbdav UUID from .meta.id sidecar becomes ItemId directly.
    let kept_id: ItemId = "0190a6f2-0c3e-7d4b-8a1f-2b3c4d5e6f70".parse().unwrap();
    let kept = db.item(kept_id).await.unwrap().unwrap();
    assert_eq!(kept.path, "/content/tv/1/5.mkv");
    assert_eq!(db.legacy_path("tv/1/5.mkv").await.unwrap(), Some(kept_id));

    // Regenerated NZB blob is attached to v3 items and decodes to valid XML.
    let item1 = db
        .item_by_path("/content/tv/1/1.mkv")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(db.legacy_path("tv/1/1.mkv").await.unwrap(), Some(item1.id));
    let nzb_blob_id = item1.nzb_blob.unwrap();
    let nzb_xml = blob::decode_nzb(&db.blob(nzb_blob_id).await.unwrap().unwrap()).unwrap();
    let nzb_str = String::from_utf8(nzb_xml).unwrap();
    assert!(nzb_str.contains("<nzb") && nzb_str.contains("plain-0@loopback"));

    // Health state: clean healthy file stays Healthy; holed file is Unchecked due now.
    let (_, h1) = db.health(item1.id).await.unwrap().unwrap();
    assert_eq!(h1.state, HealthState::Healthy);
    let item13 = db
        .item_by_path("/content/tv/3/13.mkv")
        .await
        .unwrap()
        .unwrap();
    let (_, h13) = db.health(item13.id).await.unwrap().unwrap();
    assert_eq!(h13.state, HealthState::Unchecked);
    let next13 = h13.next_check.unwrap();
    assert!(
        (before..=after).contains(&next13),
        "holed file next_check={next13} not in {before}..={after}"
    );

    // History row preserves download_id as JobId; `/content/tv/1` also holds untracked
    // sibling files (`3.mkv`, `5.mkv`, `6.mkv`), so `download_dir` stays `None` to avoid
    // claiming a shared directory.
    let job_id: JobId = "0190a6f2-0c3e-7d4b-8a1f-000000000001".parse().unwrap();
    let hist = db.history_ids(false).await.unwrap();
    assert_eq!(hist, [job_id]);
    let entry = db.history().await.unwrap();
    assert_eq!(entry.len(), 1);
    assert_eq!(entry[0].0.status, JobStatus::Completed);
    assert_eq!(entry[0].0.total_bytes, 20380 + 24496);
    assert_eq!(entry[0].0.download_dir, None);

    // Queued job 3 had altmount priority 1 (High) -> SAB priority 1, not paused.
    let queue = db.queue().await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].priority, 1);
    assert!(!queue[0].paused);

    // Running apply a second time resumes cleanly with zero duplicates and zero fetches.
    let second = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(second.files, 0);
    assert_eq!(second.directories, 0);
    assert_eq!(second.history, 0);
    assert_eq!(second.queued, 0);
    assert_eq!(server.body_commands(), 0);

    // Imported files read back byte-for-byte through Vfs.
    let vfs = Vfs::new(
        db,
        Arc::clone(&client),
        Budget::new(1 << 20),
        1 << 20,
        "/mnt/dysk/",
    )
    .with_cache(Arc::new(Cache::new(true, 1 << 20)));
    for (path, expected) in [
        ("/content/tv/1/1.mkv", &plain),
        ("/content/tv/1/2.mkv", &member),
        ("/content/tv/1/5.mkv", &plain),
    ] {
        let node = vfs.lookup(path).await.unwrap().unwrap();
        let got = read_from(&vfs, &node, 0).await;
        assert!(got == *expected, "{path}");
    }
    let counts = server.body_counts();
    assert_eq!(counts.len(), 11, "{counts:?}");
    assert!(counts.values().all(|&n| n == 1), "{counts:?}");

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn apply_probes_v1_members_and_marks_patched_files_due_now() {
    let plain = Corpus::generate(1, 5, ARTICLE).data[..5 * ARTICLE - 100].to_vec();
    let vol1 = Corpus::generate(2, 3, ARTICLE).data[..3 * ARTICLE - 10].to_vec();
    let vol2 = Corpus::generate(3, 4, ARTICLE).data[..4 * ARTICLE - 20].to_vec();
    let member = [
        &vol1[37..vol1.len() - 5],
        &vol2[ARTICLE + 5..vol2.len() - 3],
    ]
    .concat();
    let server = LoopbackServer::start(
        [
            post("plain", "1.bin", &plain, ARTICLE),
            post("vol1", "2.bin", &vol1, ARTICLE),
            post("vol2", "3.bin", &vol2, ARTICLE),
        ]
        .concat(),
    )
    .await
    .unwrap();
    let client = loopback_client(&server);

    let dir = install().await;
    // Mark plain-4@loopback as patched so 1.mkv (healthy in DB) must be forced Unchecked due now.
    let patch = sha256_hex("plain-4@loopback");
    let patch_sub = dir.join("metadata/patches").join(&patch[..2]);
    std::fs::create_dir_all(&patch_sub).unwrap();
    std::fs::write(patch_sub.join(format!("{patch}.patch")), b"x").unwrap();

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let before = now_ms();
    let imported = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    let after = now_ms();
    // All 10 eligible files (8 offline + 2 probed: v1 member 4.mkv and raw-NZB 11.mkv) succeed.
    assert_eq!(imported.files, 10);
    assert!(imported.fetched > 0);
    // Absent queued NZB 3.nzb is reported as a permanent queue omission, not retryable.
    assert_eq!(imported.queue_omitted.len(), 1);
    assert!(imported.queue_omitted[0].1.contains("not found"));
    assert_eq!(imported.retryable_failures, 0);

    // Patched file is Unchecked and due now despite being marked healthy in file_health.
    let item1 = db
        .item_by_path("/content/tv/1/1.mkv")
        .await
        .unwrap()
        .unwrap();
    let (_, h1) = db.health(item1.id).await.unwrap().unwrap();
    assert_eq!(h1.state, HealthState::Unchecked);
    let next1 = h1.next_check.unwrap();
    assert!(
        (before..=after).contains(&next1),
        "patched file next_check={next1} not in {before}..={after}"
    );

    // Both probed files read back byte-for-byte through Vfs.
    let vfs = Vfs::new(
        db,
        Arc::clone(&client),
        Budget::new(1 << 20),
        1 << 20,
        "/mnt/dysk/",
    )
    .with_cache(Arc::new(Cache::new(true, 1 << 20)));
    for (path, expected) in [
        ("/content/tv/1/4.mkv", &member),
        ("/content/tv/3/11.mkv", &plain),
    ] {
        let node = vfs.lookup(path).await.unwrap().unwrap();
        for start in [0, ARTICLE - 1, expected.len() - 1] {
            let got = read_from(&vfs, &node, start).await;
            assert!(got == expected[start..], "{path} from {start}");
        }
    }

    // read_settings extracts the admin API key and hashes it for STRM compatibility.
    let settings = read_settings(&dir, Path::new(DEFAULT_SEEN_AS))
        .await
        .unwrap();
    assert_eq!(settings.sab_api_key.as_deref(), Some("fixture-api-key"));
    let download_key = sha256_hex("fixture-api-key");
    assert_eq!(settings.strm_key_hashes, [sha256_hex(&download_key)]);
    assert_ne!(settings.strm_key_hashes[0], download_key);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn apply_strips_complete_dir_and_caps_dead_file_probes() {
    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;

    // Move metadata under `complete/` and set `complete_dir: '/complete'`.
    let complete = dir.join("metadata/complete");
    std::fs::create_dir_all(&complete).unwrap();
    std::fs::rename(dir.join("metadata/tv"), complete.join("tv")).unwrap();
    let cfg = std::fs::read_to_string(dir.join("config.yaml"))
        .unwrap()
        .replace("complete_dir: '/'", "complete_dir: '/complete'");
    std::fs::write(dir.join("config.yaml"), cfg).unwrap();

    // Update 11.mkv (raw-NZB Probe file) to stay under complete/tv/3/11.mkv.meta;
    // with an empty NNTP server, probing 4.mkv and 11.mkv must cap at 5 attempts per run.
    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let imported = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    // 1.mkv lands under /content/tv/1/1.mkv (stripped) while legacy_paths keeps full path.
    let item1 = db
        .item_by_path("/content/tv/1/1.mkv")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db.legacy_path("complete/tv/1/1.mkv").await.unwrap(),
        Some(item1.id)
    );
    // Dead-file probes stopped at the cap (<= 15 across 3 runs: 1 plain + 2 multipart runs).
    assert!(imported.fetched <= 15, "fetched={}", imported.fetched);
    assert!(server.body_commands() <= 15);

    std::fs::remove_dir_all(dir).unwrap();
}

/// Encodes a minimal v1 `FileMetadata` protobuf with `file_size` and inline `SegmentData`
/// rows (`segment_size`, `start_offset`, `end_offset`, `id`) for probe-cap tests.
fn encode_v1_meta(file_size: u64, segs: &[(&str, u64, u64, u64)]) -> Vec<u8> {
    fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
            v >>= 7;
        }
        out.push(u8::try_from(v).unwrap());
    }
    fn field_varint(out: &mut Vec<u8>, tag: u32, v: u64) {
        if v != 0 {
            varint(out, u64::from(tag << 3));
            varint(out, v);
        }
    }
    fn field_bytes(out: &mut Vec<u8>, tag: u32, bytes: &[u8]) {
        if !bytes.is_empty() {
            varint(out, u64::from((tag << 3) | 2));
            varint(out, bytes.len() as u64);
            out.extend_from_slice(bytes);
        }
    }
    let mut out = Vec::new();
    field_varint(&mut out, 1, file_size);
    for &(id, seg_size, start, end) in segs {
        let mut s = Vec::new();
        field_varint(&mut s, 1, seg_size);
        field_varint(&mut s, 3, start);
        field_varint(&mut s, 4, end);
        field_bytes(&mut s, 5, id.as_bytes());
        field_bytes(&mut out, 9, &s);
    }
    out
}

#[tokio::test]
async fn probe_cap_stops_at_five_attempts_and_never_requests_sixth_article() {
    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;
    // Keep only one custom 6-segment v1 multipart file so only one run is probed.
    std::fs::remove_dir_all(dir.join("metadata")).unwrap();
    std::fs::create_dir_all(dir.join("metadata/tv/dead")).unwrap();
    let segs: Vec<(String, u64, u64, u64)> = (0..6)
        .map(|i| {
            let start = if i == 0 { 10 } else { 0 };
            (
                format!("dead-{i}@loopback"),
                ARTICLE as u64,
                start,
                (ARTICLE - 1) as u64,
            )
        })
        .collect();
    let seg_refs: Vec<(&str, u64, u64, u64)> = segs
        .iter()
        .map(|(id, sz, s, e)| (id.as_str(), *sz, *s, *e))
        .collect();
    std::fs::write(
        dir.join("metadata/tv/dead/1.mkv.meta"),
        encode_v1_meta((6 * ARTICLE - 10) as u64, &seg_refs),
    )
    .unwrap();

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let imported = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(imported.files, 0);
    assert_eq!(imported.fetched, 5);
    assert_eq!(server.body_commands(), 5);
    let counts = server.body_counts();
    assert!(!counts.contains_key("dead-5@loopback"), "{counts:?}");

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn destination_collision_is_reported_without_mislinking_or_failing_batch() {
    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;
    std::fs::remove_file(dir.join("metadata/tv/1/4.mkv.meta")).unwrap();
    std::fs::remove_file(dir.join("metadata/tv/3/11.mkv.meta")).unwrap();

    // Put a second file at `complete/tv/1/1.mkv` while keeping `tv/1/1.mkv`, with
    // `complete_dir: '/complete'`, so both map to `/content/tv/1/1.mkv` in one batch.
    std::fs::create_dir_all(dir.join("metadata/complete/tv/1")).unwrap();
    std::fs::copy(
        dir.join("metadata/tv/1/1.mkv.meta"),
        dir.join("metadata/complete/tv/1/1.mkv.meta"),
    )
    .unwrap();
    let cfg = std::fs::read_to_string(dir.join("config.yaml"))
        .unwrap()
        .replace("complete_dir: '/'", "complete_dir: '/complete'");
    std::fs::write(dir.join("config.yaml"), cfg).unwrap();

    // Add a history row for the colliding `complete/tv/1/1.mkv` path under a second job id
    // so we can verify that only the job whose file actually landed gets `download_dir`.
    let losing_job: JobId = "0190a6f2-0c3e-7d4b-8a1f-000000000002".parse().unwrap();
    let mut am_db = SqliteConnectOptions::new()
        .filename(dir.join("altmount.db"))
        .connect()
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO import_history (download_id, nzb_name, nzb_id, file_name, file_size, \
         virtual_path, category, completed_at) VALUES ($1, '2.nzb', 2, '1.mkv', 20380, \
         'complete/tv/1/1.mkv', 'tv', '2026-12-08 03:09:00')",
    )
    .bind(losing_job.0.to_string())
    .execute(&mut am_db)
    .await
    .unwrap();
    drop(am_db);

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let imported = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(imported.files, 8);
    assert!(
        imported
            .skipped
            .iter()
            .any(|(_, r)| r.contains("collides with another altmount file")),
        "{:?}",
        imported.skipped
    );
    // Only one of the two colliding source paths may be mapped in legacy_paths.
    let a = db.legacy_path("complete/tv/1/1.mkv").await.unwrap();
    let b = db.legacy_path("tv/1/1.mkv").await.unwrap();
    assert_ne!(a.is_some(), b.is_some(), "a={a:?} b={b:?}");
    // Neither job exclusively owns `/content/tv/1` (either both jobs have files there, or
    // untracked sibling files also sit in `/content/tv/1`), so neither claims `download_dir`.
    let hist = db.history().await.unwrap();
    assert_eq!(hist.len(), 2);
    let losing_entry = hist.iter().find(|(h, _)| h.id == losing_job).unwrap();
    let winning_entry = hist.iter().find(|(h, _)| h.id != losing_job).unwrap();
    assert_eq!(losing_entry.0.download_dir, None);
    assert_eq!(winning_entry.0.download_dir, None);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn resume_recovers_history_nzb_and_reports_unreadable_queued_nzb() {
    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;
    std::fs::remove_file(dir.join("metadata/tv/1/4.mkv.meta")).unwrap();
    std::fs::remove_file(dir.join("metadata/tv/3/11.mkv.meta")).unwrap();
    // Place a directory at `.nzbs/tv/3.nzb` so reading it fails with an I/O error
    // (EISDIR) even when tests run as root.
    std::fs::create_dir_all(dir.join(".nzbs/tv/3.nzb")).unwrap();

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let first = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(first.files, 8);
    assert_eq!(first.queued, 0);
    assert_eq!(first.retryable_failures, 1);
    assert_eq!(first.queue_omitted.len(), 1);
    assert!(first.queue_omitted[0].1.contains("could not be read"));

    // Simulate interruption before history was written, then fix the queued NZB and resume.
    let job_id: JobId = "0190a6f2-0c3e-7d4b-8a1f-000000000001".parse().unwrap();
    db.delete_history(&[job_id]).await.unwrap();
    std::fs::remove_dir(dir.join(".nzbs/tv/3.nzb")).unwrap();
    std::fs::write(dir.join(".nzbs/tv/3.nzb"), SAMPLE_NZB).unwrap();

    let second = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(second.files, 0);
    assert_eq!(second.history, 1);
    assert_eq!(second.queued, 1);
    assert_eq!(second.retryable_failures, 0);
    let hist = db.history().await.unwrap();
    assert_eq!(hist.len(), 1);
    let item1 = db
        .item_by_path("/content/tv/1/1.mkv")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hist[0].0.nzb_blob, item1.nzb_blob);
    assert!(hist[0].0.nzb_blob.is_some());

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_pending_job_reusing_a_history_id_gets_its_own_id() {
    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;
    std::fs::remove_file(dir.join("metadata/tv/1/4.mkv.meta")).unwrap();
    std::fs::remove_file(dir.join("metadata/tv/3/11.mkv.meta")).unwrap();
    std::fs::create_dir_all(dir.join(".nzbs/tv")).unwrap();
    std::fs::write(dir.join(".nzbs/tv/3.nzb"), SAMPLE_NZB).unwrap();
    let history_job: JobId = "0190a6f2-0c3e-7d4b-8a1f-000000000001".parse().unwrap();
    let mut am_db = SqliteConnectOptions::new()
        .filename(dir.join("altmount.db"))
        .connect()
        .await
        .unwrap();
    sqlx::query("UPDATE import_queue SET download_id = $1 WHERE status = 'pending'")
        .bind(history_job.0.to_string())
        .execute(&mut am_db)
        .await
        .unwrap();
    drop(am_db);

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let imported = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(imported.history, 1);
    assert_eq!(imported.queued, 1);
    assert_eq!(imported.retryable_failures, 0);
    let queue = db.queue().await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_ne!(queue[0].id, history_job);
    assert!(db.history_ids(false).await.unwrap().contains(&history_job));

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn provider_error_keeps_probe_file_retryable_while_committing_independent_files() {
    let plain = Corpus::generate(1, 5, ARTICLE).data[..5 * ARTICLE - 100].to_vec();
    let vol1 = Corpus::generate(2, 3, ARTICLE).data[..3 * ARTICLE - 10].to_vec();
    let vol2 = Corpus::generate(3, 4, ARTICLE).data[..4 * ARTICLE - 20].to_vec();
    let dir = install().await;

    // Keep a local listener bound for the whole test that immediately closes every
    // accepted connection so the NNTP client gets a provider-side error without freeing a port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = listener.local_addr().unwrap().port();
    let drop_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let endpoint = Endpoint::new(
        "127.0.0.1",
        dead_port,
        TlsMode::Plain,
        None,
        Duration::from_secs(2),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        },
        Downloads::new(32),
    )
    .unwrap();
    let dead_client = Client::new([Provider {
        pool,
        key: String::new(),
        name: "down".to_owned(),
        priority: 0,
        backbone: None,
    }]);

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    let first = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &dead_client)
        .await
        .unwrap();
    // Independent offline files committed; the 2 probe files failed at the provider and
    // stayed retryable (with history deferred until they can land).
    drop_task.abort();
    assert_eq!(first.files, 8);
    assert_eq!(first.retryable_failures, 2);
    assert_eq!(first.history, 0);

    // Restore the provider and retry: the 2 blocked files import and history finishes.
    let server = LoopbackServer::start(
        [
            post("plain", "1.bin", &plain, ARTICLE),
            post("vol1", "2.bin", &vol1, ARTICLE),
            post("vol2", "3.bin", &vol2, ARTICLE),
        ]
        .concat(),
    )
    .await
    .unwrap();
    let live_client = loopback_client(&server);
    let second = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &live_client)
        .await
        .unwrap();
    assert_eq!(second.files, 2);
    assert_eq!(second.retryable_failures, 0);
    assert_eq!(second.history, 1);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn default_temp_queue_blocks_without_mount_and_imports_gzip_nzbs_with_queue_dir() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;
    std::fs::remove_file(dir.join("metadata/tv/1/4.mkv.meta")).unwrap();
    std::fs::remove_file(dir.join("metadata/tv/3/11.mkv.meta")).unwrap();

    // Stage altmount's default `/tmp/.altmount-queue/3.nzb` as gzip-compressed XML,
    // plus a second queued job colliding on the same non-UUID download_id.
    let qdir = std::env::temp_dir().join(format!("infinidysk-am-qdir-{}", ItemId::new()));
    std::fs::create_dir_all(&qdir).unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(SAMPLE_NZB).unwrap();
    let gz_bytes = gz.finish().unwrap();
    assert_eq!(&gz_bytes[..2], &[0x1f, 0x8b]);
    std::fs::write(qdir.join("3.nzb"), &gz_bytes).unwrap();
    std::fs::write(qdir.join("4.nzb"), SAMPLE_NZB).unwrap();

    let mut am_db = SqliteConnectOptions::new()
        .filename(dir.join("altmount.db"))
        .connect()
        .await
        .unwrap();
    sqlx::query(
        "UPDATE import_queue SET nzb_path = '/tmp/.altmount-queue/3.nzb', \
         download_id = 'custom-arr-queue-id' WHERE status = 'pending'",
    )
    .execute(&mut am_db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO import_queue (download_id, nzb_path, status, category, priority, file_size) \
         VALUES ('custom-arr-queue-id', '/tmp/.altmount-queue/4.nzb', 'pending', 'tv', 2, 4096)",
    )
    .execute(&mut am_db)
    .await
    .unwrap();
    drop(am_db);

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();

    // Without queue_dir, pending jobs in `/tmp/.altmount-queue/` block completion with guidance.
    let blocked = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(blocked.queued, 0);
    assert_eq!(blocked.retryable_failures, 2);
    assert!(
        blocked
            .queue_omitted
            .iter()
            .all(|(_, r)| r.contains("INFINIDYSK_IMPORT_QUEUE_DIR")),
        "{:?}",
        blocked.queue_omitted
    );

    // With queue_dir mounted, both jobs import cleanly; gzipped 3.nzb is stored as decoded XML
    // and its non-UUID download_id is preserved in legacy_job_ids.
    let resumed = apply_with_queue_dir(
        &dir,
        Path::new(DEFAULT_SEEN_AS),
        Some(&qdir),
        &db,
        &client,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(resumed.queued, 2);
    assert_eq!(resumed.retryable_failures, 0);
    let queue = db.queue().await.unwrap();
    assert_eq!(queue.len(), 2);
    let job3 = queue.iter().find(|j| j.file_name == "3.nzb").unwrap();
    let decoded = blob::decode_nzb(&db.blob(job3.nzb_blob).await.unwrap().unwrap()).unwrap();
    assert_eq!(decoded, SAMPLE_NZB);
    assert!(job3.content_hash.is_some());
    assert_eq!(
        db.legacy_job_id_by_external("custom-arr-queue-id")
            .await
            .unwrap(),
        Some(job3.id)
    );

    // A third run is idempotent and skips both jobs cleanly without PK collision.
    let third = apply_with_queue_dir(
        &dir,
        Path::new(DEFAULT_SEEN_AS),
        Some(&qdir),
        &db,
        &client,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(third.queued, 0);
    assert_eq!(third.retryable_failures, 0);

    std::fs::remove_dir_all(qdir).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn history_exclusivity_canonical_grouping_and_quota_stats_hold() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    let server = LoopbackServer::start(Vec::new()).await.unwrap();
    let client = loopback_client(&server);
    let dir = install().await;
    std::fs::remove_file(dir.join("metadata/tv/1/4.mkv.meta")).unwrap();
    std::fs::remove_file(dir.join("metadata/tv/3/11.mkv.meta")).unwrap();
    // Create a gzipped v1 source NZB at `/config/.nzbs/tv/1.nzb` (or verify source NZB decode)
    // and add a readable queued NZB.
    std::fs::write(dir.join(".nzbs/tv/3.nzb"), SAMPLE_NZB).unwrap();

    // Put two separate jobs (`job-a`, `job-b`) whose files both live in `tv/1/` (`1.mkv` and
    // `2.mkv`) AND add a `SABnzbd_nzo_`-prefixed duplicate of job 1's UUID to verify canonical
    // grouping, plus active and expired provider quota counters in `system_stats`.
    let mut am_db = SqliteConnectOptions::new()
        .filename(dir.join("altmount.db"))
        .connect()
        .await
        .unwrap();
    sqlx::query("DELETE FROM import_history")
        .execute(&mut am_db)
        .await
        .unwrap();
    let shared_uuid = "0190a6f2-0c3e-7d4b-8a1f-000000000010";
    sqlx::query(
        "INSERT INTO import_history (download_id, nzb_name, nzb_id, file_name, file_size, \
         virtual_path, category, completed_at) VALUES \
         ($1, 'a.nzb', 1, '1.mkv', 100, 'tv/1/1.mkv', 'tv', '2026-12-08 03:08:00'), \
         ($2, 'a.nzb', 1, '5.mkv', 200, 'tv/1/5.mkv', 'tv', '2026-12-08 03:09:00'), \
         ('non-uuid-job-b', 'b.nzb', 2, '2.mkv', 300, 'tv/1/2.mkv', 'tv', '2026-12-08 03:10:00')",
    )
    .bind(shared_uuid)
    .bind(format!("SABnzbd_nzo_{shared_uuid}"))
    .execute(&mut am_db)
    .await
    .unwrap();
    let future_ns = i64::try_from(i128::from(now_ms() + 86_400_000) * 1_000_000).unwrap();
    sqlx::query(
        "INSERT OR REPLACE INTO system_stats (key, value) VALUES \
         ('quota_used:1', 42000000000), ('quota_reset_at:1', $1)",
    )
    .bind(future_ns)
    .execute(&mut am_db)
    .await
    .unwrap();
    drop(am_db);

    // Check read_settings carries over provider quota_used from system_stats.
    let settings = read_settings(&dir, Path::new(DEFAULT_SEEN_AS))
        .await
        .unwrap();
    assert_eq!(settings.provider_quota_used, [42_000_000_000]);
    assert_eq!(settings.model_providers()[0].quota_used, 42_000_000_000);

    // Check gzip decompression on a v1 source_nzb_path too (and unreadable source NZB deferral).
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(SAMPLE_NZB).unwrap();
    let gz_bytes = gz.finish().unwrap();
    std::fs::create_dir_all(dir.join(".nzbs/v1")).unwrap();
    std::fs::create_dir_all(dir.join(".nzbs/v1/src.nzb")).unwrap(); // EISDIR on first pass
    // Build a v1 .meta pointing source_nzb_path (tag 2) at `/config/.nzbs/v1/src.nzb`.
    let mut v1_meta = encode_v1_meta(
        ARTICLE as u64,
        &[("plain-0@loopback", ARTICLE as u64, 0, (ARTICLE - 1) as u64)],
    );
    let src_str = b"/config/.nzbs/v1/src.nzb";
    v1_meta.push((2 << 3) | 2);
    v1_meta.push(u8::try_from(src_str.len()).unwrap());
    v1_meta.extend_from_slice(src_str);
    std::fs::create_dir_all(dir.join("metadata/tv/v1src")).unwrap();
    std::fs::write(dir.join("metadata/tv/v1src/9.mkv.meta"), &v1_meta).unwrap();

    // Also give `/tv/v1src/9.mkv` its own exclusive release folder history row so we test
    // both the positive (exclusive ownership) and negative (shared folder) cases.
    let exclusive_uuid = "0190a6f2-0c3e-7d4b-8a1f-000000000099";
    let mut am_db2 = SqliteConnectOptions::new()
        .filename(dir.join("altmount.db"))
        .connect()
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO import_history (download_id, nzb_name, nzb_id, file_name, file_size, \
         virtual_path, category, completed_at) VALUES ($1, '9.nzb', NULL, '9.mkv', 4096, \
         '/tv/v1src/9.mkv', 'tv', '2026-12-08 03:11:00')",
    )
    .bind(exclusive_uuid)
    .execute(&mut am_db2)
    .await
    .unwrap();
    drop(am_db2);

    let db = Db::connect(&format!(
        "sqlite:{}",
        dir.join("infinidysk.sqlite").display()
    ))
    .await
    .unwrap();
    // Pass 1: unreadable v1 source NZB defers 9.mkv without committing it to legacy_paths.
    let p1 = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(p1.retryable_failures, 1);
    assert_eq!(db.legacy_path("tv/v1src/9.mkv").await.unwrap(), None);

    // Pass 2: replace directory with gzipped NZB; 9.mkv commits with decoded XML NZB blob,
    // canonical history rows merge cleanly, neither job claims shared `/content/tv/1`, and
    // the exclusive job claims `/content/tv/v1src`.
    std::fs::remove_dir(dir.join(".nzbs/v1/src.nzb")).unwrap();
    std::fs::write(dir.join(".nzbs/v1/src.nzb"), &gz_bytes).unwrap();
    let p2 = apply(&dir, Path::new(DEFAULT_SEEN_AS), &db, &client)
        .await
        .unwrap();
    assert_eq!(p2.retryable_failures, 0);
    assert_eq!(p2.files, 1);
    assert_eq!(p2.history, 3);

    let item9 = db
        .item_by_path("/content/tv/v1src/9.mkv")
        .await
        .unwrap()
        .unwrap();
    let dir9 = db.item_by_path("/content/tv/v1src").await.unwrap().unwrap();
    let decoded9 =
        blob::decode_nzb(&db.blob(item9.nzb_blob.unwrap()).await.unwrap().unwrap()).unwrap();
    assert_eq!(decoded9, SAMPLE_NZB);

    let hist = db.history().await.unwrap();
    assert_eq!(hist.len(), 3);
    let exclusive_id: JobId = exclusive_uuid.parse().unwrap();
    let exclusive_row = hist.iter().find(|(h, _)| h.id == exclusive_id).unwrap();
    assert_eq!(exclusive_row.0.download_dir, Some(dir9.id));
    // Neither shared job exclusively owns `/content/tv/1`, so both have download_dir == None.
    assert!(
        hist.iter()
            .filter(|(h, _)| h.id != exclusive_id)
            .all(|(h, _)| h.download_dir.is_none()),
        "{hist:?}"
    );
    let job_a: JobId = shared_uuid.parse().unwrap();
    let row_a = hist.iter().find(|(h, _)| h.id == job_a).unwrap();
    assert_eq!(row_a.0.total_bytes, 300);
    assert_eq!(
        db.legacy_job_id_by_external(&format!("SABnzbd_nzo_{shared_uuid}"))
            .await
            .unwrap(),
        Some(job_a)
    );
    assert!(
        db.legacy_job_id_by_external("non-uuid-job-b")
            .await
            .unwrap()
            .is_some()
    );

    std::fs::remove_dir_all(dir).unwrap();
}
