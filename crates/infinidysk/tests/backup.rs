//! Backups end to end: the backup job, download, upload, restore at the next start, undo,
//! and rolling back a restored database that does not open.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use infinidysk::app::{Boot, Exit, serve};
use infinidysk_core::repair::{Patch, Source as Posted};
use infinidysk_core::{
    BlobId, ByteRange, FileMeta, ItemId, ItemKind, JobId, NzbFile, PatchId, Segment, Segments, blob,
};
use infinidysk_db::repair::Owner;
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus};
use infinidysk_nntp::patch::Store;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const DAV_PASSWORD: &str = "placeholder-webdav";
const BACKUP_JOB: &str = "/api/v1/maintenance/backup-database/run";

struct Reply {
    code: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> Reply {
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n"
    );
    for (k, v) in headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream.read_to_end(&mut response).await.unwrap();
    })
    .await
    .unwrap_or_else(|_| panic!("no answer to {method} {path}"));
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&response[..split]).into_owned();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    Reply {
        code,
        head,
        body: response[split + 4..].to_vec(),
    }
}

async fn admin(addr: SocketAddr, method: &str, path: &str, body: &str) -> Reply {
    let headers = [
        ("Content-Type", "application/json".to_owned()),
        ("Content-Length", body.len().to_string()),
    ];
    request(addr, method, path, &headers, body.as_bytes()).await
}

async fn backups(addr: SocketAddr) -> Value {
    let reply = admin(addr, "GET", "/api/v1/backups", "").await;
    assert_eq!(reply.code, 200);
    reply.json()
}

/// Runs the backup job and returns the name of the new backup.
async fn back_up(addr: SocketAddr) -> String {
    let reply = admin(addr, "POST", BACKUP_JOB, "{}").await;
    assert_eq!(reply.code, 200, "{}", reply.json());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let view = admin(addr, "GET", "/api/v1/maintenance", "").await.json();
        let report = &view["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["job"] == "backup-database")
            .unwrap()["report"];
        if view["running"].is_null() && !report.is_null() {
            assert_eq!(report["outcome"], "finished", "{report}");
            assert!(report["backup"]["size_bytes"].as_u64().unwrap() > 0);
            return report["backup"]["name"].as_str().unwrap().to_owned();
        }
        assert!(Instant::now() < deadline, "backup did not end: {view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

type Server = JoinHandle<anyhow::Result<Exit>>;

fn db_url(root: &Path) -> String {
    format!("sqlite:{}", root.join("infinidysk.sqlite").display())
}

fn live(root: &Path, suffix: &str) -> PathBuf {
    root.join(format!("infinidysk.sqlite{suffix}"))
}

/// Serves an install whose database is `root/infinidysk.sqlite`, with `mount` as the mount
/// folder when set.
async fn launch(root: &Path, mount: Option<&Path>) -> (SocketAddr, Server, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let boot = Boot {
        listen: addr,
        database_url: db_url(root),
        database_source: infinidysk::database::Source::Env,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: root.join("metrics.sqlite"),
        log_dir: root.join("logs"),
        home: root.to_owned(),
        config_dir: root.to_owned(),
        ffprobe: "ffprobe".to_owned(),
        api_docs: false,
    };
    let mut vars = vec![(
        "INFINIDYSK__AUTH__API_KEY".to_owned(),
        "adminkey".to_owned(),
    )];
    vars.extend(closed_window());
    if let Some(mount) = mount {
        vars.push((
            "INFINIDYSK__MOUNT__DIR".to_owned(),
            mount.display().to_string(),
        ));
    }
    let cancel = CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });
    (addr, server, cancel)
}

/// A one-minute maintenance window half a day away, so a scheduled job never holds the slot.
fn closed_window() -> [(String, String); 2] {
    let start = jiff::ZonedDateTime::now()
        .time()
        .wrapping_add(jiff::Span::new().hours(12));
    let end = start.wrapping_add(jiff::Span::new().minutes(1));
    [
        (
            "INFINIDYSK__MAINTENANCE__WINDOW__START".to_owned(),
            start.strftime("%H:%M").to_string(),
        ),
        (
            "INFINIDYSK__MAINTENANCE__WINDOW__END".to_owned(),
            end.strftime("%H:%M").to_string(),
        ),
    ]
}

/// [`launch`], once the server answers.
async fn start(root: &Path) -> (SocketAddr, Server, CancellationToken) {
    let (addr, server, cancel) = launch(root, Some(&root.join("mnt"))).await;
    backups(addr).await;
    (addr, server, cancel)
}

/// The binary in its own process, which restarts itself after a restore or an undo.
struct Process {
    child: tokio::process::Child,
    log: PathBuf,
    /// Starts already in the log: those of earlier processes and those waited for.
    seen: usize,
}

fn spawn(root: &Path) -> Process {
    let logs = root.join("logs");
    let log = logs.join("infinidysk.log");
    let seen = addresses(&log).len();
    // Ambient settings must not reach the server. `TZ` keeps `closed_window` closed there.
    let kept = ["PATH", "HOME", "TMPDIR", "TZ"]
        .into_iter()
        .filter_map(|key| Some((key, std::env::var_os(key)?)));
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_infinidysk"))
        .env_clear()
        .envs(kept)
        .env("INFINIDYSK_DATABASE_URL", db_url(root))
        .env("INFINIDYSK_CONFIG_DIR", root)
        .env("INFINIDYSK_LISTEN", "127.0.0.1:0")
        .env("INFINIDYSK_METRICS_PATH", root.join("metrics.sqlite"))
        .env("INFINIDYSK_LOG_DIR", logs)
        .env("RUST_LOG", "info")
        .env("INFINIDYSK__AUTH__API_KEY", "adminkey")
        .env("INFINIDYSK__WEBDAV__PASSWORD", DAV_PASSWORD)
        .env("INFINIDYSK__MOUNT__DIR", root.join("mnt"))
        .env("INFINIDYSK__MOUNT__FUSE", "false")
        .envs(closed_window())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    Process { child, log, seen }
}

/// The address of every start in `log` that got as far as serving, oldest first.
fn addresses(log: &Path) -> Vec<SocketAddr> {
    let text = fs::read_to_string(log).unwrap_or_default();
    text.lines()
        // The last line may still be half written.
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["message"] == "listening")
        .map(|event| {
            let addr = event["fields"].as_str().unwrap().strip_prefix("addr=");
            addr.unwrap().parse().unwrap()
        })
        .collect()
}

impl Process {
    /// Waits for the next start and returns its address. Each start binds a free port and
    /// logs it under this test's own root, so no other server can answer for it.
    async fn ready(&mut self) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(addr) = addresses(&self.log).get(self.seen) {
                self.seen += 1;
                return *addr;
            }
            assert_eq!(self.child.try_wait().unwrap(), None, "the server ended");
            assert!(Instant::now() < deadline, "the server did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn ended(server: Server) -> Exit {
    tokio::time::timeout(Duration::from_secs(60), server)
        .await
        .expect("the server did not stop")
        .unwrap()
        .unwrap()
}

async fn stop(server: Server, cancel: &CancellationToken) {
    cancel.cancel();
    assert_eq!(ended(server).await, Exit::Stopped);
}

fn root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("infinidysk-backup-e2e-{}", ItemId::new()));
    fs::create_dir_all(root.join("mnt")).unwrap();
    root
}

/// A finished download named `folder` under `/content/tv`.
async fn download(root: &Path, folder: &str) {
    let db = Db::connect(&db_url(root)).await.unwrap();
    add(&db, folder).await;
    db.close().await;
}

async fn add(db: &Db, folder: &str) {
    let tv = db.item_by_path("/content/tv").await.unwrap().unwrap();
    let dir = Item::child(&tv, folder, ItemKind::Directory).unwrap();
    let file = Item::child(&dir, "episode.mkv", ItemKind::NzbFile).unwrap();
    let history = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: format!("{folder}.nzb"),
        job_name: folder.to_owned(),
        category: "tv".to_owned(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &[dir, file], &[]).await.unwrap();
}

const FLOOR_KEY: &str = "maintenance.unread_observed_since_ms";

/// When the live database says read recording started.
async fn floor(root: &Path) -> Option<i64> {
    let db = Db::connect(&db_url(root)).await.unwrap();
    let config = db.config().await.unwrap();
    db.close().await;
    config
        .into_iter()
        .find(|(k, _)| k == FLOOR_KEY)
        .and_then(|(_, v)| v.parse().ok())
}

async fn has(root: &Path, folder: &str) -> bool {
    let db = Db::connect(&db_url(root)).await.unwrap();
    let found = db
        .item_by_path(&format!("/content/tv/{folder}"))
        .await
        .unwrap()
        .is_some();
    db.close().await;
    found
}

/// Starts a restore and waits for the server to restart.
async fn restore(addr: SocketAddr, server: Server, name: &str) -> String {
    let reply = admin(addr, "POST", &format!("/api/v1/backups/{name}/restore"), "").await;
    assert_eq!(reply.code, 202, "{}", reply.json());
    let attempt = reply.json()["attempt"].as_str().unwrap().to_owned();
    assert_eq!(ended(server).await, Exit::Restart);
    attempt
}

async fn undo(addr: SocketAddr, server: Server) {
    let reply = admin(addr, "POST", "/api/v1/backups/undo", "").await;
    assert_eq!(reply.code, 202, "{}", reply.json());
    assert_eq!(ended(server).await, Exit::Restart);
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn intent(root: &Path) -> Option<Value> {
    fs::read(live(root, ".restore.json"))
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap())
}

#[tokio::test]
async fn backs_up_downloads_restores_and_undoes() {
    let root = root();
    let (addr, server, _) = start(&root).await;
    download(&root, "a").await;
    // An old floor in the copy would let remove unread downloads trust reads the restored
    // database never saw.
    let db = Db::connect(&db_url(&root)).await.unwrap();
    db.write_config(&[(FLOOR_KEY, "1")], &[]).await.unwrap();
    db.close().await;
    let name = back_up(addr).await;
    let file = root.join("backups").join(&name);
    assert_eq!(mode(&file), 0o600);
    assert_eq!(
        mode(&root.join("backups").join(format!("{name}.json"))),
        0o600
    );
    let view = backups(addr).await;
    let listed = &view["backups"][0];
    assert_eq!(listed["name"], name.as_str());
    assert_eq!(listed["kind"], "manual");
    assert!(listed["sha256"].is_string() && listed["verified_ms"].is_i64());
    assert!(listed["items"].as_u64().unwrap() >= 1);
    // No repairs here; the check still records what a restore would write.
    assert_eq!(
        (
            listed["repair_files"].as_u64(),
            listed["repair_bytes"].as_u64()
        ),
        (Some(0), Some(0))
    );
    assert_eq!(view["repair_quota_bytes"], 4_000_000_000_u64);
    let range = request(
        addr,
        "GET",
        &format!("/api/v1/backups/{name}/file"),
        &[("Range", "bytes=0-15".to_owned())],
        b"",
    )
    .await;
    assert_eq!(range.code, 206, "{}", range.head);
    assert_eq!(range.body, b"SQLite format 3\0");

    download(&root, "b").await;
    let attempt = restore(addr, server, &name).await;
    assert!(intent(&root).is_some());

    let (addr, server, _) = start(&root).await;
    let view = backups(addr).await;
    assert!(has(&root, "a").await && !has(&root, "b").await);
    assert_eq!(view["last_restore"]["attempt"], attempt.as_str(), "{view}");
    assert_eq!(view["last_restore"]["backup"], name.as_str());
    assert!(view["undo"]["size_bytes"].as_u64().unwrap() > 0);
    assert!(intent(&root).is_none());
    assert!(
        floor(&root).await.is_some_and(|f| f > 1),
        "a restore starts over"
    );

    undo(addr, server).await;
    let (addr, server, cancel) = start(&root).await;
    let view = backups(addr).await;
    assert!(has(&root, "b").await);
    assert!(
        view["undo"].is_null() && view["last_restore"].is_null(),
        "{view}"
    );
    assert!(
        floor(&root).await.is_some_and(|f| f > 1),
        "an undo starts over"
    );
    stop(server, &cancel).await;
    fs::remove_dir_all(root).unwrap();
}

/// Adds `/content/<name>`, one article long, whose only readable copy is a saved repair.
/// Returns the repair's file. The server must be stopped: it owns the store.
async fn repaired(root: &Path, name: &str, data: &[u8]) -> PathBuf {
    let db = Db::connect(&db_url(root)).await.unwrap();
    let parent = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    let mut item = Item::child(&parent, name, ItemKind::NzbFile).unwrap();
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    item.size = Some(data.len() as u64);
    let message_id = format!("{name}@loopback");
    let metadata = blob::encode_meta(&FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: vec![Segment {
                id: message_id.clone(),
                size: u32::try_from(data.len()).unwrap(),
                fallbacks: vec![],
            }],
            sizes_trusted: true,
            missing: vec![0],
            corrupt: vec![],
        },
        proof: None,
    }))
    .unwrap();
    let blobs: [(_, &[u8]); 2] = [(nzb, b"nzb"), (meta, &metadata)];
    db.insert(&[item.clone()], &blobs).await.unwrap();
    let patch = Patch {
        id: PatchId::new(),
        source: Posted {
            set: [1; 16],
            file: [2; 16],
            range: ByteRange {
                start: 0,
                end: data.len() as u64,
            },
            file_length: data.len() as u64,
            message_id: Some(message_id),
            part: Some(1),
            total: Some(1),
        },
        sha256: Sha256::digest(data).into(),
    };
    let dir = root.join("repairs");
    let store = Store::open(&dir, 1_000_000).unwrap();
    store.write(&patch, data, || false).unwrap();
    drop(store);
    let source = db.repair_source(Owner::Item(item.id)).await.unwrap();
    assert!(
        db.publish_patches((), &source.unwrap(), std::slice::from_ref(&patch))
            .await
            .unwrap()
    );
    db.close().await;
    dir.join(format!("{}.patch", patch.id))
}

/// Reads `/content/<name>` over WebDAV.
async fn dav(addr: SocketAddr, name: &str) -> Reply {
    let auth = STANDARD.encode(format!("admin:{DAV_PASSWORD}"));
    let headers = [("Authorization", format!("Basic {auth}"))];
    request(addr, "GET", &format!("/content/{name}"), &headers, b"").await
}

/// A database that opens is not enough: the files it lists must read back. No provider is
/// configured, so every byte served here comes from repair storage. Each start is a real
/// process, which gives up the store's lease when it ends or restarts.
#[tokio::test]
async fn restored_and_undone_libraries_serve_their_saved_repairs() {
    const OLD: &[u8] = b"repaired before the backup";
    const NEW: &[u8] = b"repaired after the backup";
    let root = root();
    let old = repaired(&root, "old.bin", OLD).await;
    let mut process = spawn(&root);
    let addr = process.ready().await;
    let name = back_up(addr).await;
    let listed = backups(addr).await["backups"][0].clone();
    assert_eq!(listed["repair_files"], 1);
    assert_eq!(listed["repair_bytes"], fs::metadata(&old).unwrap().len());
    process.child.kill().await.unwrap();

    // The live library loses one repair and gains another that the backup lacks.
    fs::remove_file(&old).unwrap();
    repaired(&root, "new.bin", NEW).await;
    let mut process = spawn(&root);
    let addr = process.ready().await;
    // The first chunk is read before the status line, so a failed read is an empty 503.
    let lost = dav(addr, "old.bin").await;
    assert_eq!((lost.code, lost.body.as_slice()), (503, b"".as_slice()));
    let reply = admin(addr, "POST", &format!("/api/v1/backups/{name}/restore"), "").await;
    assert_eq!(reply.code, 202, "{}", reply.json());
    let attempt = reply.json()["attempt"].clone();
    let addr = process.ready().await;
    let last = backups(addr).await["last_restore"].clone();
    assert_eq!(last["attempt"], attempt);
    assert!(last["failed"].is_null(), "{last}");
    let served = dav(addr, "old.bin").await;
    assert_eq!((served.code, served.body.as_slice()), (200, OLD));
    assert_eq!(dav(addr, "new.bin").await.code, 404);

    // The undone library has its own repair, and the restore healed the lost one.
    let reply = admin(addr, "POST", "/api/v1/backups/undo", "").await;
    assert_eq!(reply.code, 202, "{}", reply.json());
    let addr = process.ready().await;
    assert!(backups(addr).await["last_restore"].is_null());
    for (name, data) in [("old.bin", OLD), ("new.bin", NEW)] {
        let served = dav(addr, name).await;
        assert_eq!((served.code, served.body.as_slice()), (200, data), "{name}");
    }
    process.child.kill().await.unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn uploads_a_backup_and_rejects_other_files() {
    let root = root();
    let (addr, server, cancel) = start(&root).await;
    let upload = async |body: &[u8]| {
        let headers = [("Content-Length", body.len().to_string())];
        request(
            addr,
            "PUT",
            "/api/v1/backups/upload?name=mine.sqlite",
            &headers,
            body,
        )
        .await
    };
    assert_eq!(upload(b"not a database").await.code, 400);
    let name = back_up(addr).await;
    let bytes = fs::read(root.join("backups").join(&name)).unwrap();
    let made = upload(&bytes).await;
    assert_eq!(made.code, 201, "{}", made.json());
    let uploaded = made.json();
    assert_eq!(uploaded["kind"], "uploaded");
    assert_eq!(uploaded["source_name"], "mine.sqlite");
    let source = backups(addr).await["backups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == name.as_str())
        .unwrap()["sha256"]
        .clone();
    assert_eq!(uploaded["sha256"], source);
    let bare = request(addr, "PUT", "/api/v1/backups/upload", &[], b"").await;
    assert_eq!(bare.code, 400);
    stop(server, &cancel).await;
    fs::remove_dir_all(root).unwrap();
}

/// Writes a restore intent at `requested` and `restore` as the staged copy.
fn stage(root: &Path, restore: &[u8]) {
    fs::write(live(root, ".restore"), restore).unwrap();
    let intent = json!({
        "format": 1,
        "attempt": "00000000-0000-0000-0000-000000000001",
        "action": "restore",
        "phase": "requested",
        "backup": "x.sqlite",
        "backup_created_ms": 1,
    });
    fs::write(live(root, ".restore.json"), intent.to_string()).unwrap();
}

/// A backup copy that records a migration newer than this build.
async fn future_backup(root: &Path) -> Vec<u8> {
    edited_backup(
        root,
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         SELECT max(version) + 1, 'future', 1, x'00', 0 FROM _sqlx_migrations",
        None,
    )
    .await
}

/// A backup copy whose stored settings do not parse.
async fn broken_settings_backup(root: &Path) -> Vec<u8> {
    edited_backup(
        root,
        "INSERT INTO config (key, value) VALUES ('health', 'not json')",
        None,
    )
    .await
}

/// A backup copy whose saved mount folder is `root`, the config folder, so it would hold the
/// default disk cache.
async fn mount_over_config_backup(root: &Path) -> Vec<u8> {
    let mount = json!({ "dir": root.display().to_string() });
    edited_backup(
        root,
        "INSERT OR REPLACE INTO config (key, value) VALUES ('mount', $1)",
        Some(mount.to_string()),
    )
    .await
}

async fn edited_backup(root: &Path, sql: &'static str, bind: Option<String>) -> Vec<u8> {
    use sqlx::ConnectOptions as _;
    let (addr, server, cancel) = start(root).await;
    let name = back_up(addr).await;
    stop(server, &cancel).await;
    let path = root.join("backups").join(&name);
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    let mut query = sqlx::query(sql);
    if let Some(value) = bind {
        query = query.bind(value);
    }
    query.execute(&mut conn).await.unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    fs::read(path).unwrap()
}

fn junk() -> Vec<u8> {
    vec![0x5a; 64 * 1024]
}

#[tokio::test]
async fn an_open_failure_records_a_rollback_and_restarts() {
    for case in ["junk", "future", "settings", "mount"] {
        let root = root();
        let restored = match case {
            "future" => future_backup(&root).await,
            "settings" => broken_settings_backup(&root).await,
            "mount" => mount_over_config_backup(&root).await,
            _ => {
                let (_, server, cancel) = start(&root).await;
                stop(server, &cancel).await;
                junk()
            }
        };
        let before: Vec<Option<Vec<u8>>> = ["", "-wal", "-shm", "-journal"]
            .iter()
            .map(|s| fs::read(live(&root, s)).ok())
            .collect();
        stage(&root, &restored);
        let mnt = root.join("mnt");
        let (_, server, _) = launch(&root, (case != "mount").then_some(mnt.as_path())).await;
        assert_eq!(ended(server).await, Exit::Restart, "case: {case}");
        let i = intent(&root).unwrap();
        assert_eq!(i["phase"], "rolling-back", "{i}");
        assert!(i["failed"].is_string());
        // The failed open may still write the header's counters; the page layout stays.
        let now = fs::read(live(&root, "")).unwrap();
        assert_eq!(now[..18], restored[..18], "case: {case}");
        assert_eq!(now.len(), restored.len(), "case: {case}");
        let undo: Vec<Option<Vec<u8>>> = ["", "-wal", "-shm", "-journal"]
            .iter()
            .map(|s| fs::read(live(&root, &format!(".before-restore{s}"))).ok())
            .collect();
        assert_eq!(undo, before, "case: {case}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn a_bad_variable_stops_startup_before_a_restore_swaps() {
    // Each is out of range with any saved settings: neither database is at fault.
    for (key, value, want) in [
        ("INFINIDYSK__QUEUE__CONCURRENCY", "50", "Concurrency"),
        (
            "INFINIDYSK__PERFORMANCE__MEMORY_CACHE_MB",
            "0",
            "Memory cache size",
        ),
        (
            "INFINIDYSK__PERFORMANCE__DISK_CACHE_DIR",
            "cache",
            "Disk cache dir",
        ),
        // No saved start makes this end valid.
        ("INFINIDYSK__MAINTENANCE__WINDOW__END", "25:00", "HH:MM"),
        (
            "INFINIDYSK__AUTH__OIDC__ISSUER",
            "not-a-url",
            "Issuer must be",
        ),
        ("INFINIDYSK__RCLONE_RC__URL", "ftp://rclone", "RC base URL"),
        // Both ends from the variable: no saved end can make them differ.
        (
            "INFINIDYSK__MAINTENANCE__WINDOW",
            r#"{"start":"07:00","end":"07:00"}"#,
            "different end",
        ),
        // A setting, but startup could not build its TLS endpoint.
        (
            "INFINIDYSK__PROVIDERS",
            r#"[{"name":"p","hostname":"news.example:563","tls":true}]"#,
            "providers[0].hostname",
        ),
    ] {
        let root = root();
        let (_, server, cancel) = start(&root).await;
        stop(server, &cancel).await;
        let restored = fs::read(live(&root, "")).unwrap();
        download(&root, "a").await;
        stage(&root, &restored);
        let before = fs::read(live(&root, "")).unwrap();

        let boot = Boot {
            listen: "127.0.0.1:0".parse().unwrap(),
            database_url: db_url(&root),
            database_source: infinidysk::database::Source::Env,
            uid: 0,
            gid: 0,
            trace_minutes: 0,
            metrics_path: root.join("metrics.sqlite"),
            log_dir: root.join("logs"),
            home: root.clone(),
            config_dir: root.clone(),
            ffprobe: "ffprobe".to_owned(),
            api_docs: false,
        };
        let vars = [
            ("INFINIDYSK__AUTH__API_KEY", "adminkey".to_owned()),
            (
                "INFINIDYSK__MOUNT__DIR",
                root.join("mnt").display().to_string(),
            ),
            (key, value.to_owned()),
        ]
        .map(|(k, v)| (k.to_owned(), v));
        let listener = TcpListener::bind(boot.listen).await.unwrap();
        let error = serve(listener, &boot, vars, CancellationToken::new())
            .await
            .expect_err("a bad variable stops startup");
        assert!(format!("{error:#}").contains(want), "{key}: {error:#}");
        assert_eq!(
            intent(&root).unwrap()["phase"],
            "requested",
            "{key}: nothing moved"
        );
        assert_eq!(fs::read(live(&root, "")).unwrap(), before, "{key}");
        assert!(
            fs::metadata(live(&root, ".before-restore")).is_err(),
            "{key}"
        );
        assert!(
            has(&root, "a").await,
            "{key}: the live database stays in place"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn a_restore_that_does_not_open_rolls_back_in_a_fresh_process() {
    for future in [false, true] {
        let root = root();
        let restored = if future {
            future_backup(&root).await
        } else {
            junk()
        };
        // The live set keeps download A only in its WAL.
        let build = root.join("build");
        fs::create_dir_all(build.join("mnt")).unwrap();
        let (_, server, cancel) = start(&build).await;
        stop(server, &cancel).await;
        let db = Db::connect(&db_url(&build)).await.unwrap();
        add(&db, "a").await;
        for s in ["", "-wal"] {
            let _ = fs::remove_file(live(&root, s));
            fs::copy(live(&build, s), live(&root, s)).unwrap();
        }
        db.close().await;
        for s in ["-shm", "-journal"] {
            let _ = fs::remove_file(live(&root, s));
        }
        assert!(fs::metadata(live(&root, "-wal")).unwrap().len() > 0);
        stage(&root, &restored);

        let mut process = spawn(&root);
        let view = backups(process.ready().await).await;
        assert!(view["last_restore"]["failed"].is_string(), "{view}");
        assert!(intent(&root).is_none());
        assert!(fs::metadata(live(&root, ".restore")).is_err());
        for s in ["", "-wal", "-shm", "-journal"] {
            assert!(fs::metadata(live(&root, &format!(".before-restore{s}"))).is_err());
        }
        process.child.kill().await.unwrap();
        assert!(has(&root, "a").await, "future: {future}");
        fs::remove_dir_all(root).unwrap();
    }
}

/// Grows the live database by `bytes`, so copying a backup of it takes a while.
async fn pad(root: &Path, bytes: usize) {
    use sqlx::ConnectOptions as _;
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(live(root, ""))
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE pad (bytes BLOB NOT NULL)")
        .execute(&mut conn)
        .await
        .unwrap();
    // Random bytes: zeros would let a filesystem that compresses copy them in no time.
    let chunk = usize::try_from(i32::MAX / 256).unwrap();
    for _ in 0..bytes.div_ceil(chunk) {
        sqlx::query("INSERT INTO pad VALUES (randomblob(?))")
            .bind(i64::try_from(chunk).unwrap())
            .execute(&mut conn)
            .await
            .unwrap();
    }
    sqlx::Connection::close(conn).await.unwrap();
}

/// Characterizes a process that ends while a restore copies its backup. The exit signal
/// does not reach the restore: it holds the maintenance slot's own cancel token, which
/// only `POST /maintenance/cancel` fires. So nothing stops the copy.
///
/// - SIGTERM: the process ends by itself with status 0. A copy that was still running
///   leaves no file and no restore request. A staging that finished while the server
///   stopped leaves a whole request, and the next start applies it.
/// - SIGKILL: the copy stays as `.restore.part` with no request; the next start deletes it.
///
/// Either way the next start has the live database or the whole backup, never a mix.
#[tokio::test]
async fn an_exit_during_a_restore_copy_leaves_the_live_database_or_the_whole_backup() {
    for signal in ["TERM", "KILL"] {
        let root = root();
        let (addr, server, cancel) = start(&root).await;
        download(&root, "a").await;
        pad(&root, 96 * 1024 * 1024).await;
        let name = back_up(addr).await;
        // Only the live database has download B.
        download(&root, "b").await;
        stop(server, &cancel).await;
        let size = fs::metadata(root.join("backups").join(&name))
            .unwrap()
            .len();

        let mut process = spawn(&root);
        let addr = process.ready().await;
        let deadline = Instant::now() + Duration::from_secs(60);

        let reply = admin(addr, "POST", &format!("/api/v1/backups/{name}/restore"), "").await;
        assert_eq!(reply.code, 202, "{}", reply.json());
        let part = live(&root, ".restore.part");
        let copied = loop {
            let copied = fs::metadata(&part).map_or(0, |m| m.len());
            if copied > 0 {
                break copied;
            }
            assert!(Instant::now() < deadline, "the copy did not start");
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        let pid = process.child.id().unwrap().to_string();
        let sent = std::process::Command::new("kill")
            .args([&format!("-{signal}"), &pid])
            .status()
            .unwrap();
        assert!(sent.success(), "{signal}");
        let status = tokio::time::timeout(Duration::from_secs(60), process.child.wait())
            .await
            .unwrap_or_else(|_| panic!("{signal}: the process did not end"))
            .unwrap();

        let requested = intent(&root);
        if signal == "TERM" {
            assert!(status.success(), "{status}");
            assert!(fs::metadata(&part).is_err(), "a clean exit leaves no copy");
            assert_eq!(
                fs::metadata(live(&root, ".restore")).is_ok(),
                requested.is_some(),
                "a staged copy and its request come together"
            );
        } else {
            assert!(copied < size, "the copy ended before the signal");
            assert!(fs::metadata(&part).is_ok(), "the kill leaves the copy");
            assert!(requested.is_none());
        }

        let (addr, server, cancel) = start(&root).await;
        let view = backups(addr).await;
        stop(server, &cancel).await;
        for s in [".restore.part", ".restore", ".restore.json"] {
            assert!(fs::metadata(live(&root, s)).is_err(), "{signal}: {s}");
        }
        assert!(has(&root, "a").await, "{signal}");
        if requested.is_some() {
            assert_eq!(view["last_restore"]["backup"], name.as_str(), "{view}");
            assert!(!has(&root, "b").await, "the backup is live");
        } else {
            assert!(view["last_restore"].is_null(), "{signal}: {view}");
            assert!(view["undo"].is_null(), "{signal}: {view}");
            assert!(has(&root, "b").await, "{signal}: the live database stays");
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn a_failed_source_manifest_update_still_restores() {
    let root = root();
    let (addr, server, _) = start(&root).await;
    let name = back_up(addr).await;
    restore(addr, server, &name).await;
    let (addr, server, _) = start(&root).await;
    let first = backups(addr).await["last_restore"]["at_ms"]
        .as_i64()
        .unwrap();
    download(&root, "c").await;
    fs::create_dir(root.join("backups").join(format!("{name}.json.tmp"))).unwrap();
    restore(addr, server, &name).await;
    let (addr, server, _) = start(&root).await;
    let view = backups(addr).await;
    assert!(!has(&root, "c").await);
    assert!(view["undo"].is_object(), "{view}");
    assert!(view["last_restore"]["at_ms"].as_i64().unwrap() > first);
    undo(addr, server).await;
    let (_, server, cancel) = start(&root).await;
    assert!(has(&root, "c").await);
    stop(server, &cancel).await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_failed_intent_publish_leaves_no_restore() {
    let root = root();
    let (addr, server, _) = start(&root).await;
    let name = back_up(addr).await;
    restore(addr, server, &name).await;
    let (addr, server, cancel) = start(&root).await;
    let before = backups(addr).await;
    download(&root, "c").await;
    fs::create_dir(live(&root, ".restore.json.tmp")).unwrap();
    let reply = admin(addr, "POST", &format!("/api/v1/backups/{name}/restore"), "").await;
    assert_eq!(reply.code, 202);
    let attempt = reply.json()["attempt"].clone();
    let deadline = Instant::now() + Duration::from_secs(60);
    let view = loop {
        let view = backups(addr).await;
        if view["attempt"]["id"] == attempt && view["attempt"]["state"] == "failed" {
            break view;
        }
        assert!(
            Instant::now() < deadline,
            "the restore did not fail: {view}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(view["attempt"]["reason"].is_string());
    assert_eq!(view["task"]["action"], "restore");
    assert!(!server.is_finished());
    assert!(intent(&root).is_none());
    assert!(fs::metadata(live(&root, ".restore")).is_err());
    assert!(fs::metadata(live(&root, ".restore.part")).is_err());
    stop(server, &cancel).await;
    let (addr, server, cancel) = start(&root).await;
    assert!(has(&root, "c").await);
    let after = backups(addr).await;
    assert_eq!(after["last_restore"], before["last_restore"]);
    assert_eq!(after["undo"], before["undo"]);
    stop(server, &cancel).await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn verify_and_restore_refuse_a_changed_backup() {
    use sqlx::ConnectOptions as _;
    let root = root();
    let (addr, server, cancel) = start(&root).await;
    download(&root, "a").await;
    let name = back_up(addr).await;
    let path = root.join("backups").join(&name);
    let sha = backups(addr).await["backups"][0]["sha256"].clone();
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    sqlx::query("UPDATE items SET name = 'changed' WHERE name = 'episode.mkv'")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    let check = infinidysk_db::check_file(&path, || false).await.unwrap();
    assert_eq!(check.failure(), None);

    let reply = admin(addr, "POST", &format!("/api/v1/backups/{name}/verify"), "").await;
    assert_eq!(reply.code, 202);
    let deadline = Instant::now() + Duration::from_secs(60);
    let listed = loop {
        let listed = backups(addr).await["backups"][0].clone();
        if listed["verify_error"].is_string() {
            break listed;
        }
        assert!(Instant::now() < deadline, "verify did not finish: {listed}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        listed["verify_error"]
            .as_str()
            .unwrap()
            .contains("checksum")
    );
    assert_eq!(listed["sha256"], sha);

    let reply = admin(addr, "POST", &format!("/api/v1/backups/{name}/restore"), "").await;
    assert_eq!(reply.code, 202);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let view = backups(addr).await;
        if view["task"]["action"] == "restore" {
            assert!(
                view["task"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("checksum")
            );
            break;
        }
        assert!(Instant::now() < deadline, "restore did not fail: {view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(intent(&root).is_none());
    stop(server, &cancel).await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn restore_rejects_unknown_and_unsafe_names() {
    let root = root();
    let (addr, server, cancel) = start(&root).await;
    let missing = admin(addr, "POST", "/api/v1/backups/nope.sqlite/restore", "").await;
    assert_eq!(missing.code, 404);
    let unsafe_name = admin(addr, "POST", "/api/v1/backups/..%2Fx.sqlite/restore", "").await;
    assert_eq!(unsafe_name.code, 400);
    stop(server, &cancel).await;
    fs::remove_dir_all(root).unwrap();
}
