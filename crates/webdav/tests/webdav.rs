//! `WebDAV` and `/view` over a seeded tree and a loopback NNTP server.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use infinidysk_core::{
    BlobId, FileMeta, ItemId, ItemKind, JobId, NzbFile, Segment, Segments, blob,
};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::Queue;
use infinidysk_stream::{Budget, Cache};
use infinidysk_testkit::{LoopbackServer, post};
use infinidysk_vfs::{Delivery, Node, Origin, Removal, Vfs};
use infinidysk_webdav::{
    Access, AltmountStrm, Auth, PlaybackBody, Shutdown, WebDav, router, router_with_shutdown,
    sign_view, strm_key,
};
use sha2::{Digest as _, Sha256};
use tower::ServiceExt;
use tracing::Level;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber as _;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

const ARTICLE: usize = 4096;
/// `user:pass`.
const BASIC: &str = "Basic dXNlcjpwYXNz";

async fn setup(data: &[u8]) -> (LoopbackServer, Router, Item, [Arc<AtomicU64>; 2], Arc<Vfs>) {
    setup_timed(data, Duration::from_secs(5)).await
}

async fn setup_timed(
    data: &[u8],
    timeout: Duration,
) -> (LoopbackServer, Router, Item, [Arc<AtomicU64>; 2], Arc<Vfs>) {
    setup_published(data, timeout, None).await
}

async fn setup_published(
    data: &[u8],
    timeout: Duration,
    replacement: Option<&[u8]>,
) -> (LoopbackServer, Router, Item, [Arc<AtomicU64>; 2], Arc<Vfs>) {
    let articles = post("a", "a.mkv", data, ARTICLE);
    let replacements =
        replacement.map_or_else(Vec::new, |bytes| post("published", "a.mkv", bytes, ARTICLE));
    let server = LoopbackServer::start(articles.iter().cloned().chain(replacements))
        .await
        .unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        timeout,
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));

    let path = std::env::temp_dir().join(format!("infinidysk-webdav-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let job = Item::child(&tv, "my job", ItemKind::Directory).unwrap();
    let nested = Item::child(&job, "nested", ItemKind::Directory).unwrap();
    let inner = Item::child(&nested, "a & b", ItemKind::NzbFile).unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            ..Segments::default()
        },
        proof: None,
    });
    let mut file = Item::child(&job, "a.mkv", ItemKind::NzbFile).unwrap();
    let blob_id = BlobId::new();
    file.size = Some(meta.size());
    file.meta_blob = Some(blob_id);
    let encoded = blob::encode_meta(&meta).unwrap();
    db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
    let history = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "my job".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: 0,
        download_seconds: 0,
        fail_message: None,
        download_dir: Some(job.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(
        &history,
        &[job, file.clone(), nested, inner],
        &[(blob_id, &encoded)],
    )
    .await
    .unwrap();

    let vfs = Arc::new(
        Vfs::new(
            db.clone(),
            Arc::clone(&client),
            Budget::new(1 << 20),
            1 << 20,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let (legacy, previous) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let dav = WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::new(Queue::new(db, client)),
        access: RwLock::new(Access {
            auth: Auth::Basic {
                user: "user".into(),
                password: "pass".into(),
            },
            download_key: Some("key".into()),
            link_key: Some("link".into()),
            strm_key: Some("strm".into()),
            previous_strm: vec![("old".into(), Arc::clone(&previous))],
            legacy_strm: Some(Arc::clone(&legacy)),
            altmount_strm: None,
            trusted_proxies: Vec::new(),
        }),
    };
    (server, router(Arc::new(dav)), file, [legacy, previous], vfs)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Response {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    app.clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn body(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

#[tokio::test]
async fn publication_waits_for_http_bytes_then_refreshes_the_remaining_response() {
    let data = vec![23; 4 * ARTICLE];
    let replacement = vec![47; data.len()];
    let (_server, app, file, _, vfs) =
        setup_published(&data, Duration::from_secs(5), Some(&replacement)).await;
    let fence = vfs.read_fence(file.id);
    let response = send(
        &app,
        "GET",
        "/content/tv/my%20job/a.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut response = response.into_body();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), fence.write())
            .await
            .is_err()
    );
    let first = response
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let received = first.len();
    assert!(
        received > 0 && received < data.len(),
        "first frame leaves unread bytes"
    );
    let held = first.slice(1..3);
    drop(first);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), fence.write())
            .await
            .is_err()
    );
    drop(held);
    let mut writers = [fence.write().await];
    let publication = infinidysk_vfs::WriteLease::arm(&mut writers);
    let metadata = file.meta_blob.unwrap();
    let mut updated = blob::decode_meta(&vfs.db().blob(metadata).await.unwrap().unwrap()).unwrap();
    let FileMeta::Nzb(updated_file) = &mut updated else {
        panic!("plain file")
    };
    for (segment, article) in updated_file.segments.items.iter_mut().zip(post(
        "published",
        "a.mkv",
        &replacement,
        ARTICLE,
    )) {
        segment.id = article.message_id;
    }
    vfs.db()
        .update_blob(metadata, &blob::encode_meta(&updated).unwrap())
        .await
        .unwrap();
    // This fixture has no native mount aliases.
    publication
        .retire()
        .unwrap()
        .acknowledge_after(async { Ok(()) })
        .await
        .unwrap();
    drop(writers);
    assert_eq!(
        response.collect().await.unwrap().to_bytes().as_ref(),
        &replacement[received..]
    );
    drop(fence.write().await);
}

/// Polls `seen` until it holds, for state that has no notification.
async fn observed(what: &str, seen: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut tick = tokio::time::interval(Duration::from_millis(1));
        while !seen() {
            tick.tick().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not seen in time: {what}"));
}

#[tokio::test]
async fn a_viewer_that_disconnects_mid_read_leaves_the_other_viewer_its_shared_fetch() {
    const URI: &str = "/content/tv/my%20job/a.mkv";
    let bound = Duration::from_secs(10);
    let data: Vec<u8> = (0..=250).cycle().take(2 * ARTICLE).collect();
    for leader_leaves in [true, false] {
        let (server, _, file, _, stored) = setup(&data).await;
        // One connection: a hedge may start if the article is held for long, but it never
        // uses the connection it avoids, so only the shared fetch can deliver the article.
        let downloads = Downloads::new(4);
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_mins(1),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_mins(1),
            min_connections: 0,
        };
        let client = Arc::new(Client::new([Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: String::new(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        let db = stored.db().clone();
        let vfs = Arc::new(
            Vfs::new(
                db.clone(),
                Arc::clone(&client),
                Budget::new(1 << 20),
                1 << 20,
                "/mnt",
            )
            .with_cache(Arc::new(Cache::new(true, 1 << 20)))
            .with_repair_publisher(),
        );
        let app = router(Arc::new(WebDav {
            vfs: Arc::clone(&vfs),
            queue: Arc::new(Queue::new(db, Arc::clone(&client))),
            access: RwLock::new(Access {
                auth: Auth::Disabled,
                download_key: None,
                link_key: None,
                strm_key: None,
                previous_strm: Vec::new(),
                legacy_strm: None,
                altmount_strm: None,
                trusted_proxies: Vec::new(),
            }),
        }));

        // The first viewer's fetch of the last article is on the wire before the second
        // viewer opens the file, so the second one joins it.
        let held = post("a", "a.mkv", &data, ARTICLE)[1].message_id.clone();
        let (arrived, release) = server.hold_article(&held);
        let leader = tokio::time::timeout(bound, send(&app, "GET", URI, &[], Vec::new()))
            .await
            .expect("the first viewer gets the first article");
        assert_eq!(leader.status(), StatusCode::OK);
        let leader = tokio::spawn(body(leader));
        tokio::time::timeout(bound, arrived)
            .await
            .expect("the first viewer fetches the last article")
            .unwrap();
        let joiner = tokio::time::timeout(bound, send(&app, "GET", URI, &[], Vec::new()))
            .await
            .expect("the second viewer gets the first article");
        assert_eq!(joiner.status(), StatusCode::OK);
        let joiner = tokio::spawn(body(joiner));
        let open = vfs.sessions().open();
        assert_eq!(open.len(), 2);
        let waits = |viewer: usize| match open[viewer].watch().head() {
            Some((1, Some(wait))) => wait.flight.map(|flight| (flight, wait.joined)),
            _ => None,
        };
        observed("both viewers wait on one fetch", || {
            matches!(
                (waits(0), waits(1)),
                (Some((led, false)), Some((joined, true))) if led == joined
            )
        })
        .await;

        let (leaving, staying, left, stayed) = if leader_leaves {
            (leader, joiner, &open[0], &open[1])
        } else {
            (joiner, leader, &open[1], &open[0])
        };
        assert_eq!(left.served(), ARTICLE as u64);
        assert!(left.watch().budget() > 0, "the pending read holds memory");
        leaving.abort();
        assert!(leaving.await.unwrap_err().is_cancelled());

        // The viewer that left lets go while the article is still held.
        let still_open = vfs.sessions().open();
        assert_eq!(still_open.len(), 1);
        assert_eq!(still_open[0].id, stayed.id);
        observed("the abandoned read returns its memory", || {
            left.watch().budget() == 0
        })
        .await;
        assert!(!staying.is_finished(), "the other viewer still waits");

        release.send(()).unwrap();
        let received = tokio::time::timeout(bound, staying)
            .await
            .expect("the other viewer finishes")
            .unwrap();
        assert!(received == data, "the other viewer reads the exact file");
        assert_eq!(
            server.body_counts()[&held],
            1,
            "the shared fetch survived the disconnect"
        );

        assert!(vfs.sessions().open().is_empty());
        let ended: Vec<_> = vfs
            .sessions()
            .take_ended()
            .iter()
            .map(|session| (session.id, session.served()))
            .collect();
        assert_eq!(
            ended,
            [(left.id, ARTICLE as u64), (stayed.id, data.len() as u64)]
        );
        observed("every permit, the connection and all memory return", || {
            downloads.available_permits() == downloads.total_permits()
                && client.free_permits() == client.total_permits()
                && client.connections() == (1, 1)
                && client.stats().iter().all(|provider| provider.busy == 0)
                && vfs.budget().available() == vfs.budget().capacity()
        })
        .await;
        let fence = vfs.read_fence(file.id);
        let writer = tokio::time::timeout(bound, fence.write())
            .await
            .expect("no read lease outlives its viewer");
        drop(writer);
    }
}

#[tokio::test]
async fn serves_the_tree_over_webdav() {
    let data: Vec<u8> = (0..3 * ARTICLE + 123)
        .map(|i| u8::try_from(i * 7 % 251).unwrap())
        .collect();
    let (_server, app, file, [legacy, previous], _) = setup(&data).await;
    let auth = [("authorization", BASIC)];

    let r = send(&app, "PROPFIND", "/", &[], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(
        &app,
        "PROPFIND",
        "/",
        &[("authorization", "Basic dXNlcjp4")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "wrong password");

    let r = send(&app, "OPTIONS", "/", &auth, Vec::new()).await;
    assert!(r.headers()["allow"].to_str().unwrap().contains("PROPFIND"));

    let r = send(
        &app,
        "PROPFIND",
        "/",
        &[auth[0], ("depth", "1")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::MULTI_STATUS);
    let xml = String::from_utf8(body(r).await).unwrap();
    for href in [
        "<D:href>/</D:href>",
        "<D:href>/content</D:href>",
        "<D:href>/.ids</D:href>",
    ] {
        assert!(xml.contains(href), "{href} in {xml}");
    }
    let r = send(
        &app,
        "PROPFIND",
        "/",
        &[auth[0], ("depth", "infinity")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let deep = [auth[0], ("depth", "infinity")];
    let job = "/content/tv/my%20job";
    let listing = send(&app, "PROPFIND", job, &deep, Vec::new()).await;
    assert_eq!(listing.status(), StatusCode::MULTI_STATUS);
    let xml = String::from_utf8(body(listing).await).unwrap();
    assert!(
        xml.contains("<D:href>/content/tv/my%20job/nested/a%20%26%20b</D:href>"),
        "{xml}"
    );
    for denied in ["/content/tv", "/content/tv/my%20job/nested", "/.ids"] {
        assert_eq!(
            send(&app, "PROPFIND", denied, &deep, Vec::new())
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let r = send(
        &app,
        "PROPFIND",
        job,
        &[auth[0], ("depth", "Infinity")],
        Vec::new(),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::MULTI_STATUS,
        "depth tokens ignore case"
    );
    let r = send(&app, "PROPFIND", "/content/tv/gone", &deep, Vec::new()).await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "a missing download folder"
    );

    let r = send(
        &app,
        "PROPFIND",
        "/completed-symlinks/tv/my%20job",
        &[auth[0], ("depth", "1")],
        Vec::new(),
    )
    .await;
    let xml = String::from_utf8(body(r).await).unwrap();
    assert!(
        xml.contains("<D:href>/completed-symlinks/tv/my%20job/a.mkv.rclonelink</D:href>"),
        "{xml}"
    );
    let id = file.id.to_string();
    let target = format!(
        "/mnt/.ids/{}/{}/{}/{}/{}/{id}",
        &id[..1],
        &id[1..2],
        &id[2..3],
        &id[3..4],
        &id[4..5]
    );
    assert!(xml.contains(&format!(
        "<D:getcontentlength>{}</D:getcontentlength>",
        target.len()
    )));
    let r = send(
        &app,
        "GET",
        "/completed-symlinks/tv/my%20job/a.mkv.rclonelink",
        &auth,
        Vec::new(),
    )
    .await;
    assert_eq!(body(r).await, target.as_bytes());

    let path = "/content/tv/my%20job/a.mkv";
    let r = send(&app, "GET", path, &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "video/x-matroska");
    assert!(body(r).await == data, "whole file");
    let r = send(
        &app,
        "GET",
        path,
        &[auth[0], ("range", "bytes=4090-4109")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes 4090-4109/{}", data.len())
    );
    assert_eq!(body(r).await, data[4090..4110]);
    let r = send(
        &app,
        "GET",
        path,
        &[auth[0], ("range", "bytes=-5")],
        Vec::new(),
    )
    .await;
    assert_eq!(body(r).await, data[data.len() - 5..]);
    let past = format!("bytes={}-", data.len());
    let r = send(&app, "GET", path, &[auth[0], ("range", &past)], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    let r = send(&app, "HEAD", path, &auth, Vec::new()).await;
    assert_eq!(
        r.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
        data.len().to_string()
    );

    let r = send(
        &app,
        "GET",
        "/view/content/tv/my%20job/a.mkv?downloadKey=key",
        &[("range", "bytes=0-9")],
        Vec::new(),
    )
    .await;
    assert_eq!(body(r).await, data[..10]);
    let r = send(
        &app,
        "GET",
        "/view/content/tv/my%20job/a.mkv?downloadKey=nope",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let token = sign_view("link", "/content/tv/my job/a.mkv", u64::MAX);
    let expired = sign_view("link", "/content/tv/my job/a.mkv", 1);
    let other = sign_view("link", "/content/tv/my job/b.mkv", u64::MAX);
    for (token, want) in [
        (&token, StatusCode::PARTIAL_CONTENT),
        (&expired, StatusCode::UNAUTHORIZED),
        (&other, StatusCode::UNAUTHORIZED),
    ] {
        let uri = format!("/view/content/tv/my%20job/a.mkv?token={token}&player=p-1");
        let r = send(&app, "GET", &uri, &[("range", "bytes=0-9")], Vec::new()).await;
        assert_eq!(r.status(), want, "{token}");
    }

    // STRM URLs as C# wrote them, per item under `/.ids`.
    let id = file.id.to_string();
    let shards: Vec<String> = id.chars().take(5).map(String::from).collect();
    let ids = format!(".ids/{}/{id}", shards.join("/"));
    let earlier = Sha256::digest(format!("{ids}_strm"))
        .iter()
        .fold(String::new(), |mut s, b| {
            write!(s, "{b:02x}").unwrap();
            s
        });
    for (key, want) in [
        (strm_key("strm", &ids), StatusCode::PARTIAL_CONTENT),
        (earlier, StatusCode::PARTIAL_CONTENT),
        (strm_key("old", &ids), StatusCode::PARTIAL_CONTENT),
        (strm_key("other", &ids), StatusCode::UNAUTHORIZED),
    ] {
        let uri = format!("/view/{ids}?downloadKey={key}&extension=mkv");
        let r = send(&app, "GET", &uri, &[("range", "bytes=0-9")], Vec::new()).await;
        assert_eq!(r.status(), want, "{key}");
    }
    assert_eq!(
        legacy.load(Ordering::Relaxed),
        1,
        "the earlier form is counted"
    );
    assert_eq!(
        previous.load(Ordering::Relaxed),
        1,
        "a replaced key is counted"
    );
    let r = send(
        &app,
        "GET",
        &format!(
            "/view/content/tv/my%20job/a.mkv?downloadKey={}",
            strm_key("strm", &ids)
        ),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "a STRM key opens its item only"
    );

    let nzb =
        b"<nzb><file poster=\"p\" date=\"0\" subject=\"x.mkv\"><groups><group>a.b</group></groups>\
        <segments><segment bytes=\"10\" number=\"1\">x@y</segment></segments></file></nzb>";
    let r = send(&app, "PUT", "/nzbs/movies/x.nzb", &auth, nzb.to_vec()).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = send(&app, "GET", "/nzbs/movies/x.nzb", &auth, Vec::new()).await;
    assert_eq!(body(r).await, nzb);
    let r = send(
        &app,
        "PUT",
        "/nzbs/movies/bad.nzb",
        &auth,
        b"not xml".to_vec(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(&app, "DELETE", "/nzbs/movies/x.nzb", &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(&app, "DELETE", "/nzbs/movies/x.nzb", &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = send(&app, "DELETE", path, &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN, "content is read-only");
    let r = send(&app, "PUT", path, &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn deleted_completed_links_go_while_content_stays() {
    let data = vec![7; ARTICLE + 5];
    let (_server, app, _file, _, _) = setup(&data).await;
    let auth = [("authorization", BASIC)];
    let status = |method: &'static str, uri: &'static str| {
        let app = &app;
        async move { send(app, method, uri, &auth, Vec::new()).await.status() }
    };
    let listing = |uri: &'static str| {
        let app = &app;
        async move {
            let r = send(app, "PROPFIND", uri, &[auth[0], ("depth", "1")], Vec::new()).await;
            assert_eq!(r.status(), StatusCode::MULTI_STATUS, "{uri}");
            String::from_utf8(body(r).await).unwrap()
        }
    };
    let job = "/completed-symlinks/tv/my%20job";
    let link = "/completed-symlinks/tv/my%20job/a.mkv.rclonelink";

    for uri in ["/completed-symlinks", "/completed-symlinks/tv"] {
        assert_eq!(status("DELETE", uri).await, StatusCode::FORBIDDEN, "{uri}");
    }
    for uri in [
        "/completed-symlinks/tv/my%20job/a.mkv",
        "/completed-symlinks/tv/missing",
    ] {
        assert_eq!(status("DELETE", uri).await, StatusCode::NOT_FOUND, "{uri}");
    }

    assert_eq!(status("DELETE", link).await, StatusCode::NO_CONTENT);
    assert_eq!(status("GET", link).await, StatusCode::NOT_FOUND);
    assert_eq!(status("DELETE", link).await, StatusCode::NOT_FOUND);
    assert!(!listing(job).await.contains("a.mkv"));

    assert_eq!(status("DELETE", job).await, StatusCode::NO_CONTENT);
    assert_eq!(status("PROPFIND", job).await, StatusCode::NOT_FOUND);
    assert!(!listing("/completed-symlinks/tv").await.contains("my%20job"));

    // Without the `client-delete` remover, content stays read-only.
    for uri in ["/content/tv/my%20job/a.mkv", "/content/tv/my%20job"] {
        assert_eq!(status("DELETE", uri).await, StatusCode::FORBIDDEN, "{uri}");
    }
    let r = send(&app, "GET", "/content/tv/my%20job/a.mkv", &auth, Vec::new()).await;
    assert!(body(r).await == data, "content stays readable");
}

/// With client deletes on, a download someone is reading answers `423` until they stop.
#[tokio::test]
async fn a_download_being_read_is_locked_against_deletes() {
    let data = vec![7; ARTICLE + 5];
    let (_server, app, file, _, vfs) = setup(&data).await;
    vfs.set_remover(Box::new(|_, _, _, _| {
        Box::pin(async { Ok(Removal::Removed) })
    }));
    let auth = [("authorization", BASIC)];
    let origin = Origin {
        delivery: Delivery::WebDav,
        client: "test".into(),
        player: None,
    };
    let reader = vfs.open(&Node::Item(file), origin).await.unwrap().unwrap();
    let r = send(&app, "DELETE", "/content/tv/my%20job", &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::LOCKED);
    drop(reader);
    let r = send(&app, "DELETE", "/content/tv/my%20job", &auth, Vec::new()).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn unreachable_providers_answer_retryable_503_before_the_body() {
    let data = vec![7; 2 * ARTICLE];
    let (server, app, _, _, _) = setup(&data).await;
    drop(server);
    let path = "/content/tv/my%20job/a.mkv";
    for range in [None, Some("bytes=4090-")] {
        let mut headers = vec![("authorization", BASIC)];
        headers.extend(range.map(|r| ("range", r)));
        let r = send(&app, "GET", path, &headers, Vec::new()).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{range:?}");
        assert_eq!(r.headers()[header::RETRY_AFTER], "5");
    }
}

#[tokio::test]
async fn webdav_stream_preserves_first_bytes_and_ranges() {
    // Larger than several response chunks, ending mid-article.
    let data: Vec<u8> = (0..150 * ARTICLE + 123)
        .map(|i| u8::try_from(i * 13 % 251).unwrap())
        .collect();
    let (_server, app, item, _, vfs) = setup(&data).await;
    let path = "/content/tv/my%20job/a.mkv";
    let r = send(&app, "GET", path, &[("authorization", BASIC)], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(body(r).await == data, "whole file");
    assert!(!vfs.sessions().has_open());
    assert!(vfs.sessions().repair_delay(item.id, true).is_some());
    for (range, from) in [("bytes=1001-", 1001), ("bytes=300000-", 300_000)] {
        let headers = [("authorization", BASIC), ("range", range)];
        let r = send(&app, "GET", path, &headers, Vec::new()).await;
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT, "{range}");
        assert!(body(r).await == data[from..], "{range}");
    }
}

/// Reasons of `webdav read failed mid-stream` warnings.
#[derive(Clone, Default)]
struct MidStream(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> Layer<S> for MidStream {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        #[derive(Default)]
        struct Fields {
            message: String,
            reason: Option<String>,
        }
        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                match field.name() {
                    "message" => self.message = format!("{value:?}"),
                    "reason" => self.reason = Some(format!("{value:?}")),
                    _ => {}
                }
            }
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if *event.metadata().level() == Level::WARN
            && fields.message == "webdav read failed mid-stream"
            && let Some(reason) = fields.reason
        {
            self.0.lock().unwrap().push(reason);
        }
    }
}

#[tokio::test]
async fn a_read_failure_mid_body_logs_one_warning() {
    let data: Vec<u8> = (0..3 * ARTICLE)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let (server, app, _, _, _) = setup_timed(&data, Duration::from_millis(200)).await;
    let last = post("a", "a.mkv", &data, ARTICLE).pop().unwrap().message_id;
    server.stall_article(&last, usize::MAX, Duration::from_secs(30));
    let path = "/content/tv/my%20job/a.mkv";
    let r = send(&app, "GET", path, &[("authorization", BASIC)], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::OK);

    let warnings = MidStream::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let result = r.into_body().collect().with_subscriber(subscriber).await;
    assert!(result.is_err(), "the body is cut short");
    assert!(
        server.stalled(&last) > 0,
        "the failure came from the stalled article"
    );
    assert_eq!(
        warnings.0.lock().unwrap().len(),
        1,
        "one warning with a reason"
    );
}

#[tokio::test]
async fn deep_propfind_outlives_the_history_row() {
    let data = vec![7u8; 100];
    let (_server, app, _, _, vfs) = setup(&data).await;
    let ids = vfs.db().history_ids(false).await.unwrap();
    assert_eq!(vfs.db().delete_history(&ids).await.unwrap(), 1);
    let r = send(
        &app,
        "PROPFIND",
        "/content/tv/my%20job",
        &[("authorization", BASIC), ("depth", "infinity")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::MULTI_STATUS);
    let xml = String::from_utf8(body(r).await).unwrap();
    assert!(
        xml.contains("<D:href>/content/tv/my%20job/nested/a%20%26%20b</D:href>"),
        "{xml}"
    );
}

#[tokio::test]
async fn decypharr_streams_bind_signatures_to_one_item_and_url_base() {
    let data: Vec<u8> = (0..10_000)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let (_server, _app, file, _, vfs) = setup(&data).await;
    let db = vfs.db().clone();
    let id = "00112233-4455-6677-8899-aabbccddeeff/0123456789abcdef";
    let sig = "be08f3245ba31044e61bc1e843493f18d4eb64301a3c281493b06192f97dfa33";
    let hash = infinidysk_webdav::altmount_download_key_verifier(sig);
    let path = "__all__/1/1.mkv".to_owned();
    db.import_legacy_paths(&[(path.clone(), file.id)])
        .await
        .unwrap();
    db.import_decypharr_streams(&[(path, id.into(), hash.clone())])
        .await
        .unwrap();
    let streams = infinidysk_webdav::DecypharrStreams::load(&db, "/media/view", Some("/view"))
        .await
        .unwrap();
    let uses = Arc::new(AtomicU64::new(0));
    let dav = Arc::new(WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::new(Queue::new(db, Arc::new(Client::new([])))),
        access: RwLock::new(Access {
            auth: Auth::Basic {
                user: "user".into(),
                password: "pass".into(),
            },
            download_key: Some("key".into()),
            link_key: None,
            strm_key: None,
            previous_strm: Vec::new(),
            legacy_strm: None,
            altmount_strm: None,
            trusted_proxies: Vec::new(),
        }),
    });
    let app = router(Arc::clone(&dav));

    let url = format!("/view/stream/{id}/1%20%23.mkv?s={sig}");
    let denied = send(&app, "GET", &url, &[], Vec::new()).await;
    assert!(!denied.status().is_success());
    dav.access.write().unwrap().altmount_strm = Some(AltmountStrm {
        decypharr: Some(Arc::new(streams)),
        key_hashes: Vec::new(),
        uses: Arc::clone(&uses),
    });
    for bad in [
        url.replace(sig, &hash),
        url.replace("/view/", "/wrong/"),
        url.replace(id, "1/2"),
        format!("{url}&s={sig}"),
    ] {
        let r = send(&app, "GET", &bad, &[], Vec::new()).await;
        assert!(!r.status().is_success());
    }
    assert_eq!(uses.load(Ordering::Relaxed), 0);
    let r = send(&app, "GET", &url, &[("range", "bytes=100-199")], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(body(r).await, data[100..200]);
    let r = send(
        &app,
        "HEAD",
        &url.replace("/view/", "/media/view/")
            .replace("1%20%23", "2"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body(r).await.len(), 0);
    assert_eq!(uses.load(Ordering::Relaxed), 2);
    uses.store(infinidysk_webdav::ALTMOUNT_RETIRED_BIT, Ordering::Release);
    assert_eq!(
        send(&app, "GET", &url, &[], Vec::new()).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn altmount_stream_and_legacy_paths_enforce_flags_keys_and_counters() {
    let sha256_hex = |s: &str| {
        let mut h = String::with_capacity(64);
        for b in Sha256::digest(s.as_bytes()) {
            let _ = write!(h, "{b:02x}");
        }
        h
    };
    let data: Vec<u8> = (0..10_000)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let (_server, _app, file, _, vfs) = setup(&data).await;
    let db = vfs.db().clone();
    let legacy_path = "tv/Show [H.265+AAC]/1 & 2.mkv";
    db.import_legacy_paths(&[(legacy_path.to_owned(), file.id)])
        .await
        .unwrap();

    // altmount's STRM URL carries `download_key = sha256(api_key)`; infinidysk stores
    // `sha256(download_key)` so the DB config row itself cannot be replayed.
    let download_key = sha256_hex("altmount-admin-key");
    let key_verifier = sha256_hex(&download_key);
    let strm_uses = Arc::new(AtomicU64::new(0));
    let path_uses = Arc::new(AtomicU64::new(0));

    let dav = Arc::new(WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::new(Queue::new(db, Arc::new(Client::new([])))),
        access: RwLock::new(Access {
            auth: Auth::Basic {
                user: "user".into(),
                password: "pass".into(),
            },
            download_key: Some("key".into()),
            link_key: None,
            strm_key: None,
            previous_strm: Vec::new(),
            legacy_strm: None,
            altmount_strm: None,
            trusted_proxies: Vec::new(),
        }),
    });
    let app = router(Arc::clone(&dav));

    // Flag off: `/api/files/stream` returns 404 (even without query parameters) and
    // legacy WebDAV paths return 404.
    let r = send(&app, "GET", "/api/files/stream", &[], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send(
        &app,
        "HEAD",
        &format!("/api/files/stream?path=/tv/1.mkv&download_key={download_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send(
        &app,
        "GET",
        "/tv/Show%20%5BH.265%2BAAC%5D/1%20%26%202.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // Turn on ONLY `altmount_strm` (keeping `legacy_paths` VFS flag OFF) to verify
    // `/api/files/stream` works independently and counts only STRM uses.
    dav.access.write().unwrap().altmount_strm = Some(AltmountStrm {
        decypharr: None,
        key_hashes: vec![key_verifier.clone()],
        uses: Arc::clone(&strm_uses),
    });

    // Missing, wrong, or replayed DB verifier -> 401; valid key without path -> 400;
    // missing / traversal -> 404.
    let r = send(
        &app,
        "GET",
        "/api/files/stream?path=/tv/1.mkv",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(
        &app,
        "GET",
        "/api/files/stream?path=/tv/1.mkv&download_key=deadbeef",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?path=/tv/1.mkv&download_key={key_verifier}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "replaying the stored verifier must not authenticate"
    );
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?download_key={download_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?path=/../etc/passwd&download_key={download_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(strm_uses.load(Ordering::Relaxed), 0);

    // Exact altmount STRM encoding (`ReplaceAll(" ", "%20")`, leaving `+` and `&` literal!).
    let strm_uri = format!(
        "/api/files/stream?path=/tv/Show%20[H.265+AAC]/1%20&%202.mkv&download_key={download_key}"
    );
    let r = send(&app, "GET", &strm_uri, &[], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "video/x-matroska");
    assert_eq!(r.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(body(r).await, data);
    assert_eq!(strm_uses.load(Ordering::Relaxed), 1);

    // Range request and HEAD work and bump the STRM counter.
    let r = send(
        &app,
        "GET",
        &strm_uri,
        &[("range", "bytes=100-199")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(body(r).await, data[100..200]);
    let r = send(&app, "HEAD", &strm_uri, &[], Vec::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_LENGTH], data.len().to_string());
    assert_eq!(body(r).await, b"");
    assert_eq!(strm_uses.load(Ordering::Relaxed), 3);

    // Enable `legacy_paths` VFS lookup: WebDAV GET/PROPFIND resolve legacy paths, DELETE is
    // forbidden, root PROPFIND stays clean, and only WebDAV legacy lookups bump `path_uses`.
    vfs.set_legacy_paths(Some(Arc::clone(&path_uses)));
    let r = send(
        &app,
        "GET",
        "/tv/Show%20%5BH.265%2BAAC%5D/1%20%26%202.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body(r).await, data);
    assert_eq!(path_uses.load(Ordering::Relaxed), 1);
    assert_eq!(strm_uses.load(Ordering::Relaxed), 3);

    let r = send(
        &app,
        "PROPFIND",
        "/",
        &[("authorization", BASIC), ("depth", "1")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::MULTI_STATUS);
    let xml = String::from_utf8(body(r).await).unwrap();
    assert!(!xml.contains("<D:href>/tv</D:href>"), "{xml}");

    let r = send(
        &app,
        "DELETE",
        "/tv/Show%20%5BH.265%2BAAC%5D/1%20%26%202.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn altmount_stream_resolves_literal_plus_ampersand_and_embedded_key_collisions() {
    let sha256_hex = |s: &str| {
        let mut h = String::with_capacity(64);
        for b in Sha256::digest(s.as_bytes()) {
            let _ = write!(h, "{b:02x}");
        }
        h
    };
    let bytes_plus = b"literal-plus-file".to_vec();
    let bytes_space = b"space-named-file!".to_vec();
    let bytes_amp = b"literal-ampersand".to_vec();
    let bytes_prefix = b"shorter-prefix-id".to_vec();
    let bytes_keyname = b"embedded-dk-bytes".to_vec();

    let all_articles = [
        post("plus", "a+b.mkv", &bytes_plus, ARTICLE),
        post("space", "a b.mkv", &bytes_space, ARTICLE),
        post("amp", "a&b.mkv", &bytes_amp, ARTICLE),
        post("pref", "a", &bytes_prefix, ARTICLE),
        post("keyname", "a&download_key=x.mkv", &bytes_keyname, ARTICLE),
    ];
    let server = LoopbackServer::start(all_articles.iter().flatten().cloned())
        .await
        .unwrap();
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
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        },
        Downloads::new(4),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p".into(),
        name: "p".into(),
        priority: 0,
        backbone: None,
    }]));

    let db = Db::connect("sqlite::memory:").await.unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let mut items = vec![(tv.clone(), infinidysk_db::HealthStatus::default())];
    let mut blobs = Vec::new();
    let mut legacy = Vec::new();
    for (vpath, name, bytes, articles) in [
        ("tv/a+b.mkv", "a+b.mkv", &bytes_plus, &all_articles[0]),
        ("tv/a b.mkv", "a b.mkv", &bytes_space, &all_articles[1]),
        ("tv/a&b.mkv", "a&b.mkv", &bytes_amp, &all_articles[2]),
        ("tv/a", "a", &bytes_prefix, &all_articles[3]),
        (
            "tv/a&download_key=x.mkv",
            "a&download_key=x.mkv",
            &bytes_keyname,
            &all_articles[4],
        ),
    ] {
        let meta = FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: articles
                    .iter()
                    .map(|a| Segment {
                        id: a.message_id.clone(),
                        size: u32::try_from(bytes.len()).unwrap(),
                        number: None,
                        fallbacks: Vec::new(),
                    })
                    .collect(),
                sizes_trusted: true,
                ..Segments::default()
            },
            proof: None,
        });
        let blob_id = BlobId::new();
        blobs.push((blob_id, blob::encode_meta(&meta).unwrap()));
        let mut item = Item::child(&tv, name, ItemKind::NzbFile).unwrap();
        item.size = Some(bytes.len() as u64);
        item.meta_blob = Some(blob_id);
        legacy.push((vpath.to_owned(), item.id));
        items.push((item, infinidysk_db::HealthStatus::default()));
    }
    let blob_refs: Vec<(BlobId, &[u8])> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    db.import_items_with_legacy_paths(&items, &blob_refs, &legacy)
        .await
        .unwrap();

    let download_key = sha256_hex("altmount-collision-key");
    let vfs = Arc::new(Vfs::new(
        db.clone(),
        Arc::clone(&client),
        Budget::new(1 << 20),
        1 << 20,
        "/mnt",
    ));
    let dav = Arc::new(WebDav {
        vfs,
        queue: Arc::new(Queue::new(db, client)),
        access: RwLock::new(Access {
            auth: Auth::Disabled,
            download_key: None,
            link_key: None,
            strm_key: None,
            previous_strm: Vec::new(),
            legacy_strm: None,
            altmount_strm: Some(AltmountStrm {
                decypharr: None,
                key_hashes: vec![sha256_hex(&download_key)],
                uses: Arc::new(AtomicU64::new(0)),
            }),
            trusted_proxies: Vec::new(),
        }),
    });
    let app = router(dav);

    // 1. Literal `+` beats form-decoded space when both `a+b.mkv` and `a b.mkv` exist.
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?path=/tv/a+b.mkv&download_key={download_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body(r).await, bytes_plus);

    // 2. Full `a&b.mkv` beats shorter `&`-split prefix `a` when both exist.
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?path=/tv/a&b.mkv&download_key={download_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body(r).await, bytes_amp);

    // 3. Embedded `&download_key=` inside the filename does not shadow the terminal key.
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?path=/tv/a&download_key=x.mkv&download_key={download_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body(r).await, bytes_keyname);

    // 4. Reversed parameter order (`download_key` first) also resolves cleanly.
    let r = send(
        &app,
        "GET",
        &format!("/api/files/stream?download_key={download_key}&path=/tv/a&b.mkv"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body(r).await, bytes_amp);
}

async fn setup_with_shutdown(data: &[u8]) -> (LoopbackServer, Router, Item, Arc<Vfs>, Shutdown) {
    let articles = post("shut", "a.mkv", data, ARTICLE);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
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
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));

    let path = std::env::temp_dir().join(format!("infinidysk-webdav-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let job = Item::child(&tv, "my job", ItemKind::Directory).unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            ..Segments::default()
        },
        proof: None,
    });
    let mut file = Item::child(&job, "a.mkv", ItemKind::NzbFile).unwrap();
    let blob_id = BlobId::new();
    file.size = Some(meta.size());
    file.meta_blob = Some(blob_id);
    let encoded = blob::encode_meta(&meta).unwrap();
    db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
    let history = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "my job".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: 0,
        download_seconds: 0,
        fail_message: None,
        download_dir: Some(job.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &[job, file.clone()], &[(blob_id, &encoded)])
        .await
        .unwrap();

    let vfs = Arc::new(
        Vfs::new(
            db.clone(),
            Arc::clone(&client),
            Budget::new(1 << 20),
            1 << 20,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let shutdown = Shutdown::new();
    let dav = Arc::new(WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::new(Queue::new(db, client)),
        access: RwLock::new(Access {
            auth: Auth::Basic {
                user: "user".into(),
                password: "pass".into(),
            },
            download_key: Some("key".into()),
            link_key: None,
            strm_key: None,
            previous_strm: Vec::new(),
            legacy_strm: None,
            altmount_strm: None,
            trusted_proxies: Vec::new(),
        }),
    });
    let app = router_with_shutdown(dav, shutdown.clone());
    (server, app, file, vfs, shutdown)
}

#[tokio::test]
async fn shutdown_cancels_active_stream_and_refuses_late_opens() {
    // Larger than one 256 KiB WebDAV chunk so the body streams across multiple frames.
    let data = vec![0x5a_u8; 600 * 1024];
    let (_server, app, _file, vfs, shutdown) = setup_with_shutdown(&data).await;

    let response = send(
        &app,
        "GET",
        "/content/tv/my%20job/a.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.extensions().get::<PlaybackBody>().is_some(),
        "a tracked read is marked as a playback body"
    );
    assert_eq!(vfs.sessions().open().len(), 1);
    let mut body = response.into_body();
    let first = body
        .frame()
        .await
        .expect("first frame")
        .expect("first frame ok")
        .into_data()
        .expect("data frame");
    assert!(!first.is_empty());
    assert_eq!(vfs.sessions().open().len(), 1);

    // A queued NZB is a memory body, not a tracked read: it is not marked as playback and
    // shutdown does not end a download already in flight.
    let nzb =
        b"<nzb><file poster=\"p\" date=\"0\" subject=\"x.mkv\"><groups><group>a.b</group></groups>\
        <segments><segment bytes=\"10\" number=\"1\">x@y</segment></segments></file></nzb>";
    let auth = [("authorization", BASIC)];
    let put = send(&app, "PUT", "/nzbs/tv/x.nzb", &auth, nzb.to_vec()).await;
    assert_eq!(put.status(), StatusCode::CREATED);
    let queued = send(&app, "GET", "/nzbs/tv/x.nzb", &auth, Vec::new()).await;
    assert_eq!(queued.status(), StatusCode::OK);
    assert!(queued.extensions().get::<PlaybackBody>().is_none());

    shutdown.trigger();
    let next = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("stream ends promptly on shutdown");
    assert!(
        matches!(next, Some(Err(_))),
        "truncated stream must end with an error, got {next:?}"
    );
    // Inner reader, session guard and budget release immediately even before `body` drops.
    assert!(vfs.sessions().open().is_empty());
    let ended = vfs.sessions().take_ended();
    assert_eq!(ended.len(), 1);
    assert!(ended[0].served() >= first.len() as u64);
    let budget = vfs.budget();
    tokio::time::timeout(Duration::from_secs(5), async {
        while budget.available() != budget.capacity() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("read-ahead budget released after shutdown");
    drop(body);

    // Late requests after shutdown get a retryable 503 and open no session.
    let late = send(
        &app,
        "GET",
        "/content/tv/my%20job/a.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(late.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        late.headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
    assert!(
        late.extensions().get::<PlaybackBody>().is_none(),
        "a shutdown 503 is not a playback body, so its socket keeps the normal drain"
    );
    assert!(vfs.sessions().open().is_empty());
    assert!(vfs.sessions().take_ended().is_empty());

    // The queued NZB download started before shutdown still completes.
    assert_eq!(crate::body(queued).await, nzb);
}

#[tokio::test]
async fn shutdown_interrupts_blocked_read_fence_before_and_during_stream() {
    let data = vec![0x3c_u8; 600 * 1024];

    // 1. Blocked before headers while awaiting `vfs.open` / `fence.read()`.
    let (_server, app, file, vfs, shutdown) = setup_with_shutdown(&data).await;
    let write = vfs.read_fence(file.id).write().await;
    // Its own task, so only the shutdown notification (not a poll from here) can wake it.
    let req = tokio::spawn({
        let app = app.clone();
        async move {
            send(
                &app,
                "GET",
                "/content/tv/my%20job/a.mkv",
                &[("authorization", BASIC)],
                Vec::new(),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!req.is_finished(), "request is blocked on the read fence");
    shutdown.trigger();
    let response = tokio::time::timeout(Duration::from_secs(5), req)
        .await
        .expect("blocked open returns promptly on shutdown")
        .expect("request task");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
    assert!(vfs.sessions().open().is_empty());
    drop(write);

    // 2. Blocked mid-stream on the second chunk while awaiting `fence.read()`.
    let (_server2, app2, file2, vfs2, shutdown2) = setup_with_shutdown(&data).await;
    let response = send(
        &app2,
        "GET",
        "/content/tv/my%20job/a.mkv",
        &[("authorization", BASIC)],
        Vec::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = body
        .frame()
        .await
        .expect("first frame")
        .expect("first frame ok");
    // Drop the first chunk so its `ReadLease` releases before acquiring the write fence.
    drop(first);
    let write2 = tokio::time::timeout(Duration::from_secs(5), vfs2.read_fence(file2.id).write())
        .await
        .expect("write fence acquired once first chunk dropped");
    // Its own task, so only the shutdown notification (not a poll from here) can wake it.
    let next_frame = tokio::spawn(async move { body.frame().await.map(|frame| frame.is_err()) });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !next_frame.is_finished(),
        "second chunk is blocked on the read fence"
    );
    shutdown2.trigger();
    let next = tokio::time::timeout(Duration::from_secs(5), next_frame)
        .await
        .expect("blocked mid-stream chunk wakes on shutdown")
        .expect("frame task");
    assert_eq!(next, Some(true), "the blocked chunk ends with an error");
    assert!(vfs2.sessions().open().is_empty());
    drop(write2);
}
