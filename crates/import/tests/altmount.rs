//! The altmount survey and conversion over fixtures altmount's own writer produced
//! (`tests/fixtures/altmount`), read back through the VFS from a loopback NNTP server.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, blob};
use infinidysk_db::{Db, Item};
use infinidysk_import::altmount::{
    DEFAULT_SEEN_AS, File, Format, Outcome, Paths, Skip, Walk, survey,
};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{Budget, Cache};
use infinidysk_testkit::{Corpus, LoopbackServer, post};
use infinidysk_vfs::{Delivery, Node, Origin, Vfs};
use sqlx::ConnectOptions as _;
use sqlx::sqlite::SqliteConnectOptions;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const ARTICLE: usize = 4096;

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
