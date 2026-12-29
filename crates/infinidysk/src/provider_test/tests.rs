//! The speed test through the real admin API of an in-process server, against loopback
//! providers. [`SEEDED`] stands in for the public test NZB, so nothing leaves the host.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, JobId, NzbFile, Segment, Segments};
use infinidysk_db::{HistoryEntry, Item, JobStatus};
use infinidysk_testkit::{Article as Posted, Corpus as Generated, Impairment, LoopbackServer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::workload::Article;
use super::*;
use crate::app::{Boot, Exit};

/// The test articles every in-process speed test uses instead of the public test NZB.
pub(super) static SEEDED: OnceLock<Arc<Corpus>> = OnceLock::new();

const TARGET: &str = "0190f6c4-0000-7000-8000-0000000000a1";
const DISABLED: &str = "0190f6c4-0000-7000-8000-0000000000a2";
const TEN_GB: u64 = 10_000_000_000;

/// The seeded test articles, for a loopback provider to serve.
fn seeded() -> Vec<Posted> {
    let generated = Generated::generate(1025, 256, 32 * 1024).articles;
    SEEDED.get_or_init(|| {
        let articles = generated.iter().map(|a| Article {
            id: a.message_id.clone(),
            bytes: u32::try_from(a.wire.len()).expect("a test article is small"),
        });
        Arc::new(Corpus::from_segments(articles).expect("the seeded articles are test articles"))
    });
    generated
}

/// A provider serving the seeded articles and `more` at 2 MB/s per connection.
async fn provider(more: &[Posted]) -> LoopbackServer {
    let articles = seeded().into_iter().chain(more.iter().cloned());
    LoopbackServer::start_impaired(
        articles,
        Impairment {
            bandwidth: Some(2_000_000),
            ..Impairment::default()
        },
    )
    .await
    .expect("the loopback server starts")
}

fn entry(id: &str, port: u16, enabled: bool) -> Value {
    json!({"id": id, "name": id, "hostname": "127.0.0.1", "port": port, "tls": false,
        "max_connections": 4, "pipeline_depth": 2, "priority": 0, "enabled": enabled})
}

struct App {
    addr: SocketAddr,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<anyhow::Result<Exit>>,
}

impl App {
    async fn start(db: PathBuf, providers: &Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let addr = listener.local_addr().expect("bound");
        let boot = Boot {
            listen: addr,
            database_url: format!("sqlite:{}", db.display()),
            database_source: crate::database::Source::Env,
            uid: 0,
            gid: 0,
            trace_minutes: 0,
            metrics_path: db.with_extension("metrics.sqlite"),
            log_dir: db.with_extension("logs"),
            home: db.with_extension("config"),
            config_dir: db.with_extension("config"),
            ffprobe: "ffprobe".to_owned(),
            api_docs: false,
        };
        let vars = [
            ("INFINIDYSK__WEBDAV__PASSWORD", "pw".to_owned()),
            ("INFINIDYSK__AUTH__API_KEY", "adminkey".to_owned()),
            ("INFINIDYSK__SAB__API_KEY", "sabkey".to_owned()),
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
            ("INFINIDYSK__PROVIDERS", providers.to_string()),
        ]
        .map(|(k, v)| (k.to_owned(), v));
        let cancel = CancellationToken::new();
        let server = tokio::spawn({
            let cancel = cancel.clone();
            async move { crate::app::serve(listener, &boot, vars, cancel).await }
        });
        Self {
            addr,
            cancel,
            server,
        }
    }

    async fn send(&self, method: &str, path: &str, body: &str) -> (String, Value) {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (head, body) = exchange(self.addr, &request).await;
        let code = head.lines().next().unwrap_or_default().to_owned();
        (code, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn revision(&self) -> Value {
        self.send("GET", "/api/v1/settings", "").await.1["revision"].clone()
    }

    async fn status(&self) -> Value {
        self.send("GET", "/api/v1/provider-tests", "").await.1
    }

    /// Starts a speed test of `provider`; returns the response code and body.
    async fn start_test(&self, provider: &str) -> (String, Value) {
        self.start_budget(provider, TEN_GB).await
    }

    async fn start_budget(&self, provider: &str, budget: u64) -> (String, Value) {
        let body = json!({"budget_bytes": budget, "revision": self.revision().await});
        let path = format!("/api/v1/providers/{provider}/speed-test");
        self.send("POST", &path, &body.to_string()).await
    }

    async fn started(&self, provider: &str) -> String {
        let (code, body) = self.start_test(provider).await;
        assert_eq!(code, "HTTP/1.1 202 Accepted", "{body}");
        body["id"].as_str().expect("a job id").to_owned()
    }

    /// The job once `done` holds for its run, within 40 seconds.
    async fn wait(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        loop {
            let job = self.status().await["job"].clone();
            if done(&job["providers"][0]) {
                return job;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never {what}: {job}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn ended(&self) -> Value {
        self.wait("ended", |run| {
            ["done", "failed", "cancelled"].contains(&run["state"].as_str().unwrap_or_default())
        })
        .await
    }

    async fn measuring(&self) -> Value {
        self.wait("measuring", |run| run["phase"] == "measuring")
            .await
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.server
            .await
            .expect("the server task ends")
            .expect("the server stops cleanly");
    }
}

async fn exchange(addr: SocketAddr, request: &str) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.expect("the server listens");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("request sent");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("response read");
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&response[..end]).into_owned();
    (head, response[end + 4..].to_vec())
}

fn database(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("infinidysk-speed-{name}-{}.sqlite", ItemId::new()))
}

#[tokio::test]
async fn a_speed_test_runs_on_the_production_workers_and_stores_a_verified_speed() {
    let nntp = provider(&[]).await;
    // Three of the four configured connections open; the fourth is refused by name.
    nntp.limit_slots(3, infinidysk_testkit::Refusal::default());
    let app = App::start(
        database("stored"),
        &json!([entry(TARGET, nntp.addr().port(), true)]),
    )
    .await;
    let revision = app.revision().await;
    let id = app.started(TARGET).await;

    let (code, body) = app.start_test(TARGET).await;
    assert_eq!(code, "HTTP/1.1 409 Conflict", "one job at a time: {body}");
    let job = app.measuring().await;
    assert_eq!(job["state"], "running");
    let run = &job["providers"][0];
    assert_eq!(
        (
            &run["configured_connections"],
            &run["peak_open_connections"],
            &run["reserved_connections"],
            &run["tested_connections"],
        ),
        (&json!(4), &json!(3), &json!(1), &json!(2)),
        "{run}"
    );
    assert_eq!(
        run["sustained_connections"],
        Value::Null,
        "not yet measured"
    );

    let job = app.ended().await;
    assert_eq!(job["id"], id.as_str());
    assert_eq!(job["state"], "done", "{job}");
    let run = &job["providers"][0];
    assert_eq!(run["state"], "done");
    assert_eq!(run["phase"], Value::Null);
    assert_eq!(run["saved"], true, "{run}");
    assert_eq!(run["sustained_connections"], 2);
    assert_eq!(run["limit_evidence"]["kind"], "explicit");
    assert_eq!(run["limit_evidence"]["stage"], "greeting");
    assert!(
        run["warnings"]
            .as_array()
            .expect("a list")
            .contains(&json!("reduced_capacity")),
        "{run}"
    );
    let sample = &run["sample"];
    let mb_per_s = sample["mb_per_s"].as_f64().expect("a measured speed");
    assert!(mb_per_s > 0.0);
    assert_eq!(sample["depth"], 2);
    assert_eq!(sample["warming"], false);
    assert_eq!(
        sample["seconds_mb_per_s"].as_array().map(Vec::len),
        Some(10)
    );
    assert_eq!(
        nntp.stat_commands(),
        3,
        "check the public corpus before sampling"
    );
    assert!(run["received_bytes"].as_u64() > sample["bytes"].as_u64());

    let status = app.status().await;
    let speed = &status["speeds"][TARGET];
    assert_eq!(speed["mb_per_s"].as_f64(), Some(mb_per_s));
    assert_eq!(speed["route"], "direct");
    assert_eq!(speed["depth"], 2);
    assert_eq!(speed["tested_connections"], 2);
    assert_eq!(speed["configured_connections"], 4);
    assert_eq!(speed["limit_evidence"], "explicit");
    assert!(status["previews"][TARGET]["estimate_bytes"].is_u64());
    assert_eq!(app.revision().await, revision, "a test writes no setting");

    // Cancelling a finished job changes nothing; another id is unknown.
    let path = format!("/api/v1/provider-tests/{id}");
    assert_eq!(
        app.send("DELETE", &path, "").await.0,
        "HTTP/1.1 204 No Content"
    );
    assert_eq!(app.status().await["job"]["state"], "done");
    let other = format!("/api/v1/provider-tests/{}", Uuid::now_v7());
    assert_eq!(
        app.send("DELETE", &other, "").await.0,
        "HTTP/1.1 404 Not Found"
    );
    app.stop().await;
}

/// A stored media item the `WebDAV` share serves at `/content/tv/job/clip.mkv`, from
/// articles of its own; and a speed stored before speeds carried a route.
async fn seed_library(db: &std::path::Path) -> Vec<Posted> {
    const ARTICLE: usize = 32 * 1024;
    let data = Generated::generate(7, 8, ARTICLE).data;
    let articles = infinidysk_testkit::post("play", "clip.mkv", &data, ARTICLE);
    let db = infinidysk_db::Db::connect(&format!("sqlite:{}", db.display()))
        .await
        .expect("a new database");
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("readable")
        .expect("the content root");
    let tv = Item::child(&content, "tv", ItemKind::Directory).expect("a valid name");
    let job = Item::child(&tv, "job", ItemKind::Directory).expect("a valid name");
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .map(|a| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE).expect("small"),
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
    let meta_bytes = infinidysk_core::blob::encode_meta(&meta).expect("encodable");
    let mut media = Item::child(&job, "clip.mkv", ItemKind::NzbFile).expect("a valid name");
    media.size = Some(meta.size());
    media.meta_blob = Some(blob_id);
    db.insert(&[tv], &[]).await.expect("inserted");
    let history = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "job".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: meta.size(),
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(job.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &[job, media], &[(blob_id, &meta_bytes)])
        .await
        .expect("added");
    let legacy = format!(r#"{{"{TARGET}":{{"mb_per_s":12.5,"at":1}}}}"#);
    db.write_config(&[(SPEEDS_KEY, &legacy)], &[])
        .await
        .expect("written");
    db.close().await;
    articles
}

#[tokio::test]
async fn the_user_settings_changes_and_playback_stop_a_test_and_keep_the_last_speed() {
    let db = database("stops");
    let clip = seed_library(&db).await;
    let nntp = provider(&clip).await;
    let off = provider(&[]).await;
    let app = App::start(
        db,
        &json!([
            entry(TARGET, nntp.addr().port(), true),
            entry(DISABLED, off.addr().port(), false),
        ]),
    )
    .await;
    let legacy = json!({"mb_per_s": 12.5, "at": 1});
    assert_eq!(app.status().await["speeds"][TARGET], legacy);

    // The user stops the job shown, and only that one.
    let id = app.started(TARGET).await;
    app.measuring().await;
    let other = format!("/api/v1/provider-tests/{}", Uuid::now_v7());
    assert_eq!(
        app.send("DELETE", &other, "").await.0,
        "HTTP/1.1 404 Not Found"
    );
    let path = format!("/api/v1/provider-tests/{id}");
    assert_eq!(
        app.send("DELETE", &path, "").await.0,
        "HTTP/1.1 204 No Content"
    );
    // A stopping job shows no run still measuring.
    let job = app.status().await["job"].clone();
    if job["state"] == "stopping" {
        assert_eq!(job["providers"][0]["state"], "stopping", "{job}");
    }
    let job = app.ended().await;
    assert_eq!(job["state"], "cancelled", "{job}");
    assert_eq!(job["providers"][0]["error"]["reason"], "cancelled");
    assert_eq!(job["providers"][0]["saved"], false);
    // The window that ran shows its bytes, but no speed.
    let sample = &job["providers"][0]["sample"];
    assert_eq!(sample["warming"], false, "{sample}");
    assert_eq!(sample["mb_per_s"], Value::Null, "{sample}");
    assert_eq!(
        app.send("DELETE", &path, "").await.0,
        "HTTP/1.1 204 No Content"
    );

    // A download limit edit stops it.
    app.started(TARGET).await;
    app.measuring().await;
    let patch = json!({"revision": app.revision().await,
        "changes": {"network": {"download_limit_mb_per_s": 500}}});
    let (code, body) = app
        .send("PATCH", "/api/v1/settings", &patch.to_string())
        .await;
    assert_eq!(code, "HTTP/1.1 200 OK", "{body}");
    let job = app.ended().await;
    assert_eq!(
        job["providers"][0]["error"]["reason"], "settings_changed",
        "{job}"
    );

    // A start with a revision the user never saw is refused before any work.
    let stale = json!({"budget_bytes": TEN_GB, "revision": Uuid::nil()});
    let start = format!("/api/v1/providers/{TARGET}/speed-test");
    let (code, _) = app.send("POST", &start, &stale.to_string()).await;
    assert_eq!(code, "HTTP/1.1 409 Conflict");

    // So does playback, which also wins the connections at once.
    app.started(TARGET).await;
    app.measuring().await;
    let read = "GET /content/tv/job/clip.mkv HTTP/1.1\r\nHost: x\r\n\
        Authorization: Basic YWRtaW46cHc=\r\nConnection: close\r\n\r\n";
    let (head, body) = tokio::time::timeout(Duration::from_secs(10), exchange(app.addr, read))
        .await
        .expect("playback does not wait for the test");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(body.len(), 8 * 32 * 1024);
    let job = app.ended().await;
    assert_eq!(job["state"], "cancelled");
    assert_eq!(job["providers"][0]["error"]["reason"], "playback", "{job}");
    assert_eq!(
        job["providers"][0]["sample"]["mb_per_s"],
        Value::Null,
        "{job}"
    );

    // A disabled entry gets a pool of its own without a playback reserve, which closes
    // with the job.
    app.started(DISABLED).await;
    let job = app.measuring().await;
    let run = &job["providers"][0];
    assert_eq!(
        (&run["reserved_connections"], &run["tested_connections"]),
        (&json!(0), &json!(4))
    );
    assert_eq!(off.peak_connections(), 4);
    let id = job["id"].as_str().expect("an id").to_owned();
    let path = format!("/api/v1/provider-tests/{id}");
    assert_eq!(
        app.send("DELETE", &path, "").await.0,
        "HTTP/1.1 204 No Content"
    );
    assert_eq!(app.ended().await["state"], "cancelled");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while off.open_connections() > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the detached pool closes"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let status = app.status().await;
    assert_eq!(
        status["speeds"][TARGET], legacy,
        "no stopped test replaces a speed"
    );
    assert_eq!(status["speeds"][DISABLED], Value::Null);
    app.stop().await;
}

/// A valid speed for both entries, stored before the app starts; returns it as the
/// status shows it.
async fn seed_speeds(db: &std::path::Path) -> Value {
    let db = infinidysk_db::Db::connect(&format!("sqlite:{}", db.display()))
        .await
        .expect("a new database");
    let speed = json!({"mb_per_s": 12.5, "at": 1});
    let speeds = json!({ TARGET: speed, DISABLED: speed }).to_string();
    db.write_config(&[(SPEEDS_KEY, &speeds)], &[])
        .await
        .expect("written");
    db.close().await;
    speed
}

/// The failed run's reason, after checking it saved no speed and gave a detail.
fn failed(job: &Value) -> &str {
    assert_eq!(job["state"], "failed", "{job}");
    let run = &job["providers"][0];
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["saved"], false, "{run}");
    assert_eq!(run["warnings"], json!([]), "{run}");
    assert!(
        run["error"]["detail"]
            .as_str()
            .is_some_and(|d| !d.is_empty()),
        "{run}"
    );
    run["error"]["reason"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn a_target_without_the_test_articles_fails_before_any_body_and_never_falls_back() {
    let db = database("missing");
    let previous = seed_speeds(&db).await;
    let empty = LoopbackServer::start(Vec::new())
        .await
        .expect("the loopback server starts");
    let fallback = provider(&[]).await;
    let mut backup = entry(DISABLED, fallback.addr().port(), true);
    backup["priority"] = json!(1);
    let app = App::start(
        db,
        &json!([entry(TARGET, empty.addr().port(), true), backup]),
    )
    .await;
    app.started(TARGET).await;
    let job = app.ended().await;
    assert_eq!(failed(&job), "article_missing", "{job}");
    assert_eq!(
        empty.stat_commands(),
        1,
        "one STAT finds the corpus missing"
    );
    assert_eq!(empty.body_commands(), 0, "no BODY after a missing corpus");
    assert_eq!(
        (fallback.stat_commands(), fallback.body_commands()),
        (0, 0),
        "a test never falls back to another provider"
    );
    let status = app.status().await;
    assert_eq!(status["speeds"][TARGET], previous);
    assert_eq!(status["speeds"][DISABLED], previous);
    app.stop().await;
}

#[tokio::test]
async fn a_budget_too_small_to_open_and_close_fails_before_any_dial() {
    let db = database("tiny");
    let previous = seed_speeds(&db).await;
    let off = provider(&[]).await;
    let app = App::start(db, &json!([entry(DISABLED, off.addr().port(), false)])).await;
    let (code, body) = app.start_budget(DISABLED, 1).await;
    assert_eq!(
        code, "HTTP/1.1 202 Accepted",
        "a positive budget starts: {body}"
    );
    let job = app.ended().await;
    assert_eq!(failed(&job), "budget", "{job}");
    assert_eq!(job["budget_bytes"], 1, "{job}");
    assert_eq!(job["providers"][0]["received_bytes"], 0, "{job}");
    assert_eq!(
        (off.peak_connections(), off.logins()),
        (0, 0),
        "nothing dials the provider"
    );
    assert_eq!(app.status().await["speeds"][DISABLED], previous);
    app.stop().await;
}

#[tokio::test]
async fn a_budget_too_small_to_fill_the_pipeline_fails_before_any_body() {
    let db = database("pipeline-floor");
    let previous = seed_speeds(&db).await;
    let off = provider(&[]).await;
    let mut wide = entry(DISABLED, off.addr().port(), false);
    wide["max_connections"] = json!(8);
    wide["pipeline_depth"] = json!(16);
    let app = App::start(db, &json!([wide])).await;
    // Covers Setup(9) + Quit(8) (~6.75 MB) so connections open, but after Quit(8)
    // (~2.62 MB) is held, the remaining ~4.18 MB cannot hold 8 × 16 + 8 bodies (~4.6 MB).
    let (code, body) = app.start_budget(DISABLED, 6_800_000).await;
    assert_eq!(code, "HTTP/1.1 202 Accepted", "{body}");
    let job = app.ended().await;
    assert_eq!(failed(&job), "budget", "{job}");
    let run = &job["providers"][0];
    assert_eq!(run["peak_open_connections"], 8, "{run}");
    assert_eq!(run["tested_connections"], 8, "{run}");
    assert_eq!(run["sample"], Value::Null, "{run}");
    let detail = run["error"]["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("8 connections at depth 16")
            && detail.contains("for a full pipeline and one more article each")
            && detail.contains("6.8 MB budget leaves"),
        "{detail}"
    );
    assert_eq!(off.stat_commands(), 0, "no STAT before pipeline check");
    assert_eq!(off.body_commands(), 0, "no BODY data burned");
    assert_eq!(app.status().await["speeds"][DISABLED], previous);
    app.stop().await;
}

#[tokio::test]
async fn an_unconfirmed_goodbye_after_a_valid_window_keeps_the_last_speed() {
    let db = database("goodbye");
    let previous = seed_speeds(&db).await;
    let nntp = provider(&[]).await;
    nntp.answer_quit(infinidysk_testkit::QuitReply::Status(
        "400 service discontinued".to_owned(),
    ));
    let app = App::start(db, &json!([entry(TARGET, nntp.addr().port(), true)])).await;
    app.started(TARGET).await;
    let job = app.ended().await;
    assert_eq!(job["state"], "done", "{job}");
    let run = &job["providers"][0];
    // Only the goodbye keeps this otherwise valid speed from being saved.
    assert!(run["sample"]["mb_per_s"].as_f64() > Some(0.0), "{run}");
    let warnings = run["warnings"].as_array().expect("a list");
    assert!(warnings.contains(&json!("cleanup_unverified")), "{run}");
    assert!(!warnings.contains(&json!("permits_limited")), "{run}");
    assert!(!warnings.contains(&json!("single_connection")), "{run}");
    assert_eq!(run["saved"], false, "{run}");
    assert!(nntp.quit_commands() > 0, "a test connection said goodbye");
    let status = app.status().await;
    assert_eq!(status["speeds"][TARGET], previous, "{status}");
    app.stop().await;
}

#[tokio::test]
async fn a_disabled_entry_measures_at_its_saved_depth_and_saves_its_speed() {
    let db = database("detached");
    let previous = seed_speeds(&db).await;
    let off = provider(&[]).await;
    let app = App::start(db, &json!([entry(DISABLED, off.addr().port(), false)])).await;
    app.started(DISABLED).await;
    let job = app.ended().await;
    let run = &job["providers"][0];
    assert_eq!(job["state"], "done", "{job}");
    assert_eq!(run["reserved_connections"], 0, "{run}");
    assert_eq!(run["sustained_connections"], 4, "{run}");
    assert_eq!(run["sample"]["depth"], 2, "{run}");
    assert_eq!(run["saved"], true, "{run}");
    let status = app.status().await;
    assert_ne!(status["speeds"][DISABLED], previous, "{status}");
    assert_eq!(status["speeds"][DISABLED]["depth"], 2);
    app.stop().await;
}

#[test]
fn speeds_saved_by_older_versions_still_load() {
    let old: HashMap<Uuid, Speed> = serde_json::from_str(&format!(
        r#"{{"{}":{{"mb_per_s":12.5,"at":1}}}}"#,
        Uuid::nil()
    ))
    .unwrap_or_default();
    assert_eq!(
        old[&Uuid::nil()],
        Speed {
            mb_per_s: 12.5,
            at: 1,
            ..Speed::default()
        }
    );
    let new = Speed {
        mb_per_s: 1.0,
        at: 2,
        route: Some(Route::Socks5),
        tested_connections: Some(3),
        limit_evidence: Some(LimitKind::None),
        ..Speed::default()
    };
    assert_eq!(
        serde_json::to_value(&new).ok(),
        Some(json!({ "mb_per_s": 1.0, "at": 2, "route": "socks5",
            "tested_connections": 3, "limit_evidence": "none" }))
    );
}
