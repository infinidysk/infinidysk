//! Queue → import → `/content` against a loopback NNTP server.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinidysk_core::{FileMeta, ItemId, blob, media};
use infinidysk_db::{Db, Handoff, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::import::{self, Inspection};
use infinidysk_queue::service::SubmissionName;
use infinidysk_queue::{HandoffJob, HandoffWriter, Queue, Submission, Written};
use infinidysk_stream::Fault;
use infinidysk_testkit::{Article, LoopbackServer, placed, post};
use simd_yenc::crc32;

#[path = "import/adjacent.rs"]
mod adjacent;
#[path = "import/downloads.rs"]
mod downloads;

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(format!("{}/../{path}", env!("CARGO_MANIFEST_DIR"))).expect("fixture exists")
}

/// `len` bytes of `fill` behind a Matroska signature.
fn mkv(len: usize, fill: u8) -> Vec<u8> {
    let mut data = vec![fill; len];
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    data
}

#[path = "support/sevenzip.rs"]
mod archive_fixture;
use archive_fixture::sevenzip;

/// The bytes a multipart file maps to inside the single posted `volume`.
fn read_parts(meta: &FileMeta, volume: &[u8]) -> Vec<u8> {
    let FileMeta::Multipart(m) = meta else {
        panic!("archive members are multipart")
    };
    m.parts
        .iter()
        .flat_map(|p| {
            let covered: u64 = p.segments.items.iter().map(|s| u64::from(s.size)).sum();
            assert!(p.offset <= p.data.start && p.offset + covered >= p.data.end);
            let range =
                usize::try_from(p.data.start).unwrap()..usize::try_from(p.data.end).unwrap();
            volume[range].to_vec()
        })
        .collect()
}

/// One NZB `<file>` per posted `(subject, articles, file length, article size)`, `bytes`
/// padded like yEnc overhead.
fn nzb(files: &[(&str, &[Article], usize, usize)]) -> Vec<u8> {
    nzb_segments(files.iter().map(|&(subject, articles, len, size)| {
        let segments = articles.iter().enumerate().map(move |(i, a)| {
            let payload = size.min(len - i * size);
            (a, payload + payload / 50 + 1)
        });
        (subject, segments)
    }))
}

/// Explicit segment sizes for uneven posts and repeated NZB entries.
fn nzb_segments<'a, S: IntoIterator<Item = (&'a Article, usize)>>(
    files: impl IntoIterator<Item = (&'a str, S)>,
) -> Vec<u8> {
    let mut xml = String::from("<?xml version=\"1.0\"?>\n<nzb>\n");
    for (subject, segments) in files {
        write!(
            xml,
            "<file poster=\"p\" date=\"0\" subject=\"{subject}\"><groups><group>a.b</group></groups><segments>"
        )
        .unwrap();
        for (i, (a, bytes)) in segments.into_iter().enumerate() {
            let id = &a.message_id;
            write!(
                xml,
                "<segment bytes=\"{bytes}\" number=\"{}\">{id}</segment>",
                i + 1
            )
            .unwrap();
        }
        xml.push_str("</segments></file>\n");
    }
    xml.push_str("</nzb>\n");
    xml.into_bytes()
}

async fn setup(articles: Vec<Article>) -> (LoopbackServer, TestQueue) {
    setup_on(LoopbackServer::start(articles).await.unwrap()).await
}

async fn setup_on(server: LoopbackServer) -> (LoopbackServer, TestQueue) {
    let queue = queue_on(&[&server]).await;
    (server, queue)
}

/// A test queue and the temp folder that holds its SQLite database. Dropping it removes the
/// folder with the database and its `-wal` and `-shm` files, also when the test panics.
struct TestQueue {
    // Declared first so the queue drops before its folder is removed.
    queue: Queue,
    dir: tempfile::TempDir,
}

impl std::ops::Deref for TestQueue {
    type Target = Queue;

    fn deref(&self) -> &Queue {
        &self.queue
    }
}

impl TestQueue {
    /// The queue in an `Arc` for a worker task, and the folder to keep until the test ends.
    fn into_shared(self) -> (Arc<Queue>, tempfile::TempDir) {
        (Arc::new(self.queue), self.dir)
    }

    /// The queue's database, for a helper that returns it after the queue is gone.
    fn into_db(self) -> TestDb {
        TestDb {
            db: self.queue.db().clone(),
            _dir: self.dir,
        }
    }
}

/// A test queue's database and the temp folder that holds it, removed when this drops.
struct TestDb {
    // Declared first so the pool drops before its folder is removed.
    db: Db,
    _dir: tempfile::TempDir,
}

impl std::ops::Deref for TestDb {
    type Target = Db;

    fn deref(&self) -> &Db {
        &self.db
    }
}

/// A new temp folder for one test database. [`db_path`] names the file inside it.
fn temp_db_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("infinidysk-queue-")
        .tempdir()
        .expect("the temp folder is writable")
}

fn db_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("queue.sqlite")
}

/// A queue whose providers are `servers`, tried in order.
async fn queue_on(servers: &[&LoopbackServer]) -> TestQueue {
    let dir = temp_db_dir();
    let queue = queue_at(servers, &db_path(&dir)).await;
    TestQueue { queue, dir }
}

/// [`queue_on`] with its SQLite database at `path`.
async fn queue_at(servers: &[&LoopbackServer], path: &std::path::Path) -> Queue {
    // Background work leaves one slot for playback; four remain for imports.
    queue_sized(servers, path, 5).await
}

/// [`queue_at`] with `max_connections` per provider.
async fn queue_sized(
    servers: &[&LoopbackServer],
    path: &std::path::Path,
    max_connections: usize,
) -> Queue {
    queue_budgeted(servers, path, max_connections, 32).await.0
}

/// [`queue_sized`] with `permits` download slots per provider, and its client.
async fn queue_budgeted(
    servers: &[&LoopbackServer],
    path: &std::path::Path,
    max_connections: usize,
    permits: usize,
) -> (Queue, Arc<Client>) {
    let config = PoolConfig {
        max_connections,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Client::new(servers.iter().zip(0..).map(|(server, priority)| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        Provider {
            pool: Pool::new(endpoint, config, Downloads::new(permits)).unwrap(),
            key: format!("p{priority}"),
            name: String::new(),
            priority,
            backbone: None,
        }
    }));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let client = Arc::new(client);
    (Queue::new(db, Arc::clone(&client)), client)
}

async fn run(queue: &Queue, db: &Db, xml: &[u8]) -> infinidysk_db::HistoryEntry {
    run_as(queue, db, "job.nzb", xml).await
}

/// [`run`] with the NZB submitted as `file_name`.
async fn run_as(
    queue: &Queue,
    db: &Db,
    file_name: &str,
    xml: &[u8],
) -> infinidysk_db::HistoryEntry {
    let job = Submission {
        file_name,
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, xml).await.unwrap();
    assert!(queue.process_next().await);
    db.history_entry(id).await.unwrap().unwrap()
}

async fn meta(db: &Db, path: &str) -> Option<FileMeta> {
    let item = db.item_by_path(path).await.unwrap()?;
    let raw = db.blob(item.meta_blob.unwrap()).await.unwrap().unwrap();
    Some(blob::decode_meta(&raw).unwrap())
}

#[tokio::test]
async fn published_metadata_is_ready_for_open_and_expires_on_update() {
    use tokio::io::AsyncReadExt as _;

    let data = mkv(4000, 1);
    let articles = post("c", "clip.mkv", &data, 1000);
    let xml = nzb(&[("clip.mkv", &articles, data.len(), 1000)]);
    let (server, queue) = setup(articles).await;
    let db = queue.db();
    let vfs = Arc::new(vfs_over(&[&server], db));
    queue.set_metadata_sink({
        let vfs = Arc::clone(&vfs);
        move |id, epoch, meta| vfs.cache_import(id, epoch, meta)
    });
    assert_eq!(run(&queue, db, &xml).await.status, JobStatus::Completed);
    assert_eq!(vfs.meta_cache_stats().items, 1);

    let path = "/content/tv/job/job.mkv";
    let (_, mut reader) = open(&vfs, path).await;
    let mut read = Vec::new();
    reader.read_to_end(&mut read).await.unwrap();
    assert_eq!(read, data);

    let item = db.item_by_path(path).await.unwrap().unwrap();
    let id = item.meta_blob.unwrap();
    let epoch = db.blob_epoch();
    let original = meta(db, path).await.unwrap();
    db.update_blob(id, b"invalid").await.unwrap();
    // A delayed import notification cannot restore a stale layout.
    vfs.cache_import(id, epoch, original);
    assert!(matches!(
        vfs.open_analysis(&item).await,
        Err(infinidysk_vfs::Error::Blob(blob::Error::Header))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_rar_volumes_become_one_member() {
    let mut articles = Vec::new();
    let mut files = Vec::new();
    for i in 1..=3 {
        let name = format!("x.part0{i}.rar");
        let vol = fixture(&format!(
            "archive/tests/fixtures/Rar5.multi.none.part0{i}.rar"
        ));
        files.push((
            name.clone(),
            post(&format!("r{i}"), &name, &vol, 16 << 10),
            vol.len(),
        ));
    }
    for (_, a, _) in &files {
        articles.extend(a.iter().cloned());
    }
    let xml = nzb(&files
        .iter()
        .map(|(n, a, len)| (n.as_str(), a.as_slice(), *len, 16 << 10))
        .collect::<Vec<_>>());
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Multipart(m)) = meta(&db, "/content/tv/job/stored.bin").await else {
        panic!("member imported as multipart")
    };
    let ranges: Vec<_> = m.parts.iter().map(|p| (p.data.start, p.data.end)).collect();
    assert_eq!(ranges, [(44, 100_044), (45, 100_045), (49, 100_049)]);
    for p in &m.parts {
        let covered: u64 = p.segments.items.iter().map(|s| u64::from(s.size)).sum();
        assert!(p.offset <= p.data.start && p.offset + covered >= p.data.end);
    }
}

fn vint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = u8::try_from(v & 0x7f).unwrap();
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// One member chunk inside a RAR5 volume.
struct Chunk<'a> {
    name: &'a str,
    total: u64,
    data: &'a [u8],
    split_before: bool,
    split_after: bool,
    /// Length of a service block (a recovery record) after the chunk; 0 for none.
    service: usize,
}

/// A stored RAR5 volume; `number` is zero-based.
fn rar5_volume(number: u32, last: bool, chunks: &[Chunk]) -> Vec<u8> {
    fn block(fields: &[u8]) -> Vec<u8> {
        let mut header = Vec::new();
        vint(fields.len() as u64, &mut header);
        header.extend_from_slice(fields);
        let mut out = crc32(0, &header).to_le_bytes().to_vec();
        out.extend(header);
        out
    }
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    let mut main = Vec::new();
    vint(1, &mut main);
    vint(0, &mut main);
    if number == 0 {
        vint(0x1, &mut main);
    } else {
        vint(0x3, &mut main);
        vint(u64::from(number), &mut main);
    }
    out.extend(block(&main));
    for c in chunks {
        let mut f = Vec::new();
        vint(2, &mut f);
        vint(
            0x2 | u64::from(c.split_before) << 3 | u64::from(c.split_after) << 4,
            &mut f,
        );
        vint(c.data.len() as u64, &mut f);
        // File flags, total size, attributes, stored, host OS, name.
        vint(0, &mut f);
        vint(c.total, &mut f);
        for _ in 0..3 {
            vint(0, &mut f);
        }
        vint(c.name.len() as u64, &mut f);
        f.extend_from_slice(c.name.as_bytes());
        out.extend(block(&f));
        out.extend_from_slice(c.data);
        if c.service > 0 {
            let mut s = Vec::new();
            vint(3, &mut s);
            vint(0x2, &mut s);
            vint(c.service as u64, &mut s);
            // File flags, size, attributes, stored, host OS, name.
            for _ in 0..5 {
                vint(0, &mut s);
            }
            vint(2, &mut s);
            s.extend_from_slice(b"RR");
            out.extend(block(&s));
            out.resize(out.len() + c.service, 0x5a);
        }
    }
    let mut end = Vec::new();
    vint(5, &mut end);
    vint(0, &mut end);
    vint(u64::from(!last), &mut end);
    out.extend(block(&end));
    out
}

/// `name` split evenly over `vols` RAR5 volumes.
fn rar5_set(name: &str, data: &[u8], vols: usize) -> Vec<Vec<u8>> {
    rar5_set_with(name, data, vols, 0)
}

/// [`rar5_set`] with a `service`-byte service block after each member chunk.
fn rar5_set_with(name: &str, data: &[u8], vols: usize, service: usize) -> Vec<Vec<u8>> {
    let parts: Vec<&[u8]> = data.chunks(data.len().div_ceil(vols)).collect();
    let n = parts.len();
    (0..n)
        .map(|i| {
            let chunk = Chunk {
                name,
                total: data.len() as u64,
                data: parts[i],
                split_before: i > 0,
                split_after: i + 1 < n,
                service,
            };
            rar5_volume(u32::try_from(i).unwrap(), i + 1 == n, &[chunk])
        })
        .collect()
}

/// Imports `vols` posted as one RAR set.
async fn import_rar(vols: &[Vec<u8>]) -> infinidysk_db::HistoryEntry {
    let named: Vec<_> = vols
        .iter()
        .enumerate()
        .map(|(i, v)| (format!("k3j9x0q2.part{:02}.rar", i + 1), v.clone()))
        .collect();
    import_files(&named).await
}

/// Imports `files` posted in this order as one release.
async fn import_files(files: &[(String, Vec<u8>)]) -> infinidysk_db::HistoryEntry {
    import_posted(files, 16 << 10).await.2
}

/// [`import_files`] in `article`-byte articles; file `i`'s message-ids start `v{i}-`.
async fn import_posted(
    files: &[(String, Vec<u8>)],
    article: usize,
) -> (LoopbackServer, TestDb, infinidysk_db::HistoryEntry) {
    let (xml, articles) = post_files(files, article);
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    (server, queue.into_db(), history)
}

fn post_files(files: &[(impl AsRef<str>, Vec<u8>)], article: usize) -> (Vec<u8>, Vec<Article>) {
    let posted: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(i, (name, v))| {
            let name = name.as_ref();
            (name, post(&format!("v{i}"), name, v, article), v.len())
        })
        .collect();
    let xml = nzb(&posted
        .iter()
        .map(|(n, a, len)| (*n, a.as_slice(), *len, article))
        .collect::<Vec<_>>());
    let articles = posted.into_iter().flat_map(|(_, a, _)| a).collect();
    (xml, articles)
}

#[tokio::test(flavor = "multi_thread")]
async fn archive_volumes_with_service_blocks_import_without_fetching_an_article_twice() {
    // A recovery record after each member chunk: (its size, articles per volume). 100 KB
    // ends the last article, starting further from its end than the bytes kept at least;
    // 300 KB starts in a middle article.
    const ARTICLE: usize = 250_000;
    let video = mkv(1_200_000, 5);
    for (service, articles) in [(100_000, 2), (300_000, 3)] {
        let files: Vec<_> = rar5_set_with("Clip.mkv", &video, 4, service)
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("q{i}x7k2m9p4w"), v))
            .collect();
        assert!(
            files
                .iter()
                .all(|(_, v)| v.len().div_ceil(ARTICLE) == articles)
        );
        let (server, db, history) = import_posted(&files, ARTICLE).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        assert!(meta(&db, "/content/tv/job/job.mkv").await.is_some());
        // First and last article of each volume for layout verification; only the final
        // volume (`split_after == false`) scans past its member into a middle-article
        // recovery record (300 KB).
        let expected = 4 * 2 + usize::from(articles > 2);
        assert_eq!(server.body_commands(), expected, "{service}-byte records");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn archive_volumes_import_from_the_articles_read_for_their_headers() {
    // Three articles per volume, each longer than the ends an import keeps of it.
    const ARTICLE: usize = 100_000;
    let video = mkv(1_200_000, 5);
    let rar: Vec<_> = rar5_set("Clip.mkv", &video, 4)
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("q{i}x7k2m9p4w"), v))
        .collect();
    let archive = sevenzip(&[("Clip.mkv", &video)]);
    let sevenzip: Vec<_> = archive
        .chunks(archive.len().div_ceil(4))
        .enumerate()
        .map(|(i, v)| (format!("x.7z.{:03}", i + 1), v.to_vec()))
        .collect();
    // BODY requests as when whole articles were kept: the first and last article of each
    // volume, and one more for 7z.
    for (files, bodies) in [(rar, 8), (sevenzip, 9)] {
        let (server, db, history) = import_posted(&files, ARTICLE).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let Some(FileMeta::Multipart(m)) = meta(&db, "/content/tv/job/job.mkv").await else {
            panic!("member imported as multipart")
        };
        let read: Vec<u8> = m
            .parts
            .iter()
            .flat_map(|p| {
                let id = &p.segments.items[0].id;
                let (volume, _) = id[1..].split_once('-').unwrap();
                let volume = &files[volume.parse::<usize>().unwrap()].1;
                volume[usize::try_from(p.data.start).unwrap()..usize::try_from(p.data.end).unwrap()]
                    .to_vec()
            })
            .collect();
        assert!(read == video, "{} volumes map the member", files.len());
        assert_eq!(server.body_commands(), bodies, "{}", files[0].0);
    }
}

fn obfuscated_rar5(video: &[u8]) -> Vec<(String, Vec<u8>)> {
    rar5_set("Clip.mkv", video, 3)
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("q{i}x7k2m9p4w"), v))
        .collect()
}

/// Three volumes of eight articles each. The NZB still lists the article withheld
/// from the provider, outside the default STAT sample.
fn without_middle_tail(files: &[(String, Vec<u8>)]) -> (Vec<u8>, Vec<Article>, Article) {
    let (xml, mut articles) = post_files(files, 100_000);
    assert_eq!(articles.len(), 24);
    let tail = articles.remove(15);
    assert_eq!(tail.message_id, "v1-7@loopback");
    (xml, articles, tail)
}

fn corrupt_crc(article: &mut Article) {
    let wire = &mut article.wire;
    let at = wire.windows(7).rposition(|w| w == b"pcrc32=").unwrap() + 7;
    wire[at] = if wire[at] == b'0' { b'1' } else { b'0' };
}

#[tokio::test]
async fn missing_or_corrupt_volume_tails_used_by_media_fail_before_sampling() {
    let video = noisy_mkv(1025, 3 * 795_000);
    let split = |name: &str, data: &[u8]| {
        data.chunks(data.len().div_ceil(3))
            .enumerate()
            .map(|(i, part)| (format!("{name}.{:03}", i + 1), part.to_vec()))
            .collect::<Vec<_>>()
    };
    for files in [
        obfuscated_rar5(&video),
        split("Clip.mkv", &video),
        split("x.7z", &sevenzip(&[("Clip.mkv", &video)])),
    ] {
        let (xml, articles, mut tail) = without_middle_tail(&files);
        corrupt_crc(&mut tail);
        // STAT would still find the corrupt article, even at 100%.
        for (corrupt, percent) in [(false, 5), (true, 5), (true, 100)] {
            let mut hosted = articles.clone();
            if corrupt {
                hosted.push(tail.clone());
            }
            let (server, queue) = setup(hosted).await;
            queue.update_rules(|r| r.check_percent = percent);
            let history = run(&queue, queue.db(), &xml).await;
            let case = format!("{} corrupt={corrupt} percent={percent}", files[0].0);
            assert_eq!(history.status, JobStatus::Failed, "{case}");
            assert!(
                history
                    .fail_message
                    .unwrap()
                    .starts_with("Missing articles: job.mkv"),
                "{case}"
            );
            assert_eq!(server.body_commands(), 6, "{case}");
            assert_eq!(server.body_counts()[&tail.message_id], 1, "{case}");
            assert_eq!(server.stat_commands(), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_missing_volume_tail_can_hold_closing_bytes_but_no_media() {
    // The middle volume has a 44-byte prefix and an 8-byte end header. Move
    // the end of the member from the article boundary to one byte past it.
    for (overlap, gap, swap) in [
        (0, false, false),
        (1, false, false),
        (0, true, false),
        (1, true, false),
        (0, false, true),
        (1, false, true),
    ] {
        let video = noisy_mkv(1025, 3 * (700_000 - 44 + overlap));
        let files = obfuscated_rar5(&video);
        assert_eq!(files[1].1.len(), 700_008 + overlap);
        let (mut xml, mut articles, _) = without_middle_tail(&files);
        if swap {
            // A disputed number reveals a swap. Prove the prefix before
            // allowing the unreadable tail to supply only closing bytes.
            let (left, right) = articles.split_at_mut(10);
            std::mem::swap(&mut left[9].wire, &mut right[0].wire);
            xml = String::from_utf8(xml).unwrap()
                .replace("v1-1@loopback</segment>",
                    r#"v1-1@loopback</segment><segment number="2" bytes="500">discarded@test</segment>"#)
                .into_bytes();
        }
        if gap {
            xml = String::from_utf8(xml)
                .unwrap()
                .replace(r#"number="8">v1-7@"#, r#"number="9">v1-7@"#)
                .into_bytes();
        }
        let (server, queue) = setup(articles).await;
        let history = run(&queue, queue.db(), &xml).await;
        if overlap == 0 {
            assert_eq!(history.status, JobStatus::Completed);
            let (read, faults) = read_clip(&server, queue.db()).await;
            assert!(faults.is_empty(), "{faults:?}");
            assert!(read == video);
        } else {
            assert_eq!(history.status, JobStatus::Failed);
            assert!(
                history
                    .fail_message
                    .unwrap()
                    .starts_with("Missing articles: job.mkv")
            );
        }
    }
}

#[tokio::test]
async fn a_second_provider_can_supply_a_missing_volume_tail() {
    use tokio::io::AsyncReadExt as _;

    let video = noisy_mkv(1025, 3 * 795_000);
    let (xml, articles, tail) = without_middle_tail(&obfuscated_rar5(&video));
    let primary = LoopbackServer::start(articles).await.unwrap();
    let backup = LoopbackServer::start([tail]).await.unwrap();
    let servers = [&primary, &backup];
    let queue = queue_on(&servers).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(history.status, JobStatus::Completed);
    assert_eq!(primary.body_commands(), 6);
    assert_eq!(backup.body_commands(), 1);
    let vfs = vfs_over(&servers, queue.db());
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut read = Vec::new();
    reader.read_to_end(&mut read).await.unwrap();
    assert!(read == video);
}

#[tokio::test]
async fn a_missing_volume_tail_used_by_media_waits_for_par2() {
    let video = noisy_mkv(1025, 3 * 795_000);
    let (xml, articles, _) = without_middle_tail(&obfuscated_rar5(&video));
    let (server, queue) = setup(articles).await;
    queue.enable_par2();
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, &xml).await.unwrap();
    assert!(queue.process_next().await);
    let db = queue.db();
    assert!(db.history_entry(id).await.unwrap().is_none());
    let queued = db.queue().await.unwrap();
    assert_eq!(queued.len(), 1);
    assert!(
        queued[0]
            .last_error
            .as_deref()
            .unwrap()
            .starts_with("Waiting for PAR2 repair: Missing articles: job.mkv")
    );
    let repair = db
        .par2_result(infinidysk_db::repair::Owner::Queue(id), false)
        .await
        .unwrap()
        .unwrap();
    assert!(repair.pending());
    assert_eq!(server.body_commands(), 6);
    assert_eq!(server.stat_commands(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn obfuscated_rar_sets_listed_out_of_order_import() {
    let a = rar5_set("Clip.A.mkv", &mkv(40_000, 5), 3);
    let b = rar5_set("Clip.B.mkv", &mkv(40_000, 6), 3);
    let order = [(&b, 2), (&a, 1), (&b, 0), (&a, 2), (&a, 0), (&b, 1)];
    let files: Vec<_> = order
        .iter()
        .enumerate()
        .map(|(i, (set, v))| (format!("q{i}x7k2m9p4w"), set[*v].clone()))
        .collect();
    let history = import_files(&files).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_incomplete_non_media_rar_member_is_left_out() {
    let media = rar5_set("Clip.mkv", &mkv(40_000, 5), 2);
    let other = [7u8; 5000];
    for (split_before, split_after) in [(true, false), (false, true)] {
        let mut vols = media.clone();
        vols.push(rar5_volume(
            2,
            true,
            &[Chunk {
                name: "other.bin",
                total: 15_000,
                data: &other,
                split_before,
                split_after,
                service: 0,
            }],
        ));
        let history = import_rar(&vols).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
    }
    let mut cut = rar5_set("Clip.mkv", &mkv(40_000, 5), 3);
    cut.pop();
    let history = import_rar(&cut).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("RAR volumes are missing")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rar_volumes_whose_posts_claim_wrong_sizes_import() {
    let vols = rar5_set("Clip.mkv", &mkv(100_000, 5), 3);
    let posted: Vec<_> = vols
        .iter()
        .enumerate()
        .map(|(v, data)| {
            let name = format!("k3j9x0q2.part{:02}.rar", v + 1);
            let mut articles = post(&format!("v{v}"), &name, data, 16 << 10);
            // A smaller file of more parts, different in every article; offsets stay right.
            for (i, a) in articles.iter_mut().enumerate() {
                let line = a.wire.iter().position(|&b| b == b'\n').unwrap();
                let claim = format!(
                    "=ybegin part={} total={} line=128 size={} name={name}\r\n",
                    i + 1,
                    40 + i,
                    5000 + 7 * i
                );
                a.wire.splice(..=line, claim.into_bytes());
            }
            (name, articles, data.len())
        })
        .collect();
    let all: Vec<Article> = posted.iter().flat_map(|(_, a, _)| a.clone()).collect();
    let import = |listed: Vec<(String, Vec<Article>, usize)>| {
        let all = all.clone();
        async move {
            let xml = nzb(&listed
                .iter()
                .map(|(n, a, len)| (n.as_str(), a.as_slice(), *len, 16 << 10))
                .collect::<Vec<_>>());
            let (_server, queue) = setup(all).await;
            let db = queue.db().clone();
            run(&queue, &db, &xml).await
        }
    };

    let history = import(posted.clone()).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );

    // Listing the last article twice adds nothing.
    let mut repeated = posted.clone();
    let again = repeated[1].1[2].clone();
    repeated[1].1.push(again);
    repeated[1].2 += 16 << 10;
    let history = import(repeated).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );

    // An NZB that leaves out the end of a volume is not taken for the whole volume.
    let mut cut = posted;
    cut[1].1.pop();
    let history = import(cut).await;
    assert_eq!(history.status, JobStatus::Failed);
}

/// Posts `data` as one file named `name` and imports it alone.
async fn import_one(
    name: &str,
    data: &[u8],
) -> (LoopbackServer, TestDb, infinidysk_db::HistoryEntry) {
    let articles = post("o", name, data, 16 << 10);
    let xml = nzb(&[(name, &articles, data.len(), 16 << 10)]);
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    (server, queue.into_db(), history)
}

#[tokio::test(flavor = "multi_thread")]
async fn rar_volumes_inside_a_7z_are_read_through_the_outer_segments() {
    let vols: Vec<Vec<u8>> = (1..=3)
        .map(|i| {
            fixture(&format!(
                "archive/tests/fixtures/Rar5.multi.none.part0{i}.rar"
            ))
        })
        .collect();
    let outer = sevenzip(&[
        ("sub/in.part01.rar", &vols[0]),
        ("sub/in.part02.rar", &vols[1]),
        ("sub/in.part03.rar", &vols[2]),
    ]);
    let (_server, db, history) = import_one("x.7z", &outer).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let meta = meta(&db, "/content/tv/job/sub/stored.bin").await.unwrap();
    let expected = [
        &vols[0][44..100_044],
        &vols[1][45..100_045],
        &vols[2][49..100_049],
    ]
    .concat();
    assert_eq!(read_parts(&meta, &outer), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn archives_open_three_levels_deep_and_compressed_inner_members_fail() {
    let clip = mkv(40_000, 7);
    let five = sevenzip(&[("Deep.Clip.mkv", &mkv(1000, 8))]);
    let four = sevenzip(&[("Layer.Five.7z", &five)]);
    let three = sevenzip(&[("Layer.Four.7z", &four)]);
    let two = sevenzip(&[("Shallow.Clip.mkv", &clip), ("Layer.Three.7z", &three)]);
    let one = sevenzip(&[("Layer.Two.7z", &two)]);
    let (_server, db, history) = import_one("Layer.One.7z", &one).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let clip_meta = meta(&db, "/content/tv/job/Shallow.Clip.mkv").await.unwrap();
    assert_eq!(read_parts(&clip_meta, &one), clip);
    let opaque = meta(&db, "/content/tv/job/Layer.Five.7z").await.unwrap();
    assert_eq!(read_parts(&opaque, &one), five);

    let lzma = fixture("archive/tests/fixtures/7Zip.LZMA.7z");
    let (_server, _db, history) = import_one("x.7z", &sevenzip(&[("in.7z", &lzma)])).await;
    assert_eq!(history.status, JobStatus::Failed);
    let message = history.fail_message.unwrap();
    assert!(
        message.contains("compressed 7z archives cannot be streamed"),
        "{message}"
    );
}

#[tokio::test]
async fn missing_obfuscated_data_waits_for_par2_instead_of_failing_empty() {
    missing_import(false).await;
}

#[tokio::test]
async fn repair_completed_during_a_failed_import_retries_the_job() {
    missing_import(true).await;
}

async fn missing_import(complete_during_import: bool) {
    let missing = post("missing-obfuscated", "obfuscated", &[1; 1000], 1000);
    let parity = fixture("par2/tests/fixtures/set.par2");
    let index = post("surviving-index", "set.par2", &parity, 32 << 10);
    let xml = nzb(&[
        ("obfuscated", &missing, 1000, 1000),
        ("set.par2", &index, parity.len(), 32 << 10),
    ]);
    let (server, queue) = setup(index).await;
    queue.enable_par2();
    let db = queue.db();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "input.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &xml,
        )
        .await
        .unwrap();
    if complete_during_import {
        let (arrived, release) = server.hold_article(&missing[0].message_id);
        let complete = async {
            tokio::time::timeout(Duration::from_secs(5), arrived)
                .await
                .unwrap()
                .unwrap();
            db.request_par2(infinidysk_db::repair::Owner::Queue(id), false, 0)
                .await
                .unwrap()
                .unwrap();
            let job = db.claim_par2(1).await.unwrap().unwrap();
            db.finish_par2(job.claim(), 3, "repaired", 0, 0, 2, None, 0)
                .await
                .unwrap();
            release.send(()).unwrap();
        };
        let (processed, ()) = tokio::join!(queue.process_next(), complete);
        assert!(processed);
    } else {
        assert!(queue.process_next().await);
    }
    assert!(
        db.history_entry(id).await.unwrap().is_none(),
        "repair must be requested before failure"
    );
    let queued = db.queue().await.unwrap();
    assert_eq!(queued.len(), 1);
    if complete_during_import {
        assert_eq!(
            queued[0].last_error.as_deref(),
            Some("PAR2 completed during the import.")
        );
    }
    let repair = db
        .par2_result(infinidysk_db::repair::Owner::Queue(id), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repair.state, if complete_during_import { 3 } else { 0 });
    // A finished repair needs no backoff; a pending one keeps it.
    let due = db.next_jobs(infinidysk_db::now_ms(), 10).await.unwrap();
    assert_eq!(due.iter().any(|j| j.id == id), complete_during_import);
}

/// How the repair a waiting import asked for ends.
#[derive(Clone, Copy, Debug)]
enum RepairEnd {
    Unavailable,
    Cancelled,
    Deferred,
}

#[tokio::test]
async fn a_waiting_import_continues_as_soon_as_its_repair_ends() {
    for end in [
        RepairEnd::Unavailable,
        RepairEnd::Cancelled,
        RepairEnd::Deferred,
    ] {
        repair_ends(end).await;
    }
}

async fn repair_ends(end: RepairEnd) {
    let missing = post("missing-obfuscated", "obfuscated", &[1; 1000], 1000);
    let parity = fixture("par2/tests/fixtures/set.par2");
    let index = post("surviving-index", "set.par2", &parity, 32 << 10);
    let xml = nzb(&[
        ("obfuscated", &missing, 1000, 1000),
        ("set.par2", &index, parity.len(), 32 << 10),
    ]);
    let (_server, queue) = setup(index).await;
    queue.enable_par2();
    let db = queue.db();
    // Four failed attempts put the next wait at 15 minutes.
    let job = infinidysk_db::QueueEntry {
        id: infinidysk_core::JobId::new(),
        created_at: 1,
        file_name: "input.nzb".into(),
        job_name: "input".into(),
        category: "tv".into(),
        priority: 0,
        post_processing: 0,
        nzb_blob: infinidysk_core::BlobId::new(),
        nzb_size: xml.len() as u64,
        total_bytes: 1000,
        paused: false,
        retry_at: None,
        attempts: 4,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&job, &blob::encode_nzb(&xml).unwrap())
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let parked = db.queue().await.unwrap()[0].retry_at.unwrap();
    assert!(parked - infinidysk_db::now_ms() > 14 * 60_000, "{end:?}");
    assert!(!queue.process_next().await, "{end:?}: parked");
    let repair = db
        .par2_result(infinidysk_db::repair::Owner::Queue(job.id), false)
        .await
        .unwrap()
        .unwrap();
    let now = infinidysk_db::now_ms();
    match end {
        RepairEnd::Cancelled => db.cancel_par2(repair.id, now).await.unwrap(),
        RepairEnd::Unavailable | RepairEnd::Deferred => {
            let claimed = db.claim_par2(now).await.unwrap().unwrap();
            assert_eq!(claimed.id, repair.id);
            let (state, retry) = match end {
                RepairEnd::Deferred => (4, Some(now + 6 * 3_600_000)),
                _ => (5, None),
            };
            db.finish_par2(claimed.claim(), state, "result", 0, 0, now, retry, 0)
                .await
                .unwrap();
        }
    }
    if matches!(end, RepairEnd::Deferred) {
        assert!(
            !queue.process_next().await,
            "a deferred repair keeps it waiting"
        );
        assert!(db.history_entry(job.id).await.unwrap().is_none());
        return;
    }
    assert!(queue.process_next().await, "{end:?}: due at once");
    let failed = db.history_entry(job.id).await.unwrap().unwrap();
    assert_eq!(failed.status, JobStatus::Failed, "{end:?}");
    let message = failed.fail_message.unwrap();
    assert!(
        message.starts_with("Missing articles: "),
        "{end:?}: {message}"
    );
}

#[tokio::test]
async fn compressed_archives_fail_without_starting_a_repair_download() {
    let data = fixture("archive/tests/fixtures/7Zip.LZMA.7z");
    let articles = post("compressed", "source.7z", &data, 7000);
    let xml = nzb(&[("source.7z", &articles, data.len(), 7000)]);
    let server = LoopbackServer::start(articles).await.unwrap();
    let queue = queue_on(&[&server]).await;
    let db = queue.db().clone();
    queue.enable_par2();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "input.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &xml,
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert_eq!(
        db.history_entry(id).await.unwrap().unwrap().status,
        JobStatus::Failed
    );
    assert!(
        db.par2_result(infinidysk_db::repair::Owner::Queue(id), false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(db.claim_par2(i64::MAX).await.unwrap().is_none());
}

#[tokio::test]
async fn category_rejections_fail_without_starting_a_repair_download() {
    let data = sevenzip(&[("BDMV/STREAM/00001.m2ts", &mkv(4096, 4))]);
    let articles = post("category-policy", "source.7z", &data, 7000);
    let xml = nzb(&[("source.7z", &articles, data.len(), 7000)]);
    let server = LoopbackServer::start(articles).await.unwrap();
    let queue = queue_on(&[&server]).await;
    let db = queue.db().clone();
    queue.update_rules(|rules| {
        rules.owners.insert("tv".into(), vec![media::Kind::Video]);
    });
    queue.enable_par2();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "input.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &xml,
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let history = db.history_entry(id).await.unwrap().unwrap();
    assert_eq!(history.status, JobStatus::Failed);
    assert_eq!(
        history.fail_message.as_deref(),
        Some("Full disc releases are not supported.")
    );
    assert!(
        db.par2_result(infinidysk_db::repair::Owner::Queue(id), false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(db.claim_par2(i64::MAX).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn par2_names_obfuscated_files() {
    check_par2_names(0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ambiguous_par2_sets_keep_file_names_but_do_not_authorize_omitted_reads() {
    check_par2_names(1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn conflicting_par2_file_descriptions_do_not_authorize_omitted_reads() {
    check_par2_names(2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_par2_copy_without_slice_checksums_keeps_the_set() {
    check_par2_names(3).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_par2_copy_without_a_main_packet_keeps_the_set() {
    check_par2_names(4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_par2_copy_without_a_main_packet_keeps_the_set() {
    check_par2_names(5).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_par2_copy_with_a_unicode_name_keeps_the_set() {
    check_par2_names(6).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unread_recovery_volume_of_another_set_leaves_the_set_unset() {
    check_par2_names(7).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prefix_matches_with_different_proofs_attach_none() {
    check_par2_names(8).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prefix_matches_with_different_names_keep_the_first_name_without_a_proof() {
    check_par2_names(9).await;
}

/// `ambiguity`: 0 one index, 1 a second set, 2 a conflicting copy, 3 a copy without
/// IFSC packets, 4 and 5 a copy without the Main packet listed after or before, 6 a copy
/// with an extra `UniFileN` packet, 7 a second set only in a recovery volume, 8 a second
/// set describing a different full-file hash, 9 a second set naming the file differently.
async fn check_par2_names(ambiguity: u8) {
    let data: Vec<u8> = (0..100_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let a = post("a", "0123abcdef", &data, 32 << 10);
    let par2 = fixture("par2/tests/fixtures/set.par2");
    let p = post("p", "x.par2", &par2, 32 << 10);
    let mut entries: Vec<(&str, &[Article], usize, usize)> = vec![
        ("0123abcdef", &a, data.len(), 32 << 10),
        ("\"x.par2\"", &p, par2.len(), 32 << 10),
    ];
    let mut other = par2.clone();
    if matches!(ambiguity, 3..=5) {
        let dropped: &[u8] = if ambiguity == 3 { b"IFSC" } else { b"Main" };
        let mut kept = Vec::new();
        let mut at = 0;
        while at < other.len() {
            let len = usize::try_from(u64::from_le_bytes(
                other[at + 8..at + 16].try_into().unwrap(),
            ))
            .unwrap();
            if !other[at + 56..at + 64].starts_with(dropped) {
                kept.extend_from_slice(&other[at..at + len]);
            }
            at += len;
        }
        assert!(
            kept.len() < other.len(),
            "the fixture has the dropped packets"
        );
        other = kept;
    }
    if ambiguity == 6 {
        let at = other
            .windows(16)
            .position(|w| w == b"PAR 2.0\0FileDesc")
            .unwrap()
            - 48;
        let mut body = other[at + 64..at + 80].to_vec();
        body.extend("b.bin\0".encode_utf16().flat_map(u16::to_le_bytes));
        body.resize(body.len().next_multiple_of(4), 0);
        let mut packet = b"PAR2\0PKT".to_vec();
        packet.extend_from_slice(&(64 + body.len() as u64).to_le_bytes());
        packet.extend_from_slice(&[0; 16]);
        packet.extend_from_slice(&other[at + 32..at + 48]);
        packet.extend_from_slice(b"PAR 2.0\0UniFileN");
        packet.extend_from_slice(&body);
        other.extend_from_slice(&packet);
    }
    // Recompute packet checksums after changing either the set or the full-file hash.
    let mut at = 0;
    while at < other.len() {
        let len = usize::try_from(u64::from_le_bytes(
            other[at + 8..at + 16].try_into().unwrap(),
        ))
        .unwrap();
        let packet = &mut other[at..at + len];
        assert!(len <= 16_384);
        if matches!(ambiguity, 1 | 7 | 8 | 9) {
            packet[32..48].fill(9);
        }
        if matches!(ambiguity, 2 | 8) && &packet[48..64] == b"PAR 2.0\0FileDesc" {
            packet[80] ^= 1;
        }
        if ambiguity == 9
            && &packet[48..64] == b"PAR 2.0\0FileDesc"
            && &packet[120..125] == b"a.bin"
        {
            packet[122..125].copy_from_slice(b"mkv");
        }
        let hash = infinidysk_par2::hash_16k(&packet[32..]);
        packet[16..32].copy_from_slice(&hash);
        at += len;
    }
    let q = post("q", "y.par2", &other, 32 << 10);
    assert!(ambiguity != 9 || other.windows(5).any(|w| w == b"a.mkv"));
    if ambiguity == 5 {
        entries.insert(1, ("\"y.par2\"", &q, other.len(), 32 << 10));
    } else if ambiguity == 7 {
        entries.push(("\"y.vol0+1.par2\"", &q, other.len(), 32 << 10));
    } else if ambiguity != 0 {
        entries.push(("\"y.par2\"", &q, other.len(), 32 << 10));
    }
    let xml = nzb(&entries);
    let (_server, queue) = setup([a.clone(), p.clone(), q].concat()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/a.bin").await else {
        panic!("deobfuscated file imported")
    };
    if matches!(ambiguity, 8 | 9) {
        assert!(f.proof.is_none(), "disagreeing candidates attach no proof");
        return;
    }
    let proof = f.proof.expect("PAR2 proof");
    assert_eq!(proof.file_length, 100_000);
    let held = matches!(ambiguity, 0 | 3..=6);
    assert_eq!(
        proof.set_id,
        if held {
            infinidysk_par2::read(&par2).set_id
        } else {
            None
        }
    );
    assert_eq!(proof.set_id.is_some(), held);
    assert!(!held || !proof.slice_md5.is_empty(), "slice checksums kept");
    assert!(!held || proof.slice_size > 0, "slice size kept");
}

/// Fixtures: `par2 create -c0 -s4096 one.par2 one.bin` and `-s8192 two.par2 two.bin`.
#[tokio::test(flavor = "multi_thread")]
async fn every_par2_index_names_its_file() {
    let data: Vec<u8> = (0..60_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let mut articles = Vec::new();
    let mut files = Vec::new();
    for (i, (bin, par2)) in [(&data[..30_000], "one"), (&data[30_000..], "two")]
        .into_iter()
        .enumerate()
    {
        let index = fixture(&format!("queue/tests/fixtures/{par2}.par2"));
        let obfuscated = format!("{i}123abcdef");
        let (a, p) = (
            post(&format!("a{i}"), &obfuscated, bin, 32 << 10),
            post(&format!("p{i}"), &format!("{i}.par2"), &index, 32 << 10),
        );
        articles.extend(a.iter().chain(&p).cloned());
        files.push((
            obfuscated,
            a,
            bin.len(),
            format!("\"{i}.par2\""),
            p,
            index.len(),
        ));
    }
    let xml = nzb(&files
        .iter()
        .flat_map(|(n, a, len, pn, p, plen)| {
            [
                (n.as_str(), a.as_slice(), *len, 32 << 10),
                (pn.as_str(), p.as_slice(), *plen, 32 << 10),
            ]
        })
        .collect::<Vec<_>>());
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    for (name, slice_size) in [("one", 4096), ("two", 8192)] {
        let Some(FileMeta::Nzb(f)) = meta(&db, &format!("/content/tv/job/{name}.bin")).await else {
            panic!("{name}.bin deobfuscated")
        };
        assert_eq!(f.proof.map(|p| p.slice_size), Some(slice_size));
    }
}

/// One listed article without `size=` posts `total=2`. Alone it shows a lost part, but a PAR2
/// length equal to its decoded length proves it is the whole file.
#[tokio::test(flavor = "multi_thread")]
async fn a_par2_length_overrides_the_count_of_a_sizeless_article() {
    let data: Vec<u8> = (0..30_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let index = fixture("queue/tests/fixtures/one.par2");
    let [article] = &post("a", "one.bin", &data, 32 << 10)[..] else {
        panic!("one article")
    };
    let article = strip_ybegin_field(article.clone(), "size");
    let at = article.wire.windows(8).position(|w| w == b" total=1");
    let parity = post("p", "0.par2", &index, 32 << 10);
    for (total, listed, status) in [
        (b'2', 2, JobStatus::Completed),
        (b'2', 1, JobStatus::Failed),
        (b'1', 1, JobStatus::Completed),
    ] {
        let mut article = article.clone();
        article.wire[at.unwrap() + 7] = total;
        let articles = [article];
        let files = [
            ("one.bin", &articles[..], data.len(), 32 << 10),
            ("\"0.par2\"", &parity[..], index.len(), 32 << 10),
        ];
        let xml = nzb(&files[..listed]);
        let (_server, queue) = setup([&articles[..], &parity[..]].concat()).await;
        let db = queue.db().clone();
        let history = run(&queue, &db, &xml).await;
        assert_eq!(history.status, status, "{:?}", history.fail_message);
        let item = db.item_by_path("/content/tv/job/one.bin").await.unwrap();
        assert_eq!(
            item.and_then(|item| item.size),
            (status == JobStatus::Completed).then_some(data.len() as u64)
        );
    }
}

/// Two articles without `size=` are numbered 1 and 3, as if part 2 were lost. A PAR2 length
/// equal to where their decoded bytes end proves that nothing is.
#[tokio::test(flavor = "multi_thread")]
async fn a_par2_length_overrides_a_numbering_gap_of_sizeless_articles() {
    let data: Vec<u8> = (0..30_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let index = fixture("queue/tests/fixtures/one.par2");
    let parity = post("p", "0.par2", &index, 16 << 10);
    let sizeless = |data: &[u8]| -> Vec<Article> {
        post("a", "one.bin", data, 16 << 10)
            .into_iter()
            .map(|a| strip_ybegin_field(a, "size"))
            .collect()
    };
    for (posted, listed, status) in [
        (30_000, 2, JobStatus::Completed),
        // Without the index nothing says that part 2 is not lost.
        (30_000, 1, JobStatus::Failed),
        // The articles end short of the proven length.
        (20_000, 2, JobStatus::Failed),
    ] {
        let articles = sizeless(&data[..posted]);
        assert_eq!(articles.len(), 2);
        let files = [
            ("one.bin", &articles[..], data.len(), 16 << 10),
            ("\"0.par2\"", &parity[..], index.len(), 16 << 10),
        ];
        let xml = String::from_utf8(nzb(&files[..listed])).unwrap();
        let xml = xml.replacen("number=\"2\"", "number=\"3\"", 1);
        let (_server, queue) = setup([&articles[..], &parity[..]].concat()).await;
        let db = queue.db().clone();
        let history = run(&queue, &db, xml.as_bytes()).await;
        assert_eq!(history.status, status, "{:?}", history.fail_message);
        let item = db.item_by_path("/content/tv/job/one.bin").await.unwrap();
        assert_eq!(
            item.and_then(|item| item.size),
            (status == JobStatus::Completed).then_some(data.len() as u64)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_media_fails_and_missing_sidecars_are_dropped() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let s = post("s", "Clip.srt", &[2; 4000], 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000), ("Clip.srt", &s, 4000, 1000)]);
    let (_server, queue) = setup([c.clone(), s[..3].to_vec()].concat()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    // Short stems count as obfuscated, so the video takes the release name.
    assert!(meta(&db, "/content/tv/job/job.mkv").await.is_some());
    assert!(meta(&db, "/content/tv/job/job.srt").await.is_none());

    let (_server, queue) = setup([c[..1].to_vec(), c[2..].to_vec()].concat()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.starts_with("Missing articles: job.mkv"), "{reason}");
}

#[tokio::test]
async fn a_corrupt_sidecar_tail_is_dropped_even_outside_the_sample() {
    let mut sidecar = post("s", "Clip.srt", &[2; 4000], 1000);
    let video = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[
        ("Clip.srt", &sidecar, 4000, 1000),
        ("Clip.mkv", &video, 4000, 1000),
    ]);
    corrupt_crc(&mut sidecar[3]);
    let hosted = [sidecar, video].concat();
    // At 5% the miss adds a follow-up STAT for the video's first article.
    // At 100% the failed BODY takes the place of the sidecar's last STAT.
    for (percent, stats) in [(5, 6), (100, 7)] {
        let (server, queue) = setup(hosted.clone()).await;
        queue.update_rules(|r| r.check_percent = percent);
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        assert_eq!(history.status, JobStatus::Completed);
        assert!(meta(db, "/content/tv/job/job.mkv").await.is_some());
        assert!(meta(db, "/content/tv/job/job.srt").await.is_none());
        assert_eq!(server.stat_commands(), stats);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_without_the_first_segment_blames_the_nzb() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c[1..], 3000, 1000)]);
    let (server, queue) = setup(c).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.contains("the NZB lacks segments"), "{reason}");
    assert!(server.body_commands() <= 2, "{}", server.body_commands());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_missing_a_middle_segment_fails_without_downloading_the_rest() {
    let c = post("c", "Clip.mkv", &mkv(10_000, 1), 1000);
    let listed = [&c[..4], &c[5..]].concat();
    let xml = nzb(&[("Clip.mkv", &listed, 10_000, 1000)]);
    let (server, queue) = setup(c).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.contains("the NZB lacks segments"), "{reason}");
    assert!(server.body_commands() <= 2, "{}", server.body_commands());
}

/// Fails its first write, then hands jobs off below `/strm`, where a folder `job` exists.
/// Counts discards.
struct Handoffs(AtomicBool, AtomicUsize);

impl HandoffWriter for Handoffs {
    fn taken<'a>(
        &'a self,
        _: &'a str,
        folder: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(folder == "job")))
    }

    fn write<'a>(
        &'a self,
        job: HandoffJob<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Written, String>> + Send + 'a>> {
        Box::pin(async move {
            if self.0.swap(false, Ordering::Relaxed) {
                return Err("disk full".to_owned());
            }
            let storage = format!("/strm/{}/{}", job.category, job.folder);
            let files = job
                .files
                .iter()
                .map(|f| Handoff {
                    path: format!("{storage}/{}", f.path.join("/")),
                    item: f.item,
                    job: Some(job.job),
                    size: None,
                })
                .collect();
            Ok(Written {
                storage,
                files,
                ..Written::default()
            })
        })
    }

    fn discard(&self, _: &Written) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_completes_only_once_handed_off() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    let (_server, queue) = setup(c).await;
    let db = queue.db().clone();
    queue.set_handoff(Arc::new(Handoffs(
        AtomicBool::new(true),
        AtomicUsize::new(0),
    )));

    let published = Arc::new(Mutex::new(Vec::new()));
    queue.set_metadata_sink({
        let published = Arc::clone(&published);
        move |id, _, _| published.lock().unwrap().push(id)
    });

    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, &xml).await.unwrap();
    assert!(queue.process_next().await);
    assert_eq!(db.history_entry(id).await.unwrap(), None);
    assert!(published.lock().unwrap().is_empty());
    let queued = db.queue().await.unwrap();
    let reason = queued[0].last_error.as_deref().unwrap();
    assert!(reason.contains("disk full"), "{reason}");

    db.retry_job(id, 0, reason).await.unwrap();
    assert!(queue.process_next().await);
    let history = db.history_entry(id).await.unwrap().unwrap();
    assert_eq!(history.status, JobStatus::Completed);
    assert_eq!(
        history.storage.as_deref(),
        Some("/strm/tv/job (2)"),
        "the folder taken on disk is skipped"
    );
    let item = db
        .item_by_path("/content/tv/job (2)/job.mkv")
        .await
        .unwrap();
    assert_eq!(
        published.lock().unwrap().as_slice(),
        &[item.as_ref().unwrap().meta_blob.unwrap()]
    );
    assert_eq!(
        db.handoff_item("/strm/tv/job (2)/job.mkv").await.unwrap(),
        item.map(|i| i.id)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn handed_off_files_stay_unless_the_failed_commit_rolled_back() {
    use sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};

    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    let (_server, queue) = setup(c).await;
    let mut conn = SqliteConnectOptions::new()
        .filename(db_path(&queue.dir))
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (id INTEGER REFERENCES parent DEFERRABLE INITIALLY DEFERRED);",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    // The missing parent refuses the COMMIT, not the DELETE. The check alone leaves
    // `attempts` as it is, so its triggers do not stop the retry.
    let commit =
        "CREATE TRIGGER fail AFTER DELETE ON queue BEGIN INSERT INTO child VALUES (1); END;";
    let delete = "CREATE TRIGGER fail BEFORE DELETE ON queue BEGIN SELECT RAISE(ABORT, 'delete refused'); END;";
    let check = "CREATE TRIGGER checked BEFORE UPDATE ON queue WHEN NEW.attempts = OLD.attempts";
    let no_row = format!("{check} BEGIN SELECT RAISE(IGNORE); END;");
    let unknown = format!("{check} BEGIN SELECT RAISE(ABORT, 'no'); END;");
    let writer = Arc::new(Handoffs(AtomicBool::new(false), AtomicUsize::new(0)));
    queue.set_handoff(Arc::clone(&writer) as Arc<dyn HandoffWriter>);
    let refused = "FOREIGN KEY constraint failed";
    for (case, fail, check, discards, cause) in [
        ("rolled back", commit, "", 1, refused),
        (
            "the check changes no row",
            commit,
            no_row.as_str(),
            0,
            refused,
        ),
        ("the check fails", commit, unknown.as_str(), 0, refused),
        (
            "failed before the commit",
            delete,
            unknown.as_str(),
            1,
            "delete refused",
        ),
    ] {
        let job = Submission {
            file_name: "job.nzb",
            category: "tv",
            priority: 0,
            post_processing: 0,
        };
        let id = queue.enqueue(&job, &xml).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("{fail}{check}")))
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(queue.process_next().await);
        assert_eq!(writer.1.swap(0, Ordering::Relaxed), discards, "{case}");
        assert_eq!(queue.db().history_entry(id).await.unwrap(), None, "{case}");
        let queued = queue.db().queue().await.unwrap();
        assert_eq!(queued[0].attempts, 1, "{case}: retried once");
        let reason = queued[0].last_error.as_deref().unwrap();
        assert!(reason.contains(cause), "{case}: {reason}");
        let unconfirmed = reason.contains("did not confirm it");
        assert_eq!(unconfirmed, discards == 0, "{case}: {reason}");
        sqlx::raw_sql("DROP TRIGGER fail; DROP TRIGGER IF EXISTS checked;")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(queue.remove_job(id).await.unwrap());
    }
}

/// Panics on its first write.
struct PanicsOnce(AtomicBool);

impl HandoffWriter for PanicsOnce {
    fn taken<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(false)))
    }

    fn write<'a>(
        &'a self,
        _: HandoffJob<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Written, String>> + Send + 'a>> {
        let panics = self.0.swap(false, Ordering::Relaxed);
        Box::pin(async move {
            assert!(!panics, "injected handoff panic");
            Ok(Written::default())
        })
    }

    fn discard(&self, _: &Written) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crashing_import_fails_its_job_and_the_queue_goes_on() {
    let c = post("c", "Clip One.mkv", &mkv(4000, 1), 1000);
    let d = post("d", "Clip Two.mkv", &mkv(4000, 2), 1000);
    let (_server, queue) = setup([c.clone(), d.clone()].concat()).await;
    let db = queue.db().clone();
    queue.set_concurrency(1);
    queue.set_handoff(Arc::new(PanicsOnce(AtomicBool::new(true))));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    for (name, articles) in [("Clip One.mkv", &c), ("Clip Two.mkv", &d)] {
        let xml = nzb(&[(name, articles, 4000, 1000)]);
        queue.enqueue(&job, &xml).await.unwrap();
    }
    let (queue, _db_dir) = queue.into_shared();
    let worker = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.run().await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while db.history().await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both jobs finished");
    assert!(!worker.is_finished());
    worker.abort();
    let mut results: Vec<_> = db
        .history()
        .await
        .unwrap()
        .into_iter()
        .map(|(h, _)| (h.status, h.fail_message))
        .collect();
    results.sort_by_key(|(status, _)| *status == JobStatus::Failed);
    assert_eq!(
        results,
        [
            (JobStatus::Completed, None),
            (
                JobStatus::Failed,
                Some("internal error while importing".to_owned())
            )
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_whose_result_cannot_be_written_is_not_rerun_at_once() {
    use sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};

    // Not a Matroska signature: the import fails after its first article.
    let articles = post("c", "Clip.mkv", &[0x55; 3000], 1000);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let queue = Arc::new(queue_at(&[&server], &path).await);
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &articles, 3000, 1000)]))
        .await
        .unwrap();
    // Every write to the job fails, as on a full disk.
    let mut conn = SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER no_update BEFORE UPDATE ON queue BEGIN SELECT RAISE(ABORT, 'disk full'); END;
         CREATE TRIGGER no_delete BEFORE DELETE ON queue BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .execute(&mut conn)
    .await
    .unwrap();

    let worker = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.run().await }
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    worker.abort();
    assert!(queue.db().history_entry(id).await.unwrap().is_none());
    let bodies = server.body_commands();
    assert!(bodies <= articles.len(), "{bodies} BODY commands");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_article_on_one_provider_falls_over_to_the_next() {
    let right = post("c", "Clip.mkv", &mkv(10_000, 1), 1000);
    let mut wrong = post("o", "Other.mkv", &mkv(10_000, 9), 1000)[3].clone();
    wrong.message_id.clone_from(&right[9].message_id);
    let mut served = right.clone();
    served[9] = wrong;
    let bad = LoopbackServer::start(served).await.unwrap();
    let good = LoopbackServer::start(right.clone()).await.unwrap();
    let queue = queue_on(&[&bad, &good]).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &nzb(&[("Clip.mkv", &right, 10_000, 1000)])).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
        panic!("clip imported")
    };
    assert!(f.segments.items.iter().all(|s| s.size == 1000));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_listing_a_part_twice_imports() {
    let c = post("c", "Clip.mkv", &mkv(10_000, 1), 1000);
    let mut repost = c[4].clone();
    repost.message_id = "repost@test".to_owned();
    let listed = [&c[..5], &[repost.clone()], &c[5..]].concat();
    let (_server, queue) = setup([c.clone(), vec![repost]].concat()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &nzb(&[("Clip.mkv", &listed, 11_000, 1000)])).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
        panic!("clip imported")
    };
    let ids: Vec<_> = f.segments.items.iter().map(|s| s.id.as_str()).collect();
    let posted: Vec<_> = c.iter().map(|a| a.message_id.as_str()).collect();
    assert_eq!(ids, posted);
    assert!(f.segments.items.iter().all(|s| s.size == 1000));
}

/// An `mkv` posted in parts of `sizes`.
fn split(sizes: &[usize]) -> Vec<Article> {
    let len: usize = sizes.iter().sum();
    let data = mkv(len, 1);
    let mut offset = 0;
    sizes
        .iter()
        .zip(1..)
        .map(|(&size, part)| {
            let id = format!("u{part}@test");
            let payload = &data[offset..offset + size];
            let article = placed(&id, part, sizes.len(), len, offset, payload);
            offset += size;
            article
        })
        .collect()
}

/// Imports `parts` with a repost of the fifth listed right after the first.
async fn import_with_an_early_repost(sizes: &[usize]) {
    let c = split(sizes);
    let mut repost = c[4].clone();
    "repost@test".clone_into(&mut repost.message_id);
    let listed = [&c[..1], &[repost.clone()], &c[1..]].concat();
    let len: usize = sizes.iter().sum();
    let (server, queue) = setup([c.clone(), vec![repost]].concat()).await;
    let db = queue.db().clone();

    let xml = nzb(&[("Clip.mkv", &listed, listed.len() * 1000, 1000)]);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
        panic!("clip imported")
    };
    let ids: Vec<_> = f.segments.items.iter().map(|s| s.id.as_str()).collect();
    let posted: Vec<_> = c.iter().map(|a| a.message_id.as_str()).collect();
    assert_eq!(ids, posted);
    assert!(f.segments.items.iter().all(|s| s.number.is_none()));
    let got: Vec<_> = f.segments.items.iter().map(|s| s.size as usize).collect();
    assert_eq!(got, sizes);
    assert_eq!(f.segments.size(), len as u64);
    // Each listed article once, the first article and the ready check. The walk finds
    // every part among the measured articles, so it asks for no other copy.
    let mut budget = downloads::Budget::measured(&listed);
    budget.allow(listed.last().unwrap());
    budget.check(
        "early repost",
        &server,
        listed.iter().map(|a| a.wire.len()).sum(),
        5,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_listing_a_repost_early_imports() {
    import_with_an_early_repost(&[1000; 10]).await;
}

#[tokio::test]
async fn a_displaced_first_entry_can_have_different_offsets_on_two_providers() {
    let (data, parts) = distinct_parts(1025, 3);
    let listed = listing(&parts, &[1, 0, 2]);
    let xml = nzb(&[("Clip.mkv", &listed, data.len(), 1000)]);
    let mut other = parts[2].clone();
    other.message_id.clone_from(&parts[1].message_id);
    let first = LoopbackServer::start(listed).await.unwrap();
    let second = LoopbackServer::start([other]).await.unwrap();
    let queue = queue_on(&[&first, &second]).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(second.body_counts()[&parts[1].message_id], 1);
    assert_eq!(first.body_counts()[&parts[0].message_id], 1);
    let (read, faults) = read_clip(&first, queue.db()).await;
    assert!(faults.is_empty() && read == data);
}

#[tokio::test]
async fn a_displaced_short_tail_with_an_overstated_count_can_cover_the_file() {
    let data = noisy_mkv(1025, 2500);
    let mut parts = post("d", "Clip.mkv", &data, 1000);
    parts[2] = placed(&parts[2].message_id, 3, 4, data.len(), 2000, &data[2000..]);
    let listed = listing(&parts, &[2, 0, 1]);
    let xml = nzb(&[("Clip.mkv", &listed, data.len(), 1000)]);
    let (server, queue) = setup(listed).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let (read, faults) = read_clip(&server, queue.db()).await;
    assert!(faults.is_empty() && read == data);
}

#[tokio::test]
async fn a_leading_repost_keeps_the_real_first_article() {
    let (data, mut parts) = distinct_parts(1025, 5);
    let mut extra = parts[4].clone();
    "extra@test".clone_into(&mut extra.message_id);
    parts.insert(0, extra);
    let xml = nzb(&[("clip.mkv", &parts, parts.len() * 1000, 1000)]);
    let (server, queue) = setup(parts).await;
    // Inspection stops at the first listed ID. Finding a displaced header
    // would require placing every entry before trusting the manifest.
    let report = inspect(&queue, &xml, None).await;
    assert_eq!(
        report.failure.unwrap().kind,
        import::FailureKind::MissingArticles
    );
    assert!(!report.manifest_complete && report.files.is_empty());
    assert_eq!(report.missing_first_segments, [] as [String; 0]);
    let inspected = server.body_counts();
    assert_eq!(inspected.len(), 1);
    assert!(inspected.contains_key("extra@test"));

    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let (read, faults) = read_clip(&server, queue.db()).await;
    assert!(faults.is_empty() && read == data);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unevenly_split_nzb_listing_a_repost_early_imports() {
    import_with_an_early_repost(&[1000, 1500, 500, 2000, 1000, 800, 1200, 2000]).await;
}

/// `articles` as some posters write them: numbered parts without a `=ypart` line.
fn without_ypart(mut articles: Vec<Article>) -> Vec<Article> {
    for a in &mut articles {
        let line =
            |from: usize| from + a.wire[from..].iter().position(|&b| b == b'\n').unwrap() + 1;
        let start = line(0);
        assert!(a.wire[start..].starts_with(b"=ypart "));
        let end = line(start);
        a.wire.drain(start..end);
    }
    articles
}

#[tokio::test(flavor = "multi_thread")]
async fn parts_without_a_byte_range_import_and_play() {
    use tokio::io::AsyncReadExt as _;
    let data = noisy_mkv(31, 9_500);
    let ranged = post("c", "Clip.mkv", &data, 1000);
    let mut requests = Vec::new();
    for articles in [ranged.clone(), without_ypart(ranged)] {
        let xml = nzb(&[("Clip.mkv", &articles, data.len(), 1000)]);
        let (server, queue) = setup(articles).await;
        let db = queue.db().clone();
        let history = run(&queue, &db, &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        requests.push((server.body_commands(), server.stat_commands()));
        let vfs = vfs_on(&server, &db);
        let (size, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
        assert_eq!(size, data.len() as u64);
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await.unwrap();
        assert!(read == data, "played bytes differ from the posted file");
    }
    assert_eq!(requests[0], requests[1], "no extra search for the parts");
}

/// Removes ` <key>=<value>` from an article's `=ybegin` line.
fn strip_ybegin_field(mut a: Article, key: &str) -> Article {
    let head_end = a.wire.iter().position(|&b| b == b'\n').unwrap() + 1;
    let head = std::str::from_utf8(&a.wire[..head_end]).unwrap();
    let start = head.find(&format!(" {key}=")).unwrap();
    let end = start + 1 + head[start + 1..].find(' ').unwrap();
    a.wire.drain(start..end);
    a
}

/// Part 1 says neither `size=` nor `total=`; the later parts carry both but no `=ypart`,
/// so each is placed by its number. Their size and count still bound a listing that
/// lost its tail.
#[tokio::test(flavor = "multi_thread")]
async fn a_sizeless_first_part_is_bounded_by_the_later_parts_headers() {
    use tokio::io::AsyncReadExt as _;
    let data = noisy_mkv(47, 16_384);
    let mut articles = post("h", "Clip.mkv", &data, 4096);
    assert_eq!(articles.len(), 4);
    let later = without_ypart(articles.split_off(1));
    let first = strip_ybegin_field(strip_ybegin_field(articles.remove(0), "size"), "total");
    let articles: Vec<Article> = std::iter::once(first).chain(later).collect();

    let xml = nzb(&[("Clip.mkv", &articles, data.len(), 4096)]);
    let (server, queue) = setup(articles.clone()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let vfs = vfs_on(&server, &db);
    let (size, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    assert_eq!(size, data.len() as u64);
    let mut read = Vec::new();
    reader.read_to_end(&mut read).await.unwrap();
    assert!(read == data, "played bytes differ from the posted file");

    // The listing lost part 4: the later parts' `size=16384 total=4` show it is short.
    let truncated = &articles[..3];
    let xml = nzb(&[("Clip.mkv", truncated, 3 * 4096, 4096)]);
    let (_server, queue) = setup(truncated.to_vec()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed, "imported a short prefix");
    assert!(meta(&db, "/content/tv/job/job.mkv").await.is_none());
}

/// Part 1 posts a lower `total=` than part 2 does, and no part says `size=`. The higher
/// count shows that a listing of both lost its tail.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_part_raises_the_count_of_a_sizeless_first_part() {
    let data = noisy_mkv(53, 12_288);
    let articles: Vec<Article> = post("t", "Clip.mkv", &data, 4096)
        .into_iter()
        .map(|a| strip_ybegin_field(a, "size"))
        .collect();
    assert_eq!(articles.len(), 3);
    for (count, status) in [(3, JobStatus::Completed), (2, JobStatus::Failed)] {
        let mut listed = articles[..count].to_vec();
        let wire = &mut listed[0].wire;
        let at = wire.windows(8).position(|w| w == b" total=3").unwrap();
        wire[at + 7] = b'2';
        let xml = nzb(&[("Clip.mkv", &listed, count * 4096, 4096)]);
        let (_server, queue) = setup(listed).await;
        let db = queue.db().clone();
        let history = run(&queue, &db, &xml).await;
        assert_eq!(history.status, status, "{:?}", history.fail_message);
        let item = db.item_by_path("/content/tv/job/job.mkv").await.unwrap();
        assert_eq!(
            item.and_then(|item| item.size),
            (count == 3).then_some(data.len() as u64)
        );
    }
}

/// Part 3's ID serves part 2's bytes, which the file does not need twice. Its `total=`
/// still says whether the listing lost a part, and another provider may hold that part.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_part_raises_the_count_of_a_sizeless_file() {
    let data = noisy_mkv(59, 12_288);
    let real: Vec<Article> = post("r", "Clip.mkv", &data, 4096)
        .into_iter()
        .map(|a| strip_ybegin_field(a, "size"))
        .collect();
    assert_eq!(real.len(), 3);
    let with_total = |mut a: Article, total: u8| {
        let at = a.wire.windows(8).position(|w| w == b" total=3").unwrap();
        a.wire[at + 7] = total;
        a
    };
    let xml = nzb(&[("Clip.mkv", &real, data.len(), 4096)]);
    for (total, fallback, expected) in [
        (b'2', false, Some(8192)),
        (b'3', false, None),
        (b'3', true, Some(12_288)),
    ] {
        let mut repeat = with_total(real[1].clone(), total);
        repeat.message_id = real[2].message_id.clone();
        let served = vec![
            with_total(real[0].clone(), b'2'),
            with_total(real[1].clone(), b'2'),
            repeat,
        ];
        let first = LoopbackServer::start(served).await.unwrap();
        let second = LoopbackServer::start(if fallback { real.clone() } else { Vec::new() })
            .await
            .unwrap();
        let queue = queue_on(&[&first, &second]).await;
        let db = queue.db().clone();
        let history = run(&queue, &db, &xml).await;
        let status = if expected.is_some() {
            JobStatus::Completed
        } else {
            JobStatus::Failed
        };
        assert_eq!(history.status, status, "{:?}", history.fail_message);
        if expected.is_none() {
            assert_eq!(
                history.fail_message.as_deref(),
                Some("Clip.mkv: the NZB lacks segments of this file")
            );
        }
        let item = db.item_by_path("/content/tv/job/job.mkv").await.unwrap();
        assert_eq!(item.and_then(|item| item.size), expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repost_listed_early_does_not_hide_a_lacking_part() {
    let c = split(&[1000, 1500, 500, 2000, 1000, 800, 1200, 2000]);
    let mut repost = c[4].clone();
    repost.message_id = "repost@test".to_owned();
    // The third part is not listed; the numbers do not show it.
    let listed = [&c[..1], &[repost.clone()], &c[1..2], &c[3..]].concat();
    let (server, queue) = setup([c.clone(), vec![repost]].concat()).await;
    let db = queue.db().clone();

    let xml = nzb(&[("Clip.mkv", &listed, listed.len() * 1000, 1000)]);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.contains("the NZB lacks segments"), "{reason}");
    // At most one request per entry on top of reading each once.
    let bodies = server.body_commands();
    assert!(bodies <= 2 * listed.len() + 1, "{bodies} BODY commands");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_article_behind_an_early_repost_falls_over_to_the_next_provider() {
    let right = post("c", "Clip.mkv", &mkv(10_000, 1), 1000);
    let other = post("o", "Other.mkv", &mkv(10_000, 9), 1000);
    let mut repost = right[4].clone();
    repost.message_id = "repost@test".to_owned();
    let listed = [&right[..1], &[repost.clone()], &right[1..]].concat();
    // The second part comes back as another file's part: one claiming a place behind the
    // walk, one claiming a place ahead of it.
    for claimed in [0, 7] {
        let mut wrong = other[claimed].clone();
        wrong.message_id.clone_from(&right[1].message_id);
        let mut served = right.clone();
        served[1] = wrong;
        served.push(repost.clone());
        let bad = LoopbackServer::start(served).await.unwrap();
        let good = LoopbackServer::start(right.clone()).await.unwrap();
        let queue = queue_on(&[&bad, &good]).await;
        let db = queue.db().clone();

        let xml = nzb(&[("Clip.mkv", &listed, 11_000, 1000)]);
        let history = run(&queue, &db, &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{claimed}: {:?}",
            history.fail_message
        );
        let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
            panic!("clip imported")
        };
        let ids: Vec<_> = f.segments.items.iter().map(|s| s.id.as_str()).collect();
        let posted: Vec<_> = right.iter().map(|a| a.message_id.as_str()).collect();
        assert_eq!(ids, posted, "{claimed}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_article_asked_at_another_offset_is_still_found_at_its_own() {
    let right = split(&[1000, 1500, 500, 2000]);
    // Listed out of order: the third part before the second.
    let listed = [&right[..1], &right[2..3], &right[1..2], &right[3..]].concat();
    // The first provider serves the fourth part's bytes under these listed parts' ids;
    // the second has every right article. The walk asks for another copy of the third
    // listed part where the second belongs, and must still ask for it at its own place.
    for wrong in [vec![2], vec![1, 2]] {
        let mut served = right.clone();
        for &i in &wrong {
            served[i].wire.clone_from(&right[3].wire);
        }
        let bad = LoopbackServer::start(served).await.unwrap();
        let good = LoopbackServer::start(right.clone()).await.unwrap();
        let queue = queue_on(&[&bad, &good]).await;
        let db = queue.db().clone();

        let xml = nzb(&[("Clip.mkv", &listed, 5000, 1000)]);
        let history = run(&queue, &db, &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{wrong:?}: {:?}",
            history.fail_message
        );
        let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
            panic!("clip imported")
        };
        let ids: Vec<_> = f.segments.items.iter().map(|s| s.id.as_str()).collect();
        let posted: Vec<_> = right.iter().map(|a| a.message_id.as_str()).collect();
        assert_eq!(ids, posted, "{wrong:?}");
        let got: Vec<_> = f.segments.items.iter().map(|s| s.size).collect();
        assert_eq!(got, [1000, 1500, 500, 2000], "{wrong:?}");
    }
}

/// A video posted in `count` articles of 1000 bytes, each holding other bytes, so a part
/// read in another part's place shows.
fn distinct_parts(seed: u64, count: usize) -> (Vec<u8>, Vec<Article>) {
    let data = noisy_mkv(seed, count * 1000);
    let articles = post("d", "Clip.mkv", &data, 1000);
    (data, articles)
}

/// The NZB entries listing `parts` in `order`: each entry the part at that index.
fn listing(parts: &[Article], order: &[usize]) -> Vec<Article> {
    order.iter().map(|&i| parts[i].clone()).collect()
}

/// Every byte of the imported clip through the shared reader, and the segments it filled.
async fn read_clip(server: &LoopbackServer, db: &Db) -> (Vec<u8>, Vec<(usize, Fault)>) {
    use tokio::io::AsyncReadExt as _;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let vfs = vfs_on(server, db).with_report(Arc::new(move |_, _, index, fault| {
        sink.lock().unwrap().push((index, fault));
    }));
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    drop(reader);
    let mut filled = seen.lock().unwrap().clone();
    filled.sort_unstable_by_key(|&(index, _)| index);
    filled.dedup();
    (bytes, filled)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_in_order_imports_with_the_first_and_last_article_and_the_sample() {
    let (_, c) = distinct_parts(51, 10);
    let (server, queue) = setup(c.clone()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &nzb(&[("Clip.mkv", &c, 10_000, 1000)])).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
        panic!("clip imported")
    };
    assert!(f.segments.sizes_trusted);
    // The fast path: BODY for the first and the last article, STAT for the sample.
    assert_eq!(server.body_commands(), 2);
    assert_eq!(server.total_wire_bytes(), c[0].wire.len() + c[9].wire.len());
    assert_eq!(
        server.stat_commands(),
        media::sample(10, media::SAMPLE_PERCENT).len()
    );
}

/// Repost one article with the original ID and part number, but a different span.
fn repost_range(parts: &mut [Article], data: &[u8], i: usize, range: std::ops::Range<usize>) {
    parts[i] = placed(
        &parts[i].message_id,
        i + 1,
        parts.len(),
        data.len(),
        range.start,
        &data[range],
    );
}

#[tokio::test]
async fn several_shifted_boundaries_preserve_every_decoded_range() {
    let two = [1000, 1300, 700, 1000, 850, 1150, 1000, 900];
    let apart = [1000, 700, 1000, 1000, 1300, 1000, 1000, 900];
    let three = [1000, 1600, 600, 800, 1000];
    for (sizes, claims) in [
        (two.as_slice(), two.as_slice()),
        (apart.as_slice(), apart.as_slice()),
        (three.as_slice(), three.as_slice()),
        (&[1000, 1000, 1000, 1000, 1000, 1000, 1000, 900], &two),
        // The largest and smallest counts can be wrong and hide a real shift.
        (&[1000, 1000, 1000, 1000, 850, 1150, 1000, 900], &two),
    ] {
        let parts = split(sizes);
        let xml = nzb_segments([("a.mkv", parts.iter().zip(claims.iter().copied()))]);
        // A uniform backup of the extremes cannot place the intervening parts.
        let server = LoopbackServer::start(parts).await.unwrap();
        let backup = LoopbackServer::start(split(&[1000; 8][..sizes.len()]))
            .await
            .unwrap();
        let queue = queue_on(&[&server, &backup]).await;
        let db = queue.db();
        let history = run(&queue, db, &xml).await;
        assert_eq!(history.status, JobStatus::Completed);
        let Some(FileMeta::Nzb(file)) = meta(db, "/content/tv/job/job.mkv").await else {
            panic!("missing file");
        };
        let segments = file.segments;
        assert!(segments.sizes_trusted);
        let got: Vec<_> = segments.items.iter().map(|s| s.size as usize).collect();
        assert_eq!(got, sizes);
        if claims == two {
            assert!(server.body_commands() <= 6);
        }
        let (read, faults) = read_clip(&server, db).await;
        assert!(faults.is_empty() && read == mkv(sizes.iter().sum(), 1));
    }
}

#[tokio::test]
async fn inaccurate_nzb_sizes_do_not_override_a_fitting_provider_copy() {
    use tokio::io::AsyncReadExt as _;

    for boundary in [3000, 3300] {
        let (data, mut parts) = distinct_parts(1025, 8);
        repost_range(&mut parts, &data, 2, 2000..boundary);
        repost_range(&mut parts, &data, 3, boundary..4000);
        let claims = [1000, 1000, 1300, 700, 1000, 1000, 1000, 1000];
        let xml = nzb_segments([("a.mkv", parts.iter().zip(claims))]);
        let mut primary = parts.clone();
        repost_range(&mut primary, &data, 2, 2000..2800);
        let first = LoopbackServer::start(primary).await.unwrap();
        let second = LoopbackServer::start(parts).await.unwrap();
        let servers = [&first, &second];
        let db_dir = temp_db_dir();
        let path = db_path(&db_dir);
        let (queue, client) = queue_budgeted(&servers, &path, 5, 32).await;
        // The repair filter can match an article with no stored repair.
        client.set_repairs(Box::new(|_| Some(Box::pin(async { Ok(None) }))));
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(history.status, JobStatus::Completed);
        assert!(first.body_commands() <= 5);
        assert_eq!(second.body_commands(), 1);
        let vfs = vfs_over(&servers, queue.db());
        let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await.unwrap();
        assert!(read == data);
    }
}

#[tokio::test]
async fn uneven_lengths_that_add_up_cannot_hide_a_gap() {
    let (data, mut parts) = distinct_parts(1025, 8);
    // The third part stops 200 bytes early. The fourth overlaps the fifth
    // by 200 bytes, so the two lengths still add up.
    repost_range(&mut parts, &data, 2, 2000..2800);
    repost_range(&mut parts, &data, 3, 3000..4200);
    let xml = nzb_segments([("a.mkv", parts.iter().map(|a| (a, a.wire.len())))]);
    let (_server, queue) = setup(parts).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("the NZB lacks segments")
    );
    assert_eq!(queue.db().children(ItemId::CONTENT).await.unwrap(), []);
}

#[tokio::test]
async fn uneven_nzb_counts_do_not_force_a_scan_when_a_probe_is_missing() {
    for missing in [7, 2, 3] {
        let (_, mut parts) = distinct_parts(1025, 8);
        let claims = [1000, 1000, 1300, 700, 1000, 1000, 1000, 1000];
        let xml = nzb_segments([("a.mkv", parts.iter().zip(claims))]);
        parts.remove(missing);
        let (server, queue) = setup(parts).await;
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(history.status, JobStatus::Failed);
        assert!(history.fail_message.unwrap().contains("Missing articles"));
        assert!(server.body_commands() <= 4);
        assert_eq!(server.stat_commands(), 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_probe_that_only_a_blocked_member_uses_keeps_the_archive() {
    let video = mkv(10_000, 1);
    let notes = noisy_mkv(36, 5_000);
    let chunks = [("Clip.mkv", &video), ("notes.txt", &notes)].map(|(name, data)| Chunk {
        name,
        total: data.len() as u64,
        data,
        split_before: false,
        split_after: false,
        service: 0,
    });
    let vol = rar5_volume(0, true, &chunks);
    let mut parts = post("r", "x.rar", &vol, 1000);
    // The notes member spans articles 11 to 14. Uneven counts select the pair
    // 12 and 13 for a probe, and article 13 is gone from every provider.
    let mut claims = vec![1000; parts.len()];
    claims[12] = 1300;
    claims[13] = 700;
    let xml = nzb_segments([("x.rar", parts.iter().zip(claims))]);
    // Both are disputed too. The size check must reuse the two probes.
    let xml = dispute(&xml, &[13, 14]);
    let lost = parts.remove(13);
    let (server, queue) = setup(parts).await;
    let db = queue.db().clone();
    queue.update_rules(|r| r.blocklist = vec!["NOTES*".to_owned()]);
    // An inspection keeps the archive too.
    let report = inspect(&queue, &xml, None).await;
    assert!(report.failure.is_none(), "{:?}", report.failure);
    assert_eq!(report.files.len(), 1);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(server.body_counts()[&lost.message_id], 2);
    let job = db.item_by_path("/content/tv/job").await.unwrap().unwrap();
    assert_eq!(db.children(job.id).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_surviving_probe_that_does_not_fit_is_read_from_another_provider() {
    let video = mkv(10_000, 1);
    let notes = noisy_mkv(36, 5_000);
    let chunks = [("Clip.mkv", &video), ("notes.txt", &notes)].map(|(name, data)| Chunk {
        name,
        total: data.len() as u64,
        data,
        split_before: false,
        split_after: false,
        service: 0,
    });
    let vol = rar5_volume(0, true, &chunks);
    let mut parts = post("r", "x.rar", &vol, 1000);
    let mut claims = vec![1000; parts.len()];
    claims[12] = 1300;
    claims[13] = 700;
    let xml = nzb_segments([("x.rar", parts.iter().zip(claims))]);
    // Article 13 is gone everywhere. The primary's copy of article 12 is short;
    // the backup's copy fits the uniform layout.
    let backup = vec![parts[12].clone()];
    repost_range(&mut parts, &vol, 12, 12_000..12_800);
    parts.remove(13);
    let server = LoopbackServer::start(parts).await.unwrap();
    let second = LoopbackServer::start(backup).await.unwrap();
    let queue = queue_on(&[&server, &second]).await;
    let db = queue.db().clone();
    queue.update_rules(|r| r.blocklist = vec!["NOTES*".to_owned()]);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(second.body_commands() >= 1);
    let job = db.item_by_path("/content/tv/job").await.unwrap().unwrap();
    assert_eq!(db.children(job.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_inner_nzb_read_exposes_a_shift_when_all_declared_sizes_match() {
    let (data, parts) = distinct_parts(1025, 100);
    let xml = nzb(&[("a.mkv", &parts, data.len(), 1000)]);
    let mut inner = post("n", "a.nzb", &xml, 1000);
    let outer = nzb(&[("a.nzb", &inner, xml.len(), 1000)]);
    repost_range(&mut inner, &xml, 1, 1000..1900);
    repost_range(&mut inner, &xml, 2, 1900..3000);
    let (server, queue) = setup([parts, inner].concat()).await;
    let history = run(&queue, queue.db(), &outer).await;
    assert_eq!(history.status, JobStatus::Completed);
    let (read, faults) = read_clip(&server, queue.db()).await;
    assert!(faults.is_empty() && read == data);
}

/// The first ID still wins. None of the later IDs exist on the server.
fn dispute(xml: &[u8], numbers: &[usize]) -> Vec<u8> {
    let mut xml = String::from_utf8(xml.to_vec()).unwrap();
    let at = xml.find("</segments>").unwrap();
    for n in numbers {
        xml.insert_str(
            at,
            &format!(r#"<segment bytes="500" number="{n}">discarded-{n}@test</segment>"#),
        );
    }
    xml.into_bytes()
}

#[tokio::test]
async fn a_disputed_number_checks_the_retained_copy_before_publication() {
    check_offsets(
        false,
        &[
            ([1, 2, 3, 4, 5], Some(3)),
            ([1, 4, 2, 3, 5], Some(5)),
            ([1, 5, 2, 4, 5], None),
        ],
    )
    .await;
}

#[tokio::test]
async fn disputed_numbers_cost_at_most_four_probes_and_none_in_inspection() {
    let (_, parts) = distinct_parts(1025, 10);
    let xml = nzb(&[("Clip.mkv", &parts, 10_000, 1000)]);
    let xml = dispute(&xml, &[1, 2, 3, 4, 5, 6, 10]);
    let (server, queue) = setup(parts.clone()).await;
    let report = inspect(&queue, &xml, None).await;
    assert!(report.failure.is_none(), "{:?}", report.failure);
    assert_eq!(server.body_commands(), 2);
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(history.status, JobStatus::Completed);
    assert_eq!(server.body_commands(), 2 + 2 + 4);
    let counts = server.body_counts();
    for (i, a) in parts.iter().enumerate() {
        let expected = match i {
            0 | 9 => 2,
            1..=4 => 1,
            _ => 0,
        };
        assert_eq!(counts.get(&a.message_id).copied().unwrap_or(0), expected);
    }
}

#[tokio::test]
async fn offset_verification_finds_reposts_hidden_by_an_identical_nzb() {
    check_offsets(
        true,
        &[
            ([1, 2, 3, 4, 5], Some(5)),
            ([1, 4, 2, 3, 5], Some(5)),
            ([1, 5, 2, 4, 5], None),
            ([1, 2, 4, 2, 5], None),
            ([1, 5, 2, 5, 5], None),
        ],
    )
    .await;
}

/// Only the bodies differ within a run. Every retained ID is distinct and answers STAT.
async fn check_offsets(verify: bool, cases: &[([usize; 5], Option<usize>)]) {
    let (data, parts) = distinct_parts(1025, 5);
    let mut xml = nzb(&[("Clip.mkv", &parts, data.len(), 1000)]);
    if !verify {
        xml = dispute(&xml, &[2]);
    }
    for &(order, reads) in cases {
        let mut posted = parts.clone();
        for (article, part) in posted.iter_mut().zip(order) {
            article.wire.clone_from(&parts[part - 1].wire);
        }
        let server = LoopbackServer::start(posted).await.unwrap();
        let (queue, client) =
            queue_budgeted(&[&server], std::path::Path::new(":memory:"), 5, 32).await;
        let cached = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&cached);
        client.set_sink(Box::new(move |id, _, _, _| {
            sink.lock().unwrap().push(id.to_owned());
        }));
        queue.update_rules(|rules| rules.verify_article_offsets = verify);
        let history = run(&queue, queue.db(), &xml).await;
        assert!(!server.body_counts().contains_key("discarded-2@test"));
        // Only the ordinary head and tail reads warm the playback cache.
        assert_eq!(
            *cached.lock().unwrap(),
            [parts[0].message_id.clone(), parts[4].message_id.clone()]
        );
        if let Some(reads) = reads {
            assert_eq!(history.status, JobStatus::Completed, "{order:?}");
            assert_eq!(server.body_commands(), reads);
            assert_eq!(
                server.total_wire_bytes(),
                if reads == parts.len() {
                    parts.iter().map(|a| a.wire.len()).sum::<usize>()
                } else {
                    parts[0].wire.len() + parts[1].wire.len() + parts[4].wire.len()
                }
            );
            assert_eq!(server.stat_commands(), parts.len());
            let (read, faults) = read_clip(&server, queue.db()).await;
            assert!(faults.is_empty(), "{order:?}: {faults:?}");
            assert!(read == data, "{order:?}");
        } else {
            assert_eq!(history.status, JobStatus::Failed, "{order:?}");
            assert!(
                history
                    .fail_message
                    .unwrap()
                    .contains("the NZB lacks segments")
            );
            assert!(meta(queue.db(), "/content/tv/job/job.mkv").await.is_none());
        }
    }
}

#[tokio::test]
async fn offset_verification_keeps_a_swap_while_replacing_a_short_copy() {
    use tokio::io::AsyncReadExt as _;

    let (data, parts) = distinct_parts(1025, 5);
    let mut shifted = parts.clone();
    shifted[1].wire.clone_from(&parts[2].wire);
    shifted[2].wire.clone_from(&parts[1].wire);
    // Only the backup has a full part 4. Taking its part 2 as well would
    // lose the only copy of part 3, which the first provider serves there.
    shifted[3] = placed(&parts[3].message_id, 4, 5, 5000, 3000, &data[3000..3500]);
    let mut backup = parts.clone();
    backup[2].wire.clone_from(&parts[1].wire);
    let mut repost = shifted.clone();
    let mut extra = parts[4].clone();
    "extra@test".clone_into(&mut extra.message_id);
    repost.insert(0, extra);

    // A displaced header can also mean part 3 comes first, with no spare.
    // Keep part 2 even though its backup fits the third listed slot.
    let mut moved = shifted.clone();
    moved.swap(0, 1);
    let mut moved_backup = parts.clone();
    moved_backup[1].wire.clone_from(&parts[2].wire);

    for (listed, other, number) in [
        (&shifted, &backup, 2),
        (&repost, &backup, 3),
        (&moved, &moved_backup, 3),
    ] {
        let xml = nzb(&[("Clip.mkv", listed, listed.len() * 1000, 1000)]);
        for (verify, xml) in [(false, dispute(&xml, &[number])), (true, xml)] {
            let first = LoopbackServer::start(listed.clone()).await.unwrap();
            let second = LoopbackServer::start(other.clone()).await.unwrap();
            let servers = [&first, &second];
            let queue = queue_on(&servers).await;
            queue.update_rules(|rules| rules.verify_article_offsets = verify);
            let history = run(&queue, queue.db(), &xml).await;
            assert_eq!(
                history.status,
                JobStatus::Completed,
                "first={}, verify={verify}: {:?}",
                listed[0].message_id,
                history.fail_message
            );
            assert_eq!(second.body_counts()[&parts[3].message_id], 1);
            assert_eq!(first.body_counts()[&parts[0].message_id], 1);
            let vfs = vfs_over(&servers, queue.db());
            let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
            let mut read = Vec::new();
            reader.read_to_end(&mut read).await.unwrap();
            assert!(read == data);
        }
    }
}

#[tokio::test]
async fn a_displaced_last_entry_keeps_backup_recovery_for_gaps_and_overlaps() {
    let (data, parts) = distinct_parts(1025, 5);
    for (start, end, wrong) in [
        (1000, 1500, false),
        (750, 1250, false),
        (1000, 1500, true),
        (1000, 2200, false),
    ] {
        let mut backup = parts.clone();
        repost_range(&mut backup, &data, 0, 0..start);
        repost_range(&mut backup, &data, 1, start..2000);
        let mut primary = backup.clone();
        repost_range(&mut primary, &data, 1, start..end);
        if wrong {
            // A separate gap needs a copy from the backup at another offset.
            primary[3].wire.clone_from(&parts[4].wire);
        }
        let mut listed = listing(&primary, &[4, 0, 1, 4, 3, 2]);
        "extra@test".clone_into(&mut listed[0].message_id);
        check_displaced_backup(&data, listed, backup).await;
    }
}

#[tokio::test]
async fn a_displaced_header_keeps_the_backup_for_the_required_leading_entry() {
    let (data, mut parts) = distinct_parts(1025, 2);
    for start in [1000, 500] {
        repost_range(&mut parts, &data, 0, 0..start);
        repost_range(&mut parts, &data, 1, start..2000);
        let mut listed = parts.clone();
        repost_range(&mut listed, &data, 1, start..start + 500);
        listed.swap(0, 1);
        check_displaced_backup(&data, listed, parts.clone()).await;
    }
}

/// Only the backup has the correct second part, even when the header is shorter.
async fn check_displaced_backup(data: &[u8], listed: Vec<Article>, backup: Vec<Article>) {
    use tokio::io::AsyncReadExt as _;

    let head_id = backup[0].message_id.clone();
    let second_id = backup[1].message_id.clone();
    let xml = nzb(&[("Clip.mkv", &listed, listed.len() * 1000, 1000)]);
    let first = LoopbackServer::start(listed).await.unwrap();
    let second = LoopbackServer::start(backup).await.unwrap();
    let servers = [&first, &second];
    let queue = queue_on(&servers).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(first.body_counts()[&head_id], 1);
    let counts = second.body_counts();
    // The recovered header is listed second and posted as part 1.
    // Check the backup once before classifying the file.
    assert_eq!(counts[&head_id], 1);
    assert!(counts.contains_key(&second_id));
    let vfs = vfs_over(&servers, queue.db());
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut read = Vec::new();
    reader.read_to_end(&mut read).await.unwrap();
    assert!(read == data);
}

#[tokio::test]
async fn a_misplaced_interior_start_cannot_shorten_the_tail_backup() {
    let data = noisy_mkv(1025, 5000);
    for (end, short_first) in [(5000, false), (4750, false), (5000, true)] {
        let data = &data[..end];
        let mut backup = post("d", "Clip.mkv", data, 1000);
        let mut listed = backup.clone();
        // This apparent boundary disappears when the backup supplies part 2.
        repost_range(&mut listed, data, 1, 4500..end);
        repost_range(&mut listed, data, 4, 4000..4500);
        let mut extra = backup[4].clone();
        "extra@test".clone_into(&mut extra.message_id);
        if short_first {
            // The other ID also has a copy that fits the false boundary.
            // Keep its original full copy available for the second pass.
            let mut short = listed[4].clone();
            short.message_id.clone_from(&extra.message_id);
            backup.push(short);
        }
        listed.insert(0, extra);
        if short_first {
            listed.swap(0, 5);
        }
        check_displaced_backup(data, listed, backup).await;
    }
}

#[tokio::test]
async fn a_short_final_copy_uses_the_exact_remaining_range_from_a_backup() {
    use tokio::io::AsyncReadExt as _;

    let data = noisy_mkv(1025, 5000);
    for (leading, end, served) in [
        (false, 5000, 4500),
        (true, 5000, 4500),
        (true, 4750, 4500),
        (true, 4750, 4750),
    ] {
        let mut parts = post("d", "Clip.mkv", &data[..end], 1000);
        let backup = parts[3..].to_vec();
        let tail_id = parts[4].message_id.clone();
        // A valid short tail must stay put even when another part needs a backup.
        if served == end {
            repost_range(&mut parts, &data[..end], 3, 3000..3500);
        }
        repost_range(&mut parts, &data[..end], 4, 4000..served);
        if leading {
            let mut extra = backup[1].clone();
            "extra@test".clone_into(&mut extra.message_id);
            parts.insert(0, extra);
        }
        let xml = nzb(&[("Clip.mkv", &parts, parts.len() * 1000, 1000)]);
        let first = LoopbackServer::start(parts).await.unwrap();
        let second = LoopbackServer::start(backup).await.unwrap();
        let servers = [&first, &second];
        let queue = queue_on(&servers).await;
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "leading={leading}, end={end}, served={served}: {:?}",
            history.fail_message
        );
        let counts = second.body_counts();
        // The backup is used for placement and the media readiness check.
        assert_eq!(
            counts.get(&tail_id).copied().unwrap_or(0),
            if served == end { 0 } else { 2 }
        );
        let vfs = vfs_over(&servers, queue.db());
        let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await.unwrap();
        assert!(read == data[..end]);
    }
}

#[tokio::test]
async fn a_tail_backup_must_agree_with_the_leading_repost() {
    let (mut data, mut parts) = distinct_parts(1025, 5);
    let mut extra = parts[4].clone();
    "extra@test".clone_into(&mut extra.message_id);
    repost_range(&mut parts, &data, 4, 4000..4500);
    let tail_id = parts[4].message_id.clone();
    data[4900] ^= 1;
    let backup = placed(&tail_id, 5, 5, data.len(), 4000, &data[4000..]);
    parts.insert(0, extra);
    let xml = nzb(&[("Clip.mkv", &parts, 6000, 1000)]);
    let first = LoopbackServer::start(parts).await.unwrap();
    let second = LoopbackServer::start([backup]).await.unwrap();
    let queue = queue_on(&[&first, &second]).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(second.body_counts()[&tail_id], 1);
    assert_eq!(history.status, JobStatus::Failed);
    assert_eq!(
        history.fail_message.as_deref(),
        Some("Clip.mkv: the NZB lacks segments of this file")
    );
    assert_eq!(queue.db().children(ItemId::CONTENT).await.unwrap(), []);
}

#[tokio::test]
async fn a_short_final_copy_can_follow_a_repeated_head_and_uneven_parts() {
    use tokio::io::AsyncReadExt as _;

    let (data, mut parts) = distinct_parts(1025, 5);
    let backup = parts[4].clone();
    let head_id = parts[0].message_id.clone();
    repost_range(&mut parts, &data, 1, 0..1000);
    repost_range(&mut parts, &data, 2, 1000..3000);
    repost_range(&mut parts, &data, 4, 4000..4500);
    let xml = nzb(&[("Clip.mkv", &parts, 5000, 1000)]);
    let first = LoopbackServer::start(parts).await.unwrap();
    let second = LoopbackServer::start([backup]).await.unwrap();
    let servers = [&first, &second];
    let queue = queue_on(&servers).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(first.body_counts()[&head_id], 1);
    let vfs = vfs_over(&servers, queue.db());
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut read = Vec::new();
    reader.read_to_end(&mut read).await.unwrap();
    assert!(read == data);
}

#[tokio::test]
async fn copies_of_a_segment_that_disagree_fail_the_import_in_either_order() {
    let (data, parts) = distinct_parts(1025, 5);
    let mut changed = data.clone();
    changed[1001] ^= 1;
    // Both copies of the second part have a valid CRC and claim the same range.
    let extra = post("extra", "Clip.mkv", &changed, 1000)[1].clone();
    for (at, verify) in [(1, false), (2, false), (1, true), (2, true)] {
        let mut listed = parts.clone();
        listed.insert(at, extra.clone());
        let xml = nzb(&[("Clip.mkv", &listed, 6000, 1000)]);
        let (_server, queue) = setup(listed).await;
        queue.update_rules(|rules| rules.verify_article_offsets = verify);
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(history.status, JobStatus::Failed, "{at} {verify}");
        assert_eq!(
            history.fail_message.as_deref(),
            Some("Clip.mkv: the NZB lists copies of a segment that disagree"),
            "{at} {verify}"
        );
        assert_eq!(queue.db().children(ItemId::CONTENT).await.unwrap(), []);
    }
}

#[tokio::test]
async fn a_metadata_read_can_disprove_a_uniform_layout() {
    // The prefix prompts a PAR2 probe, but contains no valid packet.
    let mut data = vec![0; 5000];
    data[..8].copy_from_slice(b"PAR2\0PKT");
    let mut parts = post("d", "data.iso", &data, 1000);
    let xml = nzb(&[("data.iso", &parts, data.len(), 1000)]);
    parts[1].wire = parts[4].wire.clone();
    let (_server, queue) = setup(parts).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("the NZB lacks segments")
    );
}

#[tokio::test]
async fn a_numbered_backup_header_keeps_its_posting_during_layout() {
    // The same IDs name a shorter posting with rotated part numbers on the
    // primary. The uneven split also forces measurement of the interior.
    for (sizes, verify) in [
        (&[200, 200][..], false),
        (&[100, 120, 130], false),
        (&[100, 120, 130], true),
    ] {
        let backup = split(sizes);
        let n = sizes.len();
        let primary = backup.iter().enumerate().map(|(i, article)| {
            placed(
                &article.message_id,
                (i + 1) % n + 1,
                n,
                100 * n,
                100 * i,
                &[0; 100],
            )
        });
        let first = LoopbackServer::start(primary).await.unwrap();
        let second = LoopbackServer::start(backup.clone()).await.unwrap();
        let queue = queue_on(&[&first, &second]).await;
        queue.update_rules(|rules| rules.verify_article_offsets = verify);
        let xml = nzb(&[("media.mkv", &backup, sizes.iter().sum(), 100)]);
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let Some(FileMeta::Nzb(file)) = meta(queue.db(), "/content/tv/job/job.mkv").await else {
            panic!("expected an imported file");
        };
        assert!(
            file.segments
                .items
                .iter()
                .map(|s| s.size as usize)
                .eq(sizes.iter().copied())
        );
        for server in [&first, &second] {
            assert_eq!(server.body_counts()[&backup[0].message_id], 1);
        }
    }
}

/// Even a matching number cannot displace a copy that fits the decoded range.
async fn check_split(primary: Vec<Article>, backup: Vec<Article>, sizes: [usize; 2]) {
    let xml = nzb_segments([(
        "media.mkv",
        primary.iter().zip(sizes.map(|n| n + n / 50 + 1)),
    )]);
    let first = LoopbackServer::start(primary).await.unwrap();
    let second = LoopbackServer::start(backup).await.unwrap();
    let servers = [&first, &second];
    let queue = queue_on(&servers).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(file)) = meta(queue.db(), "/content/tv/job/job.mkv").await else {
        panic!("expected an imported file");
    };
    assert!(
        file.segments
            .items
            .iter()
            .map(|s| s.size as usize)
            .eq(sizes)
    );
    let vfs = vfs_over(&servers, queue.db());
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut data = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut data)
        .await
        .unwrap();
    assert_eq!(data, mkv(sizes.iter().sum(), 1));
}

#[tokio::test]
async fn a_header_is_reclassified_using_the_copy_that_ends_at_the_next_part() {
    for (len, matching_backup) in [(100, false), (100, true), (250, false), (250, true)] {
        let mut primary = split(&[200, 200]);
        let id = &primary[0].message_id;
        let mut bytes = mkv(len, 2);
        if matching_backup {
            // Keeping this header's classification would try to open a RAR.
            bytes[..7].copy_from_slice(b"Rar!\x1a\x07\x00");
        }
        let wrong = placed(id, 1, 2, 400, 0, &bytes);
        let backup = if matching_backup {
            primary[0] = placed(id, 2, 2, 400, 0, &mkv(200, 1));
            wrong
        } else {
            std::mem::replace(&mut primary[0], wrong)
        };
        check_split(primary, vec![backup], [200, 200]).await;
    }
}

#[tokio::test]
async fn a_matching_number_cannot_shorten_overlap_or_extend_the_tail() {
    for (head, offset, len) in [
        (100, 100, 100),
        (100, 100, 250),
        (200, 100, 200),
        (200, 200, 250),
    ] {
        let mut primary = split(&[head, 200]);
        let id = &primary[1].message_id;
        let backup = placed(id, 2, 2, head + 200, offset, &vec![2; len]);
        primary[1] = placed(id, 1, 2, head + 200, head, &[1; 200]);
        check_split(primary, vec![backup], [head, 200]).await;
    }
}

#[tokio::test]
async fn stored_numbers_come_from_the_nzb_even_when_the_post_disagrees() {
    let (data, parts) = distinct_parts(1025, 2);
    let xml = String::from_utf8(nzb(&[("Clip.mkv", &parts, data.len(), 1000)])).unwrap();
    for (from, to, expected) in [
        (2, 3, [1, 3]),
        (1, 0, [0, 0]),
        (1, -1, [0, 0]),
        (2, i64::from(u32::MAX) + 1, [0, 0]),
    ] {
        let xml = xml.replace(&format!(r#"number="{from}""#), &format!(r#"number="{to}""#));
        let (_server, queue) = setup(parts.clone()).await;
        let history = run(&queue, queue.db(), xml.as_bytes()).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let Some(FileMeta::Nzb(file)) = meta(queue.db(), "/content/tv/job/job.mkv").await else {
            panic!("expected a stored NZB file");
        };
        let numbers: Vec<_> = file
            .segments
            .items
            .iter()
            .map(|s| s.number.map_or(0, std::num::NonZeroU32::get))
            .collect();
        assert_eq!(numbers, expected);
    }
}

#[tokio::test]
async fn a_numbering_gap_prompts_measurement_without_rejecting_complete_data() {
    let (data, parts) = distinct_parts(1025, 5);
    let xml = String::from_utf8(nzb(&[("Clip.mkv", &parts, data.len(), 1000)]))
        .unwrap()
        .replace(r#"number="5""#, r#"number="6""#);
    let mut repost = parts.clone();
    repost[1].wire.clone_from(&parts[4].wire);
    repost[2].wire.clone_from(&parts[1].wire);
    let (_server, queue) = setup(repost).await;
    let history = run(&queue, queue.db(), xml.as_bytes()).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("the NZB lacks segments")
    );

    let (server, queue) = setup(parts).await;
    let history = run(&queue, queue.db(), xml.as_bytes()).await;
    assert_eq!(history.status, JobStatus::Completed);
    let (read, faults) = read_clip(&server, queue.db()).await;
    assert!(read == data && faults.is_empty());
}

/// Imports `order` of a post of `parts` parts: an article listed twice in place of a
/// part the NZB lacks, under part numbers that run on without a gap. `probes`
/// lists the posted parts the importer may ask for again to fill that gap.
async fn import_with_a_repeated_article(order: &[usize], parts: usize, probes: &[usize]) {
    let (_, c) = distinct_parts(52, parts);
    let listed = listing(&c, order);
    let (server, queue) = setup(c.clone()).await;
    let db = queue.db().clone();

    let xml = nzb(&[("Clip.mkv", &listed, listed.len() * 1000, 1000)]);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed, "{order:?}");
    let reason = history.fail_message.unwrap();
    assert!(
        reason.contains("the NZB lacks segments"),
        "{order:?}: {reason}"
    );
    // The header, each listed entry, then at most one placement probe per
    // repeated id and one for the first part beyond the gap.
    let mut budget = downloads::Budget::measured(&listed);
    for &i in probes {
        budget.allow(&c[i]);
    }
    budget.check(
        "missing part",
        &server,
        c.iter().map(|a| a.wire.len()).sum(),
        0,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_article_listed_twice_before_a_lacking_part_fails_the_import() {
    import_with_a_repeated_article(&[0, 4, 1, 3, 4], 5, &[3, 4]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_article_listed_twice_after_a_lacking_part_fails_the_import() {
    import_with_a_repeated_article(&[0, 1, 3, 4, 4], 5, &[3, 4]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_articles_listed_twice_in_place_of_lacking_parts_fail_the_import() {
    import_with_a_repeated_article(&[0, 1, 5, 3, 4, 5, 6, 8, 9, 9], 10, &[3, 5, 9]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_article_listed_twice_with_no_part_lacking_imports_each_part_once() {
    let (data, c) = distinct_parts(53, 5);
    let listed = listing(&c, &[0, 1, 2, 2, 3, 4]);
    let (server, queue) = setup(c.clone()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &nzb(&[("Clip.mkv", &listed, 6000, 1000)])).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
        panic!("clip imported")
    };
    let ids: Vec<_> = f.segments.items.iter().map(|s| s.id.as_str()).collect();
    let posted: Vec<_> = c.iter().map(|a| a.message_id.as_str()).collect();
    assert_eq!(ids, posted);
    let (bytes, filled) = read_clip(&server, &db).await;
    assert!(bytes == data, "the clip reads back");
    assert!(filled.is_empty(), "{filled:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_found_under_an_article_listed_twice_on_another_provider_imports() {
    use tokio::io::AsyncReadExt as _;
    let (data, c) = distinct_parts(54, 5);
    // The NZB lists the fifth article twice and not the third. The second provider
    // holds the third part under the fifth article's id.
    let listed = listing(&c, &[0, 4, 1, 3, 4]);
    let mut backup = c.clone();
    backup[4].wire.clone_from(&c[2].wire);
    let first = LoopbackServer::start(c.clone()).await.unwrap();
    let mut fallback = downloads::Budget::default();
    fallback.allow(&backup[3]);
    fallback.allow(&backup[4]);
    let second = LoopbackServer::start(backup).await.unwrap();
    let queue = queue_on(&[&first, &second]).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &nzb(&[("Clip.mkv", &listed, 5000, 1000)])).await;
    let posted = c.iter().map(|a| a.wire.len()).sum();
    let mut primary = downloads::Budget::measured(&listed);
    // Placement probes for the gap and another read of the shared id.
    for i in [3, 4, 4] {
        primary.allow(&c[i]);
    }
    primary.check("primary", &first, posted, 4);
    fallback.check("fallback", &second, posted, 0);
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let Some(FileMeta::Nzb(f)) = meta(&db, "/content/tv/job/job.mkv").await else {
        panic!("clip imported")
    };
    let got: Vec<_> = f.segments.items.iter().map(|s| s.size).collect();
    assert_eq!(got, [1000; 5]);
    let numbers: Vec<_> = f
        .segments
        .items
        .iter()
        .map(|s| s.number.map(std::num::NonZeroU32::get))
        .collect();
    assert_eq!(numbers, [Some(1), Some(3), None, Some(4), None]);
    // Each offset from the provider that holds it.
    let vfs = vfs_over(&[&first, &second], &db);
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes == data, "the clip reads back");
    // Without the second provider, the third part is nowhere. Its place is filled and
    // never served the fifth part's bytes; one of five segments is past the gap caps.
    let vfs = vfs_on(&first, &db);
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut bytes = Vec::new();
    let read = reader.read_to_end(&mut bytes).await;
    assert!(
        read.as_ref()
            .is_err_and(|error| error.to_string().contains("unavailable")),
        "{read:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_in_the_part_numbers_of_an_article_listed_twice_does_not_fail_a_complete_file() {
    use tokio::io::AsyncReadExt as _;
    let (data, c) = distinct_parts(55, 5);
    // The NZB lists the fifth article twice and not the third, and numbers its entries
    // 1, 2, 3, 4, 6. The second provider holds the third part under the fifth article's id.
    let listed = listing(&c, &[0, 1, 4, 3, 4]);
    let mut backup = c.clone();
    backup[4].wire.clone_from(&c[2].wire);
    let first = LoopbackServer::start(c.clone()).await.unwrap();
    let second = LoopbackServer::start(backup).await.unwrap();
    let xml = String::from_utf8(nzb(&[("Clip.mkv", &listed, 5000, 1000)])).unwrap();
    let xml = xml.replace(r#"number="5""#, r#"number="6""#);

    // Only one provider: the third part is nowhere, as the gap said.
    let queue = queue_on(&[&first]).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, xml.as_bytes()).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.contains("the NZB lacks segments"), "{reason}");

    let queue = queue_on(&[&first, &second]).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, xml.as_bytes()).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let vfs = vfs_over(&[&first, &second], &db);
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes == data, "the clip reads back");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_file_with_an_article_listed_twice_reads_each_part_from_the_provider_holding_it() {
    let clip = post("c", "Clip.mkv", &mkv(200_000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 200_000, 1000)]);
    let inner = post("n", "release.nzb", &release, 1000);
    assert!(inner.len() > 5, "{}", inner.len());
    // The NZB lists the fifth article twice and not the third. The second provider
    // holds the third part under the fifth article's id. Reading the NZB file must take
    // each part from the provider that holds it, not one body for both places.
    let order: Vec<usize> = [0, 1, 4].into_iter().chain(3..inner.len()).collect();
    let listed = listing(&inner, &order);
    let outer = nzb(&[("release.nzb", &listed, release.len(), 1000)]);
    let mut backup = inner.clone();
    backup[4].wire.clone_from(&inner[2].wire);
    let first = LoopbackServer::start([clip.clone(), inner].concat())
        .await
        .unwrap();
    let second = LoopbackServer::start([clip, backup].concat())
        .await
        .unwrap();
    let queue = queue_on(&[&first, &second]).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &outer).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inner_nzb_with_a_repost_is_measured_when_read() {
    let clip = post("c", "Clip.mkv", &mkv(200_000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 200_000, 1000)]);
    let inner = post("n", "release.nzb", &release, 1000);
    let last = inner.len() - 1;
    assert!(last > 4, "{last}");
    // The third part left out, a repost of the last listed after the first: the count
    // and both ends fit, so the layout is trusted. Reading the NZB file finds the shift.
    let mut repost = inner[last].clone();
    repost.message_id = "repost@test".to_owned();
    let listed = [&inner[..1], &[repost.clone()], &inner[1..2], &inner[3..]].concat();
    let outer = nzb(&[("release.nzb", &listed, release.len(), 1000)]);
    let (_server, queue) = setup([clip, inner, vec![repost]].concat()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &outer).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.contains("the NZB lacks segments"), "{reason}");
}

/// Imports a post of `parts` parts whose NZB leaves out the parts in `lacking` and lists
/// a repost of part `part` at listing position `at` for each `(part, at)` in `reposts`.
/// The part numbers run on without a gap. Returns the posted bytes, the listing order
/// (a repost `i` as `parts + i`) and the server.
// ponytail: the import cannot tell such a listing from a clean one without reading every
// article (#2026), so it completes; the first read finds the slots.
async fn import_with_reposts(
    parts: usize,
    lacking: &[usize],
    reposts: &[(usize, usize)],
) -> (Vec<u8>, Vec<usize>, LoopbackServer, TestDb) {
    let (data, mut c) = distinct_parts(55, parts);
    let mut order: Vec<usize> = (0..parts).filter(|i| !lacking.contains(i)).collect();
    for (i, &(part, at)) in reposts.iter().enumerate() {
        let mut repost = c[part].clone();
        repost.message_id = format!("repost-{i}@test");
        c.push(repost);
        order.insert(at, parts + i);
    }
    let listed = listing(&c, &order);
    let (server, queue) = setup(c.clone()).await;
    let db = queue.db().clone();

    let xml = nzb(&[("Clip.mkv", &listed, listed.len() * 1000, 1000)]);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Completed, "{reposts:?}");
    (data, order, server, queue.into_db())
}

/// [`import_with_reposts`], then reads the clip back: a segment whose listed article is
/// posted elsewhere is filled and reported, and never serves another part's bytes.
async fn read_with_reposts(parts: usize, lacking: &[usize], reposts: &[(usize, usize)]) {
    let (data, order, server, db) = import_with_reposts(parts, lacking, reposts).await;
    let posted_at = |i: usize| if i < parts { i } else { reposts[i - parts].0 };
    let shifted: Vec<usize> = order
        .iter()
        .enumerate()
        .filter(|&(slot, &i)| posted_at(i) != slot)
        .map(|(slot, _)| slot)
        .collect();
    assert!(!shifted.is_empty(), "{reposts:?}");
    let (bytes, filled) = read_clip(&server, &db).await;
    assert_eq!(bytes.len(), data.len());
    for (slot, (read, posted)) in bytes.chunks(1000).zip(data.chunks(1000)).enumerate() {
        if shifted.contains(&slot) {
            assert!(
                read.iter().all(|&b| b == 0),
                "{reposts:?}: slot {slot} filled"
            );
        } else {
            assert!(read == posted, "{reposts:?}: slot {slot} as posted");
        }
    }
    let corrupt: Vec<_> = shifted.iter().map(|&slot| (slot, Fault::Corrupt)).collect();
    assert_eq!(filled, corrupt, "{reposts:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repost_listed_before_a_lacking_part_reads_as_filled_segments() {
    read_with_reposts(200, &[100], &[(199, 98)]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repost_listed_after_a_lacking_part_reads_as_filled_segments() {
    read_with_reposts(200, &[100], &[(199, 102)]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_reposts_listed_in_place_of_lacking_parts_read_as_filled_segments() {
    read_with_reposts(300, &[50, 250], &[(10, 48), (299, 251)]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repost_far_from_a_lacking_part_fails_the_read_past_the_damage_caps() {
    use tokio::io::AsyncReadExt as _;
    // The issue's listing: 5 parts, the third left out, a repost of the fifth after the
    // first. Two of five segments are filled, past what playback tolerates.
    let (_, _, server, db) = import_with_reposts(5, &[2], &[(4, 1)]).await;
    let vfs = vfs_on(&server, &db);
    let (_, mut reader) = open(&vfs, "/content/tv/job/job.mkv").await;
    let mut bytes = Vec::new();
    let error = reader.read_to_end(&mut bytes).await.unwrap_err();
    assert!(error.to_string().contains("unavailable"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn media_with_the_wrong_signature_fails() {
    let c = post("c", "Clip.mkv", &[1; 4000], 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    let (_server, queue) = setup(c).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert_eq!(
        history.fail_message.as_deref(),
        Some("Not a valid mkv file: job.mkv")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn samples_and_blocked_files_are_dropped_and_owners_need_their_media() {
    let m = post("m", "Clip.mkv", &mkv(10_000, 1), 1000);
    let p = post("p", "Clip-proof.mkv", &mkv(1000, 2), 1000);
    let n = post("n", "notes.txt", &[3; 1000], 1000);
    let xml = nzb(&[
        ("Clip.mkv", &m, 10_000, 1000),
        ("Clip-proof.mkv", &p, 1000, 1000),
        ("notes.txt", &n, 1000, 1000),
    ]);
    let (_server, queue) = setup([m.clone(), p, n].concat()).await;
    let db = queue.db().clone();
    queue.update_rules(|r| r.blocklist = vec!["NOTES*".to_owned()]);

    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let files = db
        .children(
            db.item_by_path("/content/tv/job")
                .await
                .unwrap()
                .unwrap()
                .id,
        )
        .await
        .unwrap();
    let names: Vec<_> = files.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["job.mkv"]);

    queue.update_rules(|r| {
        r.owners = [("tv".to_owned(), vec![media::Kind::Audio, media::Kind::Book])].into();
    });
    let history = run(&queue, &db, &nzb(&[("Clip.mkv", &m, 10_000, 1000)])).await;
    assert_eq!(
        history.fail_message.as_deref(),
        Some("No audio or book files found.")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn categories_get_folders_before_any_download() {
    let (_server, queue) = setup(Vec::new()).await;
    queue
        .add_categories(&["movies", "movies", " "])
        .await
        .unwrap();

    let folders = queue.db().children(ItemId::CONTENT).await.unwrap();
    let names: Vec<_> = folders.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["movies"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_job_does_not_hold_up_the_next_one() {
    let c = post("c", "Clip One.mkv", &mkv(4000, 1), 1000);
    let d = post("d", "Clip Two.mkv", &mkv(4000, 2), 1000);
    // The first BODY, which belongs to whichever job starts first, stalls.
    let server =
        LoopbackServer::start_stalling([c.clone(), d.clone()].concat(), 0, Duration::from_secs(3))
            .await
            .unwrap();
    // Enough connections that no request of the other job pipelines behind the stalled one.
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let queue = queue_sized(&[&server], &path, 16).await;
    let db = queue.db().clone();
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    queue
        .enqueue(&job, &nzb(&[("Clip One.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();
    queue
        .enqueue(&job, &nzb(&[("Clip Two.mkv", &d, 4000, 1000)]))
        .await
        .unwrap();
    let queue = Arc::new(queue);
    let worker = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.run().await }
    });
    let finished = |n: usize| {
        let db = db.clone();
        async move {
            while db.history().await.unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    tokio::time::timeout(Duration::from_secs(2), finished(1))
        .await
        .expect("the other job finished during the stall");
    tokio::time::timeout(Duration::from_secs(10), finished(2))
        .await
        .expect("the stalled job finished after it");
    worker.abort();
    let mut folders: Vec<_> = db
        .history()
        .await
        .unwrap()
        .into_iter()
        .map(|(h, path)| {
            assert_eq!(h.status, JobStatus::Completed, "{:?}", h.fail_message);
            path.unwrap()
        })
        .collect();
    folders.sort();
    assert_eq!(folders, ["/content/tv/job", "/content/tv/job (2)"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_attempt_is_requeued_and_retried() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let server = LoopbackServer::start_stalling(c.clone(), 0, Duration::from_secs(5))
        .await
        .unwrap();
    // The stalled connection outlives the first attempt: its abandoned reply is still
    // drained. Enough connections that no request of the retry pipelines behind it.
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let queue = queue_sized(&[&server], &path, 16)
        .await
        .with_stall_timeout(Duration::from_millis(300));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let queued = queue.db().queue().await.unwrap();
    assert_eq!(queued.len(), 1, "requeued, not failed");
    assert_eq!(queued[0].stuck_count, 1);
    assert!(queue.process_next().await);
    let done = queue.db().history_entry(id).await.unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.fail_message);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_whose_hung_requests_hold_every_slot_is_requeued() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let server = LoopbackServer::start(c.clone()).await.unwrap();
    server.stall_article(&c[0].message_id, 1, Duration::from_secs(3));
    // One download slot: the job's first hung request holds all of them.
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let (queue, _) = queue_budgeted(&[&server], &path, 4, 1).await;
    let queue = queue.with_stall_timeout(Duration::from_millis(300));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();

    let started = std::time::Instant::now();
    assert!(queue.process_next().await);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "caught before the hung reply came: {:?}",
        started.elapsed()
    );
    let queued = queue.db().queue().await.unwrap();
    assert_eq!(queued.len(), 1, "requeued, not failed");
    assert_eq!(queued[0].stuck_count, 1);
    assert_eq!(queued[0].id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_behind_its_previous_attempts_hung_request_is_requeued() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let server = LoopbackServer::start(c.clone()).await.unwrap();
    server.stall_article(&c[0].message_id, 1, Duration::from_secs(3));
    // One download slot. The first attempt's hung request keeps it after the attempt ends,
    // so the retry holds no slot at all.
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let (queue, client) = queue_budgeted(&[&server], &path, 4, 1).await;
    let queue = queue.with_stall_timeout(Duration::from_millis(300));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();

    let started = std::time::Instant::now();
    assert!(queue.process_next().await);
    assert!(queue.process_next().await);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the retry was caught while the hung request still held the slot: {:?}",
        started.elapsed()
    );
    let queued = queue.db().queue().await.unwrap();
    assert_eq!(queued.len(), 1, "requeued, not failed");
    assert_eq!(queued[0].stuck_count, 2);

    // Once the hung request ends, the next attempt gets the slot and completes.
    while client.free_permits() != Some(1) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(queue.process_next().await);
    let done = queue.db().history_entry(id).await.unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.fail_message);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_waiting_behind_another_jobs_hung_request_is_not_stuck() {
    let c = post("c", "Clip One.mkv", &mkv(1000, 1), 1000);
    let d = post("d", "Clip Two.mkv", &mkv(1000, 2), 1000);
    let server = LoopbackServer::start([c.clone(), d.clone()].concat())
        .await
        .unwrap();
    server.stall_article(&c[0].message_id, 1, Duration::from_millis(1500));
    // One download slot. The first job's hung request keeps it after that job ends.
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let (queue, client) = queue_budgeted(&[&server], &path, 4, 1).await;
    let queue = queue.with_stall_timeout(Duration::from_millis(300));
    let submission = |file_name| Submission {
        file_name,
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let first = queue
        .enqueue(
            &submission("one.nzb"),
            &nzb(&[("Clip One.mkv", &c, 1000, 1000)]),
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert_eq!(queue.db().queue().await.unwrap()[0].stuck_count, 1);
    assert_eq!(
        client.free_permits(),
        Some(0),
        "the hung request holds the slot"
    );
    assert!(queue.remove_job(first).await.unwrap());
    let second = queue
        .enqueue(
            &submission("two.nzb"),
            &nzb(&[("Clip Two.mkv", &d, 1000, 1000)]),
        )
        .await
        .unwrap();

    // The second job waits for the slot; the first job's hang is not its stall.
    assert!(queue.process_next().await);
    let done = queue.db().history_entry(second).await.unwrap();
    let done = done.expect("finished, not requeued");
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.fail_message);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_jobs_whose_hung_requests_share_every_slot_are_requeued() {
    // One article each, so each job's first request takes one of the two slots.
    let c = post("c", "Clip One.mkv", &mkv(1000, 1), 1000);
    let d = post("d", "Clip Two.mkv", &mkv(1000, 2), 1000);
    let server = LoopbackServer::start([c.clone(), d.clone()].concat())
        .await
        .unwrap();
    for article in c.iter().chain(&d) {
        server.stall_article(&article.message_id, 1, Duration::from_secs(3));
    }
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let (queue, _) = queue_budgeted(&[&server], &path, 4, 2).await;
    let queue = Arc::new(queue.with_stall_timeout(Duration::from_millis(300)));
    let db = queue.db().clone();
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    for (name, articles) in [("Clip One.mkv", &c), ("Clip Two.mkv", &d)] {
        queue
            .enqueue(&job, &nzb(&[(name, articles, 1000, 1000)]))
            .await
            .unwrap();
    }
    let worker = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.run().await }
    });

    let requeued = async {
        loop {
            let queued = db.queue().await.unwrap();
            if queued.iter().filter(|j| j.stuck_count > 0).count() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(2), requeued)
        .await
        .expect("both jobs were caught before the hung replies came");
    worker.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_waiting_behind_playback_for_every_slot_is_not_stuck() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let x = post("x", "other.bin", &[9; 1000], 1000);
    let server = LoopbackServer::start([c.clone(), x.clone()].concat())
        .await
        .unwrap();
    server.stall_article(&x[0].message_id, 1, Duration::from_millis(1500));
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let (queue, client) = queue_budgeted(&[&server], &path, 4, 1).await;
    let queue = queue.with_stall_timeout(Duration::from_millis(300));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();
    // A slow playback read holds the only slot.
    let playback = tokio::spawn({
        let (client, id) = (Arc::clone(&client), x[0].message_id.clone());
        async move {
            client
                .body(&id, infinidysk_nntp::Workload::Stream, None)
                .await
                .map(drop)
        }
    });
    while client.free_permits() != Some(0) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let started = std::time::Instant::now();
    assert!(queue.process_next().await);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the job waited for the slot"
    );
    let done = queue.db().history_entry(id).await.unwrap();
    let done = done.expect("finished, not requeued");
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.fail_message);
    playback.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_waiting_on_a_backup_provider_behind_playback_is_not_stuck() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let x = post("x", "other.bin", &[9; 1000], 1000);
    // Primary lacks every article; backup has both the import and playback's stalled article.
    let primary = LoopbackServer::start([]).await.unwrap();
    let backup = LoopbackServer::start([c.clone(), x.clone()].concat())
        .await
        .unwrap();
    backup.stall_article(&x[0].message_id, 1, Duration::from_millis(1500));

    let make = |port, priority, key: &str, max_connections, pipeline_depth| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections,
            pipeline_depth,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: key.to_owned(),
            name: String::new(),
            priority,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make(primary.addr().port(), 0, "p0", 4, 2),
        make(backup.addr().port(), 1, "p1", 1, 1),
    ]));
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db, Arc::clone(&client)).with_stall_timeout(Duration::from_millis(300));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();

    // Playback falls through to backup and holds backup's only slot while primary stays free.
    let playback = tokio::spawn({
        let (client, id) = (Arc::clone(&client), x[0].message_id.clone());
        async move {
            client
                .body(&id, infinidysk_nntp::Workload::Stream, None)
                .await
                .map(drop)
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.provider_background_budget(1).map(|b| b.pool_free) != Some(0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("playback took backup's only slot");
    assert_eq!(
        client.background_free_permits(),
        Some(6),
        "primary still has free background slots"
    );

    let started = std::time::Instant::now();
    assert!(queue.process_next().await);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the job waited for backup's slot"
    );
    let done = queue.db().history_entry(id).await.unwrap();
    let done = done.expect("finished, not requeued");
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.fail_message);
    playback.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_hung_on_a_backup_provider_is_requeued() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let primary = LoopbackServer::start([]).await.unwrap();
    let backup = LoopbackServer::start(c.clone()).await.unwrap();
    backup.stall_article(&c[0].message_id, 1, Duration::from_secs(3));

    let make = |port, priority, key: &str, max_connections, pipeline_depth| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections,
            pipeline_depth,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::with_own_downloads(endpoint, config).unwrap(),
            key: key.to_owned(),
            name: String::new(),
            priority,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make(primary.addr().port(), 0, "p0", 4, 2),
        make(backup.addr().port(), 1, "p1", 1, 1),
    ]));
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db, client).with_stall_timeout(Duration::from_millis(300));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();

    let started = std::time::Instant::now();
    assert!(queue.process_next().await);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "caught before the hung backup reply came: {:?}",
        started.elapsed()
    );
    let queued = queue.db().queue().await.unwrap();
    assert_eq!(queued.len(), 1, "requeued, not failed");
    assert_eq!(queued[0].stuck_count, 1);
    assert_eq!(queued[0].id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_an_importing_job_cancels_its_import() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let (server, queue) = setup(c.clone()).await;
    // The first BODY is never answered, so the import only ends if it is cancelled.
    let (arrived, _release) = server.hold_article(&c[0].message_id);
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue
        .enqueue(&job, &nzb(&[("Clip.mkv", &c, 4000, 1000)]))
        .await
        .unwrap();
    let queue = Arc::new(queue);
    let importing = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.process_next().await }
    });
    arrived.await.unwrap();
    assert_eq!(queue.active(), [id]);

    assert!(queue.remove_job(id).await.unwrap());
    let processed = tokio::time::timeout(Duration::from_secs(2), importing)
        .await
        .expect("the import ended once its job was removed")
        .unwrap();
    assert!(processed);
    assert!(queue.active().is_empty(), "the slot is free");
    let bodies = server.body_commands();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        server.body_commands(),
        bodies,
        "no article fetched after it ended"
    );
    let db = queue.db();
    assert_eq!(db.queue().await.unwrap().len(), 0, "not queued");
    assert!(db.history_entry(id).await.unwrap().is_none());
    assert_eq!(db.history().await.unwrap().len(), 0, "no history");
    assert!(db.item_by_path("/content/tv/job").await.unwrap().is_none());
    assert!(!queue.remove_job(id).await.unwrap(), "already gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_queue_and_paused_jobs_wait_for_resume() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    let (_server, queue) = setup(c).await;
    queue.set_paused(true).await.unwrap();
    queue.restore().await.unwrap();
    assert!(queue.is_paused(), "the pause is stored");
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: -2,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, &xml).await.unwrap();
    assert!(!queue.process_next().await, "the queue is paused");
    queue.set_paused(false).await.unwrap();
    assert!(!queue.process_next().await, "the job was added paused");
    assert_eq!(queue.pause_jobs(&[id], false).await.unwrap(), 1);
    assert!(queue.process_next().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_nzb_queues_once_and_invalid_ones_fail_at_once() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    let (_server, queue) = setup(c).await;
    let db = queue.db().clone();
    let job = |category| Submission {
        file_name: "job.nzb",
        category,
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job("tv"), &xml).await.unwrap();
    assert_eq!(queue.enqueue(&job("movies"), &xml).await.unwrap(), id);
    let queued = db.queue().await.unwrap();
    assert_eq!((queued.len(), queued[0].category.as_str()), (1, "tv"));
    assert!(queue.process_next().await);
    assert_ne!(
        queue.enqueue(&job("tv"), &xml).await.unwrap(),
        id,
        "a finished job does not count"
    );

    assert!(queue.enqueue(&job("tv"), b"<nzb/>").await.is_err());
    let failed = db
        .history()
        .await
        .unwrap()
        .into_iter()
        .filter(|(h, _)| h.status == JobStatus::Failed)
        .count();
    assert_eq!(failed, 1, "the invalid NZB is in history");
}

/// Posts `xml` as the file `release.nzb` and returns the NZB of a job holding only that.
fn wrap(prefix: &str, xml: &[u8], articles: &mut Vec<Article>) -> Vec<u8> {
    let posted = post(prefix, "release.nzb", xml, 1000);
    let outer = nzb(&[("release.nzb", &posted, xml.len(), 1000)]);
    articles.extend(posted);
    outer
}

#[tokio::test]
async fn repair_of_a_damaged_inner_nzb_keeps_the_inner_source_and_password() {
    let archive = fixture("archive/tests/fixtures/aes-5.rar");
    let packed = post("repair-inner", "pack.rar", &archive, 1000);
    let release = String::from_utf8(nzb(&[("pack.rar", &packed, archive.len(), 1000)]))
        .unwrap()
        .replacen(
            "<nzb>",
            "<nzb><head><meta type=\"password\">test</meta></head>",
            1,
        );
    let mut articles = packed[1..].to_vec();
    let outer = wrap("repair-wrapper", release.as_bytes(), &mut articles);
    let (_server, queue) = setup(articles).await;
    queue.enable_par2();
    let db = queue.db();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "job{{wrong}}.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &outer,
        )
        .await
        .unwrap();
    let original = db.queue().await.unwrap()[0].nzb_blob;
    assert!(queue.process_next().await);
    let pending = db.queue().await.unwrap();
    assert_eq!(pending.len(), 1, "damaged inner content waits for repair");
    assert_ne!(
        pending[0].nzb_blob, original,
        "repair must own the inner NZB"
    );
    let stored = db.blob(pending[0].nzb_blob).await.unwrap().unwrap();
    assert_eq!(blob::decode_nzb(&stored).unwrap(), release.as_bytes());
    assert_eq!(pending[0].file_name, "job.nzb");
    let repair = db
        .par2_result(infinidysk_db::repair::Owner::Queue(id), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repair.nzb_blob, Some(pending[0].nzb_blob.0));
    assert_eq!(repair.state, 0);
    assert!(
        !queue.process_next().await,
        "parked work waits for its retry time"
    );

    // On restart the wrapper is gone. Its original name cannot be verified.
    db.cancel_par2(repair.id, infinidysk_db::now_ms())
        .await
        .unwrap();
    let (queue, seen) = observed(queue);
    queue.restore().await.unwrap();
    assert!(queue.process_next().await);
    let reports = seen.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, id);
    assert_eq!(reports[0].1, "Unnamed NZB");
}

#[tokio::test]
async fn an_ambiguous_inner_header_keeps_the_wrapper_for_sab_retry() {
    let archive = fixture("archive/tests/fixtures/aes-4hp.rar");
    let mut articles = post("ambiguous-inner", "pack.rar", &archive, 1000);
    let release = String::from_utf8(nzb(&[("pack.rar", &articles, archive.len(), 1000)]))
        .unwrap()
        .replacen(
            "<nzb>",
            "<nzb><head><meta type=\"password\">placeholder-wrong</meta></head>",
            1,
        );
    let outer = wrap("ambiguous-wrapper", release.as_bytes(), &mut articles);
    let (_server, queue) = setup(articles).await;
    queue.enable_par2();
    let db = queue.db();

    let first = run(&queue, db, &outer).await;
    assert!(db.par2_jobs().await.unwrap().is_empty());
    let id = queue.retry(first.id).await.unwrap();
    let queued = db.queue().await.unwrap()[0].nzb_blob;
    let queued = db.blob(queued).await.unwrap().unwrap();
    assert_eq!(blob::decode_nzb(&queued).unwrap(), outer);
    assert!(queue.process_next().await);
    let retried = db.history_entry(id).await.unwrap().unwrap();

    for history in [first, retried] {
        assert_eq!(history.status, JobStatus::Failed);
        assert_eq!(
            history.fail_message.as_deref(),
            Some("pack.rar: wrong archive password, or the encrypted header is damaged.")
        );
        let stored = db.blob(history.nzb_blob.unwrap()).await.unwrap().unwrap();
        assert_eq!(blob::decode_nzb(&stored).unwrap(), outer);
    }
    assert!(db.par2_jobs().await.unwrap().is_empty());
    assert_eq!(db.children(ItemId::CONTENT).await.unwrap(), []);
}

#[tokio::test]
async fn a_dropped_inner_nzb_file_waits_for_par2_instead_of_failing_empty() {
    let missing = post("missing-obfuscated", "obfuscated", &[1; 1000], 1000);
    let parity = fixture("par2/tests/fixtures/set.par2");
    let index = post("surviving-index", "set.par2", &parity, 32 << 10);
    let release = nzb(&[
        ("obfuscated", &missing, 1000, 1000),
        ("set.par2", &index, parity.len(), 32 << 10),
    ]);
    let mut articles = index;
    let outer = wrap("missing-wrapper", &release, &mut articles);
    let (_server, queue) = setup(articles).await;
    queue.enable_par2();
    let db = queue.db();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "input.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &outer,
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert!(
        db.history_entry(id).await.unwrap().is_none(),
        "repair must be requested before failure"
    );
    let pending = db.queue().await.unwrap();
    assert_eq!(pending.len(), 1);
    let stored = db.blob(pending[0].nzb_blob).await.unwrap().unwrap();
    assert_eq!(blob::decode_nzb(&stored).unwrap(), release);
    let repair = db
        .par2_result(infinidysk_db::repair::Owner::Queue(id), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repair.nzb_blob, Some(pending[0].nzb_blob.0));
    assert_eq!(repair.state, 0);
}

async fn names_in(db: &Db, path: &str) -> Vec<String> {
    let dir = db.item_by_path(path).await.unwrap().unwrap();
    let files = db.children(dir.id).await.unwrap();
    files.into_iter().map(|i| i.name).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_holding_only_an_nzb_imports_the_release_it_names() {
    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    let inner = post("n", "release.nzb", &release, 1000);
    let info = post("i", "release.nfo", &[3; 500], 1000);
    let outer = nzb(&[
        ("release.nzb", &inner, release.len(), 1000),
        ("release.nfo", &info, 500, 1000),
    ]);
    let (_server, queue) = setup([clip, inner, info].concat()).await;
    let db = queue.db().clone();
    queue.update_rules(|r| {
        r.owners = [("tv".to_owned(), vec![media::Kind::Video])].into();
    });

    let history = run(&queue, &db, &outer).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(names_in(&db, "/content/tv/job").await, ["job.mkv"]);
    let stored = db.blob(history.nzb_blob.unwrap()).await.unwrap().unwrap();
    assert_eq!(blob::decode_nzb(&stored).unwrap(), release);
    let listed: u64 = infinidysk_queue::nzb::parse(&release)
        .unwrap()
        .files
        .iter()
        .map(infinidysk_queue::nzb::File::bytes)
        .sum();
    assert_eq!(history.total_bytes, listed);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_inside_a_stored_archive_is_followed() {
    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    let archive = sevenzip(&[("release.nzb", &release)]);
    let pack = post("p", "pack.7z", &archive, 1000);
    let outer = nzb(&[("pack.7z", &pack, archive.len(), 1000)]);
    let (_server, queue) = setup([clip, pack].concat()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &outer).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(names_in(&db, "/content/tv/job").await, ["job.mkv"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_inside_a_rar_or_compressed_is_followed() {
    use std::io::Write as _;

    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    let chunk = Chunk {
        name: "release.nzb",
        total: release.len() as u64,
        data: &release,
        split_before: false,
        split_after: false,
        service: 0,
    };
    let rar = rar5_volume(0, true, &[chunk]);
    let packed = post("r", "pack.rar", &rar, 1000);
    let in_rar = nzb(&[("pack.rar", &packed, rar.len(), 1000)]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&release).unwrap();
    let mut articles = [clip, packed].concat();
    let gzipped = wrap("g", &gz.finish().unwrap(), &mut articles);
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    bz.write_all(&release).unwrap();
    let bzipped = wrap("b", &bz.finish().unwrap(), &mut articles);
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();

    for outer in [in_rar, gzipped, bzipped] {
        let history = run(&queue, &db, &outer).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        db.delete_item(history.download_dir.unwrap()).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_inner_nzb_opens_with_its_own_password() {
    let archive = fixture("archive/tests/fixtures/aes-5.rar");
    let packed = post("a", "pack.rar", &archive, 1000);
    let release = String::from_utf8(nzb(&[("pack.rar", &packed, archive.len(), 1000)]))
        .unwrap()
        .replacen(
            "<nzb>",
            "<nzb><head><meta type=\"password\">test</meta></head>",
            1,
        );
    let mut articles = packed;
    let outer = wrap("n", release.as_bytes(), &mut articles);
    let (_server, queue) = setup(articles).await;
    let (queue, seen) = observed(queue);
    let db = queue.db().clone();
    for file_name in ["job{{wrong}}.nzb", "job{{2024}} - password=wrong.nzb"] {
        let job = Submission {
            file_name,
            category: "tv",
            priority: 0,
            post_processing: 0,
        };

        let id = queue.enqueue(&job, &outer).await.unwrap();
        assert!(queue.process_next().await);
        let history = db.history_entry(id).await.unwrap().unwrap();
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{file_name}: {:?}",
            history.fail_message
        );
        db.delete_item(history.download_dir.unwrap()).await.unwrap();

        assert_eq!(seen.lock().unwrap().last().unwrap().1, "job");
        let id = queue.retry(id).await.unwrap();
        assert!(queue.process_next().await);
        let history = db.history_entry(id).await.unwrap().unwrap();
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{file_name} retried: {:?}",
            history.fail_message
        );
        assert_eq!(seen.lock().unwrap().last().unwrap().1, "Unnamed NZB");
        db.delete_item(history.download_dir.unwrap()).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocklisted_nzb_is_not_followed() {
    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    let archive = sevenzip(&[("release.nzb", &release)]);
    let pack = post("p", "pack.7z", &archive, 1000);
    let in_7z = nzb(&[("pack.7z", &pack, archive.len(), 1000)]);
    let mut articles = [clip, pack].concat();
    let plain = wrap("n", &release, &mut articles);
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();
    queue.update_rules(|r| r.blocklist = vec!["*.nzb".to_owned()]);

    for outer in [plain, in_7z] {
        let history = run(&queue, &db, &outer).await;
        assert_eq!(
            history.fail_message.as_deref(),
            Some("No importable files found.")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_par2_an_unavailable_plain_file_keeps_the_sab_failure() {
    let notes = post("t", "notes.txt", &[3; 500], 1000);
    let outer = nzb(&[("notes.txt", &notes, 500, 1000)]);
    let (_server, queue) = setup(Vec::new()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &outer).await;
    assert_eq!(
        history.fail_message.as_deref(),
        Some("No importable files found.")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_next_to_other_files_stays_a_file() {
    let release = b"<nzb/>";
    let inner = post("n", "release.nzb", release, 1000);
    let notes = post("t", "notes.txt", &[3; 500], 1000);
    let outer = nzb(&[
        ("release.nzb", &inner, release.len(), 1000),
        ("notes.txt", &notes, 500, 1000),
    ]);
    let (_server, queue) = setup([inner, notes].concat()).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &outer).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let mut names = names_in(&db, "/content/tv/job").await;
    names.sort();
    assert_eq!(names, ["notes.txt", "release.nzb"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn several_or_unusable_inner_nzbs_fail_the_job() {
    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    let a = post("a", "a.nzb", &release, 1000);
    let b = post("b", "b.nzb", &release, 1000);
    let several = nzb(&[
        ("a.nzb", &a, release.len(), 1000),
        ("b.nzb", &b, release.len(), 1000),
    ]);
    let mut articles = [clip, a, b].concat();
    let unusable = wrap("u", b"<nzb/>", &mut articles);
    let (_server, queue) = setup(articles).await;
    // Restored articles cannot change the file layout, so PAR2 must not park these jobs.
    queue.enable_par2();
    let db = queue.db().clone();

    let history = run(&queue, &db, &several).await;
    assert_eq!(
        history.fail_message.as_deref(),
        Some("The download contains several NZB files; only one is supported.")
    );
    let history = run(&queue, &db, &unusable).await;
    assert_eq!(
        history.fail_message.as_deref(),
        Some(
            "The NZB file in this download is not usable: \
             NZB contains no file with a valid segment"
        )
    );
    assert!(db.item_by_path("/content/tv/job").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn inner_nzbs_are_followed_three_deep_and_no_further() {
    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let mut articles = clip.clone();
    let mut xml = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    for depth in 0..3 {
        xml = wrap(&format!("n{depth}"), &xml, &mut articles);
    }
    let deepest = wrap("n3", &xml, &mut articles);
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();

    let history = run(&queue, &db, &deepest).await;
    assert_eq!(
        history.fail_message.as_deref(),
        Some("The download contains NZB files nested too deep.")
    );
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
}

/// Inspects `xml` submitted as `job.nzb`.
async fn inspect(queue: &Queue, xml: &[u8], password: Option<&str>) -> Inspection {
    let slot = queue.start_inspection().expect("no inspection is running");
    slot.inspect("job.nzb", xml, password).await.unwrap()
}

/// The NZB and the articles of `files`, posted as one release.
fn release_of(files: &[(&str, Vec<u8>)]) -> (Vec<u8>, Vec<Article>) {
    post_files(files, 16 << 10)
}

/// Posts `files` as one release, inspects it, checks that nothing was stored, then
/// imports it.
async fn inspect_then_import(
    files: &[(&str, Vec<u8>)],
) -> (Inspection, infinidysk_db::HistoryEntry, TestDb) {
    let (xml, articles) = release_of(files);
    inspect_then_import_nzb(&xml, articles, None).await
}

/// Inspects `xml` with `password`, checks that nothing was stored, then imports it
/// without a password.
async fn inspect_then_import_nzb(
    xml: &[u8],
    articles: Vec<Article>,
    password: Option<&str>,
) -> (Inspection, infinidysk_db::HistoryEntry, TestDb) {
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();
    let report = inspect(&queue, xml, password).await;
    assert!(db.queue().await.unwrap().is_empty(), "queued");
    assert!(db.history().await.unwrap().is_empty(), "in history");
    let content = db.children(ItemId::CONTENT).await.unwrap();
    assert!(content.is_empty(), "published");
    let history = run(&queue, &db, xml).await;
    (report, history, queue.into_db())
}

/// Paths and sizes of the files below `/content/tv/job`.
async fn published(db: &Db) -> Vec<(String, u64)> {
    let mut files = Vec::new();
    let mut dirs = vec![db.item_by_path("/content/tv/job").await.unwrap().unwrap()];
    while let Some(dir) = dirs.pop() {
        for item in db.children(dir.id).await.unwrap() {
            match item.size {
                Some(size) => files.push((item.path["/content/tv/job/".len()..].to_owned(), size)),
                None => dirs.push(item),
            }
        }
    }
    files.sort();
    files
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_lists_what_the_import_publishes_and_stores_nothing() {
    let vols = rar5_set("Clip.A.mkv", &mkv(40_000, 5), 3);
    let split = mkv(40_000, 6);
    // `set.par2` names this file `a.bin`.
    let indexed: Vec<u8> = (0..100_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let (report, history, db) = inspect_then_import(&[
        ("k3j9x0q2.part01.rar", vols[0].clone()),
        ("k3j9x0q2.part02.rar", vols[1].clone()),
        ("k3j9x0q2.part03.rar", vols[2].clone()),
        ("0a1b2c3d4e5f.mkv", mkv(20_000, 6)),
        ("0a1b2c3d4e5f.en.srt", vec![7; 3000]),
        ("notes.nfo", vec![8; 3000]),
        ("0123abcdef", indexed),
        ("x.par2", fixture("par2/tests/fixtures/set.par2")),
        ("Clip.B.mkv.001", split[..20_000].to_vec()),
        ("Clip.B.mkv.002", split[20_000..].to_vec()),
    ])
    .await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(report.manifest_complete && report.failure.is_none());
    let mut planned: Vec<_> = report
        .files
        .iter()
        .map(|f| (f.planned_name.clone(), f.size.unwrap()))
        .collect();
    planned.sort();
    assert_eq!(planned, published(&db).await);
    let listed: Vec<_> = report
        .files
        .iter()
        .map(|f| {
            (
                f.raw_path.as_str(),
                f.planned_name.as_str(),
                f.source,
                f.set,
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            (
                "0a1b2c3d4e5f.mkv",
                "job.mkv",
                import::NameSource::Subject,
                None
            ),
            (
                "0a1b2c3d4e5f.en.srt",
                "job.en.srt",
                import::NameSource::Subject,
                None
            ),
            ("a.bin", "a.bin", import::NameSource::Par2, None),
            (
                "Clip.A.mkv",
                "Clip.A.mkv",
                import::NameSource::ArchiveHeader,
                Some(0)
            ),
            (
                "Clip.B.mkv",
                "Clip.B.mkv",
                import::NameSource::Subject,
                Some(1)
            ),
        ]
    );
    let sets: Vec<_> = report
        .archives
        .iter()
        .map(|s| (s.kind, s.depth, s.encryption, s.access(), s.streamable()))
        .collect();
    let plain = |kind| {
        (
            kind,
            0,
            import::Encrypted::None,
            import::Access::Plain,
            Some(true),
        )
    };
    assert_eq!(
        sets,
        [
            plain(import::ArchiveType::Rar5),
            plain(import::ArchiveType::Split)
        ]
    );
    assert!(report.article_requests > 0 && report.timings.archives.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pack_named_by_episode_tags_keeps_them() {
    let (report, history, db) = inspect_then_import(&[
        ("S01E01.mkv", mkv(20_000, 1)),
        ("S01E02.mkv", mkv(25_000, 2)),
        ("S01E02.en.srt", vec![3; 3000]),
    ])
    .await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(report.manifest_complete && report.failure.is_none());
    let expected = [
        ("S01E01.mkv".to_owned(), 20_000),
        ("S01E02.en.srt".to_owned(), 3000),
        ("S01E02.mkv".to_owned(), 25_000),
    ];
    let mut planned: Vec<_> = report
        .files
        .iter()
        .map(|f| (f.planned_name.clone(), f.size.unwrap()))
        .collect();
    planned.sort();
    assert_eq!(planned, expected);
    assert_eq!(published(&db).await, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_fails_like_the_import() {
    use import::{FailureKind, Step};

    let lzma = fixture("archive/tests/fixtures/7Zip.LZMA.7z");
    let compressed = sevenzip(&[("in.7z", &lzma)]);
    let mut cut = rar5_set("Clip.mkv", &mkv(40_000, 5), 3);
    cut.pop();
    let clip = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let release = nzb(&[("Clip.mkv", &clip, 4000, 1000)]);
    let cases = [
        (
            release_of(&[("x.7z", compressed.clone())]),
            FailureKind::Unsupported,
            Step::Archives,
            vec![],
        ),
        // An import stops at the compressed member before it looks for an NZB file,
        (
            release_of(&[(
                "x.7z",
                sevenzip(&[("in.7z", &lzma), ("release.nzb", &release)]),
            )]),
            FailureKind::Unsupported,
            Step::Archives,
            vec![],
        ),
        // and before it reads a broken archive after it.
        (
            release_of(&[("x.7z", compressed), ("y.7z", vec![8; 3000])]),
            FailureKind::Unsupported,
            Step::Archives,
            vec![],
        ),
        (
            release_of(&[
                ("k3j9x0q2.part01.rar", cut[0].clone()),
                ("k3j9x0q2.part02.rar", cut[1].clone()),
            ]),
            FailureKind::MissingArticles,
            Step::Archives,
            vec![],
        ),
        (
            release_of(&[("notes.nfo", vec![8; 3000])]),
            FailureKind::Other,
            Step::Archives,
            vec![],
        ),
        // No provider has the first article of the video.
        (
            (release.clone(), clip[1..].to_vec()),
            FailureKind::MissingArticles,
            Step::Layouts,
            vec!["Clip.mkv"],
        ),
        // The NZB leaves out the first segment; every article it lists is there.
        (
            (nzb(&[("Clip.mkv", &clip[1..], 3000, 1000)]), clip.clone()),
            FailureKind::MissingArticles,
            Step::Layouts,
            vec![],
        ),
    ];
    for ((xml, articles), kind, step, missing) in cases {
        let (report, history, _db) = inspect_then_import_nzb(&xml, articles, None).await;
        assert_eq!(history.status, JobStatus::Failed);
        let failure = report.failure.expect("the import failed");
        assert_eq!((failure.kind, failure.step), (kind, step));
        assert_eq!(Some(failure.message), history.fail_message);
        assert_eq!(report.missing_first_segments, missing);
        if kind == FailureKind::Unsupported {
            assert!(
                !report.files.is_empty(),
                "known unread members survive a later archive failure"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_reports_nesting_and_archives_left_unopened() {
    let five = sevenzip(&[("Deep.Clip.mkv", &mkv(1000, 8))]);
    let four = sevenzip(&[("Layer.Five.7z", &five)]);
    let three = sevenzip(&[("Layer.Four.7z", &four)]);
    let two = sevenzip(&[
        ("Shallow.Clip.mkv", &mkv(40_000, 7)),
        ("sub/Layer.Three.7z", &three),
    ]);
    let one = sevenzip(&[("Layer.Two.7z", &two)]);
    let a = rar5_set("Clip.A.mkv", &mkv(40_000, 5), 2);
    let b = rar5_set("Clip.B.mkv", &mkv(40_000, 6), 2);
    let (report, history, _db) = inspect_then_import(&[
        ("Layer.One.7z", one),
        ("a.part01.rar", a[0].clone()),
        ("a.part02.rar", a[1].clone()),
        ("b.part01.rar", b[0].clone()),
        ("b.part02.rar", b[1].clone()),
    ])
    .await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(!report.manifest_complete, "Layer.Five.7z stays a file");
    assert!(report.nested_archive_opaque);
    assert!(report.failure.is_none() && !report.limit_exceeded);
    let sets: Vec<_> = report.archives.iter().map(|s| (s.kind, s.depth)).collect();
    assert_eq!(
        sets,
        [
            (import::ArchiveType::Rar5, 0),
            (import::ArchiveType::Rar5, 0),
            (import::ArchiveType::SevenZip, 0),
            (import::ArchiveType::SevenZip, 1),
            (import::ArchiveType::SevenZip, 2),
            (import::ArchiveType::SevenZip, 3),
        ]
    );
    let mut files: Vec<_> = report
        .files
        .iter()
        .map(|f| (f.raw_path.as_str(), f.set))
        .collect();
    files.sort_unstable();
    assert_eq!(
        files,
        [
            ("Clip.A.mkv", Some(0)),
            ("Clip.B.mkv", Some(1)),
            ("Shallow.Clip.mkv", Some(3)),
            ("sub/Layer.Five.7z", Some(5)),
        ]
    );
}

/// Posts archive fixtures under `names` and inspects them with `password`.
async fn inspect_fixtures(names: &[(&str, &str)], password: Option<&str>) -> Inspection {
    let posted: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, (name, file))| {
            let data = fixture(&format!("archive/tests/fixtures/{file}"));
            (
                *name,
                post(&format!("v{i}"), name, &data, 16 << 10),
                data.len(),
            )
        })
        .collect();
    let xml = nzb(&posted
        .iter()
        .map(|(n, a, len)| (*n, a.as_slice(), *len, 16 << 10))
        .collect::<Vec<_>>());
    let articles = posted.into_iter().flat_map(|(_, a, _)| a).collect();
    let (_server, queue) = setup(articles).await;
    inspect(&queue, &xml, password).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_says_what_a_password_opened() {
    use import::{Access, ArchiveType, Encrypted, FailureKind};

    let volumes = [
        ("p.part1.rar", "aes-5v.part1.rar"),
        ("p.part2.rar", "aes-5v.part2.rar"),
        ("p.part3.rar", "aes-5v.part3.rar"),
    ];
    let member = |report: &Inspection| {
        let [file] = &report.files[..] else {
            panic!("one member: {:?}", report.files)
        };
        (file.raw_path.clone(), file.size, file.set)
    };
    let data_bin = ("data.bin".to_owned(), Some(9001), Some(0));

    // RAR5 stores a check value: the right password is confirmed, a wrong one caught.
    let right = inspect_fixtures(&volumes, Some("test")).await;
    let set = &right.archives[0];
    assert_eq!(
        (set.kind, set.encryption, set.access(), set.streamable()),
        (
            ArchiveType::Rar5,
            Encrypted::Data,
            Access::PasswordValidated,
            Some(true)
        )
    );
    assert!(right.manifest_complete && right.failure.is_none());
    assert!(!right.password_not_validated);
    assert_eq!(member(&right), data_bin);

    // Without a password the headers still list the member.
    for (password, message) in [(None, "has no password"), (Some("nope"), "wrong archive")] {
        let locked = inspect_fixtures(&volumes, password).await;
        let set = &locked.archives[0];
        assert_eq!(
            (set.encryption, set.access(), set.streamable()),
            (Encrypted::Data, Access::PasswordRequired, Some(true))
        );
        assert!(locked.manifest_complete);
        assert_eq!(member(&locked), data_bin);
        let failure = locked.failure.expect("an import fails");
        assert_eq!(failure.kind, FailureKind::Password);
        assert!(failure.message.contains(message), "{}", failure.message);
    }

    // Encrypted headers hide the members, and so whether they can be streamed.
    let hidden = inspect_fixtures(&[("p.rar", "aes-5hp.rar")], None).await;
    let set = &hidden.archives[0];
    assert_eq!(
        (set.encryption, set.access(), set.streamable()),
        (Encrypted::Headers, Access::PasswordRequired, None)
    );
    assert!(!hidden.manifest_complete && hidden.files.is_empty());
    assert_eq!(hidden.failure.unwrap().kind, FailureKind::Password);
    let shown = inspect_fixtures(&[("p.rar", "aes-5hp.rar")], Some("test")).await;
    assert_eq!(shown.archives[0].access(), Access::PasswordValidated);
    assert_eq!(member(&shown), data_bin);

    // RAR4 and 7z derive a key from any password; the headers then do not decode.
    for (posted, file) in [("p.rar", "aes-4hp.rar"), ("p.7z", "aes-7he.7z")] {
        let wrong = inspect_fixtures(&[(posted, file)], Some("nope")).await;
        assert_eq!(
            wrong.archives[0].access(),
            Access::PasswordRequired,
            "{file}"
        );
        assert!(!wrong.manifest_complete && !wrong.password_not_validated);
        assert_eq!(wrong.failure.unwrap().kind, FailureKind::Password, "{file}");
    }

    // RAR4 data has nothing to check a password against.
    let unchecked = inspect_fixtures(&[("p.rar", "aes-4.rar")], Some("nope")).await;
    let set = &unchecked.archives[0];
    assert_eq!(
        (set.kind, set.encryption, set.access()),
        (ArchiveType::Rar4, Encrypted::Data, Access::Unknown)
    );
    assert!(unchecked.password_not_validated && unchecked.failure.is_none());

    // Compressed members are listed, and no password makes them streamable.
    let compressed = inspect_fixtures(&[("p.7z", "7Zip.LZMA.7z")], None).await;
    let set = &compressed.archives[0];
    assert_eq!(
        (set.kind, set.access(), set.streamable()),
        (ArchiveType::SevenZip, Access::Unsupported, Some(false))
    );
    assert!(compressed.manifest_complete && !compressed.files.is_empty());
    assert_eq!(compressed.failure.unwrap().kind, FailureKind::Unsupported);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_reads_remembered_misses_but_adds_none() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    // The first provider lacks the first article; the second has every one.
    let partial = LoopbackServer::start(c[1..].to_vec()).await.unwrap();
    let full = LoopbackServer::start(c.clone()).await.unwrap();
    let queue = queue_on(&[&partial, &full]).await;
    let db = queue.db().clone();
    let asked = |before: usize| partial.body_commands() - before;

    let report = inspect(&queue, &xml, None).await;
    assert!(report.manifest_complete, "{:?}", report.failure);
    assert!(
        report.missing_first_segments.is_empty(),
        "the second provider had it"
    );
    let first = asked(0);
    let before = partial.body_commands();
    inspect(&queue, &xml, None).await;
    assert_eq!(asked(before), first, "the miss was not remembered");

    // An import remembers the miss, and an inspection then skips that provider for it.
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Completed);
    let before = partial.body_commands();
    inspect(&queue, &xml, None).await;
    assert_eq!(asked(before), first - 1, "a remembered miss is honoured");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_of_a_rejected_release_fetches_nothing() {
    let c = post("c", "Clip.mkv", &mkv(4000, 1), 1000);
    let xml = nzb(&[("Clip.mkv", &c, 4000, 1000)]);
    let (server, queue) = setup(c.clone()).await;
    let ids: Vec<&str> = c.iter().map(|a| a.message_id.as_str()).collect();
    queue
        .db()
        .reject_release("other", &ids[..1], 0, i64::MAX)
        .await
        .unwrap();
    let report = inspect(&queue, &xml, None).await;
    let failure = report.failure.expect("health replaced this release");
    assert_eq!(
        (failure.kind, failure.step),
        (import::FailureKind::Rejected, import::Step::Starting)
    );
    assert!(!report.manifest_complete);
    assert_eq!(server.body_commands(), 0, "nothing was fetched");
    assert!(queue.db().history().await.unwrap().is_empty(), "in history");
}

/// The failure of an NZB sharing articles with a release health replaced.
const REJECTED: &str =
    "Rejected: this NZB shares an article with a release that health recently replaced.";
/// Parts of the clips below: enough that the default sample probes fewer than all.
const PARTS: usize = 50;
/// A part outside the default sample of [`PARTS`] parts.
const UNSAMPLED: usize = 25;

/// A clip of [`PARTS`] distinct 1000-byte parts posted under `prefix`, and its NZB.
fn rejection_clip(prefix: &str, seed: u64) -> (Vec<Article>, Vec<u8>) {
    let data = noisy_mkv(seed, PARTS * 1000);
    let articles = post(prefix, "Clip.mkv", &data, 1000);
    let xml = nzb(&[("Clip.mkv", &articles, data.len(), 1000)]);
    (articles, xml)
}

/// `articles` without the part [`UNSAMPLED`], which the default sample skips.
fn without_unsampled(articles: &[Article]) -> Vec<Article> {
    let sampled = media::sample(PARTS, media::SAMPLE_PERCENT);
    assert!(sampled.len() < PARTS && !sampled.contains(&UNSAMPLED));
    [&articles[..UNSAMPLED], &articles[UNSAMPLED + 1..]].concat()
}

/// The `check_percent` the queue's saved rules hold.
fn saved_check_percent(queue: &Queue) -> u8 {
    let mut percent = 0;
    queue.update_rules(|r| percent = r.check_percent);
    percent
}

/// Health remembers the release `job` with one article no NZB below lists.
async fn reject_name(queue: &Queue) {
    queue
        .db()
        .reject_release("job", &["replaced-0@loopback"], 0, i64::MAX)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_matched_nzb_checks_every_article_and_imports() {
    let (articles, xml) = rejection_clip("name-healthy", 81);
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    reject_name(&queue).await;

    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(server.stat_commands(), PARTS, "every article answered STAT");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_matched_nzb_missing_an_unsampled_article_fails() {
    let (articles, xml) = rejection_clip("name-missing", 82);
    let (_server, queue) = setup(without_unsampled(&articles)).await;
    let db = queue.db().clone();
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    reject_name(&queue).await;

    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.starts_with("Missing articles: "), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_nzb_sharing_a_rejected_article_is_refused_without_a_request() {
    let (articles, xml) = rejection_clip("articles", 83);
    let (server, queue) = setup(articles.clone()).await;
    let db = queue.db().clone();
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    let submit = |file_name| Submission {
        file_name,
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let refused = async |file_name| {
        let id = queue.enqueue(&submit(file_name), &xml).await.unwrap();
        db.history_entry(id).await.unwrap().unwrap()
    };

    // Queued before health rejected the release.
    let id = queue.enqueue(&submit("queued.nzb"), &xml).await.unwrap();
    db.reject_release("job", &[articles[0].message_id.as_str()], 0, i64::MAX)
        .await
        .unwrap();
    // The same content sent again returns the queued job: the duplicate wins.
    let again = queue.enqueue(&submit("queued.nzb"), &xml).await.unwrap();
    assert_eq!(again, id, "the duplicate returns the queued job");
    assert!(db.history().await.unwrap().is_empty(), "nothing failed yet");
    // The worker fails it before importing.
    assert!(queue.process_next().await);
    let queued = db.history_entry(id).await.unwrap().unwrap();
    // Submitted after: an article match wins over a name match, and refuses alone too.
    for history in [queued, refused("job.nzb").await, refused("other.nzb").await] {
        assert_eq!(
            (history.status, history.fail_message.as_deref()),
            (JobStatus::Failed, Some(REJECTED))
        );
    }
    assert_eq!(
        (server.stat_commands(), server.body_commands()),
        (0, 0),
        "nothing was asked"
    );
}

/// Files of an NZB before the one whose first article health remembers.
const EARLY_FILES: usize = 1000;

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_article_in_a_late_file_refuses_a_same_named_nzb() {
    let posted: Vec<(String, Vec<Article>)> = (0..=EARLY_FILES)
        .map(|i| {
            let name = format!("f{i:04}.bin");
            let articles = post(&format!("late{i}"), &name, &[0; 100], 1000);
            (name, articles)
        })
        .collect();
    let files: Vec<_> = posted
        .iter()
        .map(|(name, articles)| (name.as_str(), articles.as_slice(), 100, 1000))
        .collect();
    let xml = nzb(&files);
    let (server, queue) = setup(Vec::new()).await;
    let db = queue.db().clone();
    let submit = |file_name| Submission {
        file_name,
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let queued = queue.enqueue(&submit("job.nzb"), &xml).await.unwrap();
    // Health remembers only the last file's first article; the name matches too.
    let late = posted[EARLY_FILES].1[0].message_id.as_str();
    db.reject_release("job", &[late], 0, i64::MAX)
        .await
        .unwrap();

    let failure = inspect(&queue, &xml, None)
        .await
        .failure
        .expect("health replaced this release");
    assert_eq!(
        (failure.kind, failure.step),
        (import::FailureKind::Rejected, import::Step::Starting)
    );
    // Queued before the rejection, the worker fails it; submitted after, it is refused.
    assert!(queue.process_next().await);
    let refused = queue.enqueue(&submit("job.nzb"), &xml).await.unwrap();
    for id in [queued, refused] {
        let history = db.history_entry(id).await.unwrap().unwrap();
        assert_eq!(
            (history.status, history.fail_message.as_deref()),
            (JobStatus::Failed, Some(REJECTED))
        );
    }
    assert_eq!(
        (server.stat_commands(), server.body_commands()),
        (0, 0),
        "nothing was asked"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_nzb_after_a_name_matched_import_is_sampled_again() {
    let (matched, matched_xml) = rejection_clip("name-first", 84);
    let (next, next_xml) = rejection_clip("name-next", 85);
    let (server, queue) = setup([matched, without_unsampled(&next)].concat()).await;
    let db = queue.db().clone();
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    reject_name(&queue).await;

    let history = run(&queue, &db, &matched_xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(server.stat_commands(), PARTS);
    assert_eq!(
        saved_check_percent(&queue),
        media::SAMPLE_PERCENT,
        "the full check was for that job only"
    );

    // The sample skips the part the server lacks.
    let history = run_as(&queue, &db, "next.nzb", &next_xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(
        server.stat_commands() - PARTS,
        media::sample(PARTS, media::SAMPLE_PERCENT).len()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_of_a_name_matched_nzb_runs_without_a_full_check() {
    let (articles, xml) = rejection_clip("name-inspect", 86);
    let (server, queue) = setup(articles).await;
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    reject_name(&queue).await;

    let report = inspect(&queue, &xml, None).await;
    assert!(report.failure.is_none(), "{:?}", report.failure);
    assert!(report.manifest_complete);
    assert_eq!(server.stat_commands(), 0, "no availability check");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inner_nzb_of_a_name_matched_job_keeps_the_full_check() {
    let (clip, release) = rejection_clip("name-inner", 87);
    let mut articles = without_unsampled(&clip);
    let outer = wrap("name-wrapper", &release, &mut articles);
    let (_server, queue) = setup(articles).await;
    let db = queue.db().clone();
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    reject_name(&queue).await;

    let history = run(&queue, &db, &outer).await;
    assert_eq!(history.status, JobStatus::Failed);
    let reason = history.fail_message.unwrap();
    assert!(reason.starts_with("Missing articles: "), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inner_nzb_sharing_a_rejected_article_fails_the_job() {
    let (clip, release) = rejection_clip("articles-inner", 88);
    let mut articles = clip.clone();
    let outer = wrap("articles-wrapper", &release, &mut articles);
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    assert_eq!(saved_check_percent(&queue), media::SAMPLE_PERCENT);
    queue
        .db()
        .reject_release("other", &[clip[0].message_id.as_str()], 0, i64::MAX)
        .await
        .unwrap();

    let history = run(&queue, &db, &outer).await;
    assert_eq!(
        (history.status, history.fail_message.as_deref()),
        (JobStatus::Failed, Some(REJECTED))
    );
    assert_eq!(
        server.stat_commands(),
        0,
        "the inner release was not checked"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inspection_follows_an_nzb_file_like_the_import() {
    // The inner NZB opens its archive with its own password, not the request's.
    let archive = fixture("archive/tests/fixtures/aes-5.rar");
    let packed = post("a", "pack.rar", &archive, 1000);
    let release = String::from_utf8(nzb(&[("pack.rar", &packed, archive.len(), 1000)]))
        .unwrap()
        .replacen(
            "<nzb>",
            "<nzb><head><meta type=\"password\">test</meta></head>",
            1,
        );
    let mut articles = packed;
    let outer = wrap("n", release.as_bytes(), &mut articles);
    let (report, history, db) = inspect_then_import_nzb(&outer, articles, Some("wrong")).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(report.manifest_complete, "{:?}", report.failure);
    assert_eq!((report.inner_nzbs, report.failure), (1, None));
    let planned: Vec<_> = report
        .files
        .iter()
        .map(|f| (f.planned_name.clone(), f.size.unwrap()))
        .collect();
    assert_eq!(planned, published(&db).await);
    let [set] = &report.archives[..] else {
        panic!("the inner NZB's archive only")
    };
    assert_eq!(set.access(), import::Access::PasswordValidated);
}

/// A 7z archive with each file in its own folder, stored and AES-256 encrypted with
/// `password` (no salt, 2^4 key rounds), and a different IV per folder.
fn sevenzip_aes(files: &[(&str, &[u8])], password: &str) -> Vec<u8> {
    use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
    use infinidysk_archive::crypt::{Kdf, Key};
    fn num(out: &mut Vec<u8>, v: usize) {
        let extra = (0..7).find(|&i| v < 1 << (7 * (i + 1))).unwrap();
        out.push((0xFF00u16 >> extra).to_le_bytes()[0] | v.to_le_bytes()[extra]);
        out.extend_from_slice(&v.to_le_bytes()[..extra]);
    }
    const CYCLES: u8 = 4;
    let Key::Aes256(key) = Kdf::SevenZip {
        salt: Vec::new(),
        cycles: CYCLES,
    }
    .derive(password)
    .unwrap()
    .key
    else {
        panic!("7z keys are AES-256")
    };
    let cipher = aes::Aes256::new(&Array(key));
    let (mut packed, mut folders) = (Vec::new(), Vec::new());
    for (i, (_, data)) in files.iter().enumerate() {
        let iv = [0x40 + u8::try_from(i).unwrap(); 16];
        let mut block = data.to_vec();
        block.resize(data.len().next_multiple_of(16), 0);
        let mut prev = iv;
        for chunk in block.chunks_mut(16) {
            for (x, p) in chunk.iter_mut().zip(prev) {
                *x ^= p;
            }
            let b: &mut Array<u8, aes::cipher::consts::U16> = chunk.try_into().unwrap();
            cipher.encrypt_block(b);
            prev.copy_from_slice(chunk);
        }
        folders.push((block.len(), data.len(), iv));
        packed.extend(block);
    }
    // Main streams: one pack stream and one AES folder per file, no substreams.
    let mut h = vec![0x01, 0x04, 0x06, 0x00];
    num(&mut h, files.len());
    h.push(0x09);
    for (len, _, _) in &folders {
        num(&mut h, *len);
    }
    h.extend([0x00, 0x07, 0x0B]);
    num(&mut h, files.len());
    h.push(0x00);
    for (_, _, iv) in &folders {
        // One coder: 4-byte id, with properties.
        h.extend([0x01, 0x24, 0x06, 0xF1, 0x07, 0x01]);
        num(&mut h, 18);
        h.extend([0x40 | CYCLES, 0x0F]);
        h.extend(iv);
    }
    h.push(0x0C);
    for (_, len, _) in &folders {
        num(&mut h, *len);
    }
    h.extend([0x00, 0x00, 0x05]);
    num(&mut h, files.len());
    let names: Vec<u8> = files
        .iter()
        .flat_map(|(n, _)| n.encode_utf16().chain([0]).flat_map(u16::to_le_bytes))
        .collect();
    h.push(0x11);
    num(&mut h, names.len() + 1);
    h.push(0x00);
    h.extend(names);
    h.extend([0x00, 0x00]);

    let mut start = (packed.len() as u64).to_le_bytes().to_vec();
    start.extend((h.len() as u64).to_le_bytes());
    start.extend(crc32(0, &h).to_le_bytes());
    let mut out = b"7z\xBC\xAF\x27\x1C\x00\x04".to_vec();
    out.extend(crc32(0, &start).to_le_bytes());
    out.extend(start);
    out.extend(packed);
    out.extend(h);
    out
}

/// One RAR4 member chunk.
struct Rar4Chunk<'a> {
    name: &'a str,
    /// The whole member's size.
    total: usize,
    data: &'a [u8],
    split_before: bool,
    split_after: bool,
    /// 0x30 is stored.
    method: u8,
    encrypted: bool,
}

/// An old-style RAR4 volume; `number` is zero-based and goes in the end header.
fn rar4_volume(number: u16, last: bool, chunks: &[Rar4Chunk]) -> Vec<u8> {
    fn block(kind: u8, flags: u16, fields: &[u8]) -> Vec<u8> {
        let mut header = vec![kind];
        header.extend(flags.to_le_bytes());
        header.extend(u16::try_from(7 + fields.len()).unwrap().to_le_bytes());
        header.extend(fields);
        let crc = u16::try_from(crc32(0, &header) & 0xffff).unwrap();
        let mut out = crc.to_le_bytes().to_vec();
        out.extend(header);
        out
    }
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    let first = if number == 0 { 0x0100 } else { 0 };
    out.extend(block(0x73, 0x0001 | first, &[0; 6]));
    for chunk in chunks {
        let mut f = Vec::new();
        f.extend(u32::try_from(chunk.data.len()).unwrap().to_le_bytes());
        f.extend(u32::try_from(chunk.total).unwrap().to_le_bytes());
        f.push(2); // host OS
        f.extend(0u32.to_le_bytes()); // CRC, unchecked for split members
        f.extend(0u32.to_le_bytes()); // mtime
        f.extend([29, chunk.method]);
        f.extend(u16::try_from(chunk.name.len()).unwrap().to_le_bytes());
        f.extend(0u32.to_le_bytes()); // attributes
        f.extend(chunk.name.as_bytes());
        let flags = 0x8000
            | u16::from(chunk.split_before)
            | u16::from(chunk.split_after) << 1
            | u16::from(chunk.encrypted) << 2;
        out.extend(block(0x74, flags, &f));
        out.extend(chunk.data);
    }
    out.extend(block(
        0x7b,
        0x0008 | u16::from(!last),
        &number.to_le_bytes(),
    ));
    out
}

/// `data` as `name` in RAR4 volumes `.rar`, `.r00`, … holding `split` bytes each.
fn rar4_set(name: &str, data: &[u8], split: usize, method: u8, encrypted: bool) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = data.chunks(split).collect();
    let n = chunks.len();
    chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            rar4_volume(
                u16::try_from(i).unwrap(),
                i + 1 == n,
                &[Rar4Chunk {
                    name,
                    total: data.len(),
                    data: c,
                    split_before: i > 0,
                    split_after: i + 1 < n,
                    method,
                    encrypted,
                }],
            )
        })
        .collect()
}

/// [`rar4_set`], stored, where volume `i` names the member `names(i)` and gives its
/// whole size as `total(i)`.
fn rar4_set_named<'a>(
    data: &[u8],
    split: usize,
    names: impl Fn(usize) -> &'a str,
    total: impl Fn(usize) -> usize,
) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = data.chunks(split).collect();
    let n = chunks.len();
    chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            rar4_volume(
                u16::try_from(i).unwrap(),
                i + 1 == n,
                &[Rar4Chunk {
                    name: names(i),
                    total: total(i),
                    data: c,
                    split_before: i > 0,
                    split_after: i + 1 < n,
                    method: 0x30,
                    encrypted: false,
                }],
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rar_member_renamed_after_the_first_volume_is_one_file() {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    const SPLIT: usize = 100_000;
    let video = noisy_mkv(41, 3 * SPLIT + 12_345);
    let vols = rar4_set_named(
        &video,
        SPLIT,
        |i| if i == 0 { "first.mkv" } else { "later.mkv" },
        |_| video.len(),
    );
    assert_eq!(vols.len(), 4);
    let files: Vec<_> = vols
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("k3j9x0q2.part{:02}.rar", i + 1), v))
        .collect();
    let (server, db, history) = import_posted(&files, 16 << 10).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let job = db.item_by_path("/content/tv/job").await.unwrap().unwrap();
    let paths: Vec<String> = db
        .children(job.id)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(paths.len(), 1, "{paths:?}");
    let Some(FileMeta::Multipart(m)) = meta(&db, &paths[0]).await else {
        panic!("member imported as multipart")
    };
    assert_eq!(m.parts.len(), 4);

    let vfs = vfs_on(&server, &db);
    let (size, mut reader) = open(&vfs, &paths[0]).await;
    assert_eq!(size, video.len() as u64);
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert!(all == video, "the whole video reads back");
    // Across the volume where the name changes, and across a later one.
    for at in [SPLIT - 32, 2 * SPLIT - 32] {
        reader
            .seek(std::io::SeekFrom::Start(at as u64))
            .await
            .unwrap();
        let mut buf = vec![0; 64];
        reader.read_exact(&mut buf).await.unwrap();
        assert!(buf == video[at..at + 64], "read at {at}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_rar_continuation_of_another_size_is_not_joined() {
    const SPLIT: usize = 100_000;
    let video = noisy_mkv(42, 2 * SPLIT);
    // The second volume continues a different member: another name and another size.
    // Its size is the size of the bytes present, so only the size comparison of the
    // two headers keeps the volumes apart.
    let vols = rar4_set_named(
        &video,
        SPLIT,
        |i| if i == 0 { "first.mkv" } else { "later.mkv" },
        |i| if i == 0 { 3 * SPLIT } else { 2 * SPLIT },
    );
    let history = import_rar(&vols).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("RAR volumes are missing")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_rar_continuation_is_not_joined_after_headers_disagreed_on_size() {
    const SPLIT: usize = 50_000;
    // The first header declares more than is present. The second keeps the name and
    // declares the bytes present, as does the renamed third: its size fits the last
    // header, but not the first.
    let video = noisy_mkv(45, 3 * SPLIT);
    let vols = rar4_set_named(
        &video,
        SPLIT,
        |i| if i < 2 { "first.mkv" } else { "later.mkv" },
        |i| if i == 0 { 4 * SPLIT } else { 3 * SPLIT },
    );
    assert_eq!(vols.len(), 3);
    let history = import_rar(&vols).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("RAR volumes are missing")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_rar_member_fails_when_a_later_header_disagrees_on_size() {
    const SPLIT: usize = 50_000;
    // The renamed second chunk joins: its size fits the first header. The third takes
    // the first name again and declares the bytes present, less than the others.
    let video = noisy_mkv(46, 3 * SPLIT);
    let vols = rar4_set_named(
        &video,
        SPLIT,
        |i| if i == 1 { "later.mkv" } else { "first.mkv" },
        |i| if i < 2 { 4 * SPLIT } else { 3 * SPLIT },
    );
    assert_eq!(vols.len(), 3);
    let history = import_rar(&vols).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("RAR volumes are missing or inconsistent")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rar_volumes_known_only_by_signature_join_by_member_name_alone() {
    const SPLIT: usize = 100_000;
    // Two archives of the same size and volume count, each with a renamed member. Only
    // the first volume of one and the second volume of the other are posted, under
    // names that say nothing about a set.
    let a = rar4_set_named(
        &noisy_mkv(43, 2 * SPLIT),
        SPLIT,
        |i| if i == 0 { "a-first.mkv" } else { "a-later.mkv" },
        |_| 2 * SPLIT,
    );
    let b = rar4_set_named(
        &noisy_mkv(44, 2 * SPLIT),
        SPLIT,
        |i| if i == 0 { "b-first.mkv" } else { "b-later.mkv" },
        |_| 2 * SPLIT,
    );
    let files = [
        ("q0x7k2m9p4w".to_owned(), a[0].clone()),
        ("q1x7k2m9p4w".to_owned(), b[1].clone()),
    ];
    let history = import_files(&files).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .unwrap()
            .contains("RAR volumes are missing")
    );
}

/// Random bytes behind a Matroska signature, so a wrong offset changes what is read.
fn noisy_mkv(seed: u64, len: usize) -> Vec<u8> {
    let mut data = infinidysk_testkit::Corpus::generate(seed, len.div_ceil(4096), 4096).data;
    data.truncate(len);
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    data
}

/// `inner` RAR volumes, and `extra` members, as members of an encrypted 7z posted in two
/// volumes cut off the block grid inside the first member; imported with password
/// `secret`.
async fn import_encrypted_7z(
    members: &[(&str, &[u8])],
) -> (LoopbackServer, TestDb, infinidysk_db::HistoryEntry) {
    const ARTICLE: usize = 16 << 10;
    let outer = sevenzip_aes(members, "secret");
    let cut = 32 + 50_007;
    let files = [
        ("pack.7z.001", &outer[..cut]),
        ("pack.7z.002", &outer[cut..]),
    ];
    let posted: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(i, (name, v))| (*name, post(&format!("v{i}"), name, v, ARTICLE), v.len()))
        .collect();
    let xml = nzb(&posted
        .iter()
        .map(|(n, a, len)| (*n, a.as_slice(), *len, ARTICLE))
        .collect::<Vec<_>>());
    let articles = posted.into_iter().flat_map(|(_, a, _)| a).collect();
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    let id = queue
        .enqueue(
            &Submission {
                file_name: "job{{secret}}.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            &xml,
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let history = db.history_entry(id).await.unwrap().unwrap();
    (server, queue.into_db(), history)
}

/// A VFS over `db` that reads from `server`.
fn vfs_on(server: &LoopbackServer, db: &Db) -> infinidysk_vfs::Vfs {
    vfs_over(&[server], db)
}

/// A vfs whose providers are `servers`, tried in order.
fn vfs_over(servers: &[&LoopbackServer], db: &Db) -> infinidysk_vfs::Vfs {
    let client = Client::new(servers.iter().zip(0..).map(|(server, priority)| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let pool = Pool::new(
            endpoint,
            PoolConfig {
                max_connections: 4,
                pipeline_depth: 4,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            },
            Downloads::new(32),
        )
        .unwrap();
        Provider {
            pool,
            key: format!("p{priority}"),
            name: String::new(),
            priority,
            backbone: None,
        }
    }));
    infinidysk_vfs::Vfs::new(
        db.clone(),
        Arc::new(client),
        infinidysk_stream::Budget::new(4 << 20),
        1 << 20,
        "/mnt",
    )
}

async fn open(
    vfs: &infinidysk_vfs::Vfs,
    path: &str,
) -> (
    u64,
    impl tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin,
) {
    let node = vfs.lookup(path).await.unwrap().unwrap();
    let reader = vfs
        .open(
            &node,
            infinidysk_vfs::Origin {
                delivery: infinidysk_vfs::Delivery::WebDav,
                client: "test".into(),
                player: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    (node.size(), reader)
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_rar_volumes_inside_an_encrypted_7z_become_one_playable_file() {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    const SPLIT: usize = 100_000;
    let video = noisy_mkv(31, 2 * SPLIT + 12_345);
    let vols = rar4_set("video.mkv", &video, SPLIT, 0x30, false);
    assert_eq!(vols.len(), 3);
    // An ordinary encrypted video next to the set stays one encrypted member.
    let plain = noisy_mkv(32, 40_000);
    let (server, db, history) = import_encrypted_7z(&[
        ("inner.rar", &vols[0]),
        ("inner.r00", &vols[1]),
        ("inner.r01", &vols[2]),
        ("plain.mkv", &plain),
    ])
    .await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    // Media take the job's name; only the two videos are published.
    let job = db.item_by_path("/content/tv/job").await.unwrap().unwrap();
    let paths: Vec<String> = db
        .children(job.id)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    let (mut sliced, mut whole) = (None, None);
    for path in paths {
        match meta(&db, &path).await.unwrap() {
            FileMeta::Sliced(f) => sliced = Some((path, f)),
            FileMeta::Multipart(m) if m.crypt.is_some() => whole = Some(path),
            other => panic!("{path}: {other:?}"),
        }
    }
    let ((video_path, sliced), plain_path) = (sliced.unwrap(), whole.unwrap());
    assert_eq!(sliced.slices.len(), 3);
    // The RAR4 data starts 61 bytes into each volume, off the block grid.
    assert!(sliced.slices.iter().all(|s| s.skip == 13));

    let vfs = vfs_on(&server, &db);
    let (size, mut reader) = open(&vfs, &video_path).await;
    assert_eq!(size, video.len() as u64);
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert!(all == video, "the whole video reads back");
    for (at, n) in [
        (SPLIT - 32, 64),
        (2 * SPLIT - 1, 2),
        (17, 100),
        (video.len() - 5, 5),
    ] {
        reader
            .seek(std::io::SeekFrom::Start(at as u64))
            .await
            .unwrap();
        let mut buf = vec![0; n];
        reader.read_exact(&mut buf).await.unwrap();
        assert!(buf == video[at..at + n], "read {n} at {at}");
    }
    let (_, mut reader) = open(&vfs, &plain_path).await;
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert!(
        all == plain,
        "the encrypted member next to the set reads back"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn archives_inside_an_encrypted_7z_that_cannot_stream_say_why() {
    let video = noisy_mkv(33, 150_000);
    // Encrypted inner members: a second layer of encryption.
    let vols = rar4_set("video.mkv", &video, 100_000, 0x30, true);
    let (_server, _db, history) =
        import_encrypted_7z(&[("inner.rar", &vols[0]), ("inner.r00", &vols[1])]).await;
    assert_eq!(history.status, JobStatus::Failed);
    let message = history.fail_message.unwrap();
    assert!(
        message.contains("only one layer of encryption"),
        "{message}"
    );

    // Compressed inner members.
    let vols = rar4_set("video.mkv", &video, 100_000, 0x33, false);
    let (_server, _db, history) =
        import_encrypted_7z(&[("inner.rar", &vols[0]), ("inner.r00", &vols[1])]).await;
    assert_eq!(history.status, JobStatus::Failed);
    let message = history.fail_message.unwrap();
    assert!(
        message.contains("compressed RAR archives cannot be streamed"),
        "{message}"
    );

    // A 7z inside an encrypted 7z stays a file.
    let inner = sevenzip(&[("video.mkv", &video)]);
    let (_server, db, history) = import_encrypted_7z(&[("inner.7z", &inner)]).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(matches!(
        meta(&db, "/content/tv/job/inner.7z").await,
        Some(FileMeta::Multipart(m)) if m.crypt.is_some()
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_member_of_an_encrypted_rar_set_is_left_out_before_it_is_mapped() {
    use tokio::io::AsyncReadExt as _;
    let video = noisy_mkv(34, 150_000);
    let sidecar = noisy_mkv(35, 3_000);
    let chunk = |name, total, data, before, after| Rar4Chunk {
        name,
        total,
        data,
        split_before: before,
        split_after: after,
        method: 0x30,
        encrypted: false,
    };
    let vols = [
        rar4_volume(
            0,
            false,
            &[
                chunk("info.nfo", sidecar.len(), &sidecar, false, false),
                chunk("video.mkv", video.len(), &video[..100_000], false, true),
            ],
        ),
        rar4_volume(
            1,
            true,
            &[chunk(
                "video.mkv",
                video.len(),
                &video[100_000..],
                true,
                false,
            )],
        ),
    ];
    let (server, db, history) =
        import_encrypted_7z(&[("inner.rar", &vols[0]), ("inner.r00", &vols[1])]).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let job = db.item_by_path("/content/tv/job").await.unwrap().unwrap();
    let paths: Vec<String> = db
        .children(job.id)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(paths.len(), 1, "only the video is published: {paths:?}");
    let Some(FileMeta::Sliced(sliced)) = meta(&db, &paths[0]).await else {
        panic!("the video is a sliced file")
    };
    assert_eq!(sliced.slices.len(), 2);
    let vfs = vfs_on(&server, &db);
    let (_, mut reader) = open(&vfs, &paths[0]).await;
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert!(all == video);
}

#[tokio::test]
async fn the_watchdog_counts_a_hung_stat_but_not_waiting_for_a_check_slot() {
    use infinidysk_queue::import::Step;

    let articles = post("sample", "media.mkv", &mkv(4000, 1), 1000);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let (arrived, _release) = server.hold_stat(&articles[0].message_id);
    let db_dir = temp_db_dir();
    let path = db_path(&db_dir);
    let (queue, client) = queue_budgeted(&[&server], &path, 4, 1).await;
    let stall = Duration::from_millis(300);
    let queue = queue.with_stall_timeout(stall);
    let submission = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    queue
        .enqueue(&submission, &nzb(&[("media.mkv", &articles, 4000, 1000)]))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let checks = client.begin_import_checks();
        let slot = checks.acquire().await;
        let attempt = queue.process_next();
        tokio::pin!(attempt);
        tokio::select! {
            _ = &mut attempt => panic!("attempt ended before checking"),
            () = async {
                while !queue.progress().iter().any(|(_, snapshot)| snapshot.step == Step::Checking) {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        // There is no provider wait yet. Even two watchdog intervals must pass.
        assert!(tokio::time::timeout(2 * stall, &mut attempt).await.is_err());
        assert_eq!(server.stat_commands(), 0);
        drop(slot);
        tokio::select! {
            _ = &mut attempt => panic!("attempt ended before the first STAT arrived"),
            result = arrived => result.unwrap(),
        }
        // The attempt now owns a hung request and has a refill queued.
        assert!(attempt.await);
        assert_eq!(queue.db().queue().await.unwrap()[0].stuck_count, 1);
    }).await.unwrap();
}

/// Deterministic 100 KB payload matching `a.bin` in `par2/tests/fixtures/set.par2`.
fn set_fixture_a_bin() -> Vec<u8> {
    (0..100_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect()
}

/// One checksum-valid PAR2 2.0 packet.
fn par2_packet(set: [u8; 16], kind: &[u8; 16], body: &[u8]) -> Vec<u8> {
    use md5::Digest as _;
    let len = (64 + body.len()) as u64;
    let mut packet = Vec::with_capacity(64 + body.len());
    packet.extend_from_slice(b"PAR2\0PKT");
    packet.extend_from_slice(&len.to_le_bytes());
    packet.extend_from_slice(&[0; 16]);
    packet.extend_from_slice(&set);
    packet.extend_from_slice(kind);
    packet.extend_from_slice(body);
    let hash = md5::Md5::digest(&packet[32..]);
    packet[16..32].copy_from_slice(&hash);
    packet
}

/// A synthetic 64-byte PAR2 packet header claiming `claimed_len` bytes, padded to `total_len`.
fn par2_header_blob(set: [u8; 16], kind: &[u8; 16], claimed_len: u64, total_len: usize) -> Vec<u8> {
    let mut blob = vec![0u8; total_len];
    blob[..8].copy_from_slice(b"PAR2\0PKT");
    blob[8..16].copy_from_slice(&claimed_len.to_le_bytes());
    blob[32..48].copy_from_slice(&set);
    blob[48..64].copy_from_slice(kind);
    blob
}

#[tokio::test]
async fn a_par2_index_continues_where_the_selected_header_ends() {
    let indexed = set_fixture_a_bin();
    let index = fixture("par2/tests/fixtures/set.par2");
    // The two splits cut through the file description and slice hashes respectively.
    for (boundary, displaced) in [(180, false), (600, false), (180, true), (600, true)] {
        let source = post("a", "0123abcdef", &indexed, 20_000);
        let parts = |at: usize, [a, b]: [usize; 2]| {
            [
                placed("left@test", a, 2, index.len(), 0, &index[..at]),
                placed("right@test", b, 2, index.len(), at, &index[at..]),
            ]
        };
        let primary = parts(boundary, if displaced { [1, 2] } else { [2, 1] });
        let mut backup = parts(boundary + 20, if displaced { [2, 1] } else { [1, 2] });
        if displaced {
            backup.swap(0, 1);
        }
        let xml = nzb_segments(
            [("0123abcdef", source.as_slice()), ("set.par2", &backup[..])]
                .into_iter()
                .map(|(name, parts)| (name, parts.iter().map(|a| (a, a.wire.len())))),
        );
        let first = LoopbackServer::start(source.into_iter().chain(primary))
            .await
            .unwrap();
        let second = LoopbackServer::start(backup).await.unwrap();
        let queue = queue_on(&[&first, &second]).await;
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let Some(FileMeta::Nzb(file)) = meta(queue.db(), "/content/tv/job/a.bin").await else {
            panic!("the index should restore the protected filename");
        };
        let proof = file.proof.expect("the complete index gives a proof");
        assert_eq!(proof.slice_size, 4096);
        assert_eq!(proof.slice_md5.len(), indexed.len().div_ceil(4096));
    }
}

#[tokio::test]
async fn reordered_par2_articles_are_read_in_decoded_order() {
    let indexed = set_fixture_a_bin();
    let index = fixture("par2/tests/fixtures/set.par2");
    let expected = infinidysk_par2::read(&index).set_id.unwrap();
    let source = post("a", "0123abcdef", &indexed, 20_000);
    let two = [
        placed("left@test", 1, 2, index.len(), 0, &index[..200]),
        placed("right@test", 2, 2, index.len(), 200, &index[200..]),
    ];
    let several = post("p", "set.par2", &index, 200);
    for (name, parts, order) in [
        ("opaque", &two[..], &[1, 0][..]),
        ("set.par2", &two, &[1, 0]),
        ("opaque", &several, &[2, 0, 1, 3, 4, 5]),
        ("set.par2", &several, &[1, 0, 2, 3, 4, 5]),
        ("set.par2", &several, &[0, 2, 1, 3, 4, 5]),
    ] {
        let listed = listing(parts, order);
        let xml = nzb(&[
            ("0123abcdef", &source, indexed.len(), 20_000),
            (name, &listed, index.len(), 200),
        ]);
        let (server, queue) = setup([source.clone(), listed].concat()).await;
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{name} {order:?}: {:?}",
            history.fail_message
        );
        assert_eq!(
            published(queue.db()).await,
            [("a.bin".to_owned(), 100_000)],
            "{name} {order:?}"
        );
        let Some(FileMeta::Nzb(file)) = meta(queue.db(), "/content/tv/job/a.bin").await else {
            panic!("missing protected file");
        };
        let proof = file.proof.unwrap();
        assert_eq!(proof.set_id, Some(expected));
        assert_eq!(proof.slice_size, 4096);
        assert_eq!(proof.slice_md5.len(), indexed.len().div_ceil(4096));
        assert_eq!(server.body_counts()[&parts[0].message_id], 1);
    }
}

#[tokio::test]
async fn a_displaced_par2_index_prefers_the_pending_copy_that_fits() {
    let indexed = set_fixture_a_bin();
    let source = post("a", "0123abcdef", &indexed, 20_000);
    let index = fixture("par2/tests/fixtures/set.par2");
    let expected = infinidysk_par2::read(&index).set_id.unwrap();
    // Both copies at 200 arrive before the missing 100..200. On a tie
    // the first must win, including when neither matches the header width.
    for (good, bad, bad_first) in [
        (100, 20, true),
        (100, 20, false),
        (100, 100, false),
        (75, 80, false),
    ] {
        let next = 200 + good;
        let len = index.len();
        let mut listed = [
            placed("good@test", 3, 4, len, 200, &index[200..next]),
            placed("head@test", 1, 4, len, 0, &index[..100]),
            placed("bad@test", 3, 4, len, 200, &vec![0; bad]),
            placed("gap@test", 2, 4, len, 100, &index[100..200]),
            placed("tail@test", 4, 4, len, next, &index[next..]),
        ];
        if bad_first {
            listed.swap(0, 2);
        }
        let xml = nzb(&[
            ("0123abcdef", &source, indexed.len(), 20_000),
            ("set.par2", &listed, len, 100),
        ]);
        let (server, queue) = setup([source.clone(), listed.to_vec()].concat()).await;
        let history = run(&queue, queue.db(), &xml).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let Some(FileMeta::Nzb(file)) = meta(queue.db(), "/content/tv/job/a.bin").await else {
            panic!("lost PAR2 name for {good}, {bad}, {bad_first}");
        };
        let proof = file.proof.unwrap();
        assert_eq!(proof.set_id, Some(expected));
        assert_eq!(proof.slice_md5.len(), indexed.len().div_ceil(4096));
        assert_eq!(server.body_counts()["head@test"], 1);
    }
}

#[tokio::test]
async fn a_displaced_par2_index_stops_at_a_gap_within_the_article_budget() {
    let indexed = set_fixture_a_bin();
    let source = post("a", "0123abcdef", &indexed, 20_000);
    let index = fixture("par2/tests/fixtures/set.par2");
    // The payloads would make a valid index if we simply concatenated them.
    // Move every byte after the first packet prefix one byte to the right.
    let mut metadata = post("p", "set.par2", &index, 16);
    let count = metadata.len();
    assert!(count > 64);
    for (i, (part, bytes)) in metadata
        .iter_mut()
        .zip(index.chunks(16))
        .enumerate()
        .skip(1)
    {
        *part = placed(
            &part.message_id,
            i + 1,
            count,
            index.len() + 1,
            i * 16 + 1,
            bytes,
        );
    }
    metadata.swap(0, 1);
    let xml = nzb(&[
        ("0123abcdef", &source, indexed.len(), 20_000),
        ("set.par2", &metadata, index.len(), 16),
    ]);
    let (server, queue) = setup([source, metadata.clone()].concat()).await;
    let history = run(&queue, queue.db(), &xml).await;
    assert_eq!(history.status, JobStatus::Completed);
    assert_eq!(
        published(queue.db()).await,
        [("0123abcdef".to_owned(), 100_000)]
    );
    let counts = server.body_counts();
    assert_eq!(counts[&metadata[1].message_id], 1);
    let requests: usize = metadata
        .iter()
        .filter_map(|a| counts.get(&a.message_id))
        .sum();
    assert!(requests <= 64, "{requests} index reads");
}

#[tokio::test(flavor = "multi_thread")]
async fn disguised_par2_files_supply_metadata_and_are_excluded_from_outputs() {
    let indexed = set_fixture_a_bin();
    let index_bytes = fixture("par2/tests/fixtures/set.par2");
    let volume_bytes = fixture("par2/tests/fixtures/set.vol0+3.par2");
    let expected_set = infinidysk_par2::read(&index_bytes).set_id;
    assert!(expected_set.is_some());

    // Each variant stands alone as the sole PAR2 source so `read_par2` cannot skip `.vol` files.
    for (par_name, par_bytes) in [
        ("file.vol-01.par", &volume_bytes),
        ("file.vol00+01.par", &volume_bytes),
        ("file.par", &index_bytes),
        ("deadbeef1234", &index_bytes),
        ("deadbeef1234.rar", &index_bytes),
        ("deadbeef1234.7z", &index_bytes),
    ] {
        let (report, history, db) = inspect_then_import(&[
            ("0123abcdef", indexed.clone()),
            (par_name, par_bytes.clone()),
        ])
        .await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{par_name}: {:?}",
            history.fail_message
        );
        assert!(report.manifest_complete, "{par_name}: {:?}", report.failure);
        assert!(report.failure.is_none(), "{par_name}: {:?}", report.failure);
        assert_eq!(report.files.len(), 1, "{par_name}: {:?}", report.files);
        assert_eq!(report.files[0].planned_name, "a.bin", "{par_name}");
        assert_eq!(
            report.files[0].source,
            import::NameSource::Par2,
            "{par_name}"
        );
        assert_eq!(
            published(&db).await,
            vec![("a.bin".to_owned(), 100_000)],
            "{par_name}"
        );
        let Some(FileMeta::Nzb(file)) = meta(&db, "/content/tv/job/a.bin").await else {
            panic!("{par_name}: deobfuscated file not published");
        };
        let proof = file.proof.expect("PAR2 proof");
        assert_eq!(proof.set_id, expected_set, "{par_name}");
        assert_eq!(proof.file_length, 100_000, "{par_name}");
        assert_eq!(proof.slice_size, 4096, "{par_name}");
        assert!(!proof.slice_md5.is_empty(), "{par_name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn skipped_and_large_slice_disguised_par2_volumes_need_no_extra_fetches() {
    let indexed = set_fixture_a_bin();
    let index_bytes = fixture("par2/tests/fixtures/set.par2");
    let volume_bytes = fixture("par2/tests/fixtures/set.vol0+3.par2");
    let expected_set = infinidysk_par2::read(&index_bytes).set_id.unwrap();
    // 2 × 16 KiB articles; first RecvSlic packet extends past article 0 (24 KiB > 16 KiB).
    let large_vol = par2_header_blob(expected_set, b"PAR 2.0\0RecvSlic", 24 << 10, 32 << 10);

    // Case 1: Coexisting index + skipped small-slice and large-slice `.par` recovery volumes.
    let (xml, articles) = release_of(&[
        ("0123abcdef", indexed),
        ("x.par2", index_bytes),
        ("file.vol-01.par", volume_bytes),
        ("file.vol-02.par", large_vol.clone()),
    ]);
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    let report = inspect(&queue, &xml, None).await;
    assert!(report.manifest_complete && report.failure.is_none());
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].planned_name, "a.bin");
    // 4 first articles + 1 last article for `0123abcdef`; segment 1 of `file.vol-02.par` stays unread.
    assert_eq!(server.body_commands(), 5);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(published(&db).await, vec![("a.bin".to_owned(), 100_000)]);
    let Some(FileMeta::Nzb(file)) = meta(&db, "/content/tv/job/a.bin").await else {
        panic!("a.bin not published");
    };
    assert_eq!(
        file.proof.as_ref().and_then(|p| p.set_id),
        Some(expected_set)
    );

    // Case 2: Standalone multi-segment large-slice `.par` volume read in the main `read_par2` loop.
    let (xml, articles) = release_of(&[
        ("Video.Clip.mkv", mkv(4000, 1)),
        ("file.vol-02.par", large_vol),
    ]);
    let (server, queue) = setup(articles).await;
    let db = queue.db().clone();
    let report = inspect(&queue, &xml, None).await;
    assert!(report.manifest_complete && report.failure.is_none());
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].planned_name, "Video.Clip.mkv");
    // 2 first articles only; `reached_recovery` stops `read_par2` before segment 1.
    assert_eq!(server.body_commands(), 2);
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(
        published(&db).await,
        vec![("Video.Clip.mkv".to_owned(), 4000)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unrelated_par_files_and_invalid_par2_headers_are_preserved() {
    let indexed = set_fixture_a_bin();
    let index_bytes = fixture("par2/tests/fixtures/set.par2");
    let expected_set = infinidysk_par2::read(&index_bytes).set_id;

    let mut bad_md5 = par2_packet([1; 16], b"PAR 2.0\0Main\0\0\0\0", &[0; 44]);
    bad_md5[16] ^= 0xFF;
    // Single-segment and two-segment files with bogus truncated headers + foreign set IDs.
    let fake_vol = par2_header_blob([0xAA; 16], b"PAR 2.0\0RecvSlic", 100_000, 128);
    let fake_multi_vol = par2_header_blob([0xBB; 16], b"PAR 2.0\0RecvSlic", 100_000, 32 << 10);

    let keep: Vec<(&str, Vec<u8>)> = vec![
        ("foo.par", b"parameter data".to_vec()),
        ("data.vol-01.par", b"non-par2 volume name".to_vec()),
        ("short-magic.par", b"PAR2\0PKTnot-par2".to_vec()),
        ("bad-md5.par", bad_md5),
        ("fake.vol-01.par", fake_vol),
        ("fake.vol-02.par", fake_multi_vol),
    ];
    let mut files = vec![("0123abcdef", indexed), ("x.par2", index_bytes)];
    files.extend(keep.iter().map(|(name, data)| (*name, data.clone())));

    let (report, history, db) = inspect_then_import(&files).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(report.manifest_complete && report.failure.is_none());

    let mut expected: Vec<(String, u64)> = keep
        .iter()
        .map(|(name, data)| ((*name).to_owned(), data.len() as u64))
        .collect();
    expected.push(("a.bin".to_owned(), 100_000));
    expected.sort();

    let mut planned: Vec<(String, u64)> = report
        .files
        .iter()
        .map(|f| (f.planned_name.clone(), f.size.unwrap()))
        .collect();
    planned.sort();
    assert_eq!(planned, expected);
    assert_eq!(published(&db).await, expected);

    // Invalid `fake.vol-01.par` must not trigger `unread` and strip `set_id` from `a.bin`.
    let Some(FileMeta::Nzb(file)) = meta(&db, "/content/tv/job/a.bin").await else {
        panic!("a.bin not published");
    };
    assert_eq!(file.proof.and_then(|p| p.set_id), expected_set);
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_source_file_starting_with_par2_magic_is_preserved() {
    use md5::Digest as _;

    // The protected file's own payload is valid PAR2 data, described under a non-`.par2` name.
    let payload = fixture("par2/tests/fixtures/set.par2");
    let hash_full: [u8; 16] = md5::Md5::digest(&payload).into();
    let hash_16k = infinidysk_par2::hash_16k(&payload);
    let len = payload.len() as u64;
    let file_name = b"fixture.bin";
    let mut id_input = Vec::new();
    id_input.extend_from_slice(&hash_16k);
    id_input.extend_from_slice(&len.to_le_bytes());
    id_input.extend_from_slice(file_name);
    let file_id: [u8; 16] = md5::Md5::digest(&id_input).into();

    let mut main_body = Vec::new();
    main_body.extend_from_slice(&4096u64.to_le_bytes());
    main_body.extend_from_slice(&1u32.to_le_bytes());
    main_body.extend_from_slice(&file_id);
    let set_id: [u8; 16] = md5::Md5::digest(&main_body).into();

    let mut desc_body = Vec::new();
    desc_body.extend_from_slice(&file_id);
    desc_body.extend_from_slice(&hash_full);
    desc_body.extend_from_slice(&hash_16k);
    desc_body.extend_from_slice(&len.to_le_bytes());
    desc_body.extend_from_slice(file_name);
    desc_body.resize(desc_body.len().next_multiple_of(4), 0);

    let mut outer_par2 = par2_packet(set_id, b"PAR 2.0\0Main\0\0\0\0", &main_body);
    outer_par2.extend_from_slice(&par2_packet(set_id, b"PAR 2.0\0FileDesc", &desc_body));

    let (report, history, db) = inspect_then_import(&[
        ("0123abcdef", payload.clone()),
        ("outer.par2", outer_par2.clone()),
    ])
    .await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(report.manifest_complete && report.failure.is_none());
    assert_eq!(published(&db).await, vec![("fixture.bin".to_owned(), len)]);
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].planned_name, "fixture.bin");
    assert_eq!(report.files[0].source, import::NameSource::Par2);

    // The NZB size falls outside the naming window. The decoded length and hash
    // still identify the source, even when the prefix spans three articles.
    for size in [16 << 10, 512] {
        let posted_src = post("src", "fixture.bin", &payload, size);
        let posted_par = post("par", "outer.par2", &outer_par2, 16 << 10);
        let xml = nzb(&[
            ("fixture.bin", &posted_src, payload.len() + 200, size),
            ("outer.par2", &posted_par, outer_par2.len(), 16 << 10),
        ]);
        let (report, history, db) =
            inspect_then_import_nzb(&xml, [posted_src, posted_par].concat(), None).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        assert!(report.manifest_complete && report.failure.is_none());
        assert_eq!(published(&db).await, vec![("fixture.bin".to_owned(), len)]);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].planned_name, "fixture.bin");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_only_job_with_disguised_par2_fails_as_no_importable_files() {
    let (report, history, db) = inspect_then_import(&[(
        "file.vol-01.par",
        fixture("par2/tests/fixtures/set.vol0+3.par2"),
    )])
    .await;
    assert_eq!(report.files, []);
    assert_eq!(
        report.failure.as_ref().map(|f| f.message.as_str()),
        Some("No importable files found.")
    );
    assert_eq!(history.status, JobStatus::Failed);
    assert_eq!(
        history.fail_message.as_deref(),
        Some("No importable files found.")
    );
    assert_eq!(db.children(ItemId::CONTENT).await.unwrap(), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn inner_nzb_wrapper_ignores_disguised_par2() {
    let video = mkv(4000, 1);
    let inner_articles = post("inner", "Video.Clip.mkv", &video, 4000);
    let inner_xml = nzb(&[("Video.Clip.mkv", &inner_articles, video.len(), 4000)]);
    let wrapped_nzb = post("wrap", "inner.nzb", &inner_xml, 16 << 10);
    let par_bytes = fixture("par2/tests/fixtures/set.vol0+3.par2");
    let wrapped_par = post("par", "file.vol-01.par", &par_bytes, 16 << 10);
    let outer_xml = nzb(&[
        ("inner.nzb", &wrapped_nzb, inner_xml.len(), 16 << 10),
        ("file.vol-01.par", &wrapped_par, par_bytes.len(), 16 << 10),
    ]);
    let articles = [inner_articles, wrapped_nzb, wrapped_par].concat();

    let (report, history, db) = inspect_then_import_nzb(&outer_xml, articles, None).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(report.manifest_complete, "{:?}", report.failure);
    assert_eq!((report.inner_nzbs, report.failure), (1, None));
    assert_eq!(
        published(&db).await,
        vec![("Video.Clip.mkv".to_owned(), 4000)]
    );
}

type Results = Arc<Mutex<Vec<(infinidysk_core::JobId, String, Result<usize, &'static str>)>>>;

/// A queue whose import observer records every call, in order.
fn observed(queue: TestQueue) -> (TestQueue, Results) {
    let TestQueue { queue, dir } = queue;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let queue = queue.with_import_observer({
        let seen = Arc::clone(&seen);
        move |job| {
            seen.lock()
                .unwrap()
                .push((job.id, job.name.to_owned(), job.result));
        }
    });
    (TestQueue { queue, dir }, seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_import_observer_hears_each_committed_result_once() {
    let media = mkv(40_000, 3);
    let good = post("observed", "a.mkv", &media, 16 << 10);
    let good_xml = nzb(&[("a.mkv", &good, media.len(), 16 << 10)]);
    let packed = fixture("archive/tests/fixtures/7Zip.LZMA.7z");
    let compressed = post("observed-compressed", "source.7z", &packed, 7000);
    let compressed_xml = nzb(&[("source.7z", &compressed, packed.len(), 7000)]);
    let server = LoopbackServer::start(good.into_iter().chain(compressed))
        .await
        .unwrap();
    let (queue, seen) = observed(queue_on(&[&server]).await);
    let submit = |file_name| Submission {
        file_name,
        category: "tv",
        priority: 0,
        post_processing: 0,
    };

    let Err(infinidysk_queue::service::Error::Invalid { job: refused, .. }) = queue
        .enqueue(&submit("broken{{placeholder-password}}.nzb"), b"not an nzb")
        .await
    else {
        panic!("an invalid NZB is refused");
    };
    let id = queue.enqueue(&submit("good.nzb"), &good_xml).await.unwrap();
    let again = queue.enqueue(&submit("good.nzb"), &good_xml).await.unwrap();
    assert_eq!(again, id, "the duplicate returns the queued job");
    assert_eq!(
        *seen.lock().unwrap(),
        [(refused, "broken".into(), Err("The NZB could not be read."))]
    );

    assert!(queue.process_next().await);
    let failing = queue
        .enqueue(&submit("compressed.nzb"), &compressed_xml)
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert!(!queue.process_next().await);

    assert_eq!(
        *seen.lock().unwrap(),
        [
            (refused, "broken".into(), Err("The NZB could not be read.")),
            (id, "good".into(), Ok(1)),
            (
                failing,
                "compressed".into(),
                Err("The archive format cannot be streamed.")
            ),
        ]
    );
    let db = queue.db();
    assert_eq!(
        db.history_entry(id).await.unwrap().unwrap().status,
        JobStatus::Completed
    );
    assert_eq!(
        db.history_entry(failing).await.unwrap().unwrap().status,
        JobStatus::Failed
    );

    // Deobfuscation copies the job name to the video. The same basename
    // can come from a verified submission or from part of a password.
    let first = db
        .item_by_path("/content/tv/good/good.mkv")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queue.file_report_name(&first), "good.mkv");
    queue
        .enqueue(
            &submit(r"job Password=placeholder-prefix\good.nzb"),
            &good_xml,
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let second = db
        .item_by_path("/content/tv/good (2)/good.mkv")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seen.lock().unwrap().last().unwrap().1, "Unnamed NZB");
    assert_eq!(queue.file_report_name(&second), "Unnamed file");
    assert_eq!(queue.file_report_name(&first), "good.mkv");

    // A decoded WebDAV separator can leave the marker in the category.
    let mut split = submit("part.nzb");
    split.category = "job Password=placeholder-prefix";
    let refused = queue
        .refuse(&split, 0, "unavailable".into(), SubmissionName::Original)
        .await
        .unwrap();
    let report = seen.lock().unwrap().pop().unwrap();
    assert_eq!(report.0, refused);
    assert_eq!(report.1, "Unnamed NZB");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_import_observer_is_not_told_of_a_retry() {
    let media = mkv(40_000, 5);
    let articles = post("observed-retry", "a.mkv", &media, 16 << 10);
    let xml = nzb(&[("a.mkv", &articles, media.len(), 16 << 10)]);
    let server = LoopbackServer::start(articles).await.unwrap();
    let (queue, seen) = observed(queue_on(&[&server]).await);
    server.refuse().await;
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, &xml).await.unwrap();

    assert!(queue.process_next().await);

    let queued = queue.db().queue().await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id, id);
    assert!(queued[0].retry_at.is_some(), "the job waits to retry");
    assert!(queue.db().history_entry(id).await.unwrap().is_none());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn import_stat_sample_is_capped_below_full_and_uncapped_at_100_percent() {
    // 1,500 segments: uncapped 5% would issue 75 STATs; capped import sample issues 64.
    const SEGS: usize = 1_500;
    const SEG_LEN: usize = 100;
    let video = mkv(SEGS * SEG_LEN, 0x22);
    let articles = post("big", "Movie.mkv", &video, SEG_LEN);
    let xml = nzb(&[("Movie.mkv", &articles, video.len(), SEG_LEN)]);

    // Default 5%: capped at IMPORT_SAMPLE_CAP (64) STATs.
    let (server, queue) = setup(articles.clone()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(server.body_commands(), 2);
    assert_eq!(server.stat_commands(), media::IMPORT_SAMPLE_CAP);

    // 100%: uncapped so first health check proves every single segment.
    let (server, queue) = setup(articles.clone()).await;
    queue.update_rules(|r| r.check_percent = 100);
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(server.stat_commands(), SEGS);

    // Contiguous 5% missing block in the middle is still caught by the 64-STAT cap.
    let damaged: Vec<Article> = articles
        .iter()
        .enumerate()
        .filter(|(i, _)| !(700..775).contains(i))
        .map(|(_, a)| a.clone())
        .collect();
    let (_server, queue) = setup(damaged).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .as_deref()
            .is_some_and(|m| m.contains("Missing articles")),
        "{:?}",
        history.fail_message
    );

    // Sidecar miss triggers the second pass while keeping both passes within the shared
    // IMPORT_SAMPLE_CAP budget, dropping the dead sidecar and keeping the live sidecar.
    let live_srt = post("ls", "Keep.srt", &[b'a'; 400], SEG_LEN);
    let dead_srt = post("ds", "Drop.srt", &[b'b'; 400], SEG_LEN);
    let multi_xml = nzb(&[
        ("Movie.mkv", &articles, video.len(), SEG_LEN),
        ("Keep.srt", &live_srt, 400, SEG_LEN),
        ("Drop.srt", &dead_srt, 400, SEG_LEN),
    ]);
    // Keep Drop.srt's first and last segments (so layout succeeds) and drop its middle.
    let hosted: Vec<Article> = [
        articles,
        live_srt,
        vec![
            dead_srt[0].clone(),
            dead_srt[1].clone(),
            dead_srt[3].clone(),
        ],
    ]
    .concat();
    let (server, queue) = setup(hosted).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &multi_xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(meta(&db, "/content/tv/job/Movie.mkv").await.is_some());
    assert!(meta(&db, "/content/tv/job/Keep.srt").await.is_some());
    assert!(meta(&db, "/content/tv/job/Drop.srt").await.is_none());
    assert_eq!(server.stat_commands(), media::IMPORT_SAMPLE_CAP);
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_files_without_ybegin_size_import_and_reject_missing_tail() {
    let strip_size = |articles: Vec<Article>| -> Vec<Article> {
        articles
            .into_iter()
            .map(|mut a| {
                let first_end = a.wire.iter().position(|&b| b == b'\n').unwrap() + 1;
                let head = std::str::from_utf8(&a.wire[..first_end]).unwrap();
                let size_pos = head.find(" size=").unwrap();
                let after = head[size_pos + 6..].find(' ').unwrap() + size_pos + 6;
                let mut wire = Vec::with_capacity(a.wire.len());
                wire.extend_from_slice(&a.wire[..size_pos]);
                wire.extend_from_slice(&a.wire[after..]);
                a.wire = wire;
                a
            })
            .collect()
    };

    // Single-article plain file without `=ybegin size=` imports cleanly.
    let single_data = mkv(4096, 0x33);
    let single_articles = strip_size(post("s1", "clip.mkv", &single_data, 4096));
    let single_xml = nzb(&[("clip.mkv", &single_articles, single_data.len(), 4096)]);
    let (_server, queue) = setup(single_articles).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &single_xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(meta(&db, "/content/tv/job/job.mkv").await.is_some());

    // Multi-article plain file without `=ybegin size=` imports cleanly.
    let multi_data = mkv(12 * 1024, 0x55);
    let multi_articles = strip_size(post("m1", "clip.mkv", &multi_data, 4096));
    assert_eq!(multi_articles.len(), 3);
    let multi_xml = nzb(&[("clip.mkv", &multi_articles, multi_data.len(), 4096)]);
    let (_server, queue) = setup(multi_articles.clone()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &multi_xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert!(meta(&db, "/content/tv/job/job.mkv").await.is_some());

    // Dropping the tail article still fails with missing articles rather than accepting
    // a short prefix.
    let (_server, queue) = setup(multi_articles[..2].to_vec()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &multi_xml).await;
    assert_eq!(history.status, JobStatus::Failed);
    assert!(
        history
            .fail_message
            .as_deref()
            .is_some_and(|m| m.contains("Missing articles")),
        "{:?}",
        history.fail_message
    );

    // Duplicate part 2 served under part 3's ID (or repeated part 2 ID in the NZB)
    // must never silently import a truncated 2-part file when `=ybegin size=` is absent.
    let mut wrong_third = multi_articles[1].clone();
    wrong_third.message_id = multi_articles[2].message_id.clone();
    let dup_served = vec![
        multi_articles[0].clone(),
        multi_articles[1].clone(),
        wrong_third.clone(),
    ];
    let (_server, queue) = setup(dup_served.clone()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &multi_xml).await;
    assert_eq!(history.status, JobStatus::Failed);

    let repeated_xml = nzb(&[(
        "clip.mkv",
        &[
            multi_articles[0].clone(),
            multi_articles[1].clone(),
            multi_articles[1].clone(),
        ],
        multi_data.len(),
        4096,
    )]);
    let (_server, queue) = setup(multi_articles[..2].to_vec()).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &repeated_xml).await;
    assert_eq!(history.status, JobStatus::Failed);

    // When priority 0 serves a duplicate copy for part 3 and priority 1 has the real
    // part 3, layout must probe priority 1 and import the full 3-part file.
    let p0 = LoopbackServer::start(dup_served).await.unwrap();
    let p1 = LoopbackServer::start(multi_articles).await.unwrap();
    let queue = queue_on(&[&p0, &p1]).await;
    let db = queue.db().clone();
    let history = run(&queue, &db, &multi_xml).await;
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let item = db
        .item_by_path("/content/tv/job/job.mkv")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.size, Some(multi_data.len() as u64));
}
