//! A Decypharr library at two debrid services moves to a running server: the real binary
//! imports it at startup, then serves every old link.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

#[path = "../../import/tests/decypharr_store/mod.rs"]
mod decypharr_store;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use infinidysk_testkit::debrid::Pack;
use serde_json::{Value, json};
use uuid::Uuid;

use decypharr_store::{Services, Version};

const PASSWORD: &str = "placeholder-dav";

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("infinidysk-k-{}", Uuid::now_v7().simple()));
        for sub in ["config", "source", "library", "export"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Self(dir.canonicalize().unwrap())
    }

    fn join(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The real binary with nothing of this process's own settings.
fn binary(home: &Home, services: &Services) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_infinidysk"));
    command.env_clear().kill_on_drop(true);
    for key in ["PATH", "HOME", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let library = json!([{"path": home.join("library")}]).to_string();
    let simulated = format!(
        "torbox={},real_debrid={}",
        services.torbox.url(),
        services.real_debrid.url()
    );
    command
        .env("RUST_LOG", "info")
        .env("INFINIDYSK_DATABASE_URL", database(home))
        .env("INFINIDYSK_CONFIG_DIR", home.join("config"))
        .env("INFINIDYSK_LISTEN", "127.0.0.1:0")
        .env("INFINIDYSK_METRICS_PATH", home.join("metrics.sqlite"))
        .env("INFINIDYSK_LOG_DIR", home.join("logs"))
        .env("INFINIDYSK__AUTH__API_KEY", "adminkey")
        .env("INFINIDYSK__WEBDAV__USER", "dav")
        .env("INFINIDYSK__WEBDAV__PASSWORD", PASSWORD)
        .env("INFINIDYSK__MOUNT__FUSE", "false")
        .env("INFINIDYSK__NETWORK__PUBLIC_URL", "http://new.example")
        .env("INFINIDYSK__IMPORTS__LIBRARY_DIRS", library)
        .env(infinidysk::debrid::SIMULATOR, simulated)
        .env(
            "INFINIDYSK_IMPORT_FROM",
            format!("decypharr:{}", home.join("source").display()),
        );
    command
}

fn database(home: &Home) -> String {
    format!("sqlite:{}", home.join("infinidysk.sqlite").display())
}

struct Server {
    child: tokio::process::Child,
    addr: SocketAddr,
    http: reqwest::Client,
}

impl Server {
    async fn start(home: &Home, services: &Services) -> Self {
        let log = home.join("logs/infinidysk.log");
        let seen = addresses(&log).len();
        let output = || std::process::Stdio::null();
        let mut child = binary(home, services)
            .stdout(output())
            .stderr(output())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let addr = loop {
            if let Some(addr) = addresses(&log).get(seen) {
                break *addr;
            }
            assert_eq!(child.try_wait().unwrap(), None, "the server ended");
            assert!(Instant::now() < deadline, "the server did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let http = reqwest::Client::new();
        Self { child, addr, http }
    }

    async fn api(&self, path: &str) -> Value {
        let url = format!("http://{}/api/v1/{path}", self.addr);
        let request = self.http.get(url).header("X-Api-Key", "adminkey");
        request.send().await.unwrap().json().await.unwrap()
    }

    /// Waits until `done` accepts the answer of `path`.
    async fn until(&self, path: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let answer = self.api(path).await;
            if done(&answer) {
                return answer;
            }
            assert!(Instant::now() < deadline, "{path}: {answer}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Reads all of `path`, which is escaped here, and 100 bytes from its middle.
    async fn plays(&self, path: &str, login: bool, pack: &Pack, index: u32) {
        let size = pack.files()[index as usize].size;
        let get = |range: Option<String>| {
            let url = format!("http://{}{path}", self.addr);
            let mut request = self.http.get(url);
            if login {
                request = request.basic_auth("dav", Some(PASSWORD));
            }
            if let Some(range) = range {
                request = request.header("Range", range);
            }
            async move { request.send().await.unwrap() }
        };
        let all = get(None).await;
        assert_eq!(all.status(), 200, "{path}");
        let all = all.bytes().await.unwrap();
        assert_eq!(all.len() as u64, size, "{path}");
        assert!(pack.matches(index, 0, &all), "{path}");
        let start = size / 2;
        let part = get(Some(format!("bytes={start}-{}", start + 99))).await;
        assert_eq!(part.status(), 206, "{path}");
        let part = part.bytes().await.unwrap();
        assert!(
            part.len() == 100 && pack.matches(index, start, &part),
            "{path}"
        );
    }

    /// Ends the server as a container does.
    async fn stop(mut self) {
        let id = self.child.id().unwrap().to_string();
        let killed = std::process::Command::new("kill")
            .args(["-TERM", &id])
            .status();
        assert!(killed.unwrap().success());
        let ended = tokio::time::timeout(Duration::from_secs(60), self.child.wait());
        assert!(ended.await.expect("it stops").unwrap().success());
    }
}

fn both_ready(accounts: &Value) -> bool {
    let accounts = accounts.as_array().unwrap();
    accounts.len() == 2 && accounts.iter().all(|a| a["state"] == "ready")
}

/// The address of every start in `log`, oldest first.
fn addresses(log: &Path) -> Vec<SocketAddr> {
    let text = fs::read_to_string(log).unwrap_or_default();
    text.lines()
        // The last line may still be half written.
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["message"] == "listening")
        .filter_map(|event| {
            event["fields"]
                .as_str()?
                .strip_prefix("addr=")?
                .parse()
                .ok()
        })
        .collect()
}

#[tokio::test]
async fn an_imported_library_plays_from_every_old_link_and_nothing_is_added() {
    for version in [Version::V25, Version::V272] {
        let services = Services::start(version, false).await;
        let home = Home::new();
        let old_mount = home.join("old-mount");
        let mut config = decypharr_store::config(
            &services.torbox.token(),
            &services.real_debrid.token(),
            old_mount.to_str().unwrap(),
        );
        config["strm"]["path"] = home.join("export").display().to_string().into();
        config["virtual_folders"] = json!([{"name": "kids"}]);
        services.store.write(&home.join("source"), &config);
        let source = decypharr_store::snapshot(&home.join("source"));

        // The copy of the export that a media server reads.
        let mut signed = Vec::new();
        if version == Version::V272 {
            let shown = services.played.iter().map(|(path, pack, index)| {
                let name = path.rsplit('/').next().unwrap();
                (name, pack, *index)
            });
            let hidden = services.hidden.iter().map(|pack| ("305.mkv", pack, 0));
            for (n, (name, pack, index)) in shown.chain(hidden).enumerate() {
                let url = services.store.signed(pack.hash(), name);
                let file = home.join(&format!("library/{n}.strm"));
                fs::write(&file, format!("http://old.example{url}")).unwrap();
                signed.push((file, url, pack, index));
            }
        }

        let server = Server::start(&home, &services).await;
        // Both logins are saved under the ids the files name, and answer.
        let accounts = server.until("debrid/accounts", both_ready).await;
        for secret in [services.torbox.token(), services.real_debrid.token()] {
            assert!(!accounts.to_string().contains(&secret));
        }
        let settings = server.api("settings").await;
        let settings = settings.get("settings").unwrap_or(&settings);
        // Everything came along, so the old mount path is ours now.
        assert_eq!(settings["mount"]["dir"], old_mount.to_str().unwrap());
        let clients = settings["torrents"]["clients"].as_array().unwrap();
        // Sonarr, and the category of a Radarr that the old settings do not name.
        for (client, name) in clients.iter().zip(["tv", "movies"]) {
            assert_eq!(client["username"], name);
            assert_eq!(client["downloads"], Value::Null);
        }
        assert_eq!(clients.len(), 2);

        // The rewrite of the copy runs at startup, and pauses for a minute once a file plays.
        if !signed.is_empty() {
            let count = signed.len() as u64;
            server
                .until("library", |view| {
                    view["decypharr_strm"]["rewritten"].as_u64() == Some(count)
                })
                .await;
        }
        // Every folder of the old mount showed them, and no symlink is rewritten yet.
        let groups = [
            "__all__",
            "torrents",
            "__bad__",
            "kids",
            "torbox",
            "realdebrid",
        ];
        for (n, (path, pack, index)) in services.played.iter().enumerate() {
            let path = path.replacen("__all__", groups[n % groups.len()], 1);
            server.plays(&format!("/{path}"), true, pack, *index).await;
        }
        for (file, url, pack, index) in &signed {
            // The old link still plays, wherever else it is kept.
            server.plays(url, false, pack, *index).await;
            let text = fs::read_to_string(file).unwrap();
            let native = text.trim().strip_prefix("http://new.example").unwrap();
            assert!(native.starts_with("/view/.ids/"), "{native}");
            server.plays(native, false, pack, *index).await;
        }
        services.untouched();

        // The variable is still set at the next start, which changes nothing.
        server.stop().await;
        let db = infinidysk_db::Db::connect(&database(&home)).await.unwrap();
        let mut entries = db.legacy_path_entries().await.unwrap();
        entries.sort();
        db.close().await;
        let server = Server::start(&home, &services).await;
        server.until("debrid/accounts", both_ready).await;
        let (path, pack, index) = &services.played[0];
        server.plays(&format!("/{path}"), true, pack, *index).await;
        server.stop().await;
        let db = infinidysk_db::Db::connect(&database(&home)).await.unwrap();
        let mut again = db.legacy_path_entries().await.unwrap();
        again.sort();
        db.close().await;
        assert_eq!(again, entries);

        // Back to the old program: the signed links are as they were.
        if !signed.is_empty() {
            let output = binary(&home, &services)
                .args(["import-rollback", "--to", "decypharr", "--decypharr-dir"])
                .arg(home.join("source"))
                .args(["--decypharr-url", "http://old.example"])
                .output()
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{text}");
            for (file, url, _, _) in &signed {
                let restored = fs::read_to_string(file).unwrap();
                let escaped = restored
                    .replace("%2E", ".")
                    .replace("%2D", "-")
                    .replace("%5F", "_");
                assert_eq!(escaped, format!("http://old.example{url}"));
            }
        }
        services.untouched();
        assert_eq!(decypharr_store::snapshot(&home.join("source")), source);
    }
}
