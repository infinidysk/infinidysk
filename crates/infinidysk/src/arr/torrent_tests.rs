//! Torrent clients of simulated Arrs: whose login is whose, and what follows from it.

use std::time::Duration;

use axum::http::StatusCode;
use infinidysk_arr::Profile;
use infinidysk_testkit::debrid::{Pack, Supply};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fake::FakeArr;
use super::*;
use crate::qbit::tests::{Rig, client};

const ONE: Uuid = Uuid::from_u128(1);
const TWO: Uuid = Uuid::from_u128(2);

/// An Arr that signs in as torrent client `n`.
async fn arr_as(name: &str, base: &str, n: u128) -> (FakeArr, i64) {
    let fake = FakeArr::start(name, Profile::Sonarr).await;
    let login = client(n, None);
    let id = fake.add_qbit(base, &login.username, &login.password.0);
    (fake, id)
}

fn logins(rig: &Rig, arr: &FakeArr) -> Vec<Option<Uuid>> {
    let status = rig.discovery.status();
    let found = status.instances.into_iter().find(|i| i.id == arr.arr.id);
    let clients = found.unwrap().torrent_clients;
    clients.into_iter().map(|c| c.login).collect()
}

/// Whether discovery was asked to look again.
async fn asked_to_look(rig: &Rig) -> bool {
    let asked = rig.discovery.rediscover.notified();
    tokio::time::timeout(Duration::from_millis(20), asked)
        .await
        .is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_arr_is_known_by_the_login_its_own_test_uses() {
    let rig = Rig::new().await;
    let base = rig.listen().await;
    let (sonarr, id) = arr_as("series", &base, 1).await;
    let arrs = [sonarr.arr.clone()];

    // Its first calls come before anyone looked, and so does its first torrent.
    let before = now_ms();
    let sid = rig.session(1).await;
    assert!(!asked_to_look(&rig).await, "a login alone says nothing");
    let view = serde_json::to_value(rig.qbit.view().await.unwrap()).unwrap();
    assert!(view[0]["last_call_at"].as_i64() >= Some(before), "{view}");
    rig.rows(&sid).await;
    assert!(asked_to_look(&rig).await);
    rig.rows(&sid).await;
    assert!(!asked_to_look(&rig).await, "not at every call");
    let pack = Pack::single("Part.mkv", 50_000);
    rig.fake.hold(&pack, Supply::Cached);
    let tv = [("category", "tv")];
    assert_eq!(rig.add_file(&sid, pack.torrent(), &tv).await.body, "Ok.");
    assert!(asked_to_look(&rig).await, "its files need an owner soon");
    let second = Pack::single("Part 2.mkv", 50_000);
    rig.add_file(&sid, second.torrent(), &tv).await;
    assert!(!asked_to_look(&rig).await, "only for the first");
    let later = |after| rig.qbit.shift(ONE, after);
    later(Duration::from_mins(1));
    rig.rows(&sid).await;
    assert!(asked_to_look(&rig).await);
    // Nobody is found, so it asks less and less, whatever the app adds.
    later(Duration::from_mins(1));
    rig.add_file(&sid, pack.torrent(), &tv).await;
    assert!(!asked_to_look(&rig).await);
    let row = rig.db.client_torrents(ONE).await.unwrap().remove(0);
    assert_eq!(row.arr_instance, None);

    assert!(rig.discovery.discover(&arrs).await);
    assert_eq!(logins(&rig, &sonarr), [Some(ONE)]);
    assert_eq!(rig.discovery.arr_of(ONE), Some(sonarr.arr.id));
    assert_eq!(rig.discovery.arr_of(TWO), None);
    let row = rig.db.client_torrents(ONE).await.unwrap().remove(0);
    assert_eq!(row.arr_instance, Some(sonarr.arr.id));
    assert!(
        !asked_to_look(&rig).await,
        "its own test is no reason to look"
    );

    // Its Arr is known. Another caller or another category can be a second app.
    later(Duration::from_mins(1));
    let sid = rig.session(1).await;
    rig.rows(&sid).await;
    assert!(!asked_to_look(&rig).await, "it signed in from there before");
    let new = [("category", "more")];
    rig.post(&sid, "torrents/createCategory", &new).await;
    rig.rows(&sid).await;
    assert!(asked_to_look(&rig).await);
    let second = rig.session_from(1, [10, 0, 0, 2]).await;
    rig.rows(&second).await;
    assert!(!asked_to_look(&rig).await, "once a minute");
    later(Duration::from_mins(1));
    rig.rows(&sid).await;
    assert!(asked_to_look(&rig).await, "it is not forgotten");
    later(Duration::from_mins(1));
    rig.rows(&second).await;
    assert!(!asked_to_look(&rig).await);

    // Neither the SAB list nor what an NZB must contain knows of it.
    let status = rig.discovery.status();
    assert!(status.instances[0].clients.is_empty() && status.categories.is_empty());
    let view = serde_json::to_value(rig.qbit.view().await.unwrap()).unwrap();
    assert_eq!(view[0]["arrs"][0]["name"], "series");
    assert_eq!(view[0]["arrs"][0]["categories"], json!(["tv"]));
    assert!(view[0]["last_call_at"].is_i64());
    assert_eq!(view[0]["warnings"], json!([]));
    assert_eq!(
        (&view[1]["arrs"], &view[1]["last_call_at"]),
        (&json!([]), &Value::Null)
    );
    assert_eq!(
        rig.discovery.torrent_folders(),
        HashSet::from(["tv".to_owned()])
    );

    // A finished torrent is announced to the Arr of its category.
    rig.row(&sid, |row| row["state"] == "stoppedUP").await;
    sonarr.lib().changes.clear();
    assert!(rig.discovery.refresh(&rig.db).await);
    assert_eq!(sonarr.lib().changes, ["POST command"]);
    assert_eq!(rig.db.pending_refreshes().await.unwrap(), []);

    // An Arr that is down keeps its login. One with a wrong password loses it.
    sonarr.lib().down = true;
    assert!(!rig.discovery.discover(&arrs).await);
    assert_eq!(logins(&rig, &sonarr), [Some(ONE)]);
    sonarr.lib().down = false;
    sonarr.password(id, "placeholder-wrong");
    rig.discovery.discover(&arrs).await;
    assert_eq!(logins(&rig, &sonarr), [None]);
    sonarr.edit(id, "enable", json!(false));
    rig.discovery.discover(&arrs).await;
    assert_eq!(logins(&rig, &sonarr), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn somebody_elses_client_is_never_tested() {
    let rig = Rig::new().await;
    let base = rig.listen().await;
    let sonarr = FakeArr::start("series", Profile::Sonarr).await;
    let arrs = [sonarr.arr.clone()];
    let root = base.trim_end_matches(crate::qbit::BASE);
    let id = sonarr.add_qbit(root, "user 1", "placeholder-1");
    rig.discovery.discover(&arrs).await;
    assert_eq!(sonarr.lib().changes, [] as [&str; 0]);
    assert_eq!(logins(&rig, &sonarr), []);

    // At our address it is, unless this installation has no torrent client.
    sonarr.edit(id, "urlBase", json!("qbittorrent/"));
    let mut settings = rig.config.read().await.settings().clone();
    let clients = std::mem::take(&mut settings.torrents.clients);
    rig.config
        .write()
        .await
        .save(settings.clone())
        .await
        .unwrap();
    rig.discovery.discover(&arrs).await;
    assert_eq!(sonarr.lib().changes, [] as [&str; 0]);
    settings.torrents.clients = clients;
    rig.config.write().await.save(settings).await.unwrap();
    rig.discovery.discover(&arrs).await;
    assert_eq!(sonarr.lib().changes[0], "POST downloadclient/test");
    assert_eq!(logins(&rig, &sonarr), [Some(ONE)]);
}

/// Sportarr and `HolyArrs` never show which login they use, so the app behind one can be them.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_of_an_arr_that_cannot_be_matched_looks_fine() {
    let rig = Rig::new().await;
    rig.session(1).await;
    let warnings = async || {
        let view = serde_json::to_value(rig.qbit.view().await.unwrap()).unwrap();
        view[0]["warnings"].to_string()
    };
    rig.discovery.discover(&[]).await;
    let lost = warnings().await;
    assert!(lost.contains("no connected Arr matched it"), "{lost}");
    for profile in [Profile::Sportarr, Profile::HolyArrs] {
        let arr = FakeArr::start("links", profile).await;
        let arrs = std::slice::from_ref(&arr.arr);
        rig.discovery.discover(arrs).await;
        assert_eq!(warnings().await, "[]", "{profile:?}");
    }
}

/// Two Arrs behind one login would take each other's downloads.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_two_arrs_share_takes_no_torrents() {
    let rig = Rig::new().await;
    let base = rig.listen().await;
    let (first, _) = arr_as("series", &base, 1).await;
    let (second, id) = arr_as("more series", &base, 1).await;
    let arrs = [first.arr.clone(), second.arr.clone()];
    let sid = rig.session(1).await;
    let tv = [("category", "tv")];
    let running = Pack::single("Part 1.mkv", 50_000);
    rig.torrents.set_paused(true).await.unwrap();
    assert_eq!(rig.add_file(&sid, running.torrent(), &tv).await.body, "Ok.");

    rig.discovery.discover(&arrs).await;
    assert_eq!(rig.discovery.arr_of(ONE), None);
    let job = rig.db.client_torrents(ONE).await.unwrap().remove(0);
    assert_eq!(job.arr_instance, None, "nobody knows whose it is");
    let more = Pack::single("Part 2.mkv", 50_000);
    assert_eq!(rig.add_file(&sid, more.torrent(), &tv).await.body, "Fails.");
    let (reason, seen) = rig.history().await.remove(0);
    assert!(
        reason.contains("more series and series") && !seen,
        "{reason}"
    );
    let view = serde_json::to_value(rig.qbit.view().await.unwrap()).unwrap();
    assert_eq!(view[0]["warnings"], json!([reason]));
    assert_eq!(view[0]["refused_last_day"], 1);
    let gone = [("hashes", running.hash()), ("deleteFiles", "true")];
    let answer = rig.post(&sid, "torrents/delete", &gone).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(rig.rows(&sid).await.len(), 1);

    // Each with its own, all is well.
    let own = client(2, None);
    second.edit(id, "username", json!(own.username));
    second.password(id, &own.password.0);
    rig.discovery.discover(&arrs).await;
    assert_eq!(rig.discovery.arr_of(ONE), Some(first.arr.id));
    assert_eq!(rig.discovery.arr_of(TWO), Some(second.arr.id));
    let answer = rig.post(&sid, "torrents/delete", &gone).await;
    assert_eq!(answer.status, StatusCode::OK);
}

/// The password of the webhook `arr` holds.
fn hook_password(arr: &FakeArr) -> String {
    let hooks = arr.lib().hooks.clone();
    assert_eq!(hooks.len(), 1, "one webhook for both kinds of client");
    let fields = hooks[0]["fields"].as_array().unwrap();
    let field = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap()["value"].clone();
    assert!(field("url").as_str().unwrap().ends_with("/webhook"));
    field("password").as_str().unwrap().to_owned()
}

/// An Arr changes from the shared credential to its own without losing an event, and one
/// without a torrent client never changes.
#[tokio::test(flavor = "multi_thread")]
async fn an_arr_with_a_torrent_client_gets_its_own_webhook_secret() {
    let rig = Rig::new().await;
    let base = rig.listen().await;
    let root = base.trim_end_matches(crate::qbit::BASE).to_owned();
    let key = "placeholder-sab".to_owned();
    let mut settings = rig.config.read().await.settings().clone();
    settings.sab.api_key.0.clone_from(&key);
    let (mixed, usenet) = (
        FakeArr::start("mixed", Profile::Sonarr).await,
        FakeArr::start("usenet", Profile::Radarr).await,
    );
    let (new, _) = arr_as("new", &base, 2).await;
    settings.arr_instances = [&mixed, &usenet, &new].map(FakeArr::instance).into();
    settings.arr_instances[2].enabled = false;
    rig.config.write().await.save(settings).await.unwrap();
    // The SAB client uses the path SABnzbd has by default.
    mixed.add_sab(&format!("{root}/sabnzbd"), &key);
    usenet.add_sab(&root, &key);
    let arrs = [mixed.arr.clone(), usenet.arr.clone()];
    let http = reqwest::Client::new();
    let send = async |arr: &FakeArr, password: &str| {
        http.post(format!("{root}/api/v1/arr/{}/webhook", arr.arr.id))
            .basic_auth("infinidysk", Some(password))
            .body(json!({ "eventType": "Test" }).to_string())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    // An Arr sends an event once, also one from before anyone looked at it.
    assert_eq!(
        (send(&mixed, &key).await, send(&new, &key).await),
        (200, 404)
    );
    rig.discovery.discover(&arrs).await;
    assert_eq!(
        (hook_password(&mixed), hook_password(&usenet)),
        (key.clone(), key.clone())
    );
    assert_eq!(
        (send(&mixed, &key).await, send(&mixed, "wrong").await),
        (200, 401)
    );

    let login = client(1, None);
    mixed.add_qbit(&base, &login.username, &login.password.0);
    rig.discovery.discover(&arrs).await;
    let secret = hook_password(&mixed);
    assert_ne!(secret, key);
    assert_eq!(hook_password(&usenet), key);
    let url = rig
        .discovery
        .status()
        .instances
        .into_iter()
        .find(|i| i.name == "mixed");
    let url = url.unwrap().webhook_url.unwrap();
    assert_eq!(url, format!("{root}/api/v1/arr/{}/webhook", mixed.arr.id));
    // Events that the Arr sent with the earlier credential still count, until one arrives
    // with the new one. That of another Arr never does.
    assert_eq!(send(&mixed, &key).await, 200);
    assert_eq!(send(&usenet, &secret).await, 401);
    assert_eq!(send(&mixed, &secret).await, 200);
    assert_eq!(
        (send(&mixed, &key).await, send(&usenet, &key).await),
        (401, 200)
    );

    // It keeps the secret after a restart and without the torrent client.
    let again = Discovery::new(
        Arc::clone(&rig.config),
        Arc::default(),
        Arc::clone(&rig.discovery.queue),
    );
    let again = again.unwrap();
    // Until it was asked, that secret says it can get torrents, also while its test fails.
    assert!(!again.has_torrent_client(mixed.arr.id));
    again.restore().await;
    let can = |discovery: &Discovery| {
        (
            discovery.has_torrent_client(mixed.arr.id),
            discovery.has_torrent_client(usenet.arr.id),
        )
    };
    assert_eq!(can(&again), (true, false));
    mixed.password(2, "placeholder-wrong");
    rig.discovery.discover(&arrs).await;
    assert_eq!(logins(&rig, &mixed), [None]);
    assert_eq!(can(&rig.discovery), (true, false));
    let known = again.hook_secrets.get(&rig.db, mixed.arr.id).await;
    let known = known.unwrap().unwrap();
    assert!(known.secret == secret && !known.previous);
    let settings = {
        let mut settings = rig.config.read().await.settings().clone();
        settings.torrents.clients.clear();
        settings
    };
    rig.config.write().await.save(settings).await.unwrap();
    rig.discovery.discover(&arrs).await;
    assert_eq!(logins(&rig, &mixed), []);
    assert_eq!(hook_password(&mixed), secret);
    assert_eq!(can(&rig.discovery), (false, false), "it has none");

    // One that never had another credential accepts only its own from the start.
    let mut settings = rig.config.read().await.settings().clone();
    settings.torrents.clients = vec![client(1, None), client(2, None)];
    settings.arr_instances[2].enabled = true;
    rig.config.write().await.save(settings).await.unwrap();
    rig.discovery.discover(std::slice::from_ref(&new.arr)).await;
    let secret = hook_password(&new);
    assert_eq!(
        (send(&new, &key).await, send(&new, &secret).await),
        (401, 200)
    );

    // A new secret takes the place of those of Arrs that are gone.
    let secrets = &rig.discovery.hook_secrets;
    let has = |arr: &FakeArr| secrets.has(arr.arr.id);
    assert!(has(&mixed) && has(&new));
    let only = [new.arr.id].into();
    secrets.ensure(&rig.db, new.arr.id, &only).await.unwrap();
    assert!(has(&mixed), "nothing was written");
    let next = Uuid::now_v7();
    secrets.ensure(&rig.db, next, &only).await.unwrap();
    assert!(!has(&mixed) && has(&new) && secrets.has(next));
    let stored = rig.db.config().await.unwrap();
    let stored = stored.iter().find(|(key, _)| key == "arr.webhook_secrets");
    let gone = mixed.arr.id.to_string();
    assert!(stored.is_some_and(|(_, secrets)| !secrets.contains(&gone)));
}

/// An app that names no category gets the default folder, with the media its Arr imports.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_a_category_uses_the_default_one() {
    let rig = Rig::new().await;
    let base = rig.listen().await;
    let lidarr = FakeArr::start("music", Profile::Lidarr).await;
    let login = client(1, None);
    let id = lidarr.add_qbit(&base, &login.username, &login.password.0);
    lidarr.edit(id, "tvCategory", json!(""));
    rig.discovery
        .discover(std::slice::from_ref(&lidarr.arr))
        .await;
    let known: Vec<Known> = rig.discovery.lock().values().cloned().collect();
    let owners = torrent_owners(&known);
    assert_eq!(owners.keys().collect::<Vec<_>>(), [""]);
    assert_eq!(owners[""].0, BTreeSet::from([Kind::Audio]));
    assert_eq!(
        rig.discovery.torrent_folders(),
        HashSet::from(["default".to_owned()])
    );
    let categories = rig.discovery.verified_categories(lidarr.arr.id);
    assert_eq!(categories, ["default"]);
    let view = serde_json::to_value(rig.qbit.view().await.unwrap()).unwrap();
    assert_eq!(view[0]["arrs"][0]["categories"], json!([]));

    // Its files are music, not the video a category without an Arr must have.
    let sid = rig.session(1).await;
    let album = Pack::single("Track 1.flac", 50_000);
    rig.fake.hold(&album, Supply::Cached);
    let none = [("category", "")];
    assert_eq!(rig.add_file(&sid, album.torrent(), &none).await.body, "Ok.");
    let job = async || rig.db.client_torrents(ONE).await.unwrap().remove(0);
    while job().await.state.is_active() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let job = job().await;
    assert_eq!(job.state, infinidysk_db::torrents::TorrentState::Completed);
    let storage = job.storage.unwrap();
    assert!(storage.contains("/default/"), "{storage}");
}

#[test]
fn a_probe_counts_only_at_the_address_that_works() {
    let call = "/qbittorrent/infinidysk-probe-0123abcd/api/v2/auth/login";
    let plain = "/qbittorrent/api/v2/auth/login".to_owned();
    assert_eq!(torrent_nonce(call), Some(("0123abcd", plain)));
    for other in [
        "/infinidysk-probe-0123abcd/api/v2/auth/login",
        "/qbittorrent/infinidysk-probe-/api/v2/auth/login",
        "/qbittorrent/infinidysk-probe-xyz/api/v2/auth/login",
        "/qbittorrent/infinidysk-probe-0123abcd/api",
        "/qbittorrent/api/v2/auth/login",
        "/other/qbittorrent/infinidysk-probe-0123abcd/api/v2/auth/login",
    ] {
        assert_eq!(torrent_nonce(other), None, "{other}");
    }
    assert_eq!(nonce(call), None);
}
