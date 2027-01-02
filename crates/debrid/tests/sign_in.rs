//! Signing in with a code, and the tokens that Real-Debrid gives for it.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

mod common;

use std::time::Duration;

use common::{ID, Rig, config, skip};
use futures_util::future::join_all;
use infinidysk_debrid::{
    Account, AccountConfig, Error, ReadLimits, ReadMode, Service, SignIn, Suspension,
};
use infinidysk_testkit::debrid::{ApiFault, Call, Options, Pack, Supply, When};
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;

const HOUR: Duration = Duration::from_hours(1);

fn service(rig: &Rig) -> Service {
    rig.account.service()
}

async fn start(rig: &Rig) -> SignIn {
    rig.accounts.sign_in(service(rig)).await.unwrap()
}

/// What a confirmed sign-in gives for the settings.
async fn sign_in(rig: &Rig) -> String {
    let started = start(rig).await;
    rig.fake.confirm_code(started.code());
    rig.accounts.signed_in(&started).await.unwrap().unwrap()
}

/// An account of Real-Debrid that somebody signed in with, and that string.
async fn signed_in(options: Options) -> (Rig, String) {
    let mut rig = Rig::new(options, ReadLimits::BALANCED).await;
    let saved = sign_in(&rig).await;
    rig.accounts.apply(vec![AccountConfig {
        token: saved.clone(),
        ..config(&rig.fake)
    }]);
    rig.account = rig.accounts.get(ID).unwrap();
    assert!(rig.account.resume());
    (rig, saved)
}

async fn works(account: &Account) {
    account.profile().await.unwrap();
}

#[tokio::test]
async fn a_confirmed_code_gives_the_account_its_access() {
    for rig in Rig::both().await {
        let started = start(&rig).await;
        assert!(started.page().as_str().starts_with("https://"));
        assert_eq!(started.every(), Duration::from_secs(5));
        assert!(started.lasts() >= Duration::from_mins(10));
        assert_eq!(rig.accounts.signed_in(&started).await, Ok(None));
        rig.fake.confirm_code(started.code());
        let saved = rig.accounts.signed_in(&started).await.unwrap().unwrap();
        // `TorBox` gives the person's own key. Real-Debrid gives one that is ours.
        assert_eq!(saved == rig.fake.token(), rig.is_torbox());
        works(&rig.accounts.unsaved(service(&rig), saved.clone())).await;

        let text = format!("{started:?} {:?}", rig.accounts);
        for secret in saved.split(':').chain([started.code()]) {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[tokio::test]
async fn an_outage_while_a_person_confirms_only_takes_longer() {
    for rig in Rig::both().await {
        let started = start(&rig).await;
        rig.fake.confirm_code(started.code());
        for _ in 0..3 {
            rig.fake
                .fault(Call::SignIn, When::Once, ApiFault::Status(502));
            let answer = rig.accounts.signed_in(&started).await;
            assert!(matches!(answer, Err(Error::Unavailable(_))), "{answer:?}");
        }
        assert!(rig.accounts.signed_in(&started).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn a_code_ends() {
    for rig in Rig::both().await {
        let started = start(&rig).await;
        skip(started.lasts()).await;
        let answer = rig.accounts.signed_in(&started).await;
        // Real-Debrid says the same as before.
        let ended = matches!(answer, Err(Error::Refused(_)));
        assert!(ended == rig.is_torbox() && (ended || answer == Ok(None)));
    }
}

/// Many calls at once, a test of the saved account and a second account object.
#[tokio::test]
async fn one_token_serves_everybody() {
    let (rig, saved) = signed_in(Options::real_debrid()).await;
    let before = rig.fake.calls(Call::SignIn);
    join_all((0..8).map(|_| works(&rig.account))).await;
    works(&rig.accounts.unsaved(Service::RealDebrid, saved)).await;
    assert_eq!(rig.fake.calls(Call::SignIn), before + 1);
}

#[tokio::test]
async fn a_new_token_comes_before_the_old_one_ends_and_nobody_waits_for_it() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    works(&rig.account).await;
    let before = rig.fake.calls(Call::SignIn);
    skip(22 * HOUR).await;
    works(&rig.account).await;
    assert_eq!(rig.fake.calls(Call::SignIn), before, "not due yet");

    // The sign-in server is silent, and the old token still works.
    rig.fake.fault(Call::SignIn, When::Always, ApiFault::Hang);
    skip(HOUR + HOUR / 2).await;
    let asked = Instant::now();
    for _ in 0..3 {
        works(&rig.account).await;
    }
    assert!(asked.elapsed() < Duration::from_secs(5), "it waited");
    while rig.fake.calls(Call::SignIn) == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(rig.fake.calls(Call::SignIn), before + 1, "one at a time");

    // It answers again. The silent try gives up, and the next one is not at once.
    rig.fake.clear_faults();
    skip(Duration::from_secs(31)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    works(&rig.account).await;
    assert_eq!(rig.fake.calls(Call::SignIn), before + 1, "it pauses");
    skip(Duration::from_secs(16)).await;
    works(&rig.account).await;
    while rig.fake.calls(Call::SignIn) < before + 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    skip(HOUR).await;
    works(&rig.account).await;
    assert_eq!(rig.fake.calls(Call::SignIn), before + 2);
}

#[tokio::test]
async fn an_outage_of_the_sign_in_is_no_rejection() {
    for fault in [ApiFault::Status(503), ApiFault::Status(403)] {
        let (rig, _) = signed_in(Options::real_debrid()).await;
        rig.fake.fault(Call::SignIn, When::Always, fault);
        let answer = rig.account.profile().await;
        assert!(matches!(answer, Err(Error::Unavailable(_))), "{answer:?}");
        // Whoever asks right after that gets the same answer without a new try.
        let calls = rig.fake.calls(Call::SignIn);
        assert_eq!(rig.account.profile().await, answer);
        assert_eq!(rig.fake.calls(Call::SignIn), calls);
        assert_eq!(rig.account.suspension(), None);
        rig.fake.clear_faults();
        skip(Duration::from_secs(16)).await;
        works(&rig.account).await;
    }
}

#[tokio::test]
async fn a_token_that_ends_early_is_replaced_while_somebody_reads() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    let pack = Pack::single("placeholder-film.mkv", 3_000_000);
    rig.fake.hold(&pack, Supply::Cached);
    let file = rig.file(&pack, 0).await;
    for _ in 0..3 {
        rig.fake.end_access_tokens();
        let mut reader = rig
            .account
            .open(file.clone(), ReadMode::Playback, None)
            .unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert!(pack.matches(0, 0, &bytes) && bytes.len() == 3_000_000);
        // Also when several calls find out at once.
        rig.fake.end_access_tokens();
        let before = rig.fake.calls(Call::SignIn);
        join_all((0..4).map(|_| works(&rig.account))).await;
        assert_eq!(rig.fake.calls(Call::SignIn), before + 1);
    }
    assert_eq!(rig.account.suspension(), None);
}

/// The page of a proxy in between says nothing about the token.
#[tokio::test]
async fn a_page_with_the_status_of_a_rejection_takes_no_token_away() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    works(&rig.account).await;
    let before = rig.fake.calls(Call::SignIn);
    rig.fake
        .fault(Call::User, When::Once, ApiFault::Status(401));
    assert!(rig.account.profile().await.is_err());
    works(&rig.account).await;
    assert_eq!(rig.fake.calls(Call::SignIn), before);
    assert_eq!(rig.account.suspension(), None);
}

#[tokio::test]
async fn a_withdrawn_permission_suspends_the_account() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    works(&rig.account).await;
    rig.fake.withdraw_sign_ins();
    assert_eq!(rig.account.profile().await, Err(Error::Unauthorized));
    assert_eq!(rig.account.suspension(), Some(Suspension::Unauthorized));
}

/// The service takes none of its own tokens. More of them would not help.
#[tokio::test]
async fn tokens_that_are_all_rejected_are_not_tried_for_ever() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    rig.fake
        .fault(Call::User, When::Always, ApiFault::error("8"));
    let before = rig.fake.calls(Call::SignIn);
    assert_eq!(rig.account.profile().await, Err(Error::Unauthorized));
    assert_eq!(rig.fake.calls(Call::SignIn), before + 2);
    assert_eq!(rig.fake.calls(Call::User), 2);
    assert_eq!(rig.account.suspension(), Some(Suspension::Unauthorized));
}

/// The caller gives up before the sign-in server answers. The next one has the token.
#[tokio::test]
async fn a_slow_renewal_ends_without_the_call_that_started_it() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    let before = rig.fake.calls(Call::SignIn);
    rig.fake
        .fault(Call::SignIn, When::Once, ApiFault::Slow(200));
    let gone = tokio::time::timeout(Duration::from_millis(50), rig.account.profile()).await;
    assert!(gone.is_err());
    works(&rig.account).await;
    assert_eq!(rig.fake.calls(Call::SignIn), before + 1);
}

/// An account that is switched off while a call waits for a token sends nothing any more.
#[tokio::test]
async fn nothing_is_sent_for_an_account_that_was_suspended_meanwhile() {
    let (rig, _) = signed_in(Options::real_debrid()).await;
    rig.fake
        .fault(Call::SignIn, When::Once, ApiFault::Slow(200));
    let pack = Pack::single("placeholder-film.mkv", 3_000_000);
    rig.fake.hold(&pack, Supply::Cached);
    let (account, source) = (rig.account.clone(), common::magnet(&pack));
    let add = tokio::spawn(async move { account.add(&source, true).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    rig.account.suspend(Suspension::Disabled);
    let answer = add.await.unwrap();
    assert_eq!(answer, Err(Error::Suspended(Suspension::Disabled)));
    assert_eq!(rig.fake.calls(Call::Add), 0);
}
