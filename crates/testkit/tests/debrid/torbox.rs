//! The simulated `TorBox` against its document.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use infinidysk_testkit::debrid::{
    ApiFault, Call, FakeDebrid, ListChange, Options, Pack, RepeatAdd, Shape, Stage, Supply, When,
    WhenFull,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::{Client, files, reply};

const LIST: &str = "/v1/api/torrents/mylist?bypass_cache=true";
const NONE: [String; 0] = [];

fn pack() -> Pack {
    Pack::season("placeholder-pack", 2, 50_000)
}

fn ids(list: &Value) -> Vec<String> {
    let items = list["data"].as_array().unwrap();
    items.iter().map(|item| item["id"].to_string()).collect()
}

#[tokio::test]
async fn a_strict_add_starts_nothing() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Download { rate: 1_000 });
    let magnet = pack.magnet();
    let strict: [(&str, &[u8]); 2] = [
        ("magnet", magnet.as_bytes()),
        ("add_only_if_cached", b"true"),
    ];
    let (status, body) = client.create(&strict).await.unwrap();
    assert_eq!(
        (status, &body["error"]),
        (404, &json!("DOWNLOAD_NOT_CACHED"))
    );
    assert_eq!(
        (service.created(), service.downloads_started()),
        (NONE.into(), NONE.into())
    );
    // It would start a download at the real service. Nobody here may send it.
    let queued = [strict[0], strict[1], ("as_queued", b"true")];
    assert_eq!(client.create(&queued).await.unwrap().0, 501);
    // Nobody can have the content of a magnet that nobody knows.
    let mut options = Options::torbox();
    options.unknown = Supply::Cached;
    let service = FakeDebrid::start(options).await.unwrap();
    let answer = Client::new(&service).create(&strict).await.unwrap();
    assert_eq!(answer.0, 404);
    // Neither does an item of the user that is not complete.
    let service = FakeDebrid::torbox().await.unwrap();
    service.users_item(&pack, Stage::Downloading);
    let answer = Client::new(&service).create(&strict).await.unwrap();
    assert_eq!(answer.0, 404);
}

#[tokio::test]
async fn an_add_waits_or_is_refused_while_all_slots_are_taken() {
    let mut options = Options::torbox();
    options.active_limit = 1;
    options.timings.appear = Duration::from_hours(1);
    let service = FakeDebrid::start(options.clone()).await.unwrap();
    let client = Client::new(&service);
    let packs = [Pack::single("a.mkv", 1_000), Pack::single("b.mkv", 1_000)];
    let [first, second] = &packs;
    let add = async |client: &Client<'_>, pack: &Pack, seed: &str| {
        let fields = [("file", pack.torrent()), ("seed", seed.as_bytes())];
        client.create(&fields).await.unwrap()
    };
    for pack in &packs {
        service.hold(pack, Supply::Download { rate: 1_000 });
    }
    add(&client, first, "1").await;
    let (status, body) = add(&client, second, "3").await;
    assert_eq!((status, body.get("error")), (200, None));
    assert!(body["data"]["queued_id"].is_u64() && body["data"].get("torrent_id").is_none());
    assert_eq!(service.downloads_started(), [first.hash(), second.hash()]);
    let (_, list) = client.get("/v1/api/queued/getqueued").await;
    assert_eq!(list["data"][0]["hash"], second.hash());
    assert_eq!(add(&client, second, "3").await.1["error"], "DIFF_ISSUE");

    // The first one seeds, so it keeps its slot until it ends after 30 days.
    let state = async |position: usize| {
        let item = client.item(&service.items()[position].id).await;
        let word = item["download_state"].as_str().unwrap().to_owned();
        let present = item["download_present"] == true;
        (
            word,
            item["active"] == true,
            item["seed_torrent"] == true,
            present,
        )
    };
    service.advance(Duration::from_hours(4));
    assert_eq!(service.items().len(), 1);
    assert_eq!(state(0).await, ("uploading".to_owned(), true, true, true));
    service.advance(Duration::from_hours(30 * 24));
    assert_eq!(state(1).await.0, "expired");
    // What leaves the queue is a new item, which the API knows at once.
    let second_id = service.items()[0].id.clone();
    assert!(service.created().contains(&second_id));
    service.advance(Duration::from_secs(20));
    let complete = ("stalled (no seeds)".to_owned(), false, false, true);
    assert_eq!(state(0).await, complete);
    let (status, body) = client.get("/v1/api/queued/getqueued").await;
    assert_eq!((status, &body["success"]), (404, &json!(true)));
    let (status, body) = client.get("/v1/api/torrents/getqueued").await;
    assert_eq!((status, &body["error"]), (410, &json!("DEPRECATED")));

    options.when_full = WhenFull::Refuse;
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    service.hold(first, Supply::NoMetadata);
    add(&client, first, "3").await;
    let (status, body) = add(&client, second, "3").await;
    assert_eq!((status, &body["error"]), (429, &json!("ACTIVE_LIMIT")));
    let data = json!({ "active_limit": 1, "current_active_downloads": 1 });
    assert_eq!(body["data"], data);
}

#[tokio::test]
async fn a_download_goes_back_and_forth_before_its_files_are_there() {
    let mut options = Options::torbox();
    options.timings.keep = Duration::MAX;
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = Pack::single("placeholder-file.mkv", 1_000_000);
    service.hold(&pack, Supply::Download { rate: 10_000 });
    let magnet = pack.magnet();
    let fields: [(&str, &[u8]); 2] = [("magnet", magnet.as_bytes()), ("details", b"true")];
    let (status, body) = client.create(&fields).await.unwrap();
    assert_eq!((status, &body["data"]["details"]), (200, &Value::Null));
    let id = body["data"]["torrent_id"].to_string();
    assert_eq!(service.downloads_started(), [pack.hash()]);
    let seen = async |seconds: u64| {
        service.advance(Duration::from_secs(seconds));
        let item = client.item(&id).await;
        let word = item["download_state"].as_str().unwrap().to_owned();
        (word, item["progress"].as_f64().unwrap(), item)
    };

    let (word, progress, item) = seen(50).await;
    assert!(
        word == "downloading" && (0.45..0.55).contains(&progress),
        "{word} {progress}"
    );
    assert_eq!(
        (&item["files"], &item["download_finished"]),
        (&Value::Null, &json!(false))
    );
    for (seconds, expected, done) in [
        (51, "processing", 1.0),
        (4, "downloading", 0.99),
        (3, "uploading (no peers)", 1.0),
    ] {
        let (word, progress, item) = seen(seconds).await;
        assert_eq!((word.as_str(), progress), (expected, done));
        assert_eq!(
            (&item["files"], &item["download_present"]),
            (&Value::Null, &json!(false))
        );
        assert_eq!(item["download_finished"], true);
        let (status, body) = client.link(&id, 0).await;
        assert_eq!(
            (status, &body["error"]),
            (404, &json!("DOWNLOAD_NOT_CACHED"))
        );
    }

    let (word, _, item) = seen(5).await;
    assert_eq!(
        (word.as_str(), &item["cached"]),
        ("uploading", &json!(true))
    );
    assert_eq!(item["expires_at"], Value::Null, "nothing expires");
    let file = &item["files"][0];
    assert_eq!(file["name"], "placeholder-file.mkv/placeholder-file.mkv");
    assert_eq!(file["hash"], pack.hash(), "it says nothing about the file");
    let read = client.read(&client.url(&id, 0).await, 0..9).await;
    assert!(pack.matches(0, 0, &read.bytes));
    // From now on everybody can have it.
    let path = format!("/v1/api/torrents/checkcached?hash={}", pack.hash());
    assert!(client.get(&path).await.1["data"][pack.hash()].is_object());
}

#[tokio::test]
async fn slow_and_failed_downloads_never_become_ready() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    for (supply, state) in [
        (
            Supply::Stalls {
                rate: 1_000,
                at: 10_000,
            },
            "stalled (no seeds)",
        ),
        (Supply::NoMetadata, "checking"),
        (
            Supply::Fails {
                rate: 1_000,
                at: 10_000,
                state: "failed (uploading)".to_owned(),
            },
            "failed (uploading)",
        ),
    ] {
        let pack = Pack::builder("placeholder-pack")
            .file(state, 500_000)
            .build();
        service.hold(&pack, supply);
        let magnet = pack.magnet();
        let (_, body) = client
            .create(&[("magnet", magnet.as_bytes())])
            .await
            .unwrap();
        let id = body["data"]["torrent_id"].to_string();
        service.advance(Duration::from_hours(100));
        let item = client.item(&id).await;
        assert_eq!(item["download_state"], state);
        assert_eq!(item["files"], Value::Null);
        // Measured: a magnet without its files has a size of -1 and the hash as its name.
        let unknown = state == "checking";
        assert_eq!(
            (item["size"] == -1, item["name"] == pack.hash()),
            (unknown, unknown)
        );
    }
    // Nobody told the service about this one. Its torrent file says what is in it.
    let unknown = Pack::single("placeholder-file.mkv", 700);
    let (_, body) = client.create(&[("file", unknown.torrent())]).await.unwrap();
    let item = client.item(&body["data"]["torrent_id"].to_string()).await;
    assert_eq!(
        (&item["download_state"], &item["size"]),
        (&json!("stalled (no seeds)"), &json!(700))
    );
}

#[tokio::test]
async fn checkcached_can_be_an_hour_out_of_date() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let (known, other) = (pack(), Pack::single("placeholder-file.mkv", 5));
    service.hold(&known, Supply::Cached);
    let path = format!(
        "/v1/api/torrents/checkcached?list_files=true&hash={},{}",
        known.hash().to_uppercase(),
        other.hash()
    );
    let hit = async || {
        let (status, body) = client.get(&path).await;
        assert_eq!(status, 200);
        assert!(body["data"].get(other.hash()).is_none());
        body["data"].get(known.hash()).cloned()
    };
    let files = hit().await.unwrap()["files"].as_array().unwrap().len();
    assert_eq!(files, known.visible().count());
    service.hold(&known, Supply::NoMetadata);
    service.advance(Duration::from_mins(59));
    assert!(hit().await.is_some(), "the answer is kept for an hour");
    service.advance(Duration::from_mins(1));
    assert!(hit().await.is_none());
    service.claim_cached(&known, true);
    assert!(hit().await.is_some());
    let fields: [(&str, &[u8]); 2] = [("file", known.torrent()), ("add_only_if_cached", b"1")];
    assert_eq!(client.create(&fields).await.unwrap().0, 404);

    let (_, list) = client.get(&format!("{path}&format=list")).await;
    assert_eq!(list["data"][0]["hash"], known.hash());
    let (status, body) = client.get(&format!("{path}&format=xml")).await;
    assert_eq!((status, &body["error"]), (400, &json!("INVALID_OPTION")));
}

#[tokio::test]
async fn lists_page_age_and_change() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let (status, body) = client.get(LIST).await;
    assert_eq!(
        (status, &body["success"], &body["data"]),
        (404, &json!(true), &Value::Null)
    );
    let added: Vec<String> = (0..5)
        .map(|n| Pack::single(&format!("placeholder-{n}.mkv"), 5))
        .map(|pack| service.users_item(&pack, Stage::Ready))
        .collect();
    let newest_first: Vec<String> = added.iter().rev().cloned().collect();
    let page = async |offset: usize| {
        let (status, body) = client.get(&format!("{LIST}&limit=2&offset={offset}")).await;
        assert_eq!(status, 200);
        ids(&body)
    };
    assert_eq!(page(0).await, newest_first[..2]);
    assert_eq!(page(4).await, newest_first[4..]);
    assert_eq!(page(9).await, NONE);

    // An item leaves between two pages, so the next offset skips one.
    service.change_list_after(1, ListChange::RemoveFirst);
    assert_eq!(page(0).await, newest_first[..2]);
    assert_eq!(page(2).await, newest_first[3..]);

    // The list misses an item that its own page still has.
    service.hide_from_list(&newest_first[2], true);
    assert!(!page(0).await.contains(&newest_first[2]));
    assert!(client.item(&newest_first[2]).await.is_object());
    service.remove_item(&newest_first[2]);
    let path = format!(
        "/v1/api/torrents/myitem?bypass_cache=true&id={}",
        newest_first[2]
    );
    let (status, body) = client.get(&path).await;
    assert_eq!((status, &body["success"]), (404, &json!(true)));

    let (status, body) = client.get(&format!("{LIST}&limit=x")).await;
    assert_eq!((status, &body["error"]), (422, &json!("VALIDATION_ERROR")));
    let (status, _) = client.get(&format!("{LIST}&tag=x")).await;
    assert_eq!(
        status, 501,
        "a filter we ignore must not pass for one that works"
    );
}

#[tokio::test]
async fn an_answer_without_bypass_cache_can_be_ten_minutes_old() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = Pack::single("placeholder-file.mkv", 1_000_000);
    service.hold(&pack, Supply::Download { rate: 1_000 });
    let count = async |bypass: bool| {
        let path = format!("/v1/api/torrents/mylist?bypass_cache={bypass}");
        let (_, body) = client.get(&path).await;
        let done = body["data"][0]["total_downloaded"].as_u64().unwrap();
        (body["data"].as_array().unwrap().len(), done / 100_000)
    };
    let other = service.users_item(&Pack::single("placeholder-other.mkv", 5), Stage::Ready);
    assert_eq!(count(false).await, (1, 0));
    // No add, no progress, no delete and no read by a better client refreshes it.
    client.create(&[("file", pack.torrent())]).await.unwrap();
    service.advance(Duration::from_secs(300));
    assert_eq!(count(true).await, (2, 3));
    service.remove_item(&other);
    service.advance(Duration::from_secs(200));
    assert_eq!((count(true).await, count(false).await), ((1, 5), (1, 0)));
    service.advance(Duration::from_secs(100));
    assert_eq!(count(false).await, (1, 6));
}

#[tokio::test]
async fn names_can_have_no_top_folder_and_padding_can_be_listed() {
    let mut options = Options::torbox();
    options.top_folder = false;
    options.lists_padding = true;
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let item = client.item(&client.add(&pack).await).await;
    let all = files(&item);
    assert_eq!(all.len(), pack.files().len());
    assert_eq!(all[0]["name"], "Season 01/episode-01.mkv");
    assert_eq!(all[1]["name"], pack.files()[1].joined());
    // A position is never an id, not even in a small pack.
    let small = Pack::builder("placeholder-pack")
        .file("a.mkv", 5)
        .file("b.mkv", 5);
    let small = service.users_item(&small.build(), Stage::Ready);
    for item in [item, client.item(&small).await] {
        for (position, file) in item["files"].as_array().unwrap().iter().enumerate() {
            assert_ne!(file["id"], position);
        }
    }
}

#[tokio::test]
async fn a_new_item_is_unknown_at_first() {
    let mut options = Options::torbox();
    options.timings.appear = Duration::from_mins(1);
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let (_, body) = client.create(&[("file", pack.torrent())]).await.unwrap();
    let id = body["data"]["torrent_id"].to_string();
    let page = format!("/v1/api/torrents/myitem?bypass_cache=true&id={id}");
    assert_eq!(
        (client.get(LIST).await.0, client.get(&page).await.0),
        (404, 404)
    );
    service.advance(Duration::from_mins(1));
    assert_eq!(client.get(&page).await.0, 200);
    assert_eq!(ids(&client.get(LIST).await.1), [id]);
}

#[tokio::test]
async fn a_lost_reply_is_not_a_lost_change() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let add: [(&str, &[u8]); 1] = [("file", pack.torrent())];
    service.fault(Call::Add, When::Once, ApiFault::NoWork);
    assert!(client.create(&add).await.is_err());
    assert_eq!(service.items(), []);
    service.fault(Call::Add, When::Once, ApiFault::LostReply);
    assert!(client.create(&add).await.is_err());
    assert_eq!(service.log().last().unwrap().status, None);
    let id = service.items()[0].id.clone();
    // The same add again returns the item that is there.
    assert_eq!(client.add(&pack).await, id);

    service.fault(Call::Control, When::Once, ApiFault::LostReply);
    let body = json!({ "torrent_id": id.parse::<u64>().unwrap(), "operation": "delete" });
    let path = "/v1/api/torrents/controltorrent";
    let request = client.request(Method::POST, path).json(&body);
    assert!(request.send().await.is_err());
    assert_eq!((service.items(), service.deleted()), (vec![], vec![id]));
    let (status, body) = client.post(path, body).await;
    assert_eq!((status, &body["error"]), (404, &json!("ITEM_NOT_FOUND")));
}

#[tokio::test]
async fn faults_replace_the_answer_and_then_end() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let me = "/v1/api/user/me";
    let get = async |fault: ApiFault| {
        service.fault(Call::User, When::Once, fault);
        client.get(me).await
    };
    let (status, body) = get(ApiFault::error("AUTH_UNAVAILABLE")).await;
    assert_eq!((status, &body["error"]), (503, &json!("AUTH_UNAVAILABLE")));
    assert_eq!(get(ApiFault::error("NO_SUCH_NAME")).await.0, 501);
    let (_, body) = get(ApiFault::error("COOLDOWN_LIMIT")).await;
    let date = |name: &str| body["data"][name].as_str().unwrap().to_owned();
    assert!(date("cooldown_until") > date("current_time"));
    let (status, body) = get(ApiFault::Status(502)).await;
    assert!(status == 502 && body.is_string());
    let (status, body) = get(ApiFault::Malformed).await;
    assert!(status == 200 && body.is_string(), "{body}");
    assert_eq!(get(ApiFault::Empty).await, (200, json!({})));
    service.fault(
        Call::User,
        When::Once,
        ApiFault::Throttled {
            retry_after: Some(9),
        },
    );
    let response = client.request(Method::GET, me).send().await.unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "9");
    assert_eq!(client.get(me).await.0, 200);
}

#[tokio::test]
async fn limits_say_when_to_come_back() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    let id = service.users_item(&pack, Stage::Ready);
    // Each path has its own hundred a minute.
    for _ in 0..100 {
        assert_eq!(client.link(&id, 0).await.0, 200);
    }
    let path = format!("/v1/api/torrents/requestdl?token=x&torrent_id={id}");
    let refused = client.request(Method::GET, &path).send().await.unwrap();
    let header = |name: &str| refused.headers()[name].to_str().unwrap().to_owned();
    let wait: u64 = header("retry-after").parse().unwrap();
    assert!((30..=60).contains(&wait), "{wait}");
    assert_eq!(header("x-ratelimit-remaining"), "0");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let reset: f64 = header("x-ratelimit-reset").parse().unwrap();
    assert!((reset - now.as_secs_f64() - Duration::from_secs(wait).as_secs_f64()).abs() < 5.0);
    let (status, body) = reply(refused).await;
    assert_eq!(
        (status, &body["error"]),
        (429, &json!("RATE_LIMIT_EXCEEDED"))
    );
    assert_eq!(client.get("/v1/api/user/me").await.0, 200);
    service.advance(Duration::from_secs(wait));
    assert_eq!(client.link(&id, 0).await.0, 200);

    // 60 uncached adds an hour, and a refused strict one counts. Cached ones do not.
    service.set_request_limit(1_000);
    for n in 0..60 {
        let new = Pack::single(&format!("placeholder-{n}.mkv"), 5);
        let strict: [(&str, &[u8]); 2] = [("file", new.torrent()), ("add_only_if_cached", b"true")];
        assert_eq!(client.create(&strict).await.unwrap().0, 404);
        client.create(&[("file", pack.torrent())]).await.unwrap();
    }
    let new = Pack::single("placeholder-60.mkv", 5);
    let refused = client.send(&[("file", new.torrent())]).await.unwrap();
    let headers = refused.headers().clone();
    assert_eq!(headers["x-ratelimit-limit"], "60");
    let wait: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((3_500..=3_600).contains(&wait), "{wait}");
    let (status, body) = reply(refused).await;
    assert_eq!((status, &body["detail"]), (429, &json!("60 per 1 hour")));
    // Waiting that long is enough, because it is rounded up.
    service.advance(Duration::from_secs(wait));
    assert_eq!(
        client.create(&[("file", new.torrent())]).await.unwrap().0,
        200
    );
    service.remove_item(&service.items()[0].id);
    assert_eq!(service.downloads_started(), [new.hash()]);
}

#[tokio::test]
async fn the_account_can_lose_its_token_plan_and_quota() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let id = client.add(&pack).await;

    service.set_quota_spent(true);
    let (status, body) = client.link(&id, 0).await;
    let error = json!("DAILY_BANDWIDTH_LIMIT_EXCEEDED");
    assert_eq!((status, &body["error"]), (429, &error));
    service.set_quota_spent(false);

    service.set_subscribed(false);
    let (status, body) = client.get(LIST).await;
    let error = json!("PLAN_RESTRICTED_FEATURE");
    assert_eq!((status, &body["error"]), (403, &error));
    assert_eq!(client.get("/v1/api/user/me").await.1["data"]["plan"], 0);
    service.set_subscribed(true);

    service.revoke_token();
    for (status, body) in [client.get(LIST).await, client.link(&id, 0).await] {
        assert_eq!((status, &body["error"]), (403, &json!("BAD_TOKEN")));
    }

    // Another user has another library. The first one finds theirs again.
    service.log_in("placeholder-second-token", 2);
    assert_eq!(client.get("/v1/api/user/me").await.1["data"]["id"], 2);
    assert_eq!((client.get(LIST).await.0, service.items()), (404, vec![]));
    let theirs = client.add(&pack).await;
    assert_ne!(theirs, id);
    service.log_in("placeholder-new-token", 1);
    assert_eq!(ids(&client.get(LIST).await.1), [id]);
}

#[tokio::test]
async fn large_packs_become_a_zip_unless_the_client_says_no() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let mut builder = Pack::builder("placeholder-pack");
    for n in 0..100 {
        builder = builder.file(&format!("file-{n}.txt"), 10);
    }
    let pack = builder.build();
    service.hold(&pack, Supply::Cached);
    let zipped = async |allow: &[u8]| {
        let fields: [(&str, &[u8]); 3] = [
            ("file", pack.torrent()),
            ("allow_zip", allow),
            ("add_only_if_cached", b"true"),
        ];
        let (_, body) = client.create(&fields).await.unwrap();
        let id = body["data"]["torrent_id"].to_string();
        let item = client.item(&id).await;
        service.remove_item(&id);
        (files(&item).len(), item["files"][0]["zipped"] == true)
    };
    assert_eq!(zipped(b"false").await, (100, false));
    assert_eq!(zipped(b"true").await, (1, true));
    // Measured: once there is a zip, everybody gets it, and `checkcached` denies the pack.
    assert_eq!(zipped(b"false").await, (1, true));
    let path = format!("/v1/api/torrents/checkcached?hash={}", pack.hash());
    assert_eq!(client.get(&path).await.1["data"], json!({}));
}

#[tokio::test]
async fn shapes_misrepresent_a_pack() {
    let file = |item: &Value, n: usize| {
        let file = &files(item)[n];
        (
            file["name"].as_str().unwrap_or("").to_owned(),
            file["size"].as_u64(),
        )
    };
    let pack = pack();
    let count = pack.visible().count();
    for shape in [
        Shape::FilesReversed,
        Shape::Renamed,
        Shape::Resized,
        Shape::FileMissing,
        Shape::FileExtra,
        Shape::Flattened,
        Shape::OtherHash,
        Shape::Zipped,
        Shape::Rar,
    ] {
        let service = FakeDebrid::torbox().await.unwrap();
        let client = Client::new(&service);
        service.hold(&pack, Supply::Cached);
        let id = service.users_item(&pack, Stage::Ready);
        let before = client.item(&id).await;
        service.shape(&pack, shape);
        // The item from before looks the same as a new one.
        let after = client.item(&service.users_item(&pack, Stage::Ready)).await;
        assert_eq!(files(&client.item(&id).await), files(&after));
        let files = after["files"].as_array().unwrap().len();
        match shape {
            Shape::FilesReversed => assert_eq!(file(&after, 0), file(&before, count - 1)),
            Shape::Renamed => {
                assert_ne!(file(&after, 0).0, file(&before, 0).0);
                assert_eq!(file(&after, 0).1, file(&before, 0).1);
            }
            Shape::Resized => assert_eq!(file(&after, 0).1, Some(49_999)),
            Shape::FileMissing => assert_eq!(files, count - 1),
            Shape::FileExtra => assert_eq!(files, count + 1),
            Shape::Flattened => {
                assert_eq!(file(&after, 0).0, "placeholder-pack/episode-01.mkv");
            }
            Shape::OtherHash => {
                assert_ne!(after["hash"], pack.hash());
                assert_eq!(after["alternative_hashes"], json!([pack.hash()]));
                assert_eq!(after["files"][0]["hash"], after["hash"]);
            }
            _ => {
                assert_eq!(files, 1);
                assert_eq!(after["files"][0]["zipped"], true);
                assert!(file(&after, 0).1.unwrap() > pack.size());
            }
        }
    }
}

#[tokio::test]
async fn users_items_are_watched() {
    let mut options = Options::torbox();
    options.repeat_add = RepeatAdd::NewItem;
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    let stages = [
        (Stage::Resolving, "checking"),
        (Stage::Downloading, "downloading"),
        (Stage::Stalled, "stalled (no seeds)"),
        (Stage::Ready, "cached"),
        (
            Stage::Failed("failed (uploading)".to_owned()),
            "failed (uploading)",
        ),
        (Stage::Expired, "expired"),
        (
            Stage::Failed("reported missing".to_owned()),
            "reported missing",
        ),
    ];
    let mut mine = Vec::new();
    for (stage, state) in stages {
        let id = service.users_item(&pack, stage);
        service.advance(Duration::from_hours(1));
        let item = client.item(&id).await;
        assert_eq!(item["download_state"], state);
        // Measured: an item without its files still says that its download has finished.
        let finished = ["cached", "expired", "reported missing"].contains(&state);
        assert_eq!(item["download_finished"], finished);
        assert_eq!(item["download_present"], state == "cached");
        mine.push(id);
    }
    let queued = service.users_item(&pack, Stage::Queued);
    service.advance(Duration::from_hours(1));
    let (_, list) = client.get("/v1/api/queued/getqueued").await;
    assert_eq!(list["data"][0]["id"].to_string(), queued);

    // A second item for the hash, made and deleted by the client, is not the user's.
    service.remove_item(&mine[0]);
    let other = Pack::single("placeholder-file.mkv", 5);
    service.hold(&other, Supply::Cached);
    let ours = client.add(&other).await;
    let again = client.add(&other).await;
    assert_ne!(ours, again);
    let path = "/v1/api/torrents/controltorrent";
    let delete =
        |id: &str| json!({ "torrent_id": id.parse::<u64>().unwrap(), "operation": "delete" });
    assert_eq!(client.post(path, delete(&ours)).await.0, 200);
    assert_eq!(
        (service.touched(), service.created()),
        (vec![], vec![ours, again])
    );
    assert_eq!(client.post(path, delete(&mine[3])).await.0, 200);
    let touched = service.touched();
    assert_eq!((touched.len(), &touched[0].id), (1, &mine[3]));
}

#[tokio::test]
async fn a_permalink_leads_to_the_file() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let id = service.users_item(&pack(), Stage::Ready);
    let bare = format!("/v1/api/torrents/requestdl?torrent_id={id}");
    let (status, _) = client.get(&bare).await;
    assert_eq!(status, 422, "the token is a parameter here");
    let path = format!("{bare}&token={}&redirect=true", service.token());
    let response = client.request(Method::GET, &path).send().await.unwrap();
    assert_eq!(response.status(), 307);
    let to = response.headers()["location"].to_str().unwrap();
    assert_eq!(client.read(to, 0..5).await.status, 206);
}

#[tokio::test]
async fn the_evidence_holds_no_secrets() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = Pack::builder("placeholder-pack")
        .file("a.mkv", 50)
        .tracker("https://tracker.invalid/placeholder-passkey/announce")
        .build();
    service.hold(&pack, Supply::Cached);
    let magnet = format!(
        "{}&tr=https://tracker.invalid/placeholder-passkey",
        pack.magnet()
    );
    client
        .create(&[("magnet", magnet.as_bytes())])
        .await
        .unwrap();
    let id = client.add(&pack).await;
    let url = client.url(&id, 0).await;
    client.read(&url, 0..5).await;
    let link = url.split(['/', '?']).nth(4).unwrap();
    let evidence = format!(
        "{:?} {:?} {:?}",
        service.log(),
        service.host().requests(),
        service.submissions()
    );
    for secret in ["placeholder-torbox-token", "passkey", "magnet:", link] {
        assert!(!evidence.contains(secret), "{secret} in {evidence}");
    }
    assert!(evidence.contains(pack.hash()) && evidence.contains("add_only_if_cached"));
    assert!(
        service
            .submissions()
            .iter()
            .all(|sent| sent.contains("placeholder-passkey"))
    );
}
