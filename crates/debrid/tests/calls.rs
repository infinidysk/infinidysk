//! Account calls against both simulated services.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

mod common;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{ID, Rig, bind, config, hash, id, layout, magnet, skip, torrent};
use infinidysk_debrid::{
    Added, Cursor, Error, FileRef, Lookup, ReadLimits, ReadMode, RemoteState, Suspended,
    Suspension, match_files,
};
use infinidysk_testkit::debrid::{
    ApiFault, Call, ETag, HostFault, ListChange, Options, Pack, RepeatAdd, Shape, Stage, Supply,
    Target, When,
};
use tokio::io::AsyncReadExt;

const NOTHING: [String; 0] = [];

fn pack() -> Pack {
    Pack::season("placeholder-pack", 3, 5_000_000)
}

#[tokio::test]
async fn a_strict_add_never_starts_a_download() {
    let rig = Rig::torbox().await;
    let (cached, other) = (pack(), Pack::single("placeholder-file.mkv", 9_000));
    rig.fake.hold(&cached, Supply::Cached);
    rig.fake.hold(&other, Supply::Download { rate: 1_000 });
    // The cache hint is wrong, and must not matter.
    rig.fake.claim_cached(&other, true);

    for source in [magnet(&cached), torrent(&cached)] {
        let Added::Item(item) = rig.account.add(&source, false).await.unwrap() else {
            panic!("an existing item without a lookup");
        };
        let remote = rig.item(item.as_str()).await;
        assert_eq!(remote.hash, hash(&cached));
        assert_eq!(remote.state, RemoteState::Complete);
        assert!(remote.added_at.is_some());
    }
    for source in [magnet(&other), torrent(&other)] {
        assert_eq!(rig.account.add(&source, false).await, Err(Error::NotCached));
    }
    assert_eq!(rig.account.find(hash(&other)).await, Ok(vec![]));
    assert_eq!(rig.fake.downloads_started(), NOTHING);
    for call in rig.fake.log().iter().filter(|r| r.call == Call::Add) {
        assert_eq!(call.params.get("add_only_if_cached").unwrap(), "true");
        assert_eq!(call.params.get("allow_zip").unwrap(), "false");
        assert_eq!(call.params.get("seed").unwrap(), "3");
        assert!(!call.params.contains_key("as_queued"));
    }
}

#[tokio::test]
async fn a_strict_real_debrid_add_only_looks_at_the_account() {
    let rig = Rig::real_debrid().await;
    let pack = pack();
    rig.fake.hold(&pack, Supply::Cached);
    for stage in [
        Stage::WaitingForSelection,
        Stage::Downloading,
        Stage::Expired,
    ] {
        rig.fake.users_item(&pack, stage);
        assert_eq!(
            rig.account.add(&magnet(&pack), false).await,
            Err(Error::NotCached)
        );
    }
    let ready = rig.fake.users_item(&pack, Stage::Ready);
    let Added::Existing(held) = rig.account.add(&torrent(&pack), false).await.unwrap() else {
        panic!("an item was added");
    };
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].id.as_str(), ready);
    assert_eq!(held[0].files.len(), layout(&pack).len());

    // Without permission not even a selection goes out.
    let files = [held[0].files[0].id.clone()];
    let refused = rig.account.select(&held[0].id, &files, false).await;
    assert!(matches!(refused, Err(Error::Refused(_))));
    for call in [Call::Add, Call::Select, Call::Control] {
        assert_eq!(rig.fake.calls(call), 0, "{call:?}");
    }
    assert!(rig.fake.created().is_empty() && rig.fake.touched().is_empty());
}

#[tokio::test]
async fn an_allowed_add_downloads_the_selected_files() {
    for rig in Rig::both().await {
        let pack = pack();
        rig.fake.hold(&pack, Supply::Download { rate: 1_000_000 });
        let Added::Item(item) = rig.account.add(&magnet(&pack), true).await.unwrap() else {
            panic!("an item without an add");
        };
        rig.fake.advance(Duration::from_secs(1));
        if !rig.is_torbox() {
            let remote = rig.item(item.as_str()).await;
            assert_eq!(remote.state, RemoteState::NeedsSelection);
            let wanted = bind(&remote, &pack, 0).unwrap().file;
            let none = rig.account.select(&item, &[], true).await;
            assert!(
                matches!(none, Err(Error::Refused(_))),
                "nothing is not everything"
            );
            rig.account
                .select(&item, std::slice::from_ref(&wanted), true)
                .await
                .unwrap();
            // The answer may get lost, so the same again is fine and another one is not.
            rig.account
                .select(&item, std::slice::from_ref(&wanted), true)
                .await
                .unwrap();
            let other = bind(&remote, &pack, 2).unwrap().file;
            let changed = rig.account.select(&item, &[other], true).await;
            assert!(matches!(changed, Err(Error::Refused(_))));
            assert_eq!(rig.fake.calls(Call::Select), 1);
            let selected = rig.item(item.as_str()).await.files;
            assert_eq!(selected.iter().filter(|f| f.selected).count(), 1);
        }
        rig.fake.advance(Duration::from_secs(3));
        let RemoteState::Downloading { done, total, .. } = rig.item(item.as_str()).await.state
        else {
            panic!("not downloading");
        };
        assert!(done > 0 && done < total, "{done} of {total}");
        rig.fake.advance(Duration::from_mins(5));
        assert_eq!(rig.item(item.as_str()).await.state, RemoteState::Complete);
        assert_eq!(rig.fake.downloads_started(), [pack.hash()]);
        for add in rig
            .fake
            .log()
            .iter()
            .filter(|r| r.call == Call::Add && rig.is_torbox())
        {
            assert_eq!(add.params.get("seed").unwrap(), "3", "no seeding");
            assert!(!add.params.contains_key("as_queued"));
        }
        assert_eq!(rig.fake.deleted(), NOTHING);
    }
}

/// A service where every add makes another item, which the list shows only later. Whoever
/// adds again without looking, or takes the first empty look for an answer, ends up with two.
#[tokio::test]
async fn a_lost_add_reply_is_reported_once_and_found_by_hash() {
    let delay = Duration::from_mins(5);
    for mut options in [Options::torbox(), Options::real_debrid()] {
        options.repeat_add = RepeatAdd::NewItem;
        options.timings.list_delay = delay;
        for fault in [ApiFault::LostReply, ApiFault::Malformed, ApiFault::Empty] {
            for downloads in [true, false] {
                let rig = Rig::new(options.clone(), ReadLimits::BALANCED).await;
                if !rig.is_torbox() && !downloads {
                    // A strict add sends nothing here that could get lost.
                    continue;
                }
                let pack = pack();
                rig.fake.hold(&pack, Supply::Cached);
                rig.fake.fault(Call::Add, When::Once, fault.clone());
                let lost = rig
                    .account
                    .add(&magnet(&pack), downloads)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(lost, Error::Unavailable(_) | Error::Malformed(_)),
                    "{fault:?}: {lost:?}"
                );
                assert_eq!(rig.account.find(hash(&pack)).await, Ok(vec![]), "not yet");
                rig.fake.advance(delay);
                let found = rig.account.find(hash(&pack)).await.unwrap();
                let [item] = found.as_slice() else {
                    panic!("{fault:?}: {} items", found.len());
                };
                assert_eq!([item.id.as_str().to_owned()][..], rig.fake.created());
                assert!(item.added_at.is_some());
                let calls: Vec<Call> = rig.fake.log().iter().map(|r| r.call).collect();
                assert_eq!(calls[0], Call::Add);
                assert!(!calls[1..].contains(&Call::Add), "only looked: {calls:?}");
                assert!(calls[1..].contains(&Call::List));
                assert_eq!(rig.fake.deleted(), NOTHING);
            }
        }
    }
}

#[tokio::test]
async fn an_add_without_an_answer_times_out_and_is_not_repeated() {
    for rig in Rig::both().await {
        let pack = pack();
        rig.fake.fault(Call::Add, When::Always, ApiFault::Hang);
        let (account, source) = (rig.account.clone(), magnet(&pack));
        let add = tokio::spawn(async move { account.add(&source, true).await });
        while rig.fake.calls(Call::Add) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        skip(Duration::from_secs(31)).await;
        assert_eq!(add.await.unwrap(), Err(Error::Timeout));
        assert_eq!(rig.fake.calls(Call::Add), 1);
    }
}

#[tokio::test]
async fn several_items_of_one_torrent_are_all_reported() {
    for rig in Rig::both().await {
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        let ids: HashSet<_> = [Stage::Ready, Stage::Ready, Stage::Downloading]
            .into_iter()
            .map(|stage| rig.fake.users_item(&pack, stage))
            .collect();
        let found = rig.account.find(hash(&pack)).await.unwrap();
        assert_eq!(found.len(), 3);
        let seen: HashSet<_> = found.iter().map(|r| r.id.as_str().to_owned()).collect();
        assert_eq!(seen, ids, "no guess which one is meant");
    }
}

#[tokio::test]
async fn a_torrent_in_the_services_own_queue_is_found_and_never_gone() {
    let rig = Rig::torbox().await;
    let pack = pack();
    rig.fake.hold(&pack, Supply::Cached);
    rig.fake.users_item(&pack, Stage::Queued);
    let found = rig.account.find(hash(&pack)).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].state, RemoteState::Resolving);
    let Lookup::Found(still) = rig.account.remote(&found[0].id).await.unwrap() else {
        panic!("gone from the queue");
    };
    assert_eq!(still, found[0]);
    // It starts and gets an item. The old id leads there.
    let item = rig.fake.users_item(&pack, Stage::Ready);
    let Lookup::Found(started) = rig.account.remote(&found[0].id).await.unwrap() else {
        panic!("gone after it started");
    };
    assert_eq!(started.id.as_str(), item);
    // A queue entry without a trace proves nothing.
    let lost = id(&format!("queued:{}", "0123456789".repeat(4)));
    assert!(matches!(
        rig.account.remote(&lost).await,
        Err(Error::Unavailable(_))
    ));
}

#[tokio::test]
async fn equal_names_and_sizes_match_by_their_folders() {
    for (torbox, padding, top) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let options = Options {
            lists_padding: padding,
            top_folder: top,
            ..if torbox {
                Options::torbox()
            } else {
                Options::real_debrid()
            }
        };
        let rig = Rig::new(options, ReadLimits::BALANCED).await;
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        rig.fake.shape(&pack, Shape::FilesReversed);
        let item = rig.item(&rig.fake.users_item(&pack, Stage::Ready)).await;
        for file in pack.visible() {
            let bound = bind(&item, &pack, file.index).unwrap();
            assert!(bound.path.ends_with(&file.path), "{:?}", bound.path);
            assert_eq!(bound.size, file.size);
        }
    }
}

#[tokio::test]
async fn an_item_that_is_not_the_torrent_is_refused() {
    for shape in [
        Shape::Renamed,
        Shape::Resized,
        Shape::FileMissing,
        Shape::FileExtra,
        Shape::Flattened,
        Shape::Zipped,
        Shape::Rar,
    ] {
        for rig in Rig::both().await {
            let pack = pack();
            rig.fake.hold(&pack, Supply::Cached);
            rig.fake.shape(&pack, shape);
            let item = rig.item(&rig.fake.users_item(&pack, Stage::Ready)).await;
            let matched = match_files(&item, &layout(&pack));
            if !rig.is_torbox() && matches!(shape, Shape::Zipped | Shape::Rar) {
                // The files still look right here. Their one link gives the archive away.
                let file = bind(&item, &pack, 0).unwrap();
                let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
                let error = reader.read_u8().await.unwrap_err();
                assert!(
                    matches!(Error::of(&error), Some(Error::Refused(_))),
                    "{error}"
                );
                assert_eq!(rig.fake.calls(Call::Link), 0);
            } else {
                assert!(
                    matches!(matched, Err(Error::Refused(_))),
                    "{shape:?}: {matched:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn twins_that_no_link_can_tell_apart_are_refused() {
    let rig = Rig::real_debrid().await;
    let pack = pack();
    rig.fake.hold(&pack, Supply::Cached);
    let twins: Vec<_> = pack
        .visible()
        .filter(|f| f.joined().ends_with("2_English.srt"))
        .collect();
    let item = rig
        .item(&rig.fake.users_item(&pack, Stage::WaitingForSelection))
        .await;
    let ids: Vec<_> = twins
        .iter()
        .map(|f| bind(&item, &pack, f.index).unwrap().file)
        .collect();
    let refused = rig.account.select(&item.id, &ids, true).await;
    assert!(matches!(refused, Err(Error::Refused(_))));
    assert_eq!(rig.fake.calls(Call::Select), 0);

    // In an account that selected them before, only the twins are out of reach.
    let file = rig.file(&pack, twins[0].index).await;
    let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
    let error = reader.read_u8().await.unwrap_err();
    assert!(
        matches!(Error::of(&error), Some(Error::Refused(_))),
        "{error}"
    );
    let video = rig.file(&pack, 0).await;
    let mut reader = rig.account.open(video, ReadMode::Probe, None).unwrap();
    assert_eq!(reader.read_u8().await.unwrap(), pack.bytes(0, 0..1)[0]);
}

/// Every documented error that can answer a lookup, and what it has to become.
#[tokio::test]
async fn documented_errors_get_a_meaning() {
    type Check = fn(&Error) -> bool;
    let unauthorized: Check = |e| *e == Error::Unauthorized;
    let plan: Check = |e| matches!(e, Error::Plan(_));
    let quota: Check = |e| matches!(e, Error::Quota { .. });
    let busy: Check = |e| *e == Error::Busy;
    let refused: Check = |e| matches!(e, Error::Refused(_));
    let throttled: Check = |e| matches!(e, Error::Throttled { .. });
    let failing: Check = |e| matches!(e, Error::Unavailable(_));

    let torbox: &[(&str, Check)] = &[
        ("BAD_TOKEN", unauthorized),
        ("NO_AUTH", unauthorized),
        ("AUTH_ERROR", unauthorized),
        ("MONTHLY_LIMIT", quota),
        ("COOLDOWN_LIMIT", quota),
        ("DAILY_BANDWIDTH_LIMIT_EXCEEDED", quota),
        ("ACTIVE_LIMIT", busy),
        ("DOWNLOAD_TOO_LARGE", refused),
        ("ITEM_NOT_ALLOWED", refused),
        ("BOZO_TORRENT", refused),
        ("RATE_LIMIT_EXCEEDED", throttled),
        ("AUTH_UNAVAILABLE", failing),
        ("DATABASE_ERROR", failing),
        ("DOWNLOAD_SERVER_ERROR", failing),
    ];
    let real_debrid: &[(&str, Check)] = &[
        ("8", unauthorized),
        ("9", plan),
        ("14", plan),
        ("20", plan),
        ("22", plan),
        ("23", quota),
        ("36", quota),
        ("21", busy),
        ("29", refused),
        ("30", refused),
        ("35", refused),
        ("5", throttled),
        ("34", throttled),
        ("25", failing),
        ("-1", failing),
        ("33", failing),
    ];
    for torbox_side in [true, false] {
        for (name, is_right) in if torbox_side { torbox } else { real_debrid } {
            let rig = if torbox_side {
                Rig::torbox().await
            } else {
                Rig::real_debrid().await
            };
            let pack = pack();
            rig.fake.hold(&pack, Supply::Cached);
            rig.fake.fault(Call::Add, When::Once, ApiFault::error(name));
            let error = rig.account.add(&magnet(&pack), true).await.unwrap_err();
            assert!(is_right(&error), "{name}: {error:?}");
            let ends = matches!(error, Error::Unauthorized | Error::Plan(_));
            assert_eq!(rig.account.suspension().is_some(), ends, "{name}");
        }
    }
}

#[tokio::test]
async fn undocumented_real_debrid_statuses_get_a_meaning_too() {
    let rig = Rig::real_debrid().await;
    let pack = pack();
    rig.fake.hold(&pack, Supply::Cached);
    let source = magnet(&pack);
    rig.fake.fault(Call::Add, When::Once, ApiFault::Status(509));
    assert_eq!(rig.account.add(&source, true).await, Err(Error::Busy));
    rig.fake.fault(Call::Add, When::Once, ApiFault::Status(451));
    let blocked = rig.account.add(&source, true).await;
    assert!(matches!(blocked, Err(Error::Refused(_))), "{blocked:?}");

    let item = rig
        .item(&rig.fake.users_item(&pack, Stage::WaitingForSelection))
        .await;
    let video = bind(&item, &pack, 0).unwrap().file;
    rig.fake
        .fault(Call::Select, When::Once, ApiFault::Status(509));
    let busy = rig.account.select(&item.id, &[video], true).await;
    assert_eq!(busy, Err(Error::Busy));

    // A file that is gone behind its link is no reason to try for a minute.
    let file = rig.file(&pack, 0).await;
    for (code, gone) in [("24", true), ("35", true), ("36", false)] {
        rig.account.resume();
        rig.fake
            .fault(Call::Link, When::Once, ApiFault::error(code));
        let mut reader = rig
            .account
            .open(file.clone(), ReadMode::Playback, None)
            .unwrap();
        let error = reader.read_u8().await.unwrap_err();
        let error = Error::of(&error).unwrap();
        assert_eq!(
            matches!(error, Error::Refused(_)),
            gone,
            "{code}: {error:?}"
        );
        assert_eq!(
            matches!(error, Error::Quota { .. }),
            !gone,
            "{code}: {error:?}"
        );
    }
}

#[tokio::test]
async fn one_torrent_the_plan_forbids_does_not_suspend_the_account() {
    let rig = Rig::torbox().await;
    let pack = pack();
    let forbidden = || ApiFault::error("PLAN_RESTRICTED_FEATURE");
    rig.fake.fault(Call::Add, When::Once, forbidden());
    let error = rig.account.add(&magnet(&pack), true).await.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    assert_eq!(rig.account.suspension(), None);

    // The whole plan is meant when a listing fails the same way.
    rig.fake.fault(Call::Add, When::Once, forbidden());
    rig.fake.fault(Call::List, When::Once, forbidden());
    let error = rig.account.add(&magnet(&pack), true).await.unwrap_err();
    assert!(matches!(error, Error::Plan(_)), "{error:?}");
    assert_eq!(rig.account.suspension(), Some(Suspension::Plan));
}

#[tokio::test]
async fn only_the_service_itself_can_say_that_an_item_is_gone() {
    for rig in Rig::both().await {
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        let item = rig.fake.users_item(&pack, Stage::Ready);
        for fault in [
            ApiFault::Status(404),
            ApiFault::Status(401),
            ApiFault::Status(403),
            ApiFault::Status(410),
            ApiFault::Status(500),
            ApiFault::Status(200),
            ApiFault::Empty,
            ApiFault::Malformed,
            ApiFault::NoWork,
        ] {
            rig.fake.fault(Call::Item, When::Once, fault.clone());
            let error = rig.account.remote(&id(&item)).await.unwrap_err();
            assert!(
                matches!(error, Error::Malformed(_) | Error::Unavailable(_)),
                "{fault:?}: {error:?}"
            );
            assert_eq!(rig.account.suspension(), None, "{fault:?}");
        }
        // Another endpoint that says "not found" is no proof either.
        let missing = if rig.is_torbox() {
            "ITEM_NOT_FOUND"
        } else {
            "7"
        };
        rig.fake
            .fault(Call::Link, When::Once, ApiFault::error(missing));
        let file = bind(&rig.item(&item).await, &pack, 0).unwrap();
        let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), pack.bytes(0, 0..1)[0]);

        rig.fake.remove_item(&item);
        assert_eq!(rig.account.remote(&id(&item)).await, Ok(Lookup::Gone));
        for odd in ["../user", "1/2", ""] {
            let error = rig.account.remote(&id(odd)).await.unwrap_err();
            assert!(matches!(error, Error::Malformed(_)), "{odd}");
        }
    }
}

#[tokio::test]
async fn an_unfinished_item_shows_its_stage() {
    for rig in Rig::both().await {
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        let mut stages = vec![Stage::Resolving, Stage::Downloading, Stage::Stalled];
        if !rig.is_torbox() {
            stages.push(Stage::WaitingForSelection);
        }
        for stage in stages {
            let state = rig
                .item(&rig.fake.users_item(&pack, stage.clone()))
                .await
                .state;
            let right = match stage {
                Stage::Resolving => state == RemoteState::Resolving,
                Stage::WaitingForSelection => state == RemoteState::NeedsSelection,
                _ => {
                    matches!(state, RemoteState::Downloading { done, total, .. } if done > 0 && done < total)
                }
            };
            assert!(right, "{stage:?}: {state:?}");
        }
        let word = if rig.is_torbox() {
            "failed (downloading)"
        } else {
            "dead"
        };
        for stage in [Stage::Failed(word.into()), Stage::Expired] {
            let state = rig
                .item(&rig.fake.users_item(&pack, stage.clone()))
                .await
                .state;
            assert!(
                matches!(state, RemoteState::Failed(_)),
                "{stage:?}: {state:?}"
            );
        }
    }
}

#[tokio::test]
async fn the_list_is_paged_and_shows_when_it_moved() {
    for rig in Rig::both().await {
        let mut ids = HashSet::new();
        for n in 0..230 {
            let pack = Pack::builder("placeholder-pack")
                .seed(n)
                .file("a.mkv", 9)
                .build();
            ids.insert(rig.fake.users_item(&pack, Stage::Ready));
        }
        let read = async || {
            let (mut seen, mut gaps, mut cursor) = (Vec::new(), 0, None);
            loop {
                let page = rig.account.for_health().page(cursor).await.unwrap();
                gaps += usize::from(page.gap);
                seen.extend(page.items.into_iter().map(|r| r.id.as_str().to_owned()));
                let Some(next) = page.next else {
                    return (seen, gaps);
                };
                // As the database keeps it.
                cursor = Some(next.to_string().parse::<Cursor>().unwrap());
            }
        };
        let (seen, gaps) = read().await;
        assert_eq!((seen.len(), gaps), (230, 0));
        assert_eq!(seen.into_iter().collect::<HashSet<_>>(), ids);
        rig.fake.advance(Duration::from_mins(20));
        rig.fake.change_list_after(1, ListChange::RemoveFirst);
        assert!(read().await.1 > 0, "an item may have been skipped");
    }
}

#[tokio::test]
async fn an_empty_account_is_empty_and_a_broken_list_is_not() {
    for as_404 in [true, false] {
        for options in [Options::torbox(), Options::real_debrid()] {
            let options = Options {
                empty_list_is_404: as_404,
                empty_list_is_204: as_404,
                ..options
            };
            let rig = Rig::new(options, ReadLimits::BALANCED).await;
            assert_eq!(rig.account.find(hash(&pack())).await, Ok(vec![]));
            assert_eq!(rig.account.page(None).await.unwrap().items, []);
            for fault in [ApiFault::Status(404), ApiFault::Empty, ApiFault::NoWork] {
                rig.fake.fault(Call::List, When::Once, fault.clone());
                assert!(rig.account.find(hash(&pack())).await.is_err(), "{fault:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_profile_names_the_user_and_the_plan() {
    for rig in Rig::both().await {
        let profile = rig.account.profile().await.unwrap();
        assert_eq!(profile.user_id, "1");
        assert!(profile.paid && profile.expires_at.is_some(), "{profile:?}");
        rig.fake.set_subscribed(false);
        assert!(!rig.account.profile().await.unwrap().paid);

        rig.fake.log_in("placeholder-new-token", 2);
        assert_eq!(rig.account.profile().await, Err(Error::Unauthorized));
        let new = rig
            .accounts
            .unsaved(rig.account.service(), "placeholder-new-token".into());
        assert_eq!(new.profile().await.unwrap().user_id, "2");
        let broken = rig
            .accounts
            .unsaved(rig.account.service(), "line\nbreak".into());
        assert_eq!(broken.profile().await, Err(Error::Unauthorized));
    }
}

#[tokio::test]
async fn a_rejected_token_suspends_the_account_until_it_is_resumed() {
    for rig in Rig::both().await {
        let mut told = rig.accounts.suspensions();
        let pack = pack();
        rig.fake.revoke_token();
        let before = rig.fake.log().len();
        let error = rig.account.find(hash(&pack)).await.unwrap_err();
        assert_eq!(error, Error::Unauthorized);
        let why = Suspension::Unauthorized;
        assert_eq!(rig.account.suspension(), Some(why));
        assert_eq!(told.try_recv(), Ok(Suspended { account: ID, why }));
        // Nothing more goes out, except for the check that can end this.
        for _ in 0..3 {
            let error = rig.account.find(hash(&pack)).await.unwrap_err();
            assert_eq!(error, Error::Suspended(why));
        }
        assert_eq!(rig.fake.log().len(), before + 1);
        rig.fake.log_in(&rig.fake.token(), 1);
        rig.account.profile().await.unwrap();
        assert_eq!(rig.account.suspension(), Some(why), "the caller decides");
        rig.account.resume();
        assert_eq!(rig.account.find(hash(&pack)).await, Ok(vec![]));
    }
}

#[tokio::test]
async fn settings_replace_disable_and_remove_accounts() {
    let rig = Rig::torbox().await;
    let mut told = rig.accounts.suspensions();
    let file = {
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        rig.file(&pack, 0).await
    };
    let open = |rig: &Rig| rig.account.open(file.clone(), ReadMode::Probe, None);
    let mut reader = open(&rig).unwrap();
    rig.accounts.apply(vec![config(&rig.fake)]);
    reader
        .read_u8()
        .await
        .expect("the same settings change nothing");

    let mut off = config(&rig.fake);
    off.enabled = false;
    rig.accounts.apply(vec![off]);
    let disabled = Error::Suspended(Suspension::Disabled);
    let error = reader.read_u8().await.unwrap_err();
    assert_eq!(Error::of(&error), Some(&disabled));
    assert_eq!(open(&rig).unwrap_err(), disabled);
    rig.accounts.apply(vec![config(&rig.fake)]);
    assert_eq!(open(&rig).unwrap_err(), disabled, "only after a check");
    rig.account.resume();
    let mut reader = open(&rig).unwrap();
    reader.read_u8().await.unwrap();

    let mut other = config(&rig.fake);
    other.token = "placeholder-other-token".into();
    rig.accounts.apply(vec![other]);
    let error = reader.read_u8().await.unwrap_err();
    let replaced = Error::Suspended(Suspension::Replaced);
    assert_eq!(Error::of(&error), Some(&replaced));
    assert!(rig.accounts.get(ID).is_some());
    rig.accounts.apply(vec![]);
    assert!(rig.accounts.get(ID).is_none());
    let reasons: Vec<_> = std::iter::from_fn(|| told.try_recv().ok())
        .map(|s| s.why)
        .collect();
    assert_eq!(
        reasons,
        [
            Suspension::Disabled,
            Suspension::Replaced,
            Suspension::Removed
        ]
    );
}

#[tokio::test]
async fn a_throttled_account_turns_background_work_away_at_once() {
    for rig in Rig::both().await {
        let retry_after = Some(30);
        rig.fake
            .fault(Call::Item, When::Once, ApiFault::Throttled { retry_after });
        let throttled = |e: &Error| matches!(e, Error::Throttled { after } if after.as_secs() > 25);
        assert!(throttled(&rig.account.remote(&id("1")).await.unwrap_err()));
        let before = rig.fake.log().len();
        assert!(throttled(
            &rig.account.find(hash(&pack())).await.unwrap_err()
        ));
        assert_eq!(rig.fake.log().len(), before);
    }
}

/// Collects what a subscriber prints at the most verbose level.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_token_link_or_magnet_leaves_through_logs_errors_or_debug() {
    let output = Output::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("trace")
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut said = String::new();
    for mut options in [Options::torbox(), Options::real_debrid()] {
        options.host.redirects = 1;
        let rig = Rig::new(options, ReadLimits::BALANCED).await;
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        let source = magnet(&pack);
        let item = rig.item(&rig.fake.users_item(&pack, Stage::Ready)).await;
        write!(said, "{item:?}{:?}", bind(&item, &pack, 0)).unwrap();
        write!(
            said,
            "{source:?}{:?}{:?}{:?}",
            rig.account,
            rig.accounts,
            config(&rig.fake)
        )
        .unwrap();
        for fault in [
            ApiFault::LostReply,
            ApiFault::NoWork,
            ApiFault::Malformed,
            ApiFault::Status(500),
        ] {
            for call in [Call::Add, Call::Link, Call::Item] {
                rig.fake.fault(call, When::Once, fault.clone());
            }
            write!(said, "{:?}", rig.account.add(&source, true).await).unwrap();
            let file: FileRef = {
                rig.fake.clear_faults();
                let file = rig.file(&pack, 0).await;
                rig.fake.fault(Call::Link, When::Once, fault);
                file
            };
            for fault in [
                HostFault::Expired,
                HostFault::Drop,
                HostFault::Redirect("https://[::1]:1/placeholder-secret".into()),
                HostFault::Redirect("http://127.0.0.1:1/placeholder-secret".into()),
            ] {
                rig.fake
                    .host()
                    .fault(Target::default(), When::Always, fault);
                let mut reader = rig
                    .account
                    .open(file.clone(), ReadMode::Playback, None)
                    .unwrap();
                write!(said, "{reader:?}").unwrap();
                let read = tokio::time::timeout(Duration::from_millis(100), reader.read_u8()).await;
                write!(said, "{read:?}").unwrap();
                rig.fake.host().clear_faults();
            }
        }
        rig.fake.host().configure(|o| o.etag = ETag::Missing);
        assert!(rig.fake.host().requests().iter().all(|r| !r.credentials));
        assert_ne!(rig.fake.host().requests(), []);
    }
    let logged = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("hosted range failed"),
        "the log was captured"
    );
    for text in [&logged, &said] {
        for secret in [
            "placeholder-",
            "/dl/",
            "magnet:",
            "token=",
            "Bearer",
            "episode-",
        ] {
            let at = text
                .find(secret)
                .map(|at| &text[at.saturating_sub(200)..at + 40]);
            assert_eq!(at, None, "{secret}");
        }
    }
}
