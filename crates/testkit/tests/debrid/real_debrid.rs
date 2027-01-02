//! The simulated Real-Debrid against its API page.

use std::time::Duration;

use infinidysk_testkit::debrid::{
    ApiFault, Call, FakeDebrid, ListChange, Options, Pack, Shape, Stage, Supply, When,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::{Client, files, reply};

const LIST: &str = "/rest/1.0/torrents";

fn pack() -> Pack {
    Pack::season("placeholder-pack", 2, 50_000)
}

async fn add_magnet(client: &Client<'_>, pack: &Pack) -> String {
    let path = "/rest/1.0/torrents/addMagnet";
    let (status, body) = client.form(path, ("magnet", &pack.magnet())).await.unwrap();
    assert_eq!(status, 201, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let uri = body["uri"].as_str().unwrap();
    assert!(uri.starts_with(&client.service.url()) && uri.ends_with(&id));
    id
}

async fn select(client: &Client<'_>, id: &str, files: &str) -> reqwest::Result<(u16, Value)> {
    let path = format!("/rest/1.0/torrents/selectFiles/{id}");
    client.form(&path, ("files", files)).await
}

fn ids(list: &Value) -> Vec<&str> {
    let items = list.as_array().unwrap();
    items
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_magnet_waits_for_a_selection_and_then_downloads_it() {
    let mut options = Options::real_debrid();
    options.timings.appear = Duration::from_mins(1);
    options.timings.resolve = Duration::from_mins(2);
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Download { rate: 1_000 });
    let id = add_magnet(&client, &pack).await;

    // Measured: a new item is unknown at first, and one without files says so oddly.
    let code = |(status, body): (u16, Value)| (status, body["error_code"].as_i64());
    assert_eq!(
        code(select(&client, &id, "all").await.unwrap()),
        (404, Some(7))
    );
    service.advance(Duration::from_mins(1));
    let item = client.item(&id).await;
    assert_eq!(
        (&item["status"], &item["filename"]),
        (&json!("magnet_conversion"), &json!("Magnet"))
    );
    assert_eq!((&item["files"], &item["seeders"]), (&json!([]), &json!(0)));
    assert!(item.get("speed").is_none() && item.get("ended").is_none());
    assert_eq!(
        code(select(&client, &id, "all").await.unwrap()),
        (404, Some(1))
    );

    service.advance(Duration::from_mins(1));
    let item = client.item(&id).await;
    assert_eq!(item["status"], "waiting_files_selection");
    assert_eq!(item["files"][0]["path"], "/Season 01/episode-01.mkv");
    assert_eq!(
        (&item["files"][0]["id"], &item["bytes"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(item["original_bytes"], pack.size());
    service.advance(Duration::from_hours(9));
    assert_eq!(client.item(&id).await["status"], "waiting_files_selection");
    assert_eq!(service.downloads_started(), Vec::<String>::new());

    assert_eq!(
        code(select(&client, &id, "2,99").await.unwrap()),
        (404, Some(2))
    );
    assert_eq!(select(&client, &id, "1,2").await.unwrap().0, 204);
    assert_eq!(service.downloads_started(), [pack.hash()]);
    // Measured: a second selection looks like it worked and changes nothing.
    assert_eq!(select(&client, &id, "all").await.unwrap(), (204, json!("")));

    service.advance(Duration::from_secs(50));
    let item = client.item(&id).await;
    let progress = item["progress"].as_f64().unwrap();
    assert!((50.0..60.0).contains(&progress), "{progress}");
    assert_eq!(
        (&item["status"], &item["speed"]),
        (&json!("downloading"), &json!(1_000))
    );
    assert_eq!(
        (&item["bytes"], &item["links"]),
        (&json!(100_000), &json!([]))
    );

    // Measured: the progress starts again while the links arrive.
    service.advance(Duration::from_secs(67));
    let item = client.item(&id).await;
    let progress = item["progress"].as_f64().unwrap();
    assert!((50.0..90.0).contains(&progress), "{progress}");
    let links = item["links"].as_array().unwrap().len();
    assert_eq!((&item["status"], links), (&json!("uploading"), 1));

    service.advance(Duration::from_secs(14));
    let item = client.item(&id).await;
    assert_eq!(
        (&item["status"], &item["progress"]),
        (&json!("downloaded"), &json!(100))
    );
    assert!(item["ended"].is_string() && item.get("seeders").is_none());
    assert_eq!(item["links"].as_array().unwrap().len(), 2);
    let selected: Vec<Value> = files(&item).iter().map(|f| f["selected"].clone()).collect();
    assert_eq!(selected[..4], [1, 1, 0, 0]);
    let (_, link) = client.link(&id, 1).await;
    assert_eq!(
        (&link["filename"], &link["filesize"]),
        (&json!("episode-02.mkv"), &json!(50_000))
    );
    let read = client
        .read(link["download"].as_str().unwrap(), 0..50_000)
        .await;
    let file = pack.visible().nth(1).unwrap();
    assert!(pack.matches(file.index, 0, &read.bytes));
}

#[tokio::test]
async fn the_selection_decides_what_comes_back() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let chosen = async |ids: &str| {
        let id = add_magnet(&client, &pack).await;
        assert_eq!(select(&client, &id, ids).await.unwrap().0, 204);
        let item = client.item(&id).await;
        let links = item["links"].as_array().unwrap().len();
        (item, links, id)
    };
    // Every video and nothing else: a link for each.
    let (item, links, _) = chosen("1,2").await;
    assert_eq!((&item["status"], links), (&json!("downloaded"), 2));
    // One text file puts everything in a single archive. The files still look selected.
    let (item, links, id) = chosen("all").await;
    assert_eq!((&item["status"], links), (&json!("downloaded"), 1));
    assert!(files(&item).iter().all(|file| file["selected"] == 1));
    let (_, link) = client.link(&id, 0).await;
    assert_eq!(link["filename"], "placeholder-pack.rar");
    assert!(link["filesize"].as_u64().unwrap() > pack.size());
    assert_eq!(service.downloads_started(), Vec::<String>::new());
    // A part of a cached pack is not cached. The item is called like its only file.
    let (item, links, _) = chosen("2").await;
    assert_eq!((item["status"] == "downloaded", links), (false, 0));
    assert_eq!(item["filename"], "episode-02.mkv");
    assert_eq!(item["original_filename"], "placeholder-pack");
    assert_eq!(service.downloads_started(), [pack.hash()]);
    // Once it has finished, the same choice is cached. Another one is not.
    service.advance(Duration::from_mins(1));
    assert_eq!(chosen("2").await.0["status"], "downloaded");
    assert_ne!(chosen("1").await.0["status"], "downloaded");
    assert_eq!(service.downloads_started().len(), 2);

    // An item that was there before counts with exactly its files.
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    service.users_item_with(&pack, Stage::Ready, &[0]);
    for (ids, status) in [("1", true), ("all", false)] {
        let id = add_magnet(&client, &pack).await;
        service.advance(Duration::from_secs(1));
        assert_eq!(select(&client, &id, ids).await.unwrap().0, 204);
        assert_eq!(client.item(&id).await["status"] == "downloaded", status);
    }
}

#[tokio::test]
async fn a_selection_that_needs_a_slot_waits_for_one() {
    let mut options = Options::real_debrid();
    options.active_limit = 1;
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Download { rate: 1_000 });
    let (one, two) = (
        add_magnet(&client, &pack).await,
        service.users_item(&pack, Stage::WaitingForSelection),
    );
    service.advance(Duration::from_secs(1));
    assert_eq!(select(&client, &one, "1").await.unwrap().0, 204);
    let (status, body) = select(&client, &two, "1").await.unwrap();
    assert_eq!((status, &body["error_code"]), (509, &json!(21)));
    assert_eq!(client.item(&two).await["status"], "waiting_files_selection");
    assert_eq!(
        (service.downloads_started().len(), service.touched()),
        (1, vec![])
    );
    service.advance(Duration::from_mins(5));
    assert_eq!(select(&client, &two, "1,2").await.unwrap().0, 204);
    assert_ne!(
        client.item(&two).await["status"],
        "downloaded",
        "one file is not the pack"
    );
}

#[tokio::test]
async fn a_link_can_be_checked_without_using_it() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    // Without a selection the user takes the two videos, and no archive.
    let id = service.users_item(&pack(), Stage::Ready);
    let links = client.item(&id).await["links"].clone();
    assert_eq!(links.as_array().unwrap().len(), 2);
    let check = async |link: &Value| {
        let field = ("link", link.as_str().unwrap());
        let path = "/rest/1.0/unrestrict/check";
        client.form(path, field).await.unwrap()
    };
    let (status, body) = check(&links[1]).await;
    assert_eq!((status, &body["filename"]), (200, &json!("episode-02.mkv")));
    assert_eq!(
        (&body["filesize"], &body["link"]),
        (&json!(50_000), &links[1])
    );
    service.expire_item(&id);
    let (status, body) = check(&links[1]).await;
    assert_eq!(
        (status, &body["error"]),
        (503, &json!("hoster_unavailable"))
    );
    let (status, body) = check(&json!("https://real-debrid.com/d/UNKNOWN")).await;
    assert_eq!((status, &body["error"]), (503, &json!("unavailable_file")));
    assert_eq!(service.host().links_made(), 0);
    // Documented: this needs no token.
    service.revoke_token();
    assert_eq!(check(&links[1]).await.0, 503);
}

#[tokio::test]
async fn lists_count_page_and_change() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let added: Vec<String> = (0..5)
        .map(|n| Pack::single(&format!("placeholder-{n}.mkv"), 5))
        .map(|pack| service.users_item(&pack, Stage::Ready))
        .collect();
    let all: Vec<&str> = added.iter().rev().map(String::as_str).collect();
    let page = async |query: &str| {
        let request = client.request(Method::GET, &format!("{LIST}?{query}"));
        let response = request.send().await.unwrap();
        let total = response
            .headers()
            .get("x-total-count")
            .map(|total| total.to_str().unwrap().to_owned());
        let (status, body) = reply(response).await;
        (status, total, body)
    };
    let (status, total, body) = page("limit=2&offset=3").await;
    assert_eq!((status, total.as_deref()), (200, Some("5")));
    assert_eq!(ids(&body), all[3..]);
    // Documented: `page` wins over `offset`.
    assert_eq!(ids(&page("limit=2&page=2&offset=0").await.2), all[2..4]);
    // Measured: an empty page has neither a body nor the total, and `offset=0` gets one.
    for query in ["page=9", "offset=6", "offset=0", "limit=2&offset=0"] {
        assert_eq!(page(query).await, (204, None, json!("")), "{query}");
    }
    assert_eq!(page("page=0").await.0, 400);
    assert_eq!(page("limit=5001").await.0, 400);
    assert_eq!(page("filter=active").await.0, 204);

    let new = pack();
    service.change_list_after(1, ListChange::AddFirst(new.clone()));
    assert_eq!(ids(&page("limit=2").await.2), all[..2]);
    let (_, total, body) = page("limit=2&offset=2").await;
    assert_eq!(
        (ids(&body), total.as_deref()),
        (all[1..3].to_vec(), Some("6"))
    );
}

#[tokio::test]
async fn lost_replies_leave_the_change_behind() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    service.fault(Call::Add, When::Once, ApiFault::LostReply);
    let magnet = pack.magnet();
    let path = "/rest/1.0/torrents/addMagnet";
    assert!(client.form(path, ("magnet", &magnet)).await.is_err());
    let id = service.items()[0].id.clone();
    service.advance(Duration::from_secs(1));
    service.fault(Call::Select, When::Once, ApiFault::LostReply);
    assert!(select(&client, &id, "1,2").await.is_err());
    assert_eq!(client.item(&id).await["status"], "downloaded");
    service.fault(Call::Control, When::Once, ApiFault::LostReply);
    let path = format!("/rest/1.0/torrents/delete/{id}");
    assert!(client.request(Method::DELETE, &path).send().await.is_err());
    assert_eq!(
        (service.items(), service.deleted()),
        (vec![], vec![id.clone()])
    );
    let response = client.request(Method::DELETE, &path).send().await.unwrap();
    assert_eq!(response.status(), 404);
    let (status, body) = client.get(&format!("/rest/1.0/torrents/info/{id}")).await;
    assert_eq!((status, &body["error_code"]), (404, &json!(7)));
}

#[tokio::test]
async fn links_can_lie() {
    let pack = pack();
    let count = 2;
    let links = async |shape: Shape| {
        let service = FakeDebrid::real_debrid().await.unwrap();
        let client = Client::new(&service);
        service.hold(&pack, Supply::Cached);
        service.shape(&pack, shape);
        let id = client.add(&pack).await;
        let item = client.item(&id).await;
        let (_, first) = client.link(&id, 0).await;
        assert_eq!(files(&item).len(), pack.visible().count(), "{shape:?}");
        let links = item["links"].as_array().unwrap().clone();
        (links, first["filename"].as_str().unwrap().to_owned())
    };
    let (reversed, name) = links(Shape::LinksReversed).await;
    assert_eq!((reversed.len(), name.as_str()), (count, "episode-02.mkv"));
    assert_eq!(links(Shape::LinkMissing).await.0.len(), count - 1);
    let (shared, _) = links(Shape::LinkShared).await;
    assert!(shared.len() == count && shared.iter().all(|link| *link == shared[0]));
    let (rar, name) = links(Shape::Rar).await;
    assert_eq!((rar.len(), name.as_str()), (1, "placeholder-pack.rar"));
}

#[tokio::test]
async fn the_users_items_can_be_in_any_state() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    let waiting = service.users_item(&pack, Stage::WaitingForSelection);
    let partly = service.users_item_with(&pack, Stage::Ready, &[0]);
    let failed = service.users_item(&pack, Stage::Failed("dead".to_owned()));
    for (stage, status) in [
        (Stage::Resolving, "magnet_conversion"),
        (Stage::Queued, "queued"),
        (Stage::Downloading, "downloading"),
        (Stage::Expired, "downloaded"),
    ] {
        let id = service.users_item(&pack, stage);
        assert_eq!(client.item(&id).await["status"], status);
    }
    service.advance(Duration::from_hours(100));
    assert_eq!(client.item(&failed).await["status"], "dead");
    assert_eq!(
        client.item(&waiting).await["status"],
        "waiting_files_selection"
    );
    let item = client.item(&partly).await;
    assert_eq!(
        (&item["status"], &item["bytes"]),
        (&json!("downloaded"), &json!(50_000))
    );
    assert_eq!(
        client.get("/rest/1.0/torrents/activeCount").await.1["nb"],
        3
    );
    assert_eq!(service.touched(), []);

    // Measured: an item stays `downloaded` when its files are gone. Only its links tell.
    service.expire_item(&partly);
    assert_eq!(client.item(&partly).await["status"], "downloaded");
    let (status, body) = client.link(&partly, 0).await;
    assert_eq!(
        (status, &body["error"]),
        (503, &json!("hoster_unavailable"))
    );

    // Somebody chooses files for the user. That is a change, and it starts what the
    // service has for the pack.
    service.hold(&pack, Supply::Download { rate: 1 });
    let waiting = service.users_item(&pack, Stage::WaitingForSelection);
    assert_eq!(select(&client, &waiting, "1").await.unwrap().0, 204);
    let touched = service.touched();
    assert_eq!((&touched[0].id, touched[0].call), (&waiting, Call::Select));
    assert_eq!(client.item(&waiting).await["status"], "downloading");
    assert_eq!(service.downloads_started(), [pack.hash()]);
}

#[tokio::test]
async fn a_second_add_makes_a_second_item() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    assert_ne!(client.add(&pack).await, client.add(&pack).await);
    let path = format!("/rest/1.0/torrents/instantAvailability/{}", pack.hash());
    let (status, body) = client.get(&path).await;
    assert_eq!((status, &body["error"]), (403, &json!("disabled_endpoint")));
}

#[tokio::test]
async fn the_account_can_lose_its_token_plan_and_patience() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let pack = pack();
    service.hold(&pack, Supply::Cached);
    let id = client.add(&pack).await;
    let code = |(status, body): (u16, Value)| (status, body["error_code"].as_i64());

    service.set_subscribed(false);
    assert_eq!(code(client.link(&id, 0).await), (403, Some(20)));
    assert_eq!(client.get("/rest/1.0/user").await.1["type"], "free");
    service.set_subscribed(true);
    service.revoke_token();
    assert_eq!(code(client.get(LIST).await), (401, Some(8)));
    service.log_in("placeholder-new-token", 1);

    // Documented: refused requests count, so asking on keeps the door closed.
    service.set_request_limit(0);
    assert_eq!(code(client.get(LIST).await), (429, Some(34)));
    service.set_request_limit(1);
    assert_eq!(code(client.get(LIST).await), (429, Some(34)));
    service.advance(Duration::from_secs(61));
    assert_eq!(client.get(LIST).await.0, 200);
    service.advance(Duration::from_secs(40));
    assert_eq!(client.get(LIST).await.0, 429);
    service.advance(Duration::from_secs(40));
    assert_eq!(
        client.get(LIST).await.0,
        429,
        "the refused request still counts"
    );
}

#[tokio::test]
async fn magnets_nobody_has_give_up_and_unknown_files_can_be_supplied() {
    let mut options = Options::real_debrid();
    options.unknown = Supply::Cached;
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    // A magnet alone does not tell what is in the torrent. A torrent file does.
    let id = add_magnet(&client, &pack()).await;
    service.advance(Duration::from_secs(300));
    assert_eq!(client.item(&id).await["status"], "magnet_conversion");
    service.advance(Duration::from_secs(18));
    assert_eq!(client.item(&id).await["status"], "magnet_error");
    let other = Pack::single("placeholder-file.mkv", 700);
    let id = client.add(&other).await;
    let read = client.read(&client.url(&id, 0).await, 0..700).await;
    assert!(other.matches(0, 0, &read.bytes));
}
