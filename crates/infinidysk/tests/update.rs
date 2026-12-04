//! An update from the admin API, on the real binary in an install folder: the new version
//! is downloaded from a release server on loopback, checked, swapped in and started, and
//! the old version comes back when the new one does not start.
//!
//! One binary plays both versions. With the test hook set it takes its version from the
//! `version.txt` beside it, which the update moves together with the binary.
// The tests use the update's test hooks, which exist in debug builds only.
#![cfg(debug_assertions)]
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use blake2::{Blake2b512, Digest as _};
use ed25519_dalek::{Signer as _, SigningKey};
use flate2::Compression;
use flate2::write::GzEncoder;
use infinidysk_core::ItemId;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const BINARY: &str = env!("CARGO_BIN_EXE_infinidysk");
const FILES: [&str; 4] = ["infinidysk", "LICENSE", "version.txt", "commit.txt"];
/// How long one step of an update may take: a download, or the starts after an install.
const PATIENCE: Duration = Duration::from_mins(3);

/// The version the binary was built as, and the one the update installs.
fn from() -> &'static str {
    include_str!("../../../version.txt").trim()
}

fn to() -> String {
    let major = from().split('.').next().unwrap();
    format!("{major}.999.0")
}

fn tag() -> String {
    format!("v{}", to())
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => panic!("no release archive for {other}"),
    }
}

fn asset() -> String {
    format!("infinidysk-{}-linux-{}.tar.gz", tag(), arch())
}

/// The key that signs the test release.
fn key() -> SigningKey {
    SigningKey::from_bytes(&[5; 32])
}

fn public_key() -> String {
    let mut bytes = b"Ed".to_vec();
    bytes.extend_from_slice(&[5; 8]);
    bytes.extend_from_slice(key().verifying_key().as_bytes());
    STANDARD.encode(bytes)
}

/// A signature file as `minisign -S -t <comment>` writes it.
fn sign(data: &[u8], comment: &str) -> String {
    let signature = key().sign(&Blake2b512::digest(data)).to_bytes();
    let mut first = b"ED".to_vec();
    first.extend_from_slice(&[5; 8]);
    first.extend_from_slice(&signature);
    let mut global = signature.to_vec();
    global.extend_from_slice(comment.as_bytes());
    format!(
        "untrusted comment: signature from a test key\n{}\ntrusted comment: {comment}\n{}\n",
        STANDARD.encode(first),
        STANDARD.encode(key().sign(&global).to_bytes())
    )
}

/// The bytes of the binary for the archive. On Linux a debug build is mostly debug
/// information, which `strip` removes; a smaller file makes every test faster.
fn binary_bytes() -> Vec<u8> {
    let copy = std::env::temp_dir().join(format!("infinidysk-update-bin-{}", ItemId::new()));
    std::fs::copy(BINARY, &copy).unwrap();
    if cfg!(target_os = "linux") {
        let _ = std::process::Command::new("strip")
            .arg("--strip-debug")
            .arg(&copy)
            .status();
    }
    let bytes = std::fs::read(&copy).unwrap();
    std::fs::remove_file(&copy).unwrap();
    bytes
}

/// The signed release archive of [`to`], made once: `(archive, signature)`.
fn release() -> &'static (Bytes, Bytes) {
    static RELEASE: OnceLock<(Bytes, Bytes)> = OnceLock::new();
    RELEASE.get_or_init(|| {
        let top = asset().trim_end_matches(".tar.gz").to_owned();
        let version = format!("{}\n", to());
        let files: [(&str, Vec<u8>, u32); 4] = [
            ("infinidysk", binary_bytes(), 0o755),
            ("LICENSE", b"MIT\n".to_vec(), 0o644),
            ("version.txt", version.into_bytes(), 0o644),
            (
                "commit.txt",
                b"0000000000000000000000000000000000000000\n".to_vec(),
                0o644,
            ),
        ];
        // Stored, not compressed: a debug build inflates slowly.
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::none()));
        for (name, data, mode) in files {
            let mut header = tar::Header::new_gnu();
            header.set_path(format!("{top}/{name}")).unwrap();
            header.set_mode(mode);
            header.set_size(data.len() as u64);
            header.set_cksum();
            tar.append(&header, data.as_slice()).unwrap();
        }
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let comment = format!("infinidysk {} {}", tag(), asset());
        let signature = sign(&archive, &comment);
        (Bytes::from(archive), Bytes::from(signature))
    })
}

type Assets = Arc<HashMap<String, Bytes>>;

async fn serve_asset(
    State(assets): State<Assets>,
    UrlPath(path): UrlPath<String>,
) -> axum::response::Response {
    match assets.get(&path) {
        Some(body) => body.clone().into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A release server on loopback; `published` says whether it has the release.
async fn release_server(published: bool) -> String {
    let mut assets = HashMap::new();
    if published {
        let (archive, signature) = release().clone();
        assets.insert(format!("{}/{}", tag(), asset()), archive);
        assets.insert(format!("{}/{}.minisig", tag(), asset()), signature);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/{*path}", get(serve_asset))
        .with_state(Arc::new(assets));
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
}

/// An install folder as the release archive gives it, a config folder, and the server
/// that runs from them.
struct Site {
    root: PathBuf,
    install: PathBuf,
    home: PathBuf,
    addr: SocketAddr,
    downloads: String,
    child: Option<tokio::process::Child>,
}

impl Site {
    async fn new(published: bool) -> Self {
        let root = std::env::temp_dir().join(format!("infinidysk-update-{}", ItemId::new()));
        let (install, home) = (root.join("install"), root.join("home"));
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let exe = install.join("infinidysk");
        if std::fs::hard_link(BINARY, &exe).is_err() {
            std::fs::copy(BINARY, &exe).unwrap();
        }
        std::fs::write(install.join("LICENSE"), "MIT\n").unwrap();
        std::fs::write(install.join("version.txt"), format!("{}\n", from())).unwrap();
        std::fs::write(
            install.join("commit.txt"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Self {
            root,
            install,
            home,
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            downloads: release_server(published).await,
            child: None,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("log")).unwrap_or_default()
    }

    /// Starts the binary of the install folder with only the variables a test needs, and
    /// waits until it answers.
    async fn start(&mut self, extra: &[(&str, String)]) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("log"))
            .unwrap();
        let mut command = tokio::process::Command::new(self.install.join("infinidysk"));
        command
            .env_clear()
            .env("RUST_LOG", "info")
            .env("INFINIDYSK_CONFIG_DIR", &self.home)
            .env("INFINIDYSK_LISTEN", self.addr.to_string())
            .env("INFINIDYSK__MOUNT__DIR", self.root.join("mnt"))
            .env("INFINIDYSK__AUTH__API_KEY", "adminkey")
            .env(
                "INFINIDYSK_TEST_UPDATE",
                format!("{}|{}|{}", self.downloads, public_key(), tag()),
            )
            .envs(extra.iter().map(|(key, value)| (*key, value.as_str())))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true);
        for key in ["PATH", "HOME", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        self.child = Some(command.spawn().unwrap());
        self.serves(from()).await;
    }

    /// One request to the admin API; `None` while nothing listens.
    async fn request(&self, method: &str, path: &str, body: &Value) -> Option<(u16, Value)> {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.ok()?;
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await.ok()?;
        let (head, body) = response.split_once("\r\n\r\n")?;
        let code = head.split(' ').nth(1)?.parse().ok()?;
        Some((code, serde_json::from_str(body).unwrap_or(Value::Null)))
    }

    async fn get(&self, path: &str) -> Value {
        let (code, body) = self.request("GET", path, &Value::Null).await.unwrap();
        assert_eq!(code, 200, "{path}: {body}");
        body
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.request("POST", path, &body).await.unwrap()
    }

    /// Waits until `check` gives a value, or fails with the log of the server.
    async fn until<T>(&self, what: &str, check: impl AsyncFn() -> Option<T>) -> T {
        let found = tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(found) = check().await {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("{what} did not happen; the log:\n{}", self.log()))
    }

    /// Waits until the server answers as `version`.
    async fn serves(&self, version: &str) {
        self.until(&format!("serving as {version}"), async || {
            let (_, status) = self.request("GET", "/api/v1/status", &Value::Null).await?;
            (status["version"] == version).then_some(())
        })
        .await;
    }

    /// Downloads the offered release and waits until it is ready; returns the job.
    async fn download(&self) -> Value {
        let (code, body) = self
            .post("/api/v1/update", json!({ "version": tag() }))
            .await;
        assert_eq!(code, 202, "{body}");
        self.until("the download", async || {
            let view = self.get("/api/v1/update").await;
            assert_eq!(view["failure"], Value::Null, "{view}");
            (view["job"]["step"] == "ready").then(|| view["job"].clone())
        })
        .await
    }

    async fn install(&self) {
        let (code, body) = self
            .post("/api/v1/update/install", json!({ "version": tag() }))
            .await;
        assert_eq!(code, 202, "{body}");
    }

    /// Waits until the server answers and says how the last update ended.
    async fn last(&self, outcome: &str) -> Value {
        self.until(&format!("an update that ended as {outcome}"), async || {
            let (_, view) = self.request("GET", "/api/v1/update", &Value::Null).await?;
            (view["last"]["outcome"] == outcome).then(|| view["last"].clone())
        })
        .await
    }

    /// The version whose four files are in the install folder.
    fn installed(&self) -> String {
        let version = std::fs::read_to_string(self.install.join("version.txt")).unwrap();
        for name in FILES {
            assert!(self.install.join(name).is_file(), "{name} is missing");
        }
        version.trim().to_owned()
    }

    fn marker(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.home.join("update.json")).unwrap()).unwrap()
    }

    fn alive(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn an_update_from_the_api_installs_the_new_version_in_the_same_process() {
    let mut site = Site::new(true).await;
    // A process that ended in the middle of a download left this.
    let leftover = site.install.join(".update").join("v2.0.1");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("half.tar.gz"), b"half a release").unwrap();
    site.start(&[]).await;
    assert!(!site.install.join(".update").exists());
    let view = site.get("/api/v1/update").await;
    assert_eq!(view["method"], "in_app", "{view}");
    assert_eq!(view["reason"], Value::Null);
    assert_eq!(view["offered"]["version"], tag());
    assert_eq!(view["job"], Value::Null);
    assert_eq!(view["last"], Value::Null);

    // The download interrupts nothing, and it can be asked for again.
    let job = site.download().await;
    assert_eq!(job["schema_changed"], false, "{job}");
    assert_eq!(job["done_bytes"], release().0.len());
    assert_eq!(site.get("/api/v1/status").await["version"], from());
    site.download().await;

    site.install().await;
    site.serves(&to()).await;
    let last = site.last("updated").await;
    assert_eq!((&last["from"], &last["to"]), (&json!(from()), &json!(to())));
    assert_eq!(last["reason"], Value::Null);
    assert_eq!(site.installed(), to());
    // The same process went on as the new version, so a supervisor saw no exit.
    assert!(site.alive());
    // The new binary has the mode of the old one, and the old files are kept.
    let mode = |path: PathBuf| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode(site.install.join("infinidysk")),
        mode(PathBuf::from(BINARY))
    );
    let kept = site.install.join(".previous").join(from());
    for name in FILES {
        assert!(kept.join(name).is_file(), "{name} was not kept");
    }
    assert!(!site.install.join(".update").exists());
    let view = site.get("/api/v1/update").await;
    assert_eq!(view["job"], Value::Null);

    // A restart from the UI starts the binary at the install path again.
    let (code, _) = site.post("/api/v1/restart", Value::Null).await;
    assert_eq!(code, 202);
    site.until("the restart", async || {
        site.log().matches("starting again").next().map(drop)
    })
    .await;
    site.serves(&to()).await;
    assert!(site.alive());
    assert_eq!(site.last("updated").await["to"], to());
}

#[tokio::test]
async fn a_new_version_that_does_not_start_is_replaced_by_the_old_one() {
    let mut site = Site::new(true).await;
    site.start(&[("INFINIDYSK_TEST_FAIL_START", to())]).await;
    for attempt in 1..=2 {
        site.download().await;
        site.install().await;
        // The old version answers again on the same port, in the same process.
        let last = site.last("rolled_back").await;
        assert_eq!(last["reason"], "start_failed", "{last}");
        assert!(
            last["detail"]
                .as_str()
                .unwrap()
                .contains("a test made this start fail"),
            "{last}"
        );
        assert_eq!(site.get("/api/v1/status").await["version"], from());
        assert_eq!(site.installed(), from());
        assert!(site.alive());
        // Both folders of the update are gone, and the kept log has the outcome once per
        // update.
        assert!(!site.install.join(".update").exists());
        assert!(!site.install.join(".previous").exists());
        let outcome = format!("the update to {} was not installed", to());
        assert_eq!(
            site.log().matches(&outcome).count(),
            attempt,
            "{}",
            site.log()
        );
        // The update is offered again, and the old version restarts as before.
        assert_eq!(site.get("/api/v1/update").await["method"], "in_app");
        let (code, _) = site.post("/api/v1/restart", Value::Null).await;
        assert_eq!(code, 202);
        site.until("the restart", async || {
            (site.log().matches("starting again").count() == attempt).then_some(())
        })
        .await;
        site.serves(from()).await;
    }
}

#[tokio::test]
async fn a_new_version_that_hangs_is_replaced_after_the_limit() {
    let mut site = Site::new(true).await;
    site.start(&[
        ("INFINIDYSK_TEST_HANG_START", to()),
        ("INFINIDYSK_TEST_START_LIMIT_MS", "1500".to_owned()),
    ])
    .await;
    site.download().await;
    site.install().await;
    let last = site.last("rolled_back").await;
    assert_eq!(last["reason"], "start_timeout", "{last}");
    assert_eq!(site.get("/api/v1/status").await["version"], from());
    assert_eq!(site.installed(), from());
    assert!(site.alive());
}

#[tokio::test]
async fn a_stop_signal_to_a_new_version_that_hangs_brings_no_old_version_back() {
    let mut site = Site::new(true).await;
    site.start(&[
        ("INFINIDYSK_TEST_HANG_START", to()),
        ("INFINIDYSK_TEST_START_LIMIT_MS", "1500".to_owned()),
    ])
    .await;
    site.download().await;
    site.install().await;
    site.until("the new version hangs", async || {
        site.log().contains("a test holds this start").then_some(())
    })
    .await;
    // The same process: the update starts the new version in place.
    let pid = site.child.as_ref().unwrap().id().unwrap();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());

    // Past the limit, the start timer has not started the old version.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(site.installed(), to(), "{}", site.log());
    let marker = site.marker();
    assert_eq!(
        (&marker["state"], &marker["starts"]),
        (&json!("pending"), &json!(0)),
        "{marker}"
    );
    assert!(!site.log().contains("going back to"), "{}", site.log());
}

#[tokio::test]
async fn after_a_schema_change_a_failed_start_is_left_for_the_admin() {
    let mut site = Site::new(true).await;
    site.start(&[
        ("INFINIDYSK_TEST_SCHEMA_CHANGE", to()),
        ("INFINIDYSK_TEST_FAIL_START", to()),
        // No limit applies: a schema change may take long.
        ("INFINIDYSK_TEST_START_LIMIT_MS", "1".to_owned()),
    ])
    .await;
    // The admin learns it before the restart.
    let job = site.download().await;
    assert_eq!(job["schema_changed"], true, "{job}");
    site.install().await;

    // The new version ends with an error and nothing is put back.
    let status = tokio::time::timeout(PATIENCE, site.child.as_mut().unwrap().wait())
        .await
        .unwrap_or_else(|_| panic!("the new version did not end; the log:\n{}", site.log()))
        .unwrap();
    assert_eq!(status.code(), Some(1), "{}", site.log());
    assert_eq!(site.installed(), to());
    let marker = site.marker();
    assert_eq!(
        (&marker["state"], &marker["rollback"]),
        (&json!("pending"), &json!("none"))
    );
    let kept = site.install.join(".previous").join(from());
    assert!(kept.join("infinidysk").is_file());
    // One warning names the way back by hand.
    let log = site.log();
    assert_eq!(log.matches("no_way_back").count(), 1, "{log}");
    assert!(
        log.contains("restore a database backup made before the update"),
        "{log}"
    );
    assert!(log.contains(&kept.display().to_string()), "{log}");
}

#[tokio::test]
async fn the_api_refuses_an_update_it_cannot_do() {
    let mut site = Site::new(true).await;
    site.start(&[]).await;
    let install =
        |version: &str| site.post("/api/v1/update/install", json!({ "version": version }));
    let download = |version: &str| site.post("/api/v1/update", json!({ "version": version }));
    let major = from().split('.').next().unwrap().to_owned();

    // Only the offered stable release of this major version.
    assert_eq!(download(&format!("v{major}.998.0")).await.0, 409);
    assert_eq!(download(&format!("v{major}.999.0-rc.1")).await.0, 400);
    assert_eq!(download("v999.0.0").await.0, 400);
    assert_eq!(download("latest").await.0, 400);
    // Nothing is downloaded yet.
    assert_eq!(install(&tag()).await.0, 409);
    site.download().await;
    assert_eq!(install(&format!("v{major}.998.0")).await.0, 409);
    // A restore that waits for the next start goes first.
    let intent = site.home.join("infinidysk.sqlite.restore.json");
    std::fs::write(&intent, b"{}").unwrap();
    let (code, body) = install(&tag()).await;
    assert_eq!(code, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("restore"),
        "{body}"
    );
    std::fs::remove_file(&intent).unwrap();
    // Nothing above changed anything.
    assert_eq!(site.get("/api/v1/status").await["version"], from());
    assert!(!site.home.join("update.json").exists());
    assert_eq!(site.get("/api/v1/update").await["job"]["step"], "ready");

    // With the restore out of the way the same download installs.
    site.install().await;
    site.serves(&to()).await;
}

#[tokio::test]
async fn with_the_check_off_nothing_is_offered() {
    let mut site = Site::new(true).await;
    site.start(&[]).await;
    assert_eq!(
        site.get("/api/v1/update").await["offered"]["version"],
        tag()
    );
    let revision = site.get("/api/v1/settings").await["revision"].clone();
    let change = json!({ "revision": revision, "changes": { "update": { "check": false } } });
    let (code, body) = site
        .request("PATCH", "/api/v1/settings", &change)
        .await
        .unwrap();
    assert_eq!(code, 200, "{body}");
    // The save applies at once: the offer is gone, and with it the update.
    let view = site.get("/api/v1/update").await;
    assert_eq!(view["offered"], Value::Null, "{view}");
    assert_eq!(view["method"], "in_app");
    assert_eq!(site.get("/api/v1/status").await["update"], Value::Null);
    let (code, body) = site
        .post("/api/v1/update", json!({ "version": tag() }))
        .await;
    assert_eq!(code, 409, "{body}");
}

#[tokio::test]
async fn a_release_that_cannot_be_downloaded_is_reported_and_changes_nothing() {
    let mut site = Site::new(false).await;
    site.start(&[]).await;
    let (code, body) = site
        .post("/api/v1/update", json!({ "version": tag() }))
        .await;
    assert_eq!(code, 202, "{body}");
    let failure = site
        .until("the failed download", async || {
            let view = site.get("/api/v1/update").await;
            (!view["failure"].is_null()).then(|| view["failure"].clone())
        })
        .await;
    assert_eq!(failure["reason"], "not_published", "{failure}");
    assert_eq!(failure["version"], tag());
    assert_ne!(failure["detail"].as_str().unwrap(), "");
    assert_eq!(site.get("/api/v1/update").await["job"], Value::Null);
    assert!(!site.install.join(".update").exists());
    let log = site.log();
    assert_eq!(
        log.matches("could not get the update ready").count(),
        1,
        "{log}"
    );
    assert!(log.contains("not_published"), "{log}");
}

#[tokio::test]
async fn a_binary_outside_its_archive_folder_does_not_update_itself() {
    let mut site = Site::new(true).await;
    // The binary alone, as when it was copied out of the extracted archive.
    std::fs::remove_file(site.install.join("commit.txt")).unwrap();
    site.start(&[]).await;
    let view = site.get("/api/v1/update").await;
    assert_eq!(
        (&view["method"], &view["reason"]),
        (&json!("manual"), &json!("not_archive"))
    );
    assert_eq!(view["offered"]["version"], tag());
    let (code, body) = site
        .post("/api/v1/update", json!({ "version": tag() }))
        .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body["error"], view["advice"]);
}

/// The swap never runs while anything serves, so a missing folder for the old files can
/// only fail it early: the old version starts again and says why.
#[tokio::test]
async fn an_install_folder_that_turns_read_only_keeps_the_old_version() {
    // Root writes anywhere, so the folder cannot be made read-only for it.
    if std::fs::metadata("/proc/self").is_ok_and(|_| is_root()) {
        eprintln!("skipped: running as root");
        return;
    }
    let mut site = Site::new(true).await;
    site.start(&[]).await;
    site.download().await;
    let read_only = |on: bool| {
        let mode = if on { 0o555 } else { 0o755 };
        std::fs::set_permissions(&site.install, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    read_only(true);
    site.install().await;
    let last = site.last("failed").await;
    read_only(false);
    assert_eq!(last["reason"], "swap_failed", "{last}");
    assert_eq!(site.get("/api/v1/status").await["version"], from());
    assert_eq!(site.installed(), from());
    assert!(site.alive());
}

fn is_root() -> bool {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|status| {
        status
            .lines()
            .any(|line| line.starts_with("Uid:") && line.split_whitespace().nth(2) == Some("0"))
    })
}
