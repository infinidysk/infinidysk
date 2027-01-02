//! Debrid accounts and torrent clients: how the settings keep them, and a running server
//! that uses the simulated services.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

#[path = "../../vfs/tests/common/hosted.rs"]
mod hosted;

use std::io::Read as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use infinidysk::app::{Boot, Exit, serve};
use infinidysk::config::{
    ConfigStore, DebridAccount, DebridService, Error, MASK, Secret, Settings, TorrentClient,
};
use infinidysk_core::{ItemKind, JobId};
use infinidysk_db::torrents::{NewTorrentJob, TorrentOrigin, TorrentSubmission};
use infinidysk_db::{
    ArrOwner, Db, HELD_AS_MISSING, HELD_FOR_UPGRADE, HealthState, HealthStatus, Item, Recheck,
    Superseded,
};
use infinidysk_testkit::debrid::{ApiFault, Call, FakeDebrid, Options, Pack, Speed, Supply, When};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn account(id: u128, service: DebridService) -> DebridAccount {
    DebridAccount {
        id: Uuid::from_u128(id),
        name: format!("account {id}"),
        service,
        token: Secret(format!("placeholder-token-{id}")),
        enabled: true,
    }
}

fn client(id: u128, account: Option<u128>) -> TorrentClient {
    TorrentClient {
        id: Uuid::from_u128(id),
        name: format!("client {id}"),
        username: format!("user {id}"),
        password: Secret(format!("placeholder-password-{id}")),
        account: account.map(Uuid::from_u128),
        downloads: account.map(|_| true),
    }
}

/// Two accounts, and a client for each.
fn two() -> Settings {
    let mut settings = Settings::default();
    settings.debrid.accounts = vec![
        account(1, DebridService::TorBox),
        account(2, DebridService::RealDebrid),
    ];
    settings.torrents.clients = vec![client(11, Some(1)), client(12, Some(2))];
    settings
}

async fn store() -> ConfigStore {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    ConfigStore::load(db, []).await.unwrap()
}

#[test]
fn each_bad_field_is_named_by_its_path() {
    type Change = fn(&mut Settings);
    let long = |n: usize| "x".repeat(n);
    let bad: [(&str, Change); 22] = [
        ("debrid.accounts.1.id", |s| {
            s.debrid.accounts[1].id = s.debrid.accounts[0].id;
        }),
        ("debrid.accounts.0.id", |s| {
            s.debrid.accounts[0].id = Uuid::nil();
        }),
        ("debrid.accounts.0.name", |s| {
            s.debrid.accounts[0].name = "  ".into();
        }),
        ("debrid.accounts.0.name", |s| {
            s.debrid.accounts[0].name = "a\nb".into();
        }),
        ("debrid.accounts.1.name", |s| {
            s.debrid.accounts[1].name = "x".repeat(101);
        }),
        ("debrid.accounts.1.token", |s| {
            s.debrid.accounts[1].token = Secret::default();
        }),
        ("debrid.accounts.1.token", |s| {
            s.debrid.accounts[1].token = Secret(MASK.into());
        }),
        ("debrid.accounts.1.token", |s| {
            s.debrid.accounts[1].token = Secret("two words".into());
        }),
        ("debrid.accounts.1.token", |s| {
            s.debrid.accounts[1].token = Secret("x".repeat(1001));
        }),
        ("debrid.accounts", |s| {
            s.debrid.accounts = (1..=17)
                .map(|i| account(i, DebridService::TorBox))
                .collect();
        }),
        ("torrents.clients", |s| {
            s.torrents.clients = (1..=65).map(|i| client(i, None)).collect();
        }),
        ("torrents.clients.1.id", |s| {
            s.torrents.clients[1].id = s.torrents.clients[0].id;
        }),
        ("torrents.clients.0.id", |s| {
            s.torrents.clients[0].id = Uuid::nil();
        }),
        ("torrents.clients.0.name", |s| {
            s.torrents.clients[0].name = String::new();
        }),
        ("torrents.clients.0.username", |s| {
            s.torrents.clients[0].username = " ".into();
        }),
        ("torrents.clients.1.username", |s| {
            s.torrents.clients[1].username = "USER 11".into();
        }),
        ("torrents.clients.1.username", |s| {
            s.torrents.clients[1].username = "x".repeat(101);
        }),
        ("torrents.clients.1.password", |s| {
            s.torrents.clients[1].password = Secret::default();
        }),
        ("torrents.clients.1.password", |s| {
            s.torrents.clients[1].password = Secret(MASK.into());
        }),
        ("torrents.clients.1.password", |s| {
            s.torrents.clients[1].password = Secret("x".repeat(101));
        }),
        ("torrents.clients.1.account", |s| {
            s.torrents.clients[1].account = Some(Uuid::from_u128(3));
        }),
        ("torrents.clients.0.account", |s| s.debrid.accounts.clear()),
    ];
    assert!(two().validate().is_ok());
    for (path, change) in bad {
        let mut settings = two();
        change(&mut settings);
        let error = settings.validate().unwrap_err();
        assert_eq!(error.path(), Some(path), "{error}");
        assert!(!error.to_string().contains("placeholder"), "{error}");
    }
    let mut settings = two();
    settings.debrid.accounts[0].name = long(100);
    settings.debrid.accounts[0].token = Secret(format!(" {}\n", long(1000)));
    settings.torrents.clients[0].username = " padded ".into();
    settings.validate().unwrap();
    assert_eq!(settings.debrid.accounts[0].token, Secret(long(1000)));
    assert_eq!(settings.torrents.clients[0].username, "padded");
}

#[tokio::test]
async fn secrets_survive_a_masked_save_and_stay_with_their_service() {
    let mut store = store().await;
    store.save(two()).await.unwrap();
    let shown = format!("{:?}", store.settings());
    assert!(!shown.contains("placeholder"), "{shown}");
    let mut masked = store.settings().masked();
    let json = serde_json::to_string(&masked).unwrap();
    assert!(!json.contains("placeholder"), "{json}");

    masked.debrid.accounts.swap(0, 1);
    masked.torrents.clients[0].name = "renamed".into();
    store.save(masked.clone()).await.unwrap();
    let saved = store.settings();
    assert_eq!(saved.debrid.accounts[0].token.0, "placeholder-token-2");
    assert_eq!(saved.torrents.clients[0].name, "renamed");
    assert_eq!(
        saved.torrents.clients[0].password.0,
        "placeholder-password-11"
    );

    // A saved token never goes to the other service.
    masked.debrid.accounts[0].service = DebridService::TorBox;
    let error = store.save(masked).await.unwrap_err();
    assert_eq!(error.path(), Some("debrid.accounts.0.service"));
}

#[tokio::test]
async fn a_client_follows_its_account_and_chooses_again() {
    let mut store = store().await;
    let mut settings = two();
    settings.torrents.clients.push(TorrentClient {
        password: Secret::default(),
        downloads: Some(true),
        ..client(13, None)
    });
    store.save(settings).await.unwrap();
    let clients = |store: &ConfigStore| store.settings().torrents.clients.clone();
    let saved = clients(&store);
    assert_eq!(saved[0].downloads, Some(true));
    assert_eq!(
        saved[2].downloads, None,
        "there is no account to choose for"
    );
    assert_eq!(saved[2].password.0.len(), 32);

    // To another account: the choice was about the first one, and nothing changes unseen.
    let mut next = store.settings().masked();
    next.torrents.clients[0].account = Some(Uuid::from_u128(2));
    let error = store.save(next.clone()).await.unwrap_err();
    assert_eq!(error.path(), Some("torrents.clients.0.downloads"));
    assert_eq!(
        error.to_string(),
        "Each account needs its own choice about downloads. Save the new account with this \
         choice empty first, then choose."
    );
    next.torrents.clients[0].downloads = None;
    // A first account may come with its choice.
    next.torrents.clients[2].account = Some(Uuid::from_u128(1));
    next.torrents.clients[2].downloads = Some(false);
    store.save(next).await.unwrap();
    let saved = clients(&store);
    assert_eq!(saved[0].account, Some(Uuid::from_u128(2)));
    assert_eq!(saved[0].downloads, None);
    assert_eq!(saved[1].downloads, Some(true));
    assert_eq!(saved[2].downloads, Some(false));

    // An account that goes takes nothing else with it.
    let mut next = store.settings().masked();
    next.debrid.accounts.remove(1);
    store.save(next).await.unwrap();
    let saved = clients(&store);
    assert_eq!((saved[0].account, saved[1].account), (None, None));
    assert_eq!(saved[1].downloads, None);
    assert_eq!(saved[2].account, Some(Uuid::from_u128(1)));

    let mut next = store.settings().masked();
    next.torrents.clients[0].account = Some(Uuid::from_u128(2));
    let error = store.save(next).await.unwrap_err();
    assert_eq!(error.path(), Some("torrents.clients.0.account"));
}

#[tokio::test]
async fn variables_lock_the_lists_and_keep_their_ids() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    // Settings of an older version know neither list and gain nothing by loading.
    let mut store = ConfigStore::load(db.clone(), []).await.unwrap();
    assert_eq!(store.settings(), &Settings::default());
    store.save(two()).await.unwrap();

    let accounts = json!([{"name": "main", "service": "torbox", "token": "placeholder-env"}]);
    let load = async |name: &str, value: Value| {
        ConfigStore::load(db.clone(), [(name.to_owned(), value.to_string())]).await
    };
    let list = load("INFINIDYSK__DEBRID__ACCOUNTS", accounts.clone())
        .await
        .unwrap();
    let object = load("INFINIDYSK__DEBRID", json!({"accounts": accounts}))
        .await
        .unwrap();
    let id = list.settings().debrid.accounts[0].id;
    assert_eq!(object.settings().debrid.accounts[0].id, id);
    // Pinned: files name this id across releases.
    assert_eq!(
        id,
        Uuid::new_v5(
            &uuid::uuid!("13428296-ca9c-44e3-8440-2056062debab"),
            b"debrid.accounts/name/main",
        )
    );
    // The saved clients lose the accounts the variable hides, but startup goes on.
    let clients = &list.settings().torrents.clients;
    assert!(
        clients
            .iter()
            .all(|c| c.account.is_none() && c.downloads.is_none())
    );

    let mut store = list;
    assert_eq!(store.locked().collect::<Vec<_>>(), ["debrid.accounts"]);
    let mut next = store.settings().masked();
    next.debrid.accounts[0].enabled = false;
    assert!(matches!(store.save(next).await, Err(Error::Locked(p)) if p == "debrid.accounts"));
    let mut next = store.settings().masked();
    next.queue.concurrency = 3;
    store.save(next).await.unwrap();

    let clients = json!([{"name": "tv", "username": "tv", "password": "placeholder-env"}]);
    let first = load("INFINIDYSK__TORRENTS__CLIENTS", clients.clone())
        .await
        .unwrap();
    let second = load("INFINIDYSK__TORRENTS__CLIENTS", clients)
        .await
        .unwrap();
    assert_eq!(
        first.settings().torrents.clients,
        second.settings().torrents.clients
    );
    // The save names the client that needs the account, not the lock on the clients.
    let env = [(
        "INFINIDYSK__TORRENTS__CLIENTS".to_owned(),
        json!([{
            "name": "tv", "username": "tv", "password": "placeholder-env",
            "account": Uuid::from_u128(1), "downloads": true,
        }])
        .to_string(),
    )];
    let mut store = ConfigStore::load(db.clone(), env).await.unwrap();
    let mut next = store.settings().masked();
    next.debrid.accounts.remove(0);
    let error = store.save(next).await.unwrap_err();
    assert_eq!(error.path(), Some("torrents.clients.0.account"));
    // A password that changed at every start would lock the app out.
    let error = load(
        "INFINIDYSK__TORRENTS__CLIENTS",
        json!([{"name": "tv", "username": "tv"}]),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.path(), Some("torrents.clients.0.password"));
}

/// A server beside both simulated services.
struct Server {
    addr: SocketAddr,
    cancel: CancellationToken,
    task: JoinHandle<anyhow::Result<Exit>>,
    http: reqwest::Client,
}

fn home() -> PathBuf {
    let home = std::env::temp_dir().join(format!("infinidysk-debrid-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&home).unwrap();
    home
}

impl Server {
    async fn start(home: &std::path::Path, torbox: &str, real_debrid: &str) -> Self {
        let database = format!("sqlite:{}", home.join("infinidysk.sqlite").display());
        Self::start_on(home, database, torbox, real_debrid).await
    }

    async fn start_on(
        home: &std::path::Path,
        database_url: String,
        torbox: &str,
        real_debrid: &str,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let boot = Boot {
            listen: addr,
            database_url,
            database_source: infinidysk::database::Source::Env,
            uid: 0,
            gid: 0,
            trace_minutes: 0,
            metrics_path: home.join("metrics.sqlite"),
            log_dir: home.join("logs"),
            home: home.join("config"),
            config_dir: home.join("config"),
            ffprobe: "ffprobe".to_owned(),
            api_docs: false,
        };
        let vars = [
            ("INFINIDYSK__AUTH__API_KEY", "adminkey".to_owned()),
            ("INFINIDYSK__MOUNT__FUSE", "false".to_owned()),
            ("INFINIDYSK__WEBDAV__USER", "dav".to_owned()),
            ("INFINIDYSK__WEBDAV__PASSWORD", "placeholder-dav".to_owned()),
            (
                infinidysk::debrid::SIMULATOR,
                format!("torbox={torbox},real_debrid={real_debrid}"),
            ),
        ]
        .map(|(name, value)| (name.to_owned(), value));
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move { serve(listener, &boot, vars, cancel).await }
        });
        Self {
            addr,
            cancel,
            task,
            http: reqwest::Client::new(),
        }
    }

    async fn send(&self, method: &str, path: &str, body: Value) -> reqwest::Response {
        let url = format!("http://{}/api/v1/{path}", self.addr);
        self.http
            .request(method.parse().unwrap(), url)
            .header("X-Api-Key", "adminkey")
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    /// The status and the answer.
    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let response = self.send(method, path, body).await;
        let status = response.status().as_u16();
        (status, response.json().await.unwrap())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call("GET", path, Value::Null).await;
        assert_eq!(status, 200, "{body}");
        body
    }

    async fn patch(&self, changes: Value) -> (u16, Value) {
        let revision = self.get("settings").await["revision"].clone();
        let body = json!({ "revision": revision, "changes": changes });
        self.call("PATCH", "settings", body).await
    }

    /// Opens the hosted file over `WebDAV`.
    async fn play(&self) -> reqwest::Response {
        let url = format!("http://{}/content/tv/pack/0.mkv", self.addr);
        let request = self.http.get(url);
        let request = request.basic_auth("dav", Some("placeholder-dav"));
        request.send().await.unwrap()
    }

    async fn accounts(&self) -> Value {
        self.get("debrid/accounts").await
    }

    /// The Prometheus lines about debrid accounts and torrents, without their help.
    async fn metrics(&self) -> Vec<String> {
        let request = self.http.get(format!("http://{}/metrics", self.addr));
        let response = request.bearer_auth("adminkey").send().await.unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains("infinidysk_open_reads 0"), "{text}");
        let lines = text.lines().filter(|l| !l.starts_with('#'));
        lines
            .filter(|l| l.contains("debrid") || l.contains("torrent"))
            .map(str::to_owned)
            .collect()
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.task.await.unwrap().unwrap();
    }
}

/// A person confirms a code in place of pasting a token. Real-Debrid's tokens end after a day,
/// and the server gets new ones by itself, also after a restart.
#[tokio::test]
async fn an_account_is_added_by_signing_in_at_the_service() {
    let (torbox, real_debrid) = (
        FakeDebrid::torbox().await.unwrap(),
        FakeDebrid::real_debrid().await.unwrap(),
    );
    let home = home();
    let server = Server::start(&home, &torbox.url(), &real_debrid.url()).await;
    let mut accounts = Vec::new();
    for (fake, service) in [(&torbox, "torbox"), (&real_debrid, "real_debrid")] {
        fake.fault(Call::SignIn, When::Once, ApiFault::Status(502));
        let body = json!({ "service": service });
        let (status, error) = server.call("POST", "debrid/sign-ins", body.clone()).await;
        assert_eq!(status, 503, "{error}");

        let response = server.send("POST", "debrid/sign-ins", body).await;
        assert_eq!(response.headers()["cache-control"], "no-store");
        let started: Value = response.json().await.unwrap();
        assert!(started["page"].as_str().unwrap().starts_with("https://"));
        assert_eq!(started["ask_every"], 5);
        assert!(started["ends_at"].as_i64().unwrap() > infinidysk_db::now_ms() + 500_000);

        let ask = format!("debrid/sign-ins/{}", started["id"].as_str().unwrap());
        let ask = async || server.call("POST", &ask, Value::Null).await;
        assert_eq!(ask().await, (200, json!({ "token": null })));
        fake.confirm_code(started["code"].as_str().unwrap());
        // The page goes away before the answer comes.
        fake.fault(Call::SignIn, When::Once, ApiFault::Slow(300));
        let gone = tokio::time::timeout(Duration::from_millis(100), ask()).await;
        assert!(gone.is_err());
        // It asks again, and can lose that answer too. So the next one is the same.
        let given = ask().await;
        assert_eq!((given.0, &given), (200, &ask().await));
        let token = given.1["token"].as_str().expect("it is confirmed");
        accounts.push(json!({
            "id": Uuid::now_v7(),
            "name": service,
            "service": service,
            "token": token,
        }));
        let (status, saved) = server
            .patch(json!({ "debrid": { "accounts": accounts } }))
            .await;
        assert_eq!(status, 200, "{saved}");
        assert!(!saved.to_string().contains(token));
        accounts = saved["settings"]["debrid"]["accounts"]
            .as_array()
            .unwrap()
            .clone();
    }
    for (body, code, why) in [
        (json!({ "service": "other" }), 400, "expected"),
        (Value::Null, 409, "has ended"),
    ] {
        let path = if body.is_null() {
            format!("debrid/sign-ins/{}", Uuid::new_v4())
        } else {
            "debrid/sign-ins".to_owned()
        };
        let (status, error) = server.call("POST", &path, body).await;
        assert!(status == code && error.to_string().contains(why), "{error}");
    }
    let states = |accounts: &Value| -> Vec<Value> {
        let accounts = accounts.as_array().unwrap();
        accounts.iter().map(|a| a["state"].clone()).collect()
    };
    assert_eq!(states(&server.accounts().await), ["ready", "ready"]);
    server.stop().await;

    let server = Server::start(&home, &torbox.url(), &real_debrid.url()).await;
    let id = server.accounts().await[1]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let reconnect = format!("debrid/accounts/{id}/reconnect");
    let (status, account) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!((status, &account["state"]), (200, &json!("ready")));
    // The person takes the permission back.
    real_debrid.withdraw_sign_ins();
    let (status, error) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!(status, 409, "{error}");
    assert!(error.to_string().contains("Sign in again"), "{error}");
    assert_eq!(states(&server.accounts().await), ["ready", "unauthorized"]);
    server.stop().await;
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn an_account_is_added_tested_reconnected_and_removed_over_the_api() {
    let (torbox, real_debrid) = (
        FakeDebrid::torbox().await.unwrap(),
        FakeDebrid::real_debrid().await.unwrap(),
    );
    let home = home();
    let server = Server::start(&home, &torbox.url(), &real_debrid.url()).await;
    assert_eq!(server.accounts().await, json!([]));

    let test = |body: Value| server.call("POST", "debrid/test", body);
    for (bad, why) in [
        (
            json!({"service": "torbox"}),
            "expected a JSON object with a service and a token",
        ),
        (
            json!({"service": "torbox", "token": " "}),
            "Enter the account's API token",
        ),
        (
            json!({"service": "torbox", "token": "two words"}),
            "This is not an API token",
        ),
    ] {
        assert_eq!(test(bad).await, (400, json!({"error": why})));
    }
    let (_, good) = test(json!({"service": "torbox", "token": torbox.token()})).await;
    assert_eq!(good["error"], Value::Null);
    assert_eq!(
        (&good["plan"]["name"], &good["known"]),
        (&json!("Essential"), &json!(false))
    );
    let (_, wrong) = test(json!({"service": "torbox", "token": "placeholder-wrong"})).await;
    assert_eq!(wrong["error"], "TorBox rejected this token.");
    // Without a plan the service still says whose token it is, and refuses the rest.
    torbox.set_subscribed(false);
    let (_, unpaid) = test(json!({"service": "torbox", "token": torbox.token()})).await;
    let why = unpaid["error"].as_str().unwrap();
    assert!(why.starts_with("This account has no paid plan."), "{why}");
    assert_eq!(unpaid["plan"]["paid"], false);
    torbox.set_subscribed(true);

    let (first, second, tv) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let main = json!({"id": first, "name": "main", "service": "torbox", "token": torbox.token()});
    let (status, saved) = server
        .patch(json!({
            "debrid": {"accounts": [main]},
            "torrents": {"clients": [
                {"id": tv, "name": "tv", "username": "tv-login", "account": first}
            ]},
        }))
        .await;
    assert_eq!(status, 200, "{saved}");
    let settings = &saved["settings"];
    assert_eq!(settings["debrid"]["accounts"][0]["token"], MASK);
    assert_eq!(settings["torrents"]["clients"][0]["password"], MASK);
    assert_eq!(settings["torrents"]["clients"][0]["downloads"], Value::Null);
    let key = format!("settings/keys/torrents.clients.{tv}.password");
    let shown = server.send("GET", &key, Value::Null).await;
    assert_eq!(shown.headers()["cache-control"], "no-store");
    let shown: Value = shown.json().await.unwrap();
    let password = shown["value"].as_str().unwrap().to_owned();
    assert_eq!(password.len(), 32);

    let view = server.accounts().await;
    assert_eq!(view[0]["state"], "ready", "{view}");
    assert_eq!(view[0]["plan"]["paid"], true);
    assert_eq!(
        (&view[0]["files"], &view[0]["listed_at"]),
        (&json!(0), &Value::Null)
    );

    // A save that is out of date anyway asks nobody.
    let asked = torbox.calls(Call::User);
    let late = json!({"revision": Uuid::new_v4(), "changes": {"debrid": {"accounts": [
        {"id": first, "name": "main", "service": "torbox", "token": "placeholder-wrong"}
    ]}}});
    let (status, _) = server.call("PATCH", "settings", late).await;
    assert_eq!((status, torbox.calls(Call::User)), (409, asked));

    // Nothing about a refused token is saved, and the old one goes on.
    let retoken = json!({"debrid": {"accounts": [
        {"id": first, "name": "main", "service": "torbox", "token": "placeholder-wrong"}
    ]}});
    let (status, refused) = server.patch(retoken).await;
    assert_eq!(
        (status, &refused["path"]),
        (400, &json!("debrid.accounts.0.token"))
    );
    assert_eq!(server.accounts().await[0]["state"], "ready");
    let (_, saved) = test(json!({"service": "torbox", "token": MASK, "id": first})).await;
    assert_eq!(
        (&saved["error"], &saved["known"]),
        (&Value::Null, &json!(false))
    );

    // A client keeps a password the document leaves out. An empty one asks for a new one.
    let mut whole = server.get("settings").await["settings"].clone();
    let fields = whole["torrents"]["clients"][0].as_object_mut().unwrap();
    fields.remove("password");
    let (status, _) = server.call("PUT", "settings", whole.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(server.get(&key).await["value"], json!(password));
    whole["torrents"]["clients"][0]["password"] = json!("");
    let (status, _) = server.call("PUT", "settings", whole).await;
    assert_eq!(status, 200);
    let rotated = server.get(&key).await["value"].as_str().unwrap().to_owned();
    assert!(rotated != password && rotated.len() == 32);
    let password = rotated;

    // An older document that knows no accounts leaves them alone.
    let mut old = server.get("settings").await["settings"].clone();
    old.as_object_mut().unwrap().remove("debrid");
    old.as_object_mut().unwrap().remove("torrents");
    let (status, kept) = server.call("PUT", "settings", old.clone()).await;
    assert_eq!(status, 200, "{kept}");
    assert_eq!(
        kept["settings"]["debrid"]["accounts"][0]["id"],
        json!(first)
    );
    assert_eq!(server.get(&key).await["value"], json!(password));

    let reconnect = format!("debrid/accounts/{first}/reconnect");
    let (status, view) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!((status, &view["state"]), (200, &json!("ready")));
    torbox.revoke_token();
    let (status, _) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!(status, 409);
    let view = server.accounts().await;
    assert_eq!(view[0]["state"], "unauthorized", "{view}");
    assert!(view[0]["retry_at"].is_i64() && view[0]["reason"].is_string());
    let (status, kept) = server.call("PUT", "settings", old).await;
    assert_eq!(
        status, 200,
        "nobody entered the refused token again: {kept}"
    );
    torbox.log_in(&torbox.token(), 1);
    torbox.fault(Call::User, When::Once, ApiFault::Status(502));
    let (status, _) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!(status, 503);
    let (status, view) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!((status, &view["state"]), (200, &json!("ready")));
    let (status, _) = server
        .call(
            "POST",
            &format!("debrid/accounts/{second}/reconnect"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 404);

    let pack = server
        .send("POST", "support-pack", json!({"include_traces": false}))
        .await;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(pack.bytes().await.unwrap())).unwrap();
    let mut all = String::new();
    for i in 0..zip.len() {
        zip.by_index(i).unwrap().read_to_string(&mut all).unwrap();
    }
    assert!(all.contains("\"plan\"") && zip.by_name("status/debrid.json").is_ok());
    assert!(zip.by_name("status/torrents.json").is_ok());
    assert!(zip.by_name("status/hosted-health.json").is_ok());
    for secret in [torbox.token().as_str(), &password, "tv-login"] {
        assert!(!all.contains(secret), "{secret} is in the support pack");
    }

    // The same user under a new id is the old account again, for its client too.
    let (status, gone) = server.patch(json!({"debrid": {"accounts": []}})).await;
    assert_eq!(status, 200, "{gone}");
    assert_eq!(
        gone["settings"]["torrents"]["clients"][0]["account"],
        Value::Null
    );
    assert_eq!(
        server.accounts().await,
        json!([]),
        "it has no files to miss"
    );
    let (_, unknown) = test(json!({"service": "torbox", "token": torbox.token()})).await;
    assert_eq!(
        (&unknown["known"], &unknown["files"]),
        (&json!(false), &json!(0))
    );
    let main = json!({"id": second, "name": "main", "service": "torbox", "token": torbox.token()});
    let (status, back) = server
        .patch(json!({
            "debrid": {"accounts": [main]},
            "torrents": {"clients": [
                {"id": tv, "name": "tv", "username": "tv-login", "account": second, "downloads": false}
            ]},
        }))
        .await;
    assert_eq!(status, 200, "{back}");
    assert_eq!(
        back["settings"]["debrid"]["accounts"][0]["id"],
        json!(first)
    );
    let client = &back["settings"]["torrents"]["clients"][0];
    assert_eq!(
        (&client["account"], &client["downloads"]),
        (&json!(first), &json!(false))
    );
    assert_eq!(server.get(&key).await["value"], json!(password));
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn a_dead_service_holds_up_neither_the_start_nor_other_settings() {
    let torbox = FakeDebrid::torbox().await.unwrap();
    // Nothing listens on the discard port.
    let dead = "http://127.0.0.1:9";
    let home = home();
    let server = Server::start(&home, &torbox.url(), dead).await;
    let id = Uuid::now_v7();
    let main = json!({"id": id, "name": "main", "service": "torbox", "token": torbox.token()});
    let (status, saved) = server.patch(json!({"debrid": {"accounts": [main]}})).await;
    assert_eq!(status, 200, "{saved}");
    let other = json!({
        "id": Uuid::now_v7(), "name": "other", "service": "real_debrid", "token": "placeholder-new",
    });
    let (status, refused) = server
        .patch(json!({"debrid": {"accounts": [{"id": id, "name": "main", "service": "torbox"}, other]}}))
        .await;
    assert_eq!(
        (status, &refused["path"]),
        (400, &json!("debrid.accounts.1.token"))
    );
    let why = refused["error"].as_str().unwrap();
    assert!(
        why.starts_with("Real-Debrid did not confirm this token"),
        "{why}"
    );
    server.stop().await;

    torbox.fault(Call::User, When::Always, ApiFault::Hang);
    let begun = Instant::now();
    let server = Server::start(&home, &torbox.url(), dead).await;
    assert_eq!(server.accounts().await[0]["state"], "ready");
    let (status, _) = server.patch(json!({"queue": {"concurrency": 3}})).await;
    assert_eq!(status, 200);
    let rename = json!([{"id": id, "name": "renamed", "service": "torbox"}]);
    let (status, _) = server.patch(json!({"debrid": {"accounts": rename}})).await;
    assert_eq!(status, 200);
    let off = json!([{"id": id, "name": "renamed", "service": "torbox", "enabled": false}]);
    let (status, _) = server.patch(json!({"debrid": {"accounts": off}})).await;
    assert_eq!(status, 200);
    assert_eq!(server.accounts().await[0]["state"], "disabled");
    let (status, _) = server
        .call(
            "POST",
            &format!("debrid/accounts/{id}/reconnect"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 409);
    assert!(
        begun.elapsed() < Duration::from_secs(15),
        "{:?}",
        begun.elapsed()
    );
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

/// Reads a response to its end, or to where it breaks.
async fn read(response: &mut reqwest::Response, got: &mut Vec<u8>) -> Result<(), reqwest::Error> {
    while let Some(chunk) = response.chunk().await? {
        got.extend_from_slice(&chunk);
    }
    Ok(())
}

#[tokio::test]
async fn a_hosted_file_plays_only_while_its_account_serves() {
    const SIZE: u64 = 40 * hosted::MB;
    let library = hosted::Library::torbox(&[SIZE]).await;
    let torbox = &library.fake;
    let speed = |per_connection| Speed {
        per_connection,
        ..Speed::default()
    };
    // Two seconds for the whole file, so that it still plays when the account goes.
    torbox.host().set_speed(speed(Some(20 * hosted::MB)));
    library.db.close().await;
    let home = home();
    let start = async || {
        // Nothing listens on the discard port.
        let dead = "http://127.0.0.1:9";
        Server::start_on(&home, library.url.clone(), &torbox.url(), dead).await
    };
    let server = start().await;
    assert_eq!(server.play().await.status(), 503, "there is no account yet");

    let id = hosted::ACCOUNT;
    let account = |enabled: bool| {
        json!({"debrid": {"accounts": [{
            "id": id, "name": "main", "service": "torbox", "token": torbox.token(),
            "enabled": enabled,
        }]}})
    };
    let (status, saved) = server.patch(account(true)).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(server.accounts().await[0]["files"], 2);
    let mut playing = server.play().await;
    assert_eq!(playing.status(), 200);
    let mut got = playing.chunk().await.unwrap().unwrap().to_vec();

    // Switched off: the running read ends and no new one starts.
    let (status, _) = server.patch(account(false)).await;
    assert_eq!(status, 200);
    let cut = read(&mut playing, &mut got).await;
    assert!(cut.is_err(), "the response ended as if it were whole");
    assert!((got.len() as u64) < SIZE, "{}", got.len());
    assert!(library.is_right(0, 0, &got));
    assert_eq!(server.play().await.status(), 503);

    // Switched on again it waits for the service to name the same user.
    torbox.fault(Call::User, When::Always, ApiFault::Status(502));
    let (status, _) = server.patch(account(true)).await;
    assert_eq!(status, 200);
    assert_eq!(server.play().await.status(), 503);
    torbox.clear_faults();
    torbox.host().set_speed(Speed::default());
    let reconnect = format!("debrid/accounts/{id}/reconnect");
    let (status, view) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!((status, &view["state"]), (200, &json!("ready")));
    let mut got = Vec::new();
    let mut playing = server.play().await;
    assert_eq!(playing.status(), 200);
    read(&mut playing, &mut got).await.unwrap();
    assert_eq!(got.len() as u64, SIZE);
    assert!(library.is_right(0, 0, &got));

    // Without an allowance there are no new links for a while, and the account says so.
    torbox.set_quota_spent(true);
    torbox.host().expire_links();
    let mut refused = server.play().await;
    let begins = refused.status() == 200;
    assert!(!begins || read(&mut refused, &mut Vec::new()).await.is_err());
    let view = server.accounts().await[0].clone();
    assert_eq!(view["state"], "quota", "{view}");
    assert!(view["reason"].as_str().unwrap().contains("allowance"));
    let left = view["retry_at"].as_i64().unwrap() - infinidysk_db::now_ms();
    assert!((840_000..=900_000).contains(&left), "{left} ms");
    torbox.set_quota_spent(false);

    // A stored suspension holds from the first request after a restart.
    torbox.revoke_token();
    let (status, _) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!(status, 409);
    server.stop().await;
    let token = torbox.token();
    torbox.log_in(&token, 1);
    torbox.fault(Call::User, When::Always, ApiFault::Status(502));
    let server = start().await;
    assert_eq!(server.play().await.status(), 503);
    torbox.clear_faults();
    let (status, _) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(server.play().await.status(), 200);

    // Removed, its files stay and wait for the same user.
    let (status, _) = server.patch(json!({"debrid": {"accounts": []}})).await;
    assert_eq!(status, 200);
    assert_eq!(server.play().await.status(), 503);
    let removed = &server.accounts().await[0];
    assert_eq!(
        (&removed["state"], &removed["files"]),
        (&json!("removed"), &json!(2))
    );
    let why = removed["reason"].as_str().unwrap();
    assert!(why.ends_with("Add the same account again to restore its files."));
    let body = json!({"service": "torbox", "token": token});
    let (_, test) = server.call("POST", "debrid/test", body).await;
    assert_eq!((&test["known"], &test["files"]), (&json!(true), &json!(2)));
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

/// The numbers outlive a token, the account and a restart, and never count as Usenet's.
#[tokio::test]
async fn the_history_keeps_the_traffic_of_an_account_apart() {
    const SIZE: u64 = 3 * hosted::MB;
    let library = hosted::Library::torbox(&[SIZE]).await;
    let torbox = &library.fake;
    library.db.close().await;
    let home = home();
    let start = async || {
        // Nothing listens on the discard port.
        let dead = "http://127.0.0.1:9";
        Server::start_on(&home, library.url.clone(), &torbox.url(), dead).await
    };
    let account = || {
        json!({"debrid": {"accounts": [{
            "id": hosted::ACCOUNT, "name": "main", "service": "torbox", "token": torbox.token(),
        }]}})
    };
    // Plays the file and returns what the account counted since its token is in use.
    let play = async |server: &Server| {
        let mut playing = server.play().await;
        assert_eq!(playing.status(), 200);
        let mut got = Vec::new();
        read(&mut playing, &mut got).await.unwrap();
        assert_eq!(got.len() as u64, SIZE);
        let usage = server.accounts().await[0]["usage"].clone();
        usage["served_bytes"].as_u64().unwrap()
    };
    // The overview once its history has `served` bytes. A sample comes every 2 s.
    let history = async |server: &Server, served: u64| {
        let begun = Instant::now();
        loop {
            let overview = server.get("overview?window=1h").await;
            if overview["debrid"][0]["served_bytes"] == served {
                return overview;
            }
            let told = &overview["debrid"];
            assert!(
                begun.elapsed() < Duration::from_secs(10),
                "{served}: {told}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    let server = start().await;
    assert_eq!(server.get("overview").await["debrid"], json!([]));
    assert_eq!(server.patch(account()).await.0, 200);
    play(&server).await;
    let first = play(&server).await;
    assert!(first >= 2 * SIZE, "{first}");
    history(&server, first).await;

    // The new counters are below the old ones at the next sample, so they count in full.
    torbox.log_in("placeholder-next", 1);
    assert_eq!(server.patch(account()).await.0, 200);
    let fresh = server.accounts().await[0]["usage"]["served_bytes"].clone();
    assert_eq!(fresh, 0, "the client counts from the new token");
    let both = first + play(&server).await;
    let overview = history(&server, both).await;
    let told = &overview["debrid"][0];
    assert_eq!(told["account"], json!(hosted::ACCOUNT));
    assert!(told["fetched_bytes"].as_u64().unwrap() >= SIZE, "{told}");
    assert!(told["api_requests"].as_u64().unwrap() > 0, "{told}");
    assert!(told["file_requests"].as_u64().unwrap() > 0, "{told}");
    // The buckets have the same bytes as playback, beside those of Usenet.
    let points = overview["points"].as_array().unwrap();
    let sum = |field: &str| -> u64 {
        let values = points.iter().filter_map(|p| p.pointer(field)?.as_u64());
        values.sum()
    };
    assert_eq!(
        json!(sum("/debrid/stream_bytes")),
        told["fetched_bytes"],
        "{told}"
    );
    assert_eq!((sum("/fetched"), sum("/peak_fetch_bps")), (0, 0));
    assert!(sum("/peak_download_bps") > 0);
    let live = server.get("live").await;
    assert!(live["debrid_minute"].as_u64().unwrap() >= SIZE, "{live}");

    assert_eq!(
        server.patch(json!({"debrid": {"accounts": []}})).await.0,
        200
    );
    server.stop().await;
    let server = start().await;
    let overview = history(&server, both).await;
    for usenet in ["totals", "lifetime"] {
        let numbers = &overview[usenet];
        assert_eq!(numbers["fetched"], 0, "{numbers}");
        assert_eq!(numbers["requests"], 0, "{numbers}");
    }
    assert_eq!(overview["providers"], json!([]));
    assert_eq!(overview["records"]["busiest_hour"], Value::Null);
    assert_eq!(overview["records"]["busiest_day"], Value::Null);
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

/// An app that was refused went on to another release, and can have sent this one again.
#[tokio::test]
async fn what_an_app_was_refused_is_not_retried_for_it() {
    let library = hosted::Library::torbox(&[hosted::MB]).await;
    let now = infinidysk_db::now_ms();
    let new = NewTorrentJob {
        id: JobId::new(),
        created_at: now,
        origin: TorrentOrigin::Client,
        client: Some(Uuid::now_v7()),
        arr_instance: None,
        info_hash: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
        account: hosted::ACCOUNT,
        downloads: false,
        category: "tv",
        name: "refused",
        selection: None,
        total_bytes: 1,
        source: b"",
    };
    let submitted = library.db.submit_torrent(&new).await.unwrap();
    let TorrentSubmission::Created(job) = submitted else {
        panic!("{submitted:?}")
    };
    let stamp = job.stamp();
    let failed = library.db.fail_torrent(&stamp, "no", true, now).await;
    assert!(failed.unwrap());
    library.db.close().await;
    let home = home();
    let nowhere = "http://127.0.0.1:9";
    let server = Server::start_on(&home, library.url.clone(), nowhere, nowhere).await;
    let retry = format!("torrents/{}/retry", new.id.0);
    let (status, answer) = server.call("POST", &retry, Value::Null).await;
    assert_eq!(status, 409);
    let why = answer["error"].as_str().unwrap();
    assert!(
        why.starts_with("The app went on to another release."),
        "{why}"
    );
    let job = server.get(&format!("torrents/{}", new.id.0)).await;
    assert_eq!(
        (&job["state"], &job["refused"]),
        (&json!("failed"), &json!(true))
    );
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

/// A file whose replacement never gets proved is listed with its Arr, and a person can end
/// the wait. The torrent file stays.
#[tokio::test]
async fn a_kept_file_waits_until_a_person_ends_it() {
    let library = hosted::Library::torbox(&[hosted::MB]).await;
    let owner = |n: usize| ArrOwner {
        item: library.files[n].id,
        file_id: Some(7),
        path: "/library/tv/placeholder.mkv".to_owned(),
        remap_pending: false,
    };
    let mut holds = Vec::new();
    for (n, reason, days) in [(0, HELD_FOR_UPGRADE, 2), (1, HELD_AS_MISSING, 0)] {
        let why = Superseded {
            kind: "episode",
            media: &[1],
            reason,
            at: infinidysk_db::now_ms() - days * 25 * 60 * 60 * 1000,
        };
        let owner = owner(n);
        let hold = library.db.hold_before(Uuid::now_v7(), &owner, None, &why);
        holds.push(hold.await.unwrap().unwrap());
    }
    // A repair of the second file hid it for the time it takes.
    let hidden = HealthStatus {
        state: HealthState::Hidden,
        next_check: Some(i64::MAX),
        ..HealthStatus::default()
    };
    let db = &library.db;
    db.set_health(library.files[1].id, &hidden, Recheck::None)
        .await
        .unwrap();
    library.db.close().await;
    let item = library.files[0].id.0;
    let home = home();
    let nowhere = "http://127.0.0.1:9";
    let server = Server::start_on(&home, library.url.clone(), nowhere, nowhere).await;

    let page = server.get("health/kept").await;
    assert_eq!((&page["total"], &page["overdue"]), (&json!(2), &json!(1)));
    let old = &page["files"][0];
    assert_eq!(old["id"], json!(holds[0].id));
    assert_eq!(old["item_id"], json!(item));
    assert_eq!(
        (&old["reason"], &old["arr_name"]),
        (&json!("upgrade"), &Value::Null)
    );
    assert_eq!(page["files"][1]["reason"], "missing");
    let late = server.get("health/kept?overdue=true&limit=1").await;
    assert_eq!(
        (&late["total"], &late["files"][0]["id"]),
        (&json!(1), &json!(holds[0].id))
    );
    let other = server
        .get(&format!("health/kept?item={}", Uuid::now_v7()))
        .await;
    assert_eq!(other["total"], 0);

    let one = format!("health/kept/{}", holds[0].id);
    for expected in [204, 404] {
        let status = server.send("DELETE", &one, Value::Null).await.status();
        assert_eq!(status, expected);
    }
    let two = format!("health/kept/{}", holds[1].id);
    let (status, refused) = server.call("DELETE", &two, Value::Null).await;
    assert_eq!(status, 409);
    let why = refused["error"].as_str().unwrap();
    assert!(why.starts_with("A repair of this file runs now."), "{why}");
    let left = server.get("health/kept").await;
    assert_eq!((&left["total"], &left["overdue"]), (&json!(1), &json!(0)));
    let file = server.get(&format!("files/{item}")).await;
    assert_eq!(file["entry"]["item_id"], json!(item), "{file}");
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn a_file_says_which_account_serves_it_until_it_is_removed() {
    let library = hosted::Library::torbox(&[hosted::MB]).await;
    let (torbox, id) = (&library.fake, hosted::ACCOUNT);
    // The settings lack the login of its job, so the daily cleanup would end the offer.
    let now = infinidysk_db::now_ms().to_string();
    let ran = [("cleanup.last_run", now.as_str())];
    library.db.write_config(&ran, &[]).await.unwrap();
    library.db.close().await;
    let home = home();
    let server = Server::start_on(
        &home,
        library.url.clone(),
        &torbox.url(),
        // Nothing listens on the discard port.
        "http://127.0.0.1:9",
    )
    .await;
    let accounts = |enabled: Option<bool>| {
        let account = enabled.map(|enabled| {
            json!({
                "id": id, "name": "main", "service": "torbox", "token": torbox.token(),
                "enabled": enabled,
            })
        });
        json!({"debrid": {"accounts": Vec::from_iter(account)}})
    };
    let first = async || server.get("files?path=/content/tv/pack").await["entries"][1].clone();

    // Nobody knows the account yet.
    let entry = first().await;
    assert_eq!(entry["name"], "0.mkv", "{entry}");
    assert_eq!(
        (&entry["source"], &entry["hosted"]),
        (&json!("torrent"), &Value::Null)
    );
    // The states of Usenet health say nothing about it.
    assert_eq!(entry["state"], Value::Null);

    let (status, saved) = server.patch(accounts(Some(true))).await;
    assert_eq!(status, 200, "{saved}");
    let entry = first().await;
    let hosted = &entry["hosted"];
    assert_eq!(
        (
            &hosted["account"],
            &hosted["account_name"],
            &hosted["service"],
            &hosted["account_state"],
            &hosted["state"]
        ),
        (
            &json!(id),
            &json!("main"),
            &json!("torbox"),
            &json!("ready"),
            &json!("available")
        )
    );
    let page = server.get("files?kind=torrent_file").await;
    assert_eq!(page["total"], 2);
    assert_eq!(page["entries"][0]["hosted"]["account"], json!(id));
    let folder = server.get("files?path=/content/tv").await["entries"][0].clone();
    assert_eq!(
        (&folder["source"], &folder["hosted"]),
        (&Value::Null, &Value::Null)
    );
    let link = server
        .get("files?path=/completed-symlinks/tv/pack&search=0.mkv")
        .await;
    assert_eq!(link["entries"][0]["kind"], "symlink", "{link}");
    assert_eq!(link["entries"][0]["hosted"]["account_name"], "main");

    let file = format!("files/{}", entry["item_id"].as_str().unwrap());
    let details = server.get(&file).await;
    assert_eq!(details["entry"]["hosted"], *hosted);
    assert_eq!(
        (&details["job"]["id"], &details["job"]["name"]),
        (&hosted["job"], &json!("pack"))
    );
    assert_eq!(details["job"]["status"], "completed");
    assert_eq!(
        (&details["has_nzb"], &details["segments"], &details["media"]),
        (&json!(false), &Value::Null, &Value::Null)
    );
    let offered = |details: &Value| {
        let links = details["links"].as_array().unwrap().clone();
        links
            .iter()
            .any(|l| l.as_str().unwrap().contains("/completed-symlinks/tv/pack/"))
    };
    assert!(offered(&details), "{details}");

    for (settings, state, name) in [
        (accounts(Some(false)), "disabled", json!("main")),
        (accounts(None), "removed", Value::Null),
    ] {
        let (status, saved) = server.patch(settings).await;
        assert_eq!(status, 200, "{saved}");
        let hosted = first().await["hosted"].clone();
        assert_eq!(
            (&hosted["account_state"], &hosted["account_name"]),
            (&json!(state), &name)
        );
        assert_eq!(hosted["state"], "account_down");
        assert_eq!(hosted["service"], "torbox");
    }

    // Removing it with its history also ends what the client was offered.
    let gone = format!("{file}?forget_history=true&files=1");
    let status = server.send("DELETE", &gone, Value::Null).await.status();
    assert_eq!(status, 204);
    let page = server.get("files?kind=torrent_file").await;
    assert_eq!(page["total"], 1);
    let other = page["entries"][0]["item_id"].as_str().unwrap().to_owned();
    let details = server.get(&format!("files/{other}")).await;
    assert_eq!(details["job"], Value::Null);
    assert!(!offered(&details), "{details}");
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

impl Server {
    /// Adds torrents the way the interface does.
    async fn add(
        &self,
        fields: &[(&'static str, String)],
        files: &[(&'static str, &[u8])],
    ) -> (u16, Value) {
        const EDGE: &str = "placeholder-boundary";
        let mut body = Vec::new();
        for (name, value) in fields {
            let head = format!("Content-Disposition: form-data; name=\"{name}\"");
            body.extend(format!("--{EDGE}\r\n{head}\r\n\r\n{value}\r\n").bytes());
        }
        for (name, data) in files {
            let head =
                format!("Content-Disposition: form-data; name=\"torrent\"; filename=\"{name}\"");
            body.extend(format!("--{EDGE}\r\n{head}\r\n\r\n").bytes());
            body.extend(*data);
            body.extend(b"\r\n");
        }
        body.extend(format!("--{EDGE}--\r\n").bytes());
        let response = self
            .http
            .post(format!("http://{}/api/v1/torrents", self.addr))
            .header("X-Api-Key", "adminkey")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={EDGE}"),
            )
            .body(body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap())
    }

    /// The job once `done` accepts it.
    async fn job(&self, id: &str, done: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let job = self.get(&format!("torrents/{id}")).await;
            if done(&job) {
                return job;
            }
            assert!(Instant::now() < until, "{job}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn is(state: &'static str) -> impl Fn(&Value) -> bool {
    move |job| job["state"] == state
}

#[tokio::test(flavor = "multi_thread")]
async fn torrents_are_added_together_and_each_says_what_became_of_it() {
    let (torbox, real_debrid) = (
        FakeDebrid::torbox().await.unwrap(),
        FakeDebrid::real_debrid().await.unwrap(),
    );
    let pack = |name: &str| {
        Pack::builder(name)
            .file("one.mkv", 3 * hosted::MB)
            .file("two.mkv", 2 * hosted::MB)
            .build()
    };
    let (cached, by_file, uncached) = (pack("cached"), pack("by-file"), pack("uncached"));
    torbox.hold(&cached, Supply::Cached);
    torbox.hold(&by_file, Supply::Cached);
    torbox.hold(&uncached, Supply::Download { rate: 1 });
    let home = home();
    let server = Server::start(&home, &torbox.url(), &real_debrid.url()).await;
    let id = Uuid::now_v7();
    let main = json!({"id": id, "name": "main", "service": "torbox", "token": torbox.token()});
    let (status, saved) = server.patch(json!({"debrid": {"accounts": [main]}})).await;
    assert_eq!(status, 200, "{saved}");

    let account = ("account", id.to_string());
    let links = ("magnet", format!("{}\n\n not a link \n", cached.magnet()));
    let fields = [account.clone(), links, ("magnet", uncached.magnet())];
    let files: [(&str, &[u8]); 2] = [("by.torrent", by_file.torrent()), ("bad.torrent", b"no")];
    let (status, results) = server.add(&fields, &files).await;
    assert_eq!(status, 200, "{results}");
    let outcomes: Vec<&Value> = (0..5).map(|i| &results[i]["outcome"]).collect();
    assert_eq!(
        outcomes,
        ["added", "invalid", "refused", "added", "invalid"],
        "{results}"
    );
    assert_eq!(results[0]["name"], "cached");
    assert!(results[2]["error"].is_string() && results[2]["job"].is_string());
    assert_eq!(results[4]["name"], "bad.torrent");
    // A link can hold a personal tracker key, so an answer never repeats it.
    assert!(!results.to_string().contains("magnet:"), "{results}");
    assert_eq!(torbox.downloads_started(), [] as [String; 0]);

    let added = results[0]["job"].as_str().unwrap();
    let job = server.job(added, is("completed")).await;
    assert_eq!(
        (&job["added_by"], &job["account_name"], &job["service"]),
        (&json!("person"), &json!("main"), &json!("torbox"))
    );
    assert_eq!(
        (&job["file_count"], &job["total_bytes"]),
        (&json!(2), &json!(5 * hosted::MB))
    );
    assert_eq!(
        (&job["files"][0]["path"], &job["in_account"]),
        (&json!("one.mkv"), &json!(true))
    );
    // Without leave to download, nothing was sent.
    let kept = async |result: &Value| {
        let job = server
            .get(&format!("torrents/{}", result["job"].as_str().unwrap()))
            .await;
        assert_eq!(job["refused"], true, "{job}");
        job["in_account"].clone()
    };
    assert_eq!(kept(&results[2]).await, false);
    let item = job["files"][0]["item_id"].as_str().unwrap();
    let file = server.get(&format!("files/{item}")).await;
    assert_eq!(file["entry"]["hosted"]["job"], json!(added));
    let folder = job["path"].as_str().unwrap();
    assert!(
        file["entry"]["path"].as_str().unwrap().starts_with(folder),
        "{file}"
    );
    server
        .job(results[3]["job"].as_str().unwrap(), is("completed"))
        .await;

    // The same torrent again is the job there is. A refused one keeps its reason.
    let again = [account.clone(), ("magnet", cached.magnet())];
    let (_, results) = server.add(&again, &[]).await;
    assert_eq!(
        (&results[0]["outcome"], &results[0]["job"]),
        (&json!("existing"), &json!(added))
    );
    assert_eq!(results[0]["error"], Value::Null, "it is complete already");
    let finished = server.get("torrents?list=finished").await;
    assert_eq!(finished["total"], 3, "{finished}");
    let refused = server.get("torrents?list=finished&state=failed").await;
    assert_eq!(refused["torrents"][0]["refused"], true, "{refused}");
    assert_eq!(refused["torrents"][0]["name"], "uncached");
    assert!(refused["torrents"][0]["reason"].is_string());
    let total = async |filter: &str| {
        let page = server.get(&format!("torrents?list=finished{filter}")).await;
        page["total"].as_u64().unwrap()
    };
    assert_eq!(total("&refused=true").await, 1);
    assert_eq!(total("&state=failed&refused=false").await, 0);
    assert_eq!(total("&refused=false").await, 2);
    let found = server
        .get("torrents?list=finished&search=BY-&limit=1")
        .await;
    assert_eq!(
        (&found["total"], &found["torrents"][0]["name"]),
        (&json!(1), &json!("by-file"))
    );
    // The two lists stay apart.
    assert_eq!(server.get("history").await, json!([]));
    assert_eq!(server.get("queue").await, json!([]));

    for (fields, why) in [
        (vec![("magnet", cached.magnet())], "choose a debrid account"),
        (
            vec![account.clone()],
            "no magnet link or torrent file was sent",
        ),
        (
            vec![account.clone(), ("magnet", "x\n".repeat(51))],
            "add at most 50 torrents at once",
        ),
        (
            vec![
                account.clone(),
                ("magnet", "x".into()),
                ("selection", "1".into()),
            ],
            "selection needs exactly one torrent file",
        ),
        (
            vec![
                account.clone(),
                ("magnet", "x".into()),
                ("category", "nope".into()),
            ],
            "unknown category \"nope\"",
        ),
        (
            vec![("account", Uuid::nil().to_string()), ("magnet", "x".into())],
            "unknown account",
        ),
    ] {
        let (status, body) = server.add(&fields, &[]).await;
        assert_eq!((status, &body["error"]), (400, &json!(why)));
    }
    // With it, the service tells the files of a link only once it has the torrent, and keeps it
    // when they are refused.
    let archive = Pack::builder("archive").file("one.rar", hosted::MB).build();
    torbox.hold(&archive, Supply::Cached);
    let link = ("magnet", archive.magnet());
    let fields = [account.clone(), link, ("downloads", "true".to_owned())];
    let (_, answer) = server.add(&fields, &[]).await;
    assert_eq!(answer[0]["outcome"], "refused", "{answer}");
    assert_eq!(kept(&answer[0]).await, true);
    // Adding it again does not bring deleted files back, which is said once none is left.
    let again = async || {
        let (_, answer) = server
            .add(&[account.clone(), ("magnet", cached.magnet())], &[])
            .await;
        assert_eq!(answer[0]["outcome"], "existing", "{answer}");
        answer[0]["error"].clone()
    };
    for file in job["files"].as_array().unwrap() {
        assert_eq!(again().await, Value::Null);
        let path = format!("files/{}?files=1", file["item_id"].as_str().unwrap());
        let status = server.send("DELETE", &path, Value::Null).await.status();
        assert_eq!(status, 204);
    }
    let why = again().await;
    assert!(
        why.as_str().unwrap().starts_with("Its files were deleted."),
        "{why}"
    );
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_is_held_resumed_retried_and_removed() {
    let mut options = Options::torbox();
    options.timings.resolve = Duration::ZERO;
    options.timings.finish = Duration::ZERO;
    options.timings.appear = Duration::ZERO;
    let torbox = FakeDebrid::start(options).await.unwrap();
    let pack = Pack::builder("held")
        .file("one.mkv", 4 * hosted::MB)
        .build();
    // Five seconds into the download, the service gives up. The job is looked at every two.
    let fails = Supply::Fails {
        rate: 600_000,
        at: 3_000_000,
        state: "error".to_owned(),
    };
    torbox.hold(&pack, fails);
    let home = home();
    // Nothing listens on the discard port.
    let server = Server::start(&home, &torbox.url(), "http://127.0.0.1:9").await;
    let id = Uuid::now_v7();
    let main = json!({"id": id, "name": "main", "service": "torbox", "token": torbox.token()});
    server.patch(json!({"debrid": {"accounts": [main]}})).await;

    // Held as a whole, a torrent is stored and nothing is sent.
    let hold = async |paused: bool| {
        let body = json!({ "paused": paused });
        let (status, answer) = server.call("PUT", "torrents/paused", body.clone()).await;
        assert_eq!((status, &answer), (200, &body));
        assert_eq!(server.get("torrents/paused").await, body);
    };
    hold(true).await;
    assert_eq!(server.get("queue/paused").await, json!({"paused": false}));
    let fields = [
        ("account", id.to_string()),
        ("downloads", "true".to_owned()),
    ];
    // TorBox lists the files of a magnet link only once it has them all.
    let file: (&str, &[u8]) = ("held.torrent", pack.torrent());
    let (status, results) = server.add(&fields, &[file]).await;
    assert_eq!((status, &results[0]["outcome"]), (200, &json!("added")));
    let job = results[0]["job"].as_str().unwrap().to_owned();
    assert_eq!(torbox.downloads_started(), [] as [String; 0]);
    hold(false).await;
    let running = server
        .job(&job, |job| {
            job["state"] == "downloading" && job["done_bytes"].as_u64() > Some(0)
        })
        .await;
    assert_eq!(running["downloads"], true);
    assert!(running["speed_bps"].as_u64() > Some(0), "{running}");
    assert_eq!(server.get("torrents").await["total"], 1);

    let act = async |what: &str| {
        let path = format!("torrents/{job}/{what}");
        server
            .send("POST", &path, Value::Null)
            .await
            .status()
            .as_u16()
    };
    assert_eq!(act("pause").await, 204);
    assert_eq!(server.get(&format!("torrents/{job}")).await["paused"], true);
    assert_eq!(act("resume").await, 204);
    assert_eq!(
        server.get(&format!("torrents/{job}")).await["paused"],
        false
    );
    assert_eq!(act("retry").await, 409, "it did not fail");

    let failed = server.job(&job, is("failed")).await;
    assert_eq!(failed["refused"], false, "it was accepted: {failed}");
    assert_eq!(act("pause").await, 404);
    let (_, again) = server.add(&fields, &[file]).await;
    assert_eq!(again[0]["outcome"], "existing");
    let why = again[0]["error"].as_str().unwrap();
    assert!(why.starts_with("This torrent failed before."), "{why}");
    for item in torbox.items() {
        torbox.remove_item(&item.id);
    }
    torbox.hold(&pack, Supply::Cached);
    assert_eq!(act("retry").await, 204);
    server.job(&job, is("completed")).await;

    let remove = json!({ "ids": [job, Uuid::now_v7()] });
    let (status, removed) = server.call("POST", "torrents/delete", remove).await;
    assert_eq!((status, &removed["removed"]), (200, &json!(1)));
    let (status, _) = server
        .call("GET", &format!("torrents/{job}"), Value::Null)
        .await;
    assert_eq!(status, 404);
    // Its files stay.
    assert_eq!(server.get("files?kind=torrent_file").await["total"], 1);
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn the_health_of_hosted_files_is_told_over_the_api() {
    let library = hosted::Library::torbox(&[3 * hosted::MB]).await;
    let torbox = &library.fake;
    let (id, lost) = (library.files[0].id, library.files[1].id);
    let content = library.db.item_by_path("/content").await.unwrap().unwrap();
    let usenet = Item::child(&content, "usenet.mkv", ItemKind::NzbFile).unwrap();
    library
        .db
        .insert(std::slice::from_ref(&usenet), &[])
        .await
        .unwrap();
    library.db.close().await;
    let home = home();
    // Nothing listens on the discard port.
    let dead = "http://127.0.0.1:9";
    let server = Server::start_on(&home, library.url.clone(), &torbox.url(), dead).await;
    let file = format!("files/{}", id.0);

    // Without its account a file is not lost, but it cannot be read.
    let health = server.get("health/hosted").await;
    assert_eq!(health["accounts"], json!([]), "nobody added one yet");
    let on = json!({"metrics": {"prometheus": true}});
    assert_eq!(server.patch(on).await.0, 200);
    assert_eq!(server.metrics().await, Vec::<String>::new());
    let one = server.get(&format!("{file}/hosted")).await;
    assert_eq!(
        (&one["state"], &one["action"]),
        (&json!("account_down"), &json!("add_account"))
    );

    let account = json!([{
        "id": hosted::ACCOUNT, "name": "main", "service": "torbox", "token": torbox.token(),
    }]);
    let (status, saved) = server.patch(json!({"debrid": {"accounts": account}})).await;
    assert_eq!(status, 200, "{saved}");
    let health = server.get("health/hosted").await;
    let main = &health["accounts"][0];
    assert_eq!(
        (&health["routine"], &main["serves"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(main["files"]["total"], 2, "{health}");
    assert_eq!(
        health["check_access"],
        json!({"max_reads": 8, "max_bytes": 8_000_000})
    );
    let list = server.get("health/hosted/files").await;
    assert_eq!(list, json!({"files": [], "total": 0}));

    let check = format!("{file}/check-access");
    let (status, report) = server.call("POST", &check, Value::Null).await;
    assert_eq!(
        (status, &report["result"]),
        (200, &json!("works")),
        "{report}"
    );
    assert_eq!(report["health"]["state"], "available");
    let sent = torbox.host().requests().len();
    assert!((1..=4).contains(&sent), "{sent} requests");

    // The user deletes the torrent at the service.
    let item = torbox.items()[0].id.clone();
    torbox.remove_item(&item);
    let check = format!("files/{}/check-access", lost.0);
    let (status, report) = server.call("POST", &check, Value::Null).await;
    assert_eq!((status, &report["result"]), (200, &json!("not_there")));
    assert_eq!(torbox.host().requests().len(), sent, "no byte is asked for");
    for query in [
        "",
        "?state=suspected",
        &format!("?account={}", hosted::ACCOUNT),
    ] {
        let list = server.get(&format!("health/hosted/files{query}")).await;
        assert_eq!(list["total"], 1, "{list}");
        let row = &list["files"][0];
        assert_eq!(row["item_id"], json!(lost.0));
        assert_eq!(
            (&row["category"], &row["owned"]),
            (&json!("tv"), &json!(false))
        );
        assert_eq!(row["health"]["state"], "suspected");
    }
    let list = server.get("health/hosted/files?state=missing").await;
    assert_eq!(list["total"], 0);
    let main = server.get("health/hosted").await["accounts"][0].clone();
    assert_eq!(main["files"]["suspected"], 1, "{main}");
    assert_eq!(main["action"], "wait");
    let metrics = server.metrics().await;
    for line in [
        "infinidysk_debrid_account_ready{account=\"main\",service=\"torbox\"} 1".to_owned(),
        format!(
            "infinidysk_debrid_requests_total{{account=\"main\",service=\"torbox\",\
             kind=\"file\"}} {sent}"
        ),
        "infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"suspected\"} 1"
            .to_owned(),
        "infinidysk_torrent_jobs{state=\"failed\"} 0".to_owned(),
    ] {
        assert!(metrics.contains(&line), "{line} in {metrics:#?}");
    }

    let pack = json!({"include_traces": false});
    let pack = server.send("POST", "support-pack", pack).await;
    let pack = std::io::Cursor::new(pack.bytes().await.unwrap());
    let mut zip = zip::ZipArchive::new(pack).unwrap();
    let mut text = String::new();
    let mut entry = zip.by_name("status/hosted-health.json").unwrap();
    entry.read_to_string(&mut text).unwrap();
    let told: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(told["overview"]["accounts"][0]["files"]["suspected"], 1);
    let trouble = &told["in_trouble"];
    assert_eq!(trouble["total"], 1, "{text}");
    let told = &trouble["files"][0]["health"];
    assert_eq!(told["state"], "suspected", "{text}");
    assert!(
        told["missed_at"].is_i64() && !text.contains(&torbox.token()),
        "{text}"
    );

    // While the account serves nothing, that is told once. The list keeps what it knows of
    // each file.
    let off = json!([{
        "id": hosted::ACCOUNT, "name": "main", "service": "torbox", "enabled": false,
    }]);
    let (status, _) = server.patch(json!({"debrid": {"accounts": off}})).await;
    assert_eq!(status, 200);
    let list = server.get("health/hosted/files?state=suspected").await;
    assert_eq!(list["files"][0]["health"]["state"], "suspected", "{list}");
    let one = server.get(&format!("files/{}/hosted", lost.0)).await;
    assert_eq!(one["state"], "account_down");
    assert_eq!(
        one["summary"],
        "The account main is disabled. Enable it to play again."
    );
    let main = server.get("health/hosted").await["accounts"][0].clone();
    assert_eq!(main["serves"], false);
    assert!(
        main["summary"]
            .as_str()
            .unwrap()
            .ends_with("2 files cannot be played.")
    );

    // Each kind of file has its own checks.
    for (method, path) in [("GET", "hosted"), ("POST", "check-access")] {
        let other = format!("files/{}/{path}", usenet.id.0);
        assert_eq!(server.call(method, &other, Value::Null).await.0, 400);
        let none = format!("files/{}/{path}", Uuid::now_v7());
        assert_eq!(server.call(method, &none, Value::Null).await.0, 404);
    }
    for action in ["check", "repair", "analyze"] {
        let (status, _) = server
            .call("POST", &format!("{file}/{action}"), Value::Null)
            .await;
        assert_eq!(status, 400, "{action}");
    }
    assert_eq!(server.get("health/action-needed").await["total"], 0);
    let (status, _) = server.patch(json!({"debrid": {"accounts": []}})).await;
    assert_eq!(status, 200);
    let left = server.metrics().await;
    assert_eq!(left, Vec::<String>::new(), "it left the settings");
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_whose_account_serves_nothing_says_why_it_waits() {
    let mut options = Options::torbox();
    options.timings.resolve = Duration::ZERO;
    options.timings.appear = Duration::ZERO;
    let torbox = FakeDebrid::start(options).await.unwrap();
    let pack = Pack::builder("slow")
        .file("one.mkv", 90 * hosted::MB)
        .build();
    torbox.hold(&pack, Supply::Download { rate: 1_000_000 });
    let home = home();
    // Nothing listens on the discard port.
    let server = Server::start(&home, &torbox.url(), "http://127.0.0.1:9").await;
    let id = Uuid::now_v7();
    let accounts = |enabled: bool| {
        json!({"debrid": {"accounts": [{
            "id": id, "name": "main", "service": "torbox", "token": torbox.token(),
            "enabled": enabled,
        }]}})
    };
    let (status, saved) = server.patch(accounts(true)).await;
    assert_eq!(status, 200, "{saved}");
    let fields = |downloads: bool| {
        [
            ("account", id.to_string()),
            ("downloads", downloads.to_string()),
        ]
    };
    let file: (&str, &[u8]) = ("slow.torrent", pack.torrent());
    let (_, results) = server.add(&fields(true), &[file]).await;
    let job = results[0]["job"].as_str().unwrap().to_owned();
    let runs = |job: &Value| job["speed_bps"].as_u64() > Some(0);
    let running = server.job(&job, runs).await;
    assert_eq!(
        (&running["waiting"], &running["reason"]),
        (&json!(false), &Value::Null)
    );

    // The same torrent with another choice: the job there keeps its own, and that is said.
    let (_, again) = server.add(&fields(true), &[file]).await;
    assert_eq!(
        (&again[0]["outcome"], &again[0]["error"]),
        (&json!("existing"), &Value::Null)
    );
    let (_, again) = server.add(&fields(false), &[file]).await;
    assert_eq!(again[0]["outcome"], "existing");
    let why = again[0]["error"].as_str().unwrap();
    assert!(why.starts_with("Remove it from the list first"), "{why}");

    let waits = async |why: &str| {
        let job = server.get(&format!("torrents/{job}")).await;
        assert_eq!(job["state"], "downloading", "{job}");
        assert_eq!(
            (&job["waiting"], &job["speed_bps"], &job["seeds"]),
            (&json!(true), &json!(0), &json!(0)),
            "{job}"
        );
        let reason = job["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        // The list says the same.
        assert_eq!(
            server.get("torrents").await["torrents"][0]["reason"],
            reason
        );
    };
    let pause = async |paused: bool| {
        let body = json!({ "paused": paused });
        assert_eq!(server.call("PUT", "torrents/paused", body).await.0, 200);
    };
    pause(true).await;
    waits("All torrents are paused").await;
    // What is wrong with the account comes first: nobody can solve it by resuming.
    server.patch(accounts(false)).await;
    waits("The account is disabled.").await;
    pause(false).await;
    waits("The account is disabled.").await;
    server.patch(accounts(true)).await;
    torbox.revoke_token();
    let reconnect = format!("debrid/accounts/{id}/reconnect");
    let (status, _) = server.call("POST", &reconnect, Value::Null).await;
    assert_eq!(status, 409);
    waits("no longer accepts").await;
    server.patch(json!({"debrid": {"accounts": []}})).await;
    waits("no longer in the settings").await;
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_that_only_the_service_told_keep_the_folders_that_tell_them_apart() {
    let mut options = Options::real_debrid();
    options.timings.resolve = Duration::ZERO;
    options.timings.appear = Duration::ZERO;
    let real_debrid = FakeDebrid::start(options).await.unwrap();
    let discs = Pack::builder("discs")
        .file("Season 01/Disc 1/placeholder.S01E01.mkv", hosted::MB)
        .file("Season 01/Disc 2/placeholder.S01E01.mkv", hosted::MB + 1)
        .build();
    real_debrid.hold(&discs, Supply::Cached);
    let home = home();
    // Nothing listens on the discard port.
    let server = Server::start(&home, "http://127.0.0.1:9", &real_debrid.url()).await;
    let id = Uuid::now_v7();
    let main = json!({
        "id": id, "name": "main", "service": "real_debrid", "token": real_debrid.token(),
    });
    let (status, saved) = server.patch(json!({"debrid": {"accounts": [main]}})).await;
    assert_eq!(status, 200, "{saved}");
    let fields = [
        ("account", id.to_string()),
        ("downloads", "true".to_owned()),
        ("magnet", discs.magnet()),
    ];
    let (_, results) = server.add(&fields, &[]).await;
    let added = results[0]["job"].as_str().unwrap();
    let paths = |job: &Value| [0, 1].map(|i| job["files"][i]["path"].clone());
    // The service never names the torrent, so a folder that both share is one of its own.
    let with_folders = [
        "Season 01/Disc 1/placeholder.S01E01.mkv",
        "Season 01/Disc 2/placeholder.S01E01.mkv",
    ];
    let done = server.job(added, is("completed")).await;
    assert_eq!(paths(&done), with_folders);
    // That stays known without the account.
    let (status, _) = server.patch(json!({"debrid": {"accounts": []}})).await;
    assert_eq!(status, 200);
    let job = server.get(&format!("torrents/{added}")).await;
    assert_eq!(paths(&job), with_folders);
    let list = server.get("torrents?list=finished").await;
    for job in [&job, &list["torrents"][0]] {
        assert_eq!(
            (&job["service"], &job["account_name"]),
            (&json!("real_debrid"), &Value::Null)
        );
    }

    // A body past the limit is no mistake in its fields. The length alone gives it away.
    let too_large = server
        .http
        .post(format!("http://{}/api/v1/torrents", server.addr))
        .header("X-Api-Key", "adminkey")
        .header("Content-Type", "multipart/form-data; boundary=edge")
        .body(
            [
                b"--edge\r\nContent-Disposition: form-data; name=\"torrent\"\r\n\r\n".to_vec(),
                vec![b'x'; 101_000_000],
                b"\r\n--edge--\r\n".to_vec(),
            ]
            .concat(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(too_large.status(), 413);
    server.stop().await;
    let _ = std::fs::remove_dir_all(home);
}
