//! A bucket-only repair through the real delivery stack: the stream reader that FUSE
//! uses, `WebDAV` ranges, a STRM URL and the strict analysis read.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body as HttpBody;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use infinidysk_stream::{Budget, Cache};
use infinidysk_vfs::{Delivery, Origin, Vfs};
use infinidysk_webdav::{Access, Auth, WebDav, router};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tower::ServiceExt as _;

use super::read::Remote;
use super::*;
use crate::repair::tests::DATA;

const STRM_KEY: &str = "strm-key";
const PATH: &str = "/content/source.bin";

/// A ranged GET through the router: the status and the body, or the body's error.
async fn get(app: &axum::Router, uri: &str, range: &str) -> (StatusCode, Result<Bytes, String>) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("Range", range)
                .body(HttpBody::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await;
    (
        status,
        body.map(http_body_util::Collected::to_bytes)
            .map_err(|e| e.to_string()),
    )
}

async fn check(omitted: bool) {
    let r = Remote::new(omitted, false).await;
    // Wired as the app wires the segment cache, but filled by every body the client
    // hands over: a repaired body must never reach it.
    let cache = Arc::new(Cache::new(true, 1_000_000));
    let sunk = Arc::new(AtomicUsize::new(0));
    {
        let (cache, sunk) = (Arc::clone(&cache), Arc::clone(&sunk));
        r.client.set_sink(Box::new(move |id, _, body, _| {
            sunk.fetch_add(1, Ordering::Relaxed);
            cache.insert(id, body);
        }));
    }
    let vfs = Arc::new(
        Vfs::new(
            r.f.db.clone(),
            Arc::clone(&r.client),
            Budget::new(1_000_000),
            1_000_000,
            "/mnt",
        )
        .with_cache(Arc::clone(&cache))
        .with_repair_publisher(),
    );
    let app = router(Arc::new(WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::new(infinidysk_queue::Queue::new(
            r.f.db.clone(),
            Arc::clone(&r.client),
        )),
        access: std::sync::RwLock::new(Access {
            auth: Auth::Disabled,
            download_key: None,
            link_key: None,
            strm_key: Some(STRM_KEY.into()),
            previous_strm: vec![],
            legacy_strm: None,
            altmount_strm: None,
            trusted_proxies: vec![],
        }),
    }));
    let item = r.f.db.item_by_path(PATH).await.unwrap().unwrap();
    let strm = crate::handoff::strm_url("", STRM_KEY, item.id, "bin");
    let origin = || Origin {
        delivery: Delivery::Fuse,
        client: "test".into(),
        player: None,
    };

    // A refill would turn later reads local; holding the writer skips it, so every
    // read below needs the bucket.
    let writer = r.repairs.lifecycle.lock().await;

    let (status, body) = get(&app, PATH, "bytes=2-8").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.unwrap().as_ref(), &DATA[2..9], "WebDAV range");
    assert_eq!(r.gets(), 1);

    let (status, body) = get(&app, &strm, "bytes=9-").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.unwrap().as_ref(), &DATA[9..], "STRM range");
    // Nothing kept the first read's bytes: a new reader asks the bucket again.
    assert_eq!(r.gets(), 2);

    let node = vfs.lookup(PATH).await.unwrap().unwrap();
    let mut reader = vfs.open(&node, origin()).await.unwrap().unwrap();
    reader.seek(std::io::SeekFrom::Start(5)).await.unwrap();
    let mut middle = [0; 4];
    reader.read_exact(&mut middle).await.unwrap();
    assert_eq!(middle, DATA[5..9], "FUSE read after a seek");
    assert_eq!(r.gets(), 3);
    reader.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert_eq!(all, DATA, "FUSE read after seeking back");
    drop(reader);
    let before = r.gets();
    assert!((3..=4).contains(&before), "{before} GETs");

    let mut analysis = vfs.open_analysis(&item).await.unwrap();
    let mut all = Vec::new();
    analysis.read_to_end(&mut all).await.unwrap();
    assert_eq!(all, DATA, "strict analysis read");
    drop(analysis);
    assert_eq!(r.gets(), before + 1);

    assert_eq!(
        sunk.load(Ordering::Relaxed),
        0,
        "no body reached the cache sink"
    );
    assert_eq!(cache.stats().memory_items, 0);
    let copy = r.f.db.patch_copy(r.f.patch.id).await.unwrap().unwrap();
    assert!(!copy.on_disk, "every read above came from the bucket");

    // An outage: the 5xx answer and its one retry.
    r.server.fake.fault(503, "SlowDown");
    r.server.fake.fault(503, "SlowDown");
    let mut reader = vfs.open(&node, origin()).await.unwrap().unwrap();
    let mut data = vec![9; DATA.len()];
    let started = Instant::now();
    // An error, never the gap filler of a known hole: the repair still exists.
    assert!(reader.read_exact(&mut data).await.is_err());
    assert!(!data.contains(&0), "no filler: {data:?}");
    assert!(started.elapsed() < Lane::Playback.total());
    assert_eq!(r.gets(), before + 3);
    // During the pause WebDAV fails at once, without asking the bucket.
    let (status, body) = get(&app, PATH, "bytes=0-").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.unwrap().is_empty());
    assert_eq!(r.gets(), before + 3);

    // After the pause one read probes; the same open reader then serves the repair.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    reader.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    reader.read_exact(&mut data).await.unwrap();
    assert_eq!(data, DATA, "the outage left no filler in the open reader");
    assert_eq!(r.gets(), before + 4);
    drop(reader);
    drop(writer);
    drop(app);
    drop(vfs);
    r.close().await;
}

#[tokio::test]
async fn a_bucket_only_repair_reads_the_same_bytes_through_every_delivery_path() {
    check(false).await;
}

#[tokio::test]
async fn a_bucket_only_omitted_article_reads_the_same_bytes_through_every_delivery_path() {
    check(true).await;
}
