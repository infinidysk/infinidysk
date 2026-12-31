//! The simulated `TorBox` against its document.

use std::time::Duration;

use infinidysk_testkit::debrid::{
    ApiFault, Call, FakeDebrid, ListChange, Options, Pack, RepeatAdd, Shape, Stage, Supply, When,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::{Client, reply};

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
async fn a_strict_add_starts_nothing_unless_it_is_also_queued() {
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

    // Documented: `as_queued` wins.
    let queued = [strict[0], strict[1], ("as_queued", b"true")];
    let (status, body) = client.create(&queued).await.unwrap();
    assert_eq!(status, 200);
    assert!(body.get("error").is_none() && body["data"]["queued_id"].is_u64());
    assert_eq!(service.downloads_started(), [pack.hash()]);
    let (_, list) = client.get("/v1/api/queued/getqueued").await;
    assert_eq!(list["data"][0]["hash"], pack.hash());
    service.advance(Duration::from_secs(30));
    assert_eq!(service.items().len(), 1);
    let (status, body) = client.get("/v1/api/queued/getqueued").await;
    assert_eq!((status, &body["success"]), (404, &json!(true)));
    let (status, body) = client.get("/v1/api/torrents/getqueued").await;
    assert_eq!((status, &body["error"]), (410, &json!("DEPRECATED")));
}

#[tokio::test]
async fn a_download_shows_no_files_until_they_can_be_fetched() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = Pack::single("placeholder-file.mkv", 1_000_000);
    service.hold(&pack, Supply::Download { rate: 10_000 });
    let magnet = pack.magnet();
    let (status, body) = client
        .create(&[("magnet", magnet.as_bytes()), ("details", b"true")])
        .await
        .unwrap();
    assert_eq!(
        (status, &body["data"]["details"]["files"]),
        (200, &json!([]))
    );
    let id = body["data"]["torrent_id"].to_string();
    assert_eq!(service.downloads_started(), [pack.hash()]);
    let seen = async |seconds: u64| {
        service.advance(Duration::from_secs(seconds));
        client.item(&id).await
    };

    let item = client.item(&id).await;
    assert_eq!(
        (&item["download_state"], &item["size"]),
        (&json!("metaDL"), &json!(0))
    );
    let item = seen(50).await;
    assert_eq!(item["download_state"], "downloading");
    assert_eq!(
        (&item["files"], &item["download_present"]),
        (&Value::Null, &json!(false))
    );
    let progress = item["progress"].as_f64().unwrap();
    assert!((0.45..0.55).contains(&progress), "{progress}");
    let (status, body) = client.link(&id, 0).await;
    assert_eq!(
        (status, &body["error"]),
        (404, &json!("DOWNLOAD_NOT_CACHED"))
    );

    let item = seen(60).await;
    assert_eq!(item["download_state"], "uploading");
    assert_eq!(
        (&item["cached"], &item["progress"]),
        (&json!(false), &json!(1.0))
    );
    assert_eq!(item["files"][0]["name"], "placeholder-file.mkv");
    let read = client.read(&client.url(&id, 0).await, 0..9).await;
    assert!(pack.matches(0, 0, &read.bytes));
}

#[tokio::test]
async fn completed_is_not_ready() {
    let mut options = Options::torbox();
    options.timings.finish = Duration::from_hours(1);
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(
        &pack,
        Supply::Download {
            rate: 1_000_000_000,
        },
    );
    let (_, body) = client.create(&[("file", pack.torrent())]).await.unwrap();
    let id = body["data"]["torrent_id"].to_string();
    service.advance(Duration::from_secs(5));
    let item = client.item(&id).await;
    assert_eq!(item["download_state"], "completed");
    assert_eq!(
        (&item["files"], &item["download_present"]),
        (&Value::Null, &json!(false))
    );
    service.advance(Duration::from_hours(1));
    assert!(client.item(&id).await["files"].is_array());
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
        (Supply::NoMetadata, "metaDL"),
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
async fn a_list_without_bypass_cache_can_be_ten_minutes_old() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = Pack::single("placeholder-file.mkv", 1_000_000);
    service.hold(&pack, Supply::Download { rate: 1_000 });
    client.create(&[("file", pack.torrent())]).await.unwrap();
    let done = async |bypass: bool| {
        let path = format!("/v1/api/torrents/mylist?bypass_cache={bypass}");
        let (_, body) = client.get(&path).await;
        body["data"][0]["total_downloaded"].as_u64().unwrap() / 100_000
    };
    assert_eq!(done(false).await, 0);
    service.advance(Duration::from_secs(300));
    assert_eq!(done(false).await, 0);
    assert_eq!(done(true).await, 3);
    assert_eq!(done(false).await, 3);
    service.advance(Duration::from_secs(600));
    assert_eq!(done(false).await, 9);

    // The user deletes the item on the website. Only a client that insists sees it.
    let id = service.items()[0].id.clone();
    let page = async |bypass: bool| {
        let path = format!("/v1/api/torrents/myitem?id={id}&bypass_cache={bypass}");
        client.get(&path).await.0
    };
    assert_eq!(page(true).await, 200);
    service.remove_item(&id);
    assert_eq!(done(false).await, 9);
    assert_eq!((page(false).await, page(true).await), (200, 404));
    assert_eq!(client.get(LIST).await.0, 404);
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
    let files = item["files"].as_array().unwrap();
    assert_eq!(files.len(), pack.files().len());
    assert_eq!(files[0]["name"], "Season 01/episode-01.mkv");
    assert_eq!(files[1]["name"], pack.files()[1].joined());
}

#[tokio::test]
async fn a_new_item_can_reach_the_list_late() {
    let mut options = Options::torbox();
    options.timings.list_delay = Duration::from_mins(1);
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let id = client.add(&pack).await;
    assert_eq!(client.get(LIST).await.0, 404);
    assert!(client.item(&id).await.is_object());
    service.advance(Duration::from_mins(1));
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
    assert_eq!((status, &body["error"]), (409, &json!("NOT_OWNER")));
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
    service.set_request_limit(2);
    let me = async || {
        let request = client.request(Method::GET, "/v1/api/user/me");
        request.send().await.unwrap()
    };
    assert_eq!(me().await.headers()["x-ratelimit-remaining"], "1");
    assert_eq!(me().await.status(), 200);
    let refused = me().await;
    let wait: u64 = refused.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((55..=60).contains(&wait), "{wait}");
    let (status, body) = reply(refused).await;
    assert_eq!(
        (status, &body["error"]),
        (429, &json!("RATE_LIMIT_EXCEEDED"))
    );
    service.advance(Duration::from_secs(wait + 1));
    assert_eq!(me().await.status(), 200);

    // 60 uncached adds an hour. Cached and strict adds do not count.
    service.set_request_limit(1_000);
    let cached = pack();
    service.hold(&cached, Supply::Cached);
    let mut last = (0, Value::Null);
    for n in 0..61 {
        let new = Pack::single(&format!("placeholder-{n}.mkv"), 5);
        let strict: [(&str, &[u8]); 2] = [("file", new.torrent()), ("add_only_if_cached", b"true")];
        assert_eq!(client.create(&strict).await.unwrap().0, 404);
        client.add(&cached).await;
        last = client.create(&strict[..1]).await.unwrap();
        for item in service.items().iter().filter(|item| !item.ready) {
            service.remove_item(&item.id);
        }
    }
    assert_eq!((last.0, &last.1["detail"]), (429, &json!("60 per 1 hour")));
    assert_eq!(service.downloads_started().len(), 60);
}

#[tokio::test]
async fn the_account_can_lose_its_token_plan_and_quota() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let id = client.add(&pack).await;
    let url = client.url(&id, 0).await;

    service.set_quota_spent(true);
    let (status, body) = client.link(&id, 0).await;
    let error = json!("DAILY_BANDWIDTH_LIMIT_EXCEEDED");
    assert_eq!((status, &body["error"]), (429, &error));
    service.set_quota_spent(false);

    service.set_subscribed(false);
    let (status, body) = client.get(LIST).await;
    assert_eq!(
        (status, &body["error"]),
        (403, &json!("PLAN_RESTRICTED_FEATURE"))
    );
    assert_eq!(client.get("/v1/api/user/me").await.1["data"]["plan"], 0);
    service.set_subscribed(true);

    service.revoke_token();
    for (status, body) in [client.get(LIST).await, client.link(&id, 0).await] {
        assert_eq!((status, &body["error"]), (401, &json!("BAD_TOKEN")));
    }
    assert_eq!(
        client.read(&url, 0..5).await.status,
        206,
        "issued links work on"
    );
    service.log_in("placeholder-new-token", 2);
    assert_eq!(client.get("/v1/api/user/me").await.1["data"]["id"], 2);
}

#[tokio::test]
async fn large_packs_become_a_zip_unless_the_client_says_no() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    for (count, allow, files) in [(99, "true", 99), (100, "true", 1), (100, "false", 100)] {
        let mut builder = Pack::builder(&format!("placeholder-{count}-{allow}"));
        for n in 0..count {
            builder = builder.file(&format!("file-{n}.txt"), 10);
        }
        let pack = builder.build();
        service.hold(&pack, Supply::Cached);
        let fields = [("file", pack.torrent()), ("allow_zip", allow.as_bytes())];
        let (_, body) = client.create(&fields).await.unwrap();
        let item = client.item(&body["data"]["torrent_id"].to_string()).await;
        let list = item["files"].as_array().unwrap();
        assert_eq!(list.len(), files);
        assert_eq!(list[0]["zipped"], files == 1);
    }
}

#[tokio::test]
async fn shapes_misrepresent_a_pack() {
    let file = |item: &Value, n: usize| {
        let file = &item["files"][n];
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
        Shape::Zipped,
        Shape::Rar,
    ] {
        let service = FakeDebrid::torbox().await.unwrap();
        let client = Client::new(&service);
        service.hold(&pack, Supply::Cached);
        let before = client.item(&client.add(&pack).await).await;
        service.remove_item(&service.items()[0].id);
        service.shape(&pack, shape);
        let after = client.item(&client.add(&pack).await).await;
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
            _ => {
                assert_eq!(files, 1);
                assert_eq!(after["files"][0]["zipped"], true);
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
        (Stage::Resolving, "metaDL"),
        (Stage::Downloading, "downloading"),
        (Stage::Stalled, "stalled (no seeds)"),
        (Stage::Ready, "cached"),
        (
            Stage::Failed("failed (uploading)".to_owned()),
            "failed (uploading)",
        ),
        (Stage::Expired, "expired"),
    ];
    let mut mine = Vec::new();
    for (stage, state) in stages {
        let id = service.users_item(&pack, stage);
        service.advance(Duration::from_hours(1));
        assert_eq!(client.item(&id).await["download_state"], state);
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
async fn requests_that_are_wrong_fail_as_documented() {
    let service = FakeDebrid::torbox().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let magnet = pack.magnet();
    let both: [(&str, &[u8]); 2] = [("magnet", magnet.as_bytes()), ("file", pack.torrent())];
    for (fields, error) in [
        (&both[..], "TOO_MANY_OPTIONS"),
        (&[("seed", &b"3"[..])], "MISSING_REQUIRED_OPTION"),
        (&[("file", &b"<html>"[..])], "BOZO_TORRENT"),
        (&[("magnet", &b"magnet:?dn=x"[..])], "BOZO_TORRENT"),
    ] {
        let (status, body) = client.create(fields).await.unwrap();
        assert_eq!((status, &body["error"]), (400, &json!(error)));
    }
    let id = client.add(&pack).await;
    let bare = format!("/v1/api/torrents/requestdl?torrent_id={id}");
    assert_eq!(
        client.get(&bare).await.0,
        422,
        "the token is a parameter here"
    );
    let path = format!(
        "{bare}&token={}&redirect=true&append_name=true",
        service.token()
    );
    let response = client.request(Method::GET, &path).send().await.unwrap();
    assert_eq!(response.status(), 307);
    let to = response.headers()["location"].to_str().unwrap().to_owned();
    assert!(to.ends_with("?filename=episode-01.mkv"));
    assert_eq!(client.read(&to, 0..5).await.status, 206);

    let url = format!("{}/v1/api/user/me", service.url());
    let (status, body) = reply(client.http.get(url).send().await.unwrap()).await;
    assert_eq!((status, &body["error"]), (401, &json!("NO_AUTH")));
    let (status, body) = client.post("/v1/api/user/me", json!({})).await;
    assert_eq!(
        (status, &body["error"]),
        (405, &json!("METHOD_NOT_ALLOWED"))
    );
    assert_eq!(client.get("/v1/api/usenet/mylist").await.0, 501);
    let (status, body) = client.get("/v1/api/nothing").await;
    assert_eq!(
        (status, &body["error"]),
        (404, &json!("ENDPOINT_NOT_FOUND"))
    );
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
    let link = url.split('/').nth(4).unwrap();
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
