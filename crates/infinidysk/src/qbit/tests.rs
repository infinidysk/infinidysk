//! The API as an app drives it, over a simulated debrid service.

use axum::http::HeaderMap;
use http_body_util::BodyExt as _;
use infinidysk_debrid::{AccountConfig, Accounts, Endpoints, ReadLimits, Service, Suspension};
use infinidysk_nntp::Client;
use infinidysk_stream::Budget;
use infinidysk_testkit::debrid::{Call, FakeDebrid, Pack, Supply};
use infinidysk_vfs::Vfs;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tower::{Layer as _, ServiceExt as _};

use super::*;
use crate::config::{ImportStrategy, Secret};
use crate::handoff::Writer;

const ACCOUNT: Uuid = Uuid::from_u128(7);

pub(crate) fn client(n: u128, downloads: Option<bool>) -> TorrentClient {
    TorrentClient {
        id: Uuid::from_u128(n),
        name: format!("client {n}"),
        username: format!("user {n}"),
        password: Secret(format!("placeholder-{n}")),
        account: Some(ACCOUNT),
        downloads,
    }
}

/// An installation with one `TorBox` account and two clients.
pub(crate) struct Rig {
    pub db: Db,
    pub fake: FakeDebrid,
    pub accounts: Arc<Accounts>,
    pub torrents: Arc<Torrents>,
    pub config: Arc<RwLock<ConfigStore>>,
    pub discovery: Arc<Discovery>,
    pub qbit: Arc<Qbit>,
    pub app: Router,
    pub dir: tempfile::TempDir,
}

pub(crate) struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

impl Rig {
    pub(crate) async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("db.sqlite").display());
        let db = Db::connect(&url).await.unwrap();
        let fake = FakeDebrid::torbox().await.unwrap();
        let base = |path: &str| format!("{}/{path}", fake.url()).parse().unwrap();
        let endpoints = Endpoints::simulated(base(""), base("rest/1.0/"));
        let accounts = Arc::new(Accounts::new(ReadLimits::BALANCED, endpoints).unwrap());
        accounts.apply(vec![AccountConfig {
            id: ACCOUNT,
            service: Service::TorBox,
            token: fake.token(),
            enabled: true,
        }]);
        assert!(accounts.get(ACCOUNT).unwrap().resume());
        let usenet = Arc::new(Client::new([]));
        let vfs = Vfs::new(
            db.clone(),
            Arc::clone(&usenet),
            Budget::new(1 << 20),
            0,
            "/mnt",
        );
        let vfs = Arc::new(vfs.with_accounts(Arc::clone(&accounts)));
        let mut store = ConfigStore::load(db.clone(), []).await.unwrap();
        let mut settings = store.settings().clone();
        settings.mount.dir = "/mnt".into();
        settings.imports.strategy = ImportStrategy::Symlinks;
        settings.debrid.accounts = vec![crate::config::DebridAccount {
            id: ACCOUNT,
            name: "account".into(),
            service: crate::config::DebridService::TorBox,
            token: Secret(fake.token()),
            enabled: true,
        }];
        settings.torrents.clients = vec![client(1, Some(false)), client(2, Some(true))];
        store.save(settings).await.unwrap();
        let handoff = Writer::new(Arc::clone(&vfs), (1000, 1000), store.settings());
        let handoff = Arc::new(handoff);
        let queue = Arc::new(Queue::new(db.clone(), usenet));
        queue.set_handoff(Arc::clone(&handoff) as _);
        let torrents = crate::torrents::start(&queue, &accounts, &vfs, &handoff)
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(store));
        let discovery = Discovery::new(Arc::clone(&config), Arc::default(), Arc::clone(&queue));
        let discovery = Arc::new(discovery.unwrap().with_torrents(Arc::clone(&torrents)));
        let qbit = Arc::new(Qbit::new(
            Arc::clone(&torrents),
            queue,
            Arc::clone(&config),
            Arc::clone(&discovery),
        ));
        Self {
            db,
            fake,
            accounts,
            torrents,
            config,
            discovery,
            app: router(Arc::clone(&qbit)),
            qbit,
            dir,
        }
    }

    /// Serves the API on loopback, as behind the application's own routes. Returns the base
    /// for an app.
    pub(crate) async fn listen(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = self
            .app
            .clone()
            .merge(crate::arr::router(Arc::clone(&self.discovery)));
        let app = axum::middleware::map_request(crate::app::probe_path).layer(app);
        tokio::spawn(async move {
            axum::serve(
                listener,
                axum::ServiceExt::<Request>::into_make_service(app),
            )
            .await
        });
        format!("http://{address}{BASE}")
    }

    pub(crate) async fn send(&self, request: Request) -> Answer {
        let answer = self.app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (answer.status(), answer.headers().clone());
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        Answer {
            status,
            headers,
            body,
        }
    }

    pub(crate) async fn log_in(&self, username: &str, password: &str) -> Answer {
        let form = encoded(&[("username", username), ("password", password)]);
        self.send(post("auth/login", "", form)).await
    }

    /// The session cookie of client `n`.
    pub(crate) async fn session(&self, n: u128) -> String {
        let client = client(n, None);
        let answer = self.log_in(&client.username, &client.password.0).await;
        assert_eq!((answer.status, &*answer.body), (StatusCode::OK, "Ok."));
        let cookie = answer.headers[header::SET_COOKIE].to_str().unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    /// [`Self::session`] of an app at the address `ip`.
    pub(crate) async fn session_from(&self, n: u128, ip: [u8; 4]) -> String {
        let client = client(n, None);
        let form = encoded(&[
            ("username", &client.username),
            ("password", &client.password.0),
        ]);
        let mut request = post("auth/login", "", form);
        let peer = std::net::SocketAddr::from((ip, 1));
        let peer = axum::extract::ConnectInfo(peer);
        request.extensions_mut().insert(peer);
        let answer = self.send(request).await;
        let cookie = answer.headers[header::SET_COOKIE].to_str().unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    pub(crate) async fn get(&self, sid: &str, call: &str) -> Answer {
        let request = Request::get(format!("/qbittorrent/api/v2/{call}"))
            .header(header::COOKIE, sid)
            .body(Body::empty());
        self.send(request.unwrap()).await
    }

    pub(crate) async fn post(&self, sid: &str, call: &str, fields: &[(&str, &str)]) -> Answer {
        self.send(post(call, sid, encoded(fields))).await
    }

    pub(crate) async fn add_file(
        &self,
        sid: &str,
        torrent: &[u8],
        fields: &[(&str, &str)],
    ) -> Answer {
        self.send(upload(sid, torrent, fields)).await
    }

    pub(crate) async fn rows(&self, sid: &str) -> Vec<Value> {
        let answer = self.get(sid, "torrents/info?category=tv").await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        serde_json::from_str(&answer.body).unwrap()
    }

    /// The only row of a client, once `done` accepts it.
    pub(crate) async fn row(&self, sid: &str, done: impl Fn(&Value) -> bool) -> Value {
        let found = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let rows = self.rows(sid).await;
                assert_eq!(rows.len(), 1, "{rows:?}");
                if done(&rows[0]) {
                    break rows[0].clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        found.await.expect("the row gets there")
    }

    pub(crate) async fn history(&self) -> Vec<(String, bool)> {
        let all = infinidysk_db::torrents::TorrentQuery {
            list: infinidysk_db::torrents::TorrentList::Finished,
            limit: 100,
            ..Default::default()
        };
        let (jobs, _) = self.db.torrent_page(&all).await.unwrap();
        jobs.into_iter()
            .map(|job| (job.last_error.unwrap_or_default(), job.client_visible))
            .collect()
    }
}

fn encoded(fields: &[(&str, &str)]) -> (String, Vec<u8>) {
    let body = reqwest::Url::parse_with_params("http://x", fields).unwrap();
    let body = body.query().unwrap_or_default().as_bytes().to_vec();
    ("application/x-www-form-urlencoded".to_owned(), body)
}

fn post(call: &str, sid: &str, (kind, body): (String, Vec<u8>)) -> Request {
    Request::post(format!("/qbittorrent/api/v2/{call}"))
        .header(header::COOKIE, sid)
        .header(header::CONTENT_TYPE, kind)
        .body(Body::from(body))
        .unwrap()
}

/// An add as the apps send it.
fn upload(sid: &str, torrent: &[u8], fields: &[(&str, &str)]) -> Request {
    let mut body = Vec::new();
    for (name, value) in fields {
        let part =
            format!("--edge\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
        body.extend(part.into_bytes());
    }
    body.extend(
        b"--edge\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"a.torrent\"\r\n\
          Content-Type: application/x-bittorrent\r\n\r\n",
    );
    body.extend(torrent);
    body.extend(b"\r\n--edge--\r\n");
    let kind = "multipart/form-data; boundary=\"edge\"".to_owned();
    post("torrents/add", sid, (kind, body))
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_traced_calls_exist_and_each_needs_a_login() {
    let rig = Rig::new().await;
    let sid = rig.session(1).await;
    for (method, path) in [
        ("GET", "/qbittorrent"),
        ("GET", "/qbittorrent/"),
        ("GET", "/qbittorrent/api"),
        ("GET", "/qbittorrent/api/v2/app/version"),
        ("GET", "/qbittorrent/api/v2/auth/login"),
        ("GET", "/qbittorrent/api/v2/torrents/files"),
        ("GET", "/qbittorrent/api/v2/torrents/delete"),
        ("HEAD", "/qbittorrent/api/v2/torrents/info"),
        ("POST", "/qbittorrent/api/v2/torrents/info"),
        ("POST", "/qbittorrent/api/v2/torrents/setShareLimits"),
        ("POST", "/qbittorrent/api/v2/torrents/pause"),
        ("GET", "/qbittorrent/x/api/v2/torrents/info"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &sid)
            .body(Body::empty());
        let answer = rig.send(request.unwrap()).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    for call in ["app/webapiVersion", "torrents/info", "torrents/categories"] {
        for sid in ["", "SID=", "SID=0123456789abcdef0123456789abcdef"] {
            assert_eq!(rig.get(sid, call).await.status, StatusCode::FORBIDDEN);
        }
        assert_eq!(rig.get(&sid, call).await.status, StatusCode::OK);
    }
    for (username, password) in [("user 1", "placeholder-2"), ("user 1", ""), ("", "")] {
        let answer = rig.log_in(username, password).await;
        assert_eq!((answer.status, &*answer.body), (StatusCode::OK, REFUSED));
        assert!(!answer.headers.contains_key(header::SET_COOKIE));
    }
    // A login that is blocked by now looks like a wrong one, so nobody learns which names exist.
    for username in ["user 2", "nobody"] {
        for _ in 0..8 {
            let answer = rig.log_in(username, "wrong").await;
            assert_eq!((answer.status, &*answer.body), (StatusCode::OK, REFUSED));
        }
    }
    let right = rig.log_in("user 2", "placeholder-2").await;
    assert_eq!((right.status, &*right.body), (StatusCode::OK, REFUSED));
    assert_eq!(rig.get(&sid, "app/webapiVersion").await.body, API_VERSION);
    let preferences = rig.get(&sid, "app/preferences").await.json();
    assert_eq!(preferences["save_path"], "/mnt/completed-symlinks");
    assert_eq!(preferences["dht"], true);
    assert_eq!(preferences["max_ratio_enabled"], false);
    assert_eq!(preferences["max_ratio_act"], 0);

    // The state of the account is no reason to turn an app away.
    let account = rig.accounts.get(ACCOUNT).unwrap();
    account.suspend(Suspension::Unauthorized);
    let sid = rig.session(1).await;
    assert_eq!(rig.rows(&sid).await, [] as [Value; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cached_torrent_goes_from_the_add_to_the_delete() {
    let rig = Rig::new().await;
    let (one, two) = (rig.session(1).await, rig.session(2).await);
    let pack = Pack::builder("Pack").file("Part One.mkv", 900_000).build();
    rig.fake.hold(&pack, Supply::Cached);

    // The app makes its category first and looks for the folder.
    assert_eq!(rig.get(&one, "torrents/categories").await.json(), json!({}));
    let made = rig
        .post(&one, "torrents/createCategory", &[("category", "tv")])
        .await;
    assert_eq!(made.status, StatusCode::OK);
    let categories = rig.get(&one, "torrents/categories").await.json();
    let folder = "/mnt/completed-symlinks/tv";
    assert_eq!(
        categories,
        json!({ "tv": { "name": "tv", "savePath": folder } })
    );
    assert!(rig.db.item_by_path("/content/tv").await.unwrap().is_some());
    let others = rig.get(&two, "torrents/categories").await.json();
    assert_eq!(others, json!({}), "another login sees none of it");

    let added = rig
        .add_file(&one, pack.torrent(), &[("category", "tv")])
        .await;
    assert_eq!((added.status, &*added.body), (StatusCode::OK, "Ok."));
    let row = rig.row(&one, |row| row["state"] == "stoppedUP").await;
    assert_eq!(row["hash"], pack.hash());
    assert_eq!(row["save_path"], folder);
    assert_eq!(row["content_path"], format!("{folder}/Pack"));
    assert_eq!(row["progress"], 1.0);
    assert_eq!((&row["ratio"], &row["ratio_limit"]), (&json!(0), &json!(0)));
    // The same again is the same job.
    let again = rig
        .add_file(&one, pack.torrent(), &[("category", "tv")])
        .await;
    assert_eq!(again.body, "Ok.");
    assert_eq!(rig.rows(&one).await.len(), 1);

    let upper = pack.hash().to_uppercase();
    let properties = rig
        .get(&one, &format!("torrents/properties?hash={upper}"))
        .await;
    assert_eq!(properties.json()["save_path"], folder);

    // Another login can neither see nor change it.
    assert_eq!(rig.rows(&two).await, [] as [Value; 0]);
    let unseen = format!("torrents/properties?hash={}", pack.hash());
    assert_eq!(rig.get(&two, &unseen).await.status, StatusCode::NOT_FOUND);
    let delete = [("hashes", &*upper), ("deleteFiles", "true")];
    assert_eq!(
        rig.post(&two, "torrents/delete", &delete).await.status,
        StatusCode::OK,
        "what is not in its list is gone already"
    );
    assert_eq!(rig.rows(&one).await.len(), 1);

    // The two settings an app has for the priority of a torrent it just added.
    let hash = [("hashes", &*upper), ("value", "true")];
    for (call, status) in [
        ("torrents/setForceStart", StatusCode::OK),
        ("torrents/topPrio", StatusCode::CONFLICT),
    ] {
        assert_eq!(rig.post(&one, call, &hash).await.status, status);
        assert_eq!(
            rig.post("", call, &hash).await.status,
            StatusCode::FORBIDDEN
        );
    }

    // With a category for imported torrents the app moves the row and deletes it at once.
    let moved = [("hashes", &*upper), ("category", "imported")];
    let refused = rig.post(&one, "torrents/setCategory", &moved).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    rig.post(&one, "torrents/createCategory", &[("category", "imported")])
        .await;
    let moved = rig.post(&one, "torrents/setCategory", &moved).await;
    assert_eq!(moved.status, StatusCode::OK);
    assert_eq!(rig.rows(&one).await, [] as [Value; 0]);
    let all = rig.get(&one, "torrents/info").await.json();
    assert_eq!(all[0]["category"], "imported");
    assert_eq!(all[0]["save_path"], folder, "its files stay where they are");
    // The app would wait for this one in `tv`, where it is not.
    let elsewhere = rig
        .add_file(&one, pack.torrent(), &[("category", "tv")])
        .await;
    assert_eq!(
        (elsewhere.status, &*elsewhere.body),
        (StatusCode::OK, REFUSED)
    );
    let (reason, seen) = rig.history().await.remove(0);
    assert!(reason.contains("in another category") && !seen, "{reason}");
    // A category that is listed can be used, also one that only another torrent has.
    let other = Pack::single("Part Two.mkv", 50_000);
    rig.fake.hold(&other, Supply::Cached);
    let added = rig
        .add_file(&one, other.torrent(), &[("category", "only its own")])
        .await;
    assert_eq!(added.body, "Ok.");
    let listed = rig.get(&one, "torrents/categories").await.json();
    assert!(listed["only its own"].is_object(), "{listed}");
    let moved = [("hashes", &*upper), ("category", "only its own")];
    let moved = rig.post(&one, "torrents/setCategory", &moved).await;
    assert_eq!(moved.status, StatusCode::OK);
    rig.post(&one, "torrents/delete", &[("hashes", other.hash())])
        .await;
    for _ in 0..2 {
        let deleted = rig.post(&one, "torrents/delete", &delete).await;
        assert_eq!(deleted.status, StatusCode::OK);
    }
    assert_eq!(rig.get(&one, "torrents/info").await.json(), json!([]));
    let file = rig.db.item_by_path("/content/tv/Pack/Part One.mkv").await;
    assert!(file.unwrap().is_some(), "a delete takes only the row");

    let bad = rig.get(&one, "torrents/info?filter=completed").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let all = [("hashes", "all"), ("deleteFiles", "true")];
    let bad = rig.post(&one, "torrents/delete", &all).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

/// Every refusal is `Fails.` with 200, stays on no list of the app and is kept with its
/// reason for a person.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_lets_the_app_take_another_release_and_keeps_the_reason() {
    let rig = Rig::new().await;
    let sid = rig.session(1).await;
    let pack = |n: u32| Pack::single(&format!("Part {n}.mkv"), 50_000);
    let missing = pack(1);
    rig.fake.hold(&missing, Supply::Download { rate: 1_000 });
    let tv = ("category", "tv");
    let expect = async |answer: Answer, kept: usize, reason: &str| {
        assert_eq!((answer.status, &*answer.body), (StatusCode::OK, REFUSED));
        assert_eq!(rig.rows(&sid).await, [] as [Value; 0]);
        let history = rig.history().await;
        assert_eq!(history.len(), kept, "{history:?}");
        assert!(
            history
                .iter()
                .any(|(why, seen)| why.contains(reason) && !seen),
            "{reason}: {history:?}"
        );
    };
    let answer = rig.add_file(&sid, missing.torrent(), &[tv]).await;
    expect(answer, 1, "does not have this torrent ready").await;
    assert_eq!(rig.fake.downloads_started(), [] as [&str; 0]);

    for (n, (field, reason)) in [
        (("ratioLimit", "1.5"), "never seeds"),
        (("seedingTimeLimit", "60"), "never seeds"),
        (("stopped", "true"), "Initial State"),
        (("savepath", "/elsewhere"), "another folder"),
    ]
    .into_iter()
    .enumerate()
    {
        let calls = rig.fake.log().len();
        let pack = pack(10 + u32::try_from(n).unwrap());
        rig.fake.hold(&pack, Supply::Cached);
        let answer = rig.add_file(&sid, pack.torrent(), &[tv, field]).await;
        expect(answer, 2 + n, reason).await;
        assert_eq!(rig.fake.log().len(), calls, "the service was not asked");
    }
    // Limits an app sends for "none" are no obligation.
    let free = pack(20);
    rig.fake.hold(&free, Supply::Cached);
    let none = [tv, ("ratioLimit", "-2"), ("seedingTimeLimit", "0")];
    let answer = rig.add_file(&sid, free.torrent(), &none).await;
    assert_eq!(answer.body, "Ok.");
    rig.row(&sid, |row| row["state"] == "stoppedUP").await;
    let hash = [("hashes", free.hash())];
    rig.post(&sid, "torrents/delete", &hash).await;

    // What is no torrent has no name to keep.
    for (field, value) in [
        ("urls", "https://indexer.example/a.torrent"),
        ("urls", "magnet:?dn=x"),
        ("urls", ""),
        ("category", "tv"),
    ] {
        let answer = rig.post(&sid, "torrents/add", &[(field, value)]).await;
        assert_eq!((answer.status, &*answer.body), (StatusCode::OK, REFUSED));
    }
    let long = ("category", &*"x".repeat(MAX_CATEGORY + 1));
    let answer = rig.add_file(&sid, pack(21).torrent(), &[long]).await;
    assert_eq!(answer.body, REFUSED);
    let answer = rig.add_file(&sid, b"not a torrent", &[tv]).await;
    assert_eq!(answer.body, REFUSED);
    let answer = rig.add_file(&sid, &vec![b'x'; MAX_ADD + 1], &[tv]).await;
    assert_eq!((answer.status, &*answer.body), (StatusCode::OK, REFUSED));

    // Without an account or a choice, and with a suspended account.
    let before = rig.history().await.len();
    let mut settings = rig.config.read().await.settings().clone();
    settings.torrents.clients[0].downloads = None;
    rig.config.write().await.save(settings).await.unwrap();
    let answer = rig.add_file(&sid, pack(30).torrent(), &[tv]).await;
    expect(answer, before + 1, "Choose in the settings").await;
    let account = rig.accounts.get(ACCOUNT).unwrap();
    account.suspend(Suspension::Plan);
    let two = rig.session(2).await;
    let answer = rig.add_file(&two, pack(31).torrent(), &[tv]).await;
    assert_eq!((answer.status, &*answer.body), (StatusCode::OK, REFUSED));
    assert_eq!(rig.rows(&two).await, [] as [Value; 0]);
}

/// The client is still offered a torrent that failed. An app that adds it again would wait
/// for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_torrent_is_not_added_again() {
    let rig = Rig::new().await;
    let sid = rig.session(1).await;
    let pack = Pack::single("Part.mkv", 50_000);
    rig.fake.hold(&pack, Supply::Cached);
    let tv = [("category", "tv")];
    assert_eq!(rig.add_file(&sid, pack.torrent(), &tv).await.body, "Ok.");
    rig.row(&sid, |row| row["state"] == "stoppedUP").await;
    let failed = "UPDATE torrent_jobs SET state = 7";
    let url = format!("sqlite:{}", rig.dir.path().join("db.sqlite").display());
    let raw = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query(failed).execute(&raw).await.unwrap();
    raw.close().await;
    let again = rig.add_file(&sid, pack.torrent(), &tv).await;
    assert_eq!((again.status, &*again.body), (StatusCode::OK, REFUSED));
    let history = rig.history().await;
    let kept = history
        .iter()
        .any(|(why, seen)| why.contains("has failed") && !seen);
    assert!(kept, "{history:?}");
}

/// The same with one that finished, when its files were deleted since, with or without the folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_lost_its_files_is_not_added_again() {
    let rig = Rig::new().await;
    let sid = rig.session(1).await;
    let pack = Pack::season("Pack", 2, 50_000);
    rig.fake.hold(&pack, Supply::Cached);
    let tv = [("category", "tv")];
    assert_eq!(rig.add_file(&sid, pack.torrent(), &tv).await.body, "Ok.");
    rig.row(&sid, |row| row["state"] == "stoppedUP").await;
    let tv_folder = rig.db.item_by_path("/content/tv").await.unwrap().unwrap();
    let folder = rig.db.children(tv_folder.id).await.unwrap().remove(0);
    let files = rig.db.children(folder.id).await.unwrap();
    let last = files.len() - 1;
    for (n, item) in files.iter().chain([&folder]).enumerate() {
        rig.db.delete_item(item.id).await.unwrap();
        let again = rig.add_file(&sid, pack.torrent(), &tv).await;
        assert_eq!(again.status, StatusCode::OK);
        let answer = if n < last { "Ok." } else { REFUSED };
        assert_eq!(again.body, answer, "{n} of {}", files.len());
    }
    let history = rig.history().await;
    let kept = history
        .iter()
        .any(|(why, seen)| why.contains("lost its files") && !seen);
    assert!(kept, "{history:?}");
}

/// An app that gave up has taken another release already.
#[tokio::test(flavor = "multi_thread")]
async fn a_grab_whose_app_hung_up_is_cancelled() {
    let rig = Rig::new().await;
    let sid = rig.session(2).await;
    let pack = Pack::single("Part.mkv", 50_000);
    rig.fake.hold(&pack, Supply::Download { rate: 100 });
    rig.fake.fault(
        Call::Add,
        infinidysk_testkit::debrid::When::Once,
        infinidysk_testkit::debrid::ApiFault::Slow(700),
    );
    let add = upload(&sid, pack.torrent(), &[("category", "tv")]);
    let sent = rig.app.clone().oneshot(add);
    let gone = tokio::time::timeout(Duration::from_millis(300), sent).await;
    assert!(gone.is_err(), "the app stops waiting first");
    assert_eq!(rig.rows(&sid).await.len(), 1);
    let cancelled = tokio::time::timeout(Duration::from_secs(10), async {
        while !rig.rows(&sid).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    cancelled.await.expect("nobody waits for this torrent");
}

/// Unless the app sent the torrent again meanwhile, and was told yes the second time.
#[tokio::test(flavor = "multi_thread")]
async fn a_grab_that_was_sent_again_survives_the_first_hang_up() {
    let rig = Rig::new().await;
    let sid = rig.session(2).await;
    let pack = Pack::single("Part.mkv", 50_000);
    rig.fake.hold(&pack, Supply::Download { rate: 100 });
    rig.fake.fault(
        Call::Add,
        infinidysk_testkit::debrid::When::Once,
        infinidysk_testkit::debrid::ApiFault::Slow(700),
    );
    let add = || upload(&sid, pack.torrent(), &[("category", "tv")]);
    let sent = rig.app.clone().oneshot(add());
    let gone = tokio::time::timeout(Duration::from_millis(300), sent).await;
    assert!(gone.is_err(), "the app stops waiting first");
    let again = rig.send(add()).await;
    assert_eq!((again.status, &*again.body), (StatusCode::OK, "Ok."));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.rows(&sid).await.len(), 1, "the app waits for it");
}

/// The apps ask for `Connection: close` on every call. Unless the answer repeats it, they use
/// the closed connection once more and lose a grab.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_repeats_connection_close() {
    let rig = Rig::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = rig.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let ask = async |request: String| {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer.to_ascii_lowercase()
    };
    let head = "HTTP/1.1\r\nHost: x\r\nConnection: close\r\n";
    let login = "username=user+1&password=placeholder-1";
    let kind = "Content-Type: application/x-www-form-urlencoded";
    let path = "/qbittorrent/api/v2";
    let length = login.len();
    for request in [
        format!("GET {path}/torrents/info {head}\r\n"),
        format!("GET {path}/nothing {head}\r\n"),
        format!("POST {path}/auth/login {head}{kind}\r\nContent-Length: {length}\r\n\r\n{login}"),
    ] {
        let answer = ask(request).await;
        assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_state_is_shown_as_the_apps_read_it() {
    let rig = Rig::new().await;
    // Paused as a whole, so the job stays as it is stored.
    rig.torrents.set_paused(true).await.unwrap();
    let sid = rig.session(2).await;
    let pack = Pack::single("Part.mkv", 50_000);
    let magnet = pack.magnet();
    let added = rig
        .post(
            &sid,
            "torrents/add",
            &[("urls", &magnet), ("category", "tv")],
        )
        .await;
    assert_eq!(added.body, "Ok.");
    let row = rig.row(&sid, |_| true).await;
    assert_eq!(row["state"], "stoppedDL");
    let job = rig.db.client_torrents(Uuid::from_u128(2)).await.unwrap();
    let mut job = job[0].clone();
    (job.total_bytes, job.done_bytes) = (1_000, 250);
    let now = job.created_at + 10_000;
    for (state, name, shown, left) in [
        (TorrentState::Submitted, "downloading", 0.25, 30),
        (TorrentState::Adding, "downloading", 0.25, 30),
        (TorrentState::Resolving, "downloading", 0.25, 30),
        (TorrentState::Downloading, "downloading", 0.25, 30),
        (TorrentState::Verifying, "checkingDL", 1.0, CHECKING_ETA),
        (TorrentState::Publishing, "checkingDL", 1.0, CHECKING_ETA),
        (TorrentState::Completed, "stoppedUP", 1.0, NO_ETA),
        (TorrentState::Failed, "error", 0.25, NO_ETA),
    ] {
        job.state = state;
        assert_eq!(shown_state(&job, false), name, "{state:?}");
        let held = if state.is_active() { "stoppedDL" } else { name };
        assert_eq!(shown_state(&job, true), held, "{state:?}");
        assert!((progress(&job) - shown).abs() < 1e-9, "{state:?}");
        assert_eq!(eta(&job, name, 0, now), left, "{state:?}");
    }
    job.state = TorrentState::Downloading;
    assert_eq!(eta(&job, DOWNLOADING, 100, now), 7);
    assert_eq!(eta(&job, DOWNLOADING, u64::MAX, now), 1);
    (job.total_bytes, job.done_bytes) = (0, 0);
    assert_eq!(eta(&job, DOWNLOADING, 0, now), UNKNOWN_ETA);
    assert!(progress(&job).abs() < f64::EPSILON);

    // The two paths never are the same.
    assert_eq!(
        paths(&job, "/mnt/done"),
        ("/mnt/done/tv".to_owned(), String::new())
    );
    job.storage = Some("/old/root/tv/Pack/".to_owned());
    let (save, content) = paths(&job, "/mnt/done");
    assert_eq!((&*save, &*content), ("/old/root/tv", "/old/root/tv/Pack"));
    drop(rig.dir);
}
