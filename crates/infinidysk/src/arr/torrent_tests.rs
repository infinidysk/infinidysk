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
    let sid = rig.session(1).await;
    assert!(!asked_to_look(&rig).await, "a login alone says nothing");
    rig.rows(&sid).await;
    assert!(asked_to_look(&rig).await);
    rig.rows(&sid).await;
    assert!(!asked_to_look(&rig).await, "not at every call");
    let pack = Pack::single("Part.mkv", 50_000);
    rig.fake.hold(&pack, Supply::Cached);
    let tv = [("category", "tv")];
    assert_eq!(rig.add_file(&sid, pack.torrent(), &tv).await.body, "Ok.");
    assert!(asked_to_look(&rig).await, "its files need an owner soon");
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
