//! The SAB API as a download client drives it.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use infinidysk::config::ConfigStore;
use infinidysk::sab::{Sab, router};
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus, QueueEntry};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::Queue;
use serde_json::Value;
use tokio::sync::RwLock;
use tower::ServiceExt;

const NZB: &str = r#"<?xml version="1.0"?><nzb><file poster="p" date="0" subject="a.mkv"><groups><group>a.b</group></groups><segments><segment bytes="100" number="1">a@b</segment></segments></file></nzb>"#;

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let res = app.clone().oneshot(req).await.unwrap();
    let code = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (code, serde_json::from_slice(&body).unwrap())
}

fn get(query: &str) -> Request<Body> {
    Request::get(format!("/api?{query}&output=json"))
        .body(Body::empty())
        .unwrap()
}

/// A SAB API over a fresh database whose queue worker never runs.
async fn setup() -> (Router, Db) {
    let (sab, db) = setup_sab().await;
    (router(Arc::new(sab)), db)
}

async fn setup_sab() -> (Sab, Db) {
    let path = std::env::temp_dir().join(format!("infinidysk-sab-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let env = [
        (
            "INFINIDYSK__SAB__UNREAD_API_KEY".to_owned(),
            "cleanup".to_owned(),
        ),
        ("INFINIDYSK__SAB__API_KEY".to_owned(), "key".to_owned()),
        ("INFINIDYSK__MOUNT__DIR".to_owned(), "/mnt/x/".to_owned()),
    ];
    let config = ConfigStore::load(db.clone(), env).await.unwrap();
    // Never contacted: the queue worker is not running.
    let endpoint =
        Endpoint::new("127.0.0.1", 9, TlsMode::Plain, None, Duration::from_secs(1)).unwrap();
    let config_pool = PoolConfig {
        max_connections: 1,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(1),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config_pool, Downloads::new(1)).unwrap();
    let client = Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    let queue = Arc::new(Queue::new(db.clone(), Arc::new(client)));
    let sab = Sab::new(queue, Arc::new(RwLock::new(config))).unwrap();
    (sab, db)
}

#[tokio::test]
async fn the_sabnzbd_url_base_answers_like_the_root() {
    let (app, _db) = setup().await;
    let root = send(&app, get("mode=version")).await;
    let based = Request::get("/sabnzbd/api?mode=version&output=json")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, based).await, root);
    let req = Request::post("/sabnzbd/api?mode=queue&apikey=key")
        .body(Body::empty())
        .unwrap();
    let (code, body) = send(&app, req).await;
    assert_eq!(code, StatusCode::OK);
    assert!(body["queue"].is_object());
}

#[tokio::test]
async fn queue_reports_sab_fields_and_totals_before_filtering_and_paging() {
    let (app, db) = setup().await;
    let (code, body) = send(&app, get("mode=queue&limit=50&apikey=key")).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["status"], true);
    assert_eq!(body.get("error"), Some(&Value::Null));
    let queue = &body["queue"];
    assert_eq!(queue["version"], "4.5.1");
    assert_eq!(queue["status"], "Idle");
    assert_eq!(queue["slots"], serde_json::json!([]));
    assert_eq!(queue["limit"], 50);
    assert_eq!(queue["finish"], 50);
    assert_eq!(queue["noofslots_total"], 0);
    assert_eq!(queue["mb"], "0.00");
    assert_eq!(queue["sizeleft"], "0 B");
    assert_eq!(queue["have_quota"], false);
    for field in ["quota", "left_quota", "diskspace1_norm", "diskspace2_norm"] {
        assert_eq!(queue[field], "0 ", "{field}");
    }
    for field in [
        "diskspace1",
        "diskspace2",
        "diskspacetotal1",
        "diskspacetotal2",
    ] {
        assert_eq!(queue[field], "0.00", "{field}");
    }
    assert_eq!(queue["paused_all"], false);
    assert_eq!(queue["have_warnings"], "0");
    assert_eq!(queue["cache_art"], "0");
    assert_eq!(queue["cache_size"], "0 B");
    assert_eq!(queue.get("finishaction"), Some(&Value::Null));

    // Seed the stored values directly, including the 1.x default for post-processing.
    for (i, (category, total_bytes, post_processing, paused)) in [
        ("tv", 150, 2, false),
        ("tv", 1_572_864, -1, false),
        // All 150 bytes of the first job bring the total just above the rounding boundary.
        ("other", 529_400, 0, false),
        ("other", 1_048_576, 0, true),
    ]
    .into_iter()
    .enumerate()
    {
        let job = QueueEntry {
            id: JobId::new(),
            created_at: 1_700_000_000_123 + i64::try_from(i).unwrap(),
            file_name: format!("job-{i}.nzb"),
            job_name: format!("job-{i}"),
            category: category.into(),
            priority: 0,
            post_processing,
            nzb_blob: BlobId::new(),
            nzb_size: 0,
            total_bytes,
            paused,
            retry_at: None,
            attempts: 0,
            stuck_count: 0,
            last_error: None,
            content_hash: None,
        };
        db.enqueue(&job, &[]).await.unwrap();
    }
    let (_, body) = send(&app, get("mode=queue&apikey=key")).await;
    let slot = &body["queue"]["slots"][0];
    assert_eq!(slot["size"], "150 B");
    assert_eq!(slot["sizeleft"], "150 B");
    assert_eq!(slot["time_added"], 1_700_000_000);
    assert_eq!(slot["unpackopts"], "2");
    assert_eq!(slot["avg_age"], "-");
    assert_eq!(slot["script"], "None");
    assert_eq!(slot["labels"], serde_json::json!([]));
    assert_eq!(slot["password"], "");
    assert_eq!(slot["mbmissing"], "0.00");
    assert_eq!(slot.get("direct_unpack"), Some(&Value::Null));

    send(&app, get("mode=pause&apikey=key")).await;
    let (_, body) = send(&app, get("mode=queue&cat=tv&start=1&limit=1&apikey=key")).await;
    let queue = &body["queue"];
    assert_eq!(queue["status"], "Paused");
    assert_eq!(queue["paused"], true);
    assert_eq!(queue["start"], 1);
    assert_eq!(queue["finish"], 2);
    assert_eq!(queue["noofslots_total"], 3);
    assert_eq!(queue["noofslots"], 2);
    assert_eq!(queue["slots"].as_array().unwrap().len(), 1);
    assert_eq!(queue["slots"][0]["size"], "1.5 MB");
    assert_eq!(queue["slots"][0]["unpackopts"], "0");
    assert_eq!(queue["mb"], "2.01");
    assert_eq!(queue["mbleft"], "2.01");
    assert_eq!(queue["size"], "2.0 MB");
    assert_eq!(queue["sizeleft"], "2.0 MB");
}

#[tokio::test]
async fn add_list_report_storage_and_delete() {
    let (app, db) = setup().await;

    let (code, body) = send(&app, get("mode=version")).await;
    assert_eq!(
        (code, body["version"].as_str()),
        (StatusCode::OK, Some("4.5.1"))
    );
    let (code, body) = send(&app, get("mode=queue&apikey=nope")).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "API Key Incorrect");
    let (code, _) = send(&app, get("mode=bogus&apikey=key")).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, body) = send(&app, get("mode=config&name=speedlimit&value=50&apikey=key")).await;
    assert_eq!(
        (code, body["status"].as_bool()),
        (StatusCode::OK, Some(true))
    );

    let multipart = format!(
        "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"job.nzb.gz\"\r\n\r\n{NZB}\r\n--b--\r\n"
    );
    let req = Request::post("/api?mode=addfile&CAT=tv&priority=1&apikey=key")
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
        .body(Body::from(multipart))
        .unwrap();
    let (code, body) = send(&app, req).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let id = body["nzo_ids"][0].as_str().unwrap().to_owned();

    let (_, body) = send(&app, get("mode=queue&cat=tv&apikey=key")).await;
    let slot = &body["queue"]["slots"][0];
    assert_eq!(body["queue"]["noofslots"], 1);
    assert_eq!(
        (
            slot["nzo_id"].as_str(),
            slot["filename"].as_str(),
            slot["priority"].as_str()
        ),
        (Some(id.as_str()), Some("job"), Some("High"))
    );

    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let dir = Item::child(&tv, "done", ItemKind::Directory).unwrap();
    let kept_dir = Item::child(&tv, "kept", ItemKind::Directory).unwrap();
    db.insert(&[tv, dir.clone(), kept_dir.clone()], &[])
        .await
        .unwrap();
    let done = HistoryEntry {
        id: JobId::new(),
        created_at: 5_000,
        file_name: "done.nzb".into(),
        job_name: "done".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: 10,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: None,
        storage: None,
    };
    let gone = HistoryEntry {
        id: JobId::new(),
        created_at: 6_000,
        download_dir: None,
        ..done.clone()
    };
    // Handed off elsewhere (an import from C#): reported as stored.
    let kept = HistoryEntry {
        id: JobId::new(),
        created_at: 4_000,
        download_dir: Some(kept_dir.id),
        storage: Some("/data/completed-downloads/tv/kept".into()),
        ..done.clone()
    };
    db.add_history(&done, &[], &[]).await.unwrap();
    db.add_history(&gone, &[], &[]).await.unwrap();
    db.add_history(&kept, &[], &[]).await.unwrap();

    let (_, body) = send(&app, get("mode=history&limit=1&apikey=key")).await;
    let slots = body["history"]["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 3, "limit is ignored");
    assert_eq!(slots[0]["status"], "Failed");
    assert_eq!(
        slots[0]["fail_message"],
        "Download folder no longer exists."
    );
    assert_eq!(slots[1]["storage"], "/mnt/x/completed-symlinks/tv/done");
    assert_eq!(slots[1]["completed"], 5);
    assert_eq!(slots[2]["storage"], "/data/completed-downloads/tv/kept");

    let (_, body) = send(&app, get("mode=history&failed_only=1&apikey=key")).await;
    assert_eq!(body["history"]["noofslots"], 1);

    // A failed job is queued again from its stored NZB; a completed one is not.
    let queued = db.queue().await.unwrap().remove(0);
    let failed = HistoryEntry {
        id: queued.id,
        status: JobStatus::Failed,
        file_name: queued.file_name.clone(),
        nzb_blob: Some(queued.nzb_blob),
        download_dir: None,
        ..done.clone()
    };
    assert!(db.finish_job(&failed, &[], &[], &[], &[]).await.unwrap());
    let (code, body) = send(
        &app,
        get(&format!("mode=retry&value={id},{}&apikey=key", done.id)),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        body["failed"][0]["error"],
        "Only failed history items can be retried."
    );
    let id = body["nzo_id"].as_str().unwrap().to_owned();
    let requeued = db.queue().await.unwrap();
    assert_eq!(
        (requeued.len(), requeued[0].file_name.as_str()),
        (1, "job.nzb")
    );
    assert_eq!(requeued[0].id.to_string(), id);

    let req = Request::post("/api?mode=queue&name=delete&apikey=key")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("value={id}")))
        .unwrap();
    send(&app, req).await;
    let (_, body) = send(&app, get("mode=history&name=delete&value=all&apikey=key")).await;
    assert_eq!(body["status"], true);
    assert_eq!(db.queue().await.unwrap().len(), 0);
    assert_eq!(db.history().await.unwrap().len(), 0);
    assert!(
        db.item(dir.id).await.unwrap().is_some(),
        "downloads outlive history"
    );
}

#[tokio::test]
async fn addurl_names_the_job_from_the_best_usable_source() {
    use axum::response::Redirect;
    use axum::routing::get as route;
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

    let both = [
        ("x-dnzb-name", "dnzb-name"),
        (
            "content-disposition",
            r#"attachment; filename="disposition.nzb""#,
        ),
    ];
    let long = "x".repeat(300);
    let indexer = Router::new()
        .route("/both", route(move || async move { (both, NZB) }))
        .route(
            "/unsafe/job.nzb",
            route(move || async move {
                let headers = [
                    ("x-dnzb-name", long),
                    (
                        "content-disposition",
                        "attachment; filename*=UTF-8''..%2Fescape.nzb".to_owned(),
                    ),
                ];
                (headers, NZB)
            }),
        )
        .route(
            "/fetch",
            route(|| async { Redirect::to("/files/redirected.nzb") }),
        )
        .route("/files/redirected.nzb", route(|| async { NZB }))
        .route("/dl/packed.NZB.gz", route(|| async { NZB }))
        .route(
            "/latin1",
            route(|| async {
                let name = axum::http::HeaderValue::from_bytes(b"caf\xe9")
                    .expect("obs-text is a valid header byte");
                ([("x-dnzb-name", name)], NZB)
            }),
        )
        .route(
            "/twice",
            route(|| async {
                let disposition = r#"attachment; filename="twice.gz.gz""#;
                ([("content-disposition", disposition)], NZB)
            }),
        )
        .route("/api", route(|| async { NZB }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, indexer).await });

    for (path, extra, expected) in [
        ("/both", "", "dnzb-name.nzb"),
        ("/both", "&nzbname=given", "given.nzb"),
        ("/unsafe/job.nzb", "", "job.nzb"),
        ("/fetch?t=get&id=1", "", "redirected.nzb"),
        ("/dl/packed.NZB.gz", "", "packed.NZB"),
        // Latin-1 header bytes are kept, as SABnzbd keeps them.
        ("/latin1", "", "caf\u{e9}.nzb"),
        // One compression suffix is dropped, as for an upload of the same name.
        ("/twice", "", "twice.gz.nzb"),
        ("/api?t=get&id=abc&apikey=secret", "", "Unnamed NZB "),
    ] {
        let (app, db) = setup().await;
        let url = utf8_percent_encode(&format!("{base}{path}"), NON_ALPHANUMERIC).to_string();
        let query = format!("mode=addurl&name={url}{extra}&apikey=key");
        let (code, body) = send(&app, get(&query)).await;
        assert_eq!(code, StatusCode::OK, "{path}: {body}");
        let queued = db.queue().await.unwrap();
        let name = queued[0].file_name.as_str();
        if expected == "Unnamed NZB " {
            // Named by time only: nothing from the query string.
            let stamp = name
                .strip_prefix(expected)
                .and_then(|n| n.strip_suffix(".nzb"))
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
            assert!(stamp.is_some(), "{path}: {name}");
        } else {
            assert_eq!(name, expected, "{path}");
        }
    }
}

#[tokio::test]
async fn addurl_follows_redirects_and_records_failures() {
    use axum::response::Redirect;
    use axum::routing::get as route;

    let indexer = Router::new()
        .route(
            "/r",
            route(|| async { Redirect::to("/get/job.nzb?apikey=secret") }),
        )
        .route(
            "/get/job.nzb",
            route(|headers: header::HeaderMap| async move {
                if headers
                    .get(header::USER_AGENT)
                    .is_some_and(|ua| ua == "SABnzbd/5.2.0")
                {
                    Ok(NZB)
                } else {
                    Err(StatusCode::FORBIDDEN)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, indexer).await });
    let (app, db) = setup().await;

    let (code, body) = send(&app, get(&format!("mode=addurl&name={base}/r&apikey=key"))).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let queued = db.queue().await.unwrap();
    assert_eq!((queued.len(), queued[0].file_name.as_str()), (1, "job.nzb"));
    assert_eq!(
        body["nzo_ids"][0].as_str(),
        Some(queued[0].id.to_string().as_str())
    );

    for (url, reason) in [
        (
            "http://169.254.169.254/latest".to_owned(),
            "The URL points to a link-local or cloud-metadata address.",
        ),
        (
            format!("{base}/gone"),
            "The indexer answered 404 Not Found.",
        ),
    ] {
        let (code, body) = send(&app, get(&format!("mode=addurl&name={url}&apikey=key"))).await;
        assert_eq!(
            (code, &body["status"]),
            (StatusCode::OK, &Value::Bool(true))
        );
        let id = body["nzo_ids"][0].as_str().unwrap();
        let history = db.history().await.unwrap();
        let (failed, _) = history
            .iter()
            .find(|(h, _)| h.id.to_string() == id)
            .unwrap();
        assert_eq!(
            (failed.status, failed.fail_message.as_deref()),
            (JobStatus::Failed, Some(reason))
        );
    }
}

#[tokio::test]
async fn addurl_uses_the_saved_user_agent_on_every_hop() {
    use axum::middleware::{Next, from_fn};
    use axum::response::Redirect;
    use axum::routing::get as route;
    use infinidysk::config::NzbUserAgent;

    let (sab, db) = setup_sab().await;
    let mut settings = sab.config.read().await.settings().clone();
    let key = settings.sab.api_key.0.clone();
    settings.queue.nzb_user_agent = NzbUserAgent::Infinidysk;
    sab.config.write().await.save(settings).await.unwrap();
    let app = router(Arc::new(sab));

    let indexer = Router::new()
        .route("/start", route(|| async { Redirect::to("/job.nzb") }))
        .route("/job.nzb", route(|| async { NZB }))
        .layer(from_fn(|req: Request<Body>, next: Next| async move {
            let expected = format!("infinidysk/{}", infinidysk::update::running());
            let values = req.headers().get_all(header::USER_AGENT);
            if !values.iter().eq([expected.as_str()]) {
                return Err(StatusCode::FORBIDDEN);
            }
            Ok(next.run(req).await)
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, indexer).await });

    let query = format!("mode=addurl&name=http://{addr}/start&apikey={key}");
    let (code, _) = send(&app, get(&query)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(db.queue().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_bzip2_upload_is_queued_and_stored_like_a_plain_one() {
    use std::io::Write as _;

    let (app, db) = setup().await;
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    bz.write_all(NZB.as_bytes()).unwrap();
    let multipart = [
        &b"--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"job.nzb.BZ2\"\r\n\r\n"[..],
        &bz.finish().unwrap(),
        b"\r\n--b--\r\n",
    ]
    .concat();
    let req = Request::post("/api?mode=addfile&cat=tv&apikey=key")
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
        .body(Body::from(multipart))
        .unwrap();
    let (code, body) = send(&app, req).await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let (_, body) = send(&app, get("mode=queue&cat=tv&apikey=key")).await;
    assert_eq!(body["queue"]["slots"][0]["filename"], "job");
    let job = db.queue().await.unwrap().remove(0);
    assert_eq!(job.file_name, "job.nzb");
    let stored = db.blob(job.nzb_blob).await.unwrap().unwrap();
    assert_eq!(
        infinidysk_core::blob::decode_nzb(&stored).unwrap(),
        NZB.as_bytes()
    );
}

#[tokio::test]
async fn shared_category_consent_follows_all_submitters_after_history_pruning() {
    let indexer = Router::new().route("/job", axum::routing::get(|| async { NZB }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/job", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, indexer).await });

    for (keys, consent) in [
        (vec!["cleanup"], true),
        (vec!["key", "cleanup"], false),
        (vec!["cleanup", "key"], false),
    ] {
        let (app, db) = setup().await;
        for key in keys {
            let (_, body) = send(
                &app,
                get(&format!("mode=addurl&cat=Movies&name={url}&apikey={key}")),
            )
            .await;
            assert_eq!(body["status"], true, "{body}");
        }
        let (_, listing) = send(&app, get("mode=queue&apikey=cleanup")).await;
        assert!(listing["queue"]["slots"].is_array());
        let (_, denied) = send(&app, get("mode=queue&name=delete&apikey=cleanup")).await;
        assert_eq!(denied["error"], "API Key Incorrect");
        let jobs = db.queue().await.unwrap();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let category = Item::child(&content, "Movies", ItemKind::Directory).unwrap();
        let dir = Item::child(&category, "job", ItemKind::Directory).unwrap();
        let history = HistoryEntry {
            id: job.id,
            category: job.category.clone(),
            created_at: 1,
            file_name: job.file_name.clone(),
            job_name: job.job_name.clone(),
            status: JobStatus::Completed,
            total_bytes: 1,
            download_seconds: 1,
            fail_message: None,
            download_dir: Some(dir.id),
            nzb_blob: Some(job.nzb_blob),
            storage: None,
        };
        assert!(
            db.finish_job(&history, &[category, dir], &[], &[], &[])
                .await
                .unwrap()
        );
        assert_eq!(db.prune_history(Some(2), 2).await.unwrap(), 1);
        let roots = db.unread_roots(i64::MAX).await.unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].unread_consent, consent);
    }
}

#[tokio::test]
async fn legacy_external_nzo_id_works_for_queue_and_history_lookup_and_responses() {
    let (app, db) = setup().await;
    let multipart = format!(
        "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"job.nzb\"\r\n\r\n{NZB}\r\n--b--\r\n"
    );
    let req = Request::post("/api?mode=addfile&cat=tv&apikey=key")
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
        .body(Body::from(multipart))
        .unwrap();
    let (_, body) = send(&app, req).await;
    assert_eq!(body["status"], true, "{body}");
    let job = db.queue().await.unwrap().remove(0);
    let ext_id = "custom-arr-nzo-42";
    db.import_legacy_job_ids(&[(ext_id.to_owned(), job.id)])
        .await
        .unwrap();

    // Queue listing reports the preserved external nzo_id verbatim.
    let (_, body) = send(&app, get("mode=queue&apikey=key")).await;
    assert_eq!(body["queue"]["slots"][0]["nzo_id"], ext_id);

    // Pausing by the external nzo_id succeeds and echoes it back.
    let (_, body) = send(
        &app,
        get(&format!("mode=queue&name=pause&value={ext_id}&apikey=key")),
    )
    .await;
    assert_eq!(body["status"], true, "{body}");
    assert_eq!(body["nzo_ids"], serde_json::json!([ext_id]));
    assert!(db.queue().await.unwrap()[0].paused);

    // A bulk call skips ids it does not know and names a job once, whichever id it came by.
    let bulk = |value: &str| get(&format!("mode=queue&name=resume&value={value}&apikey=key"));
    let (_, body) = send(&app, bulk("unknown")).await;
    assert_eq!(body["nzo_ids"], serde_json::json!([]), "{body}");
    assert!(db.queue().await.unwrap()[0].paused);
    let (_, body) = send(&app, bulk(&format!("unknown,{ext_id},{}", job.id))).await;
    assert_eq!(body["nzo_ids"], serde_json::json!([ext_id]), "{body}");
    assert!(!db.queue().await.unwrap()[0].paused);

    // Move the job to history and verify nzo_ids filter, response, and delete all work.
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let category = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let dir = Item::child(&category, "job", ItemKind::Directory).unwrap();
    let history = HistoryEntry {
        id: job.id,
        category: job.category.clone(),
        created_at: 1,
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    assert!(
        db.finish_job(&history, &[category, dir], &[], &[], &[])
            .await
            .unwrap()
    );

    let (code, body) = send(
        &app,
        get(&format!("mode=history&nzo_ids={ext_id}&apikey=key")),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["history"]["slots"].as_array().unwrap().len(), 1);
    assert_eq!(body["history"]["slots"][0]["nzo_id"], ext_id);

    // A listing refuses an unknown id instead of leaving it out; a delete removes nothing.
    let (code, body) = send(
        &app,
        get(&format!("mode=history&nzo_ids={ext_id},unknown&apikey=key")),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "Invalid nzo_ids parameter: 'unknown'");
    let delete = get("mode=history&name=delete&value=unknown&apikey=key");
    let (_, body) = send(&app, delete).await;
    assert_eq!(body["status"], true, "{body}");
    assert_eq!(db.history().await.unwrap().len(), 1);

    let (_, body) = send(
        &app,
        get(&format!(
            "mode=history&name=delete&value={ext_id}&apikey=key"
        )),
    )
    .await;
    assert_eq!(body["status"], true, "{body}");
    assert_eq!(db.history().await.unwrap().len(), 0);
}

#[tokio::test]
async fn warnings_and_server_stats_modes_enforce_auth_and_contract() {
    let (app, _db) = setup().await;

    // Both modes require the regular SAB key; missing, wrong and unread cleanup keys get 401.
    for query in [
        "mode=server_stats",
        "mode=warnings",
        "mode=warnings&name=show",
        "mode=warnings&name=clear",
    ] {
        let (code, body) = send(&app, get(query)).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (StatusCode::UNAUTHORIZED, Some("API Key Required"))
        );
        let (code, body) = send(&app, get(&format!("{query}&apikey=wrong"))).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (StatusCode::UNAUTHORIZED, Some("API Key Incorrect"))
        );
        let (code, body) = send(&app, get(&format!("{query}&apikey=cleanup"))).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (StatusCode::UNAUTHORIZED, Some("API Key Incorrect"))
        );
    }

    // warnings: omitted name, show, and clear all return an empty warnings array on both paths and GET/POST.
    for path in ["/api", "/sabnzbd/api"] {
        for suffix in [
            "mode=warnings",
            "mode=warnings&name=show",
            "mode=warnings&name=clear",
        ] {
            let get_req = Request::get(format!("{path}?{suffix}&apikey=key"))
                .body(Body::empty())
                .unwrap();
            let (code, body) = send(&app, get_req).await;
            assert_eq!(
                (code, body),
                (StatusCode::OK, serde_json::json!({ "warnings": [] }))
            );

            let post_req = Request::post(format!("{path}?{suffix}&apikey=key"))
                .body(Body::empty())
                .unwrap();
            let (code, body) = send(&app, post_req).await;
            assert_eq!(
                (code, body),
                (StatusCode::OK, serde_json::json!({ "warnings": [] }))
            );
        }
    }

    // Invalid name parameter returns 400.
    let (code, body) = send(&app, get("mode=warnings&name=bogus&apikey=key")).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(body["status"], false);

    // server_stats without a metrics store degrades cleanly to zeros on both paths and GET/POST.
    let expected = serde_json::json!({
        "total": 0,
        "month": 0,
        "week": 0,
        "day": 0,
        "servers": {},
    });
    for path in ["/api", "/sabnzbd/api"] {
        let (code, body) = send(
            &app,
            Request::get(format!("{path}?mode=server_stats&apikey=key"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!((code, body), (StatusCode::OK, expected.clone()));

        let (code, body) = send(
            &app,
            Request::post(format!("{path}?mode=server_stats&apikey=key"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!((code, body), (StatusCode::OK, expected.clone()));
    }
}
