//! Account calls against both simulated services.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::{ID, Rig, bind, config, hash, id, layout, magnet, skip, torrent};
use infinidysk_debrid::{
    Account, Added, Cursor, Error, Lookup, ReadLimits, ReadMode, RemoteState, Suspended,
    Suspension, match_files,
};
use infinidysk_testkit::debrid::{
    ApiFault, Call, ListChange, Options, Pack, RepeatAdd, Shape, Stage, Supply, When,
};
use tokio::io::AsyncReadExt;

const NOTHING: [String; 0] = [];
/// Longer than a service needs until it knows a new item.
const MOMENT: Duration = Duration::from_secs(1);
/// What Real-Debrid wants between two adds.
const BETWEEN_ADDS: Duration = Duration::from_secs(20);

fn pack() -> Pack {
    Pack::season("placeholder-pack", 3, 5_000_000)
}

#[tokio::test]
async fn a_strict_add_never_starts_a_download() {
    let rig = Rig::torbox().await;
    let (cached, other) = (pack(), Pack::single("placeholder-file.mkv", 9_000));
    rig.fake.hold(&cached, Supply::Cached);
    rig.fake.hold(&other, Supply::Download { rate: 1_000 });

    for source in [magnet(&cached), torrent(&cached)] {
        let Added::Item(item) = rig.account.add(&source, false).await.unwrap() else {
            panic!("an existing item without a lookup");
        };
        // Not known yet is not gone.
        let early = rig.account.remote(&item).await;
        assert!(!matches!(early, Ok(Lookup::Gone)), "{early:?}");
        rig.fake.advance(MOMENT);
        let remote = rig.item(item.as_str()).await;
        assert_eq!(remote.hash, hash(&cached));
        assert_eq!(remote.state, RemoteState::Complete);
        assert!(remote.added_at.is_some());
    }
    // A miss costs no add, which are few. A wrong hint costs one and nothing else.
    let adds = rig.fake.calls(Call::Add);
    let missed = Err(Error::NotCached);
    assert_eq!(rig.account.add(&magnet(&other), false).await, missed);
    assert_eq!(rig.fake.calls(Call::Add), adds);
    rig.fake.claim_cached(&other, true);
    for source in [magnet(&other), torrent(&other)] {
        assert_eq!(rig.account.add(&source, false).await, missed);
    }
    assert_eq!(rig.fake.calls(Call::Add), adds + 2);
    // Without an answer to the question nothing is added.
    rig.fake
        .fault(Call::Cached, When::Once, ApiFault::Status(500));
    assert!(rig.account.add(&magnet(&cached), false).await.is_err());
    assert_eq!(rig.fake.calls(Call::Add), adds + 2);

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
        Stage::Failed("dead".into()),
    ] {
        rig.fake.users_item(&pack, stage);
        assert_eq!(
            rig.account.add(&magnet(&pack), false).await,
            Err(Error::NotCached)
        );
    }
    let ready = rig.ready(&pack);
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
async fn real_debrid_adds_keep_their_distance() {
    let rig = Rig::real_debrid().await;
    rig.fake.hold(&pack(), Supply::Cached);
    let source = magnet(&pack());
    rig.account.add(&source, true).await.unwrap();
    let early = rig.account.add(&source, true).await.unwrap_err();
    assert!(
        matches!(early, Error::Throttled { after } if after.as_secs() >= 18),
        "{early:?}"
    );
    assert_eq!(rig.fake.calls(Call::Add), 1, "nothing was sent");
    skip(BETWEEN_ADDS).await;
    rig.account.add(&source, true).await.unwrap();
}

#[tokio::test]
async fn a_call_that_waits_does_not_go_out_after_a_suspension() {
    let rig = Rig::torbox().await;
    rig.fake.hold(&pack(), Supply::Cached);
    rig.fake.fault(Call::Item, When::Always, ApiFault::Hang);
    // Everything but the place that is kept for a player.
    let running: Vec<_> = (1..=3)
        .map(|n| {
            let account = rig.account.clone();
            tokio::spawn(async move { account.remote(&id(&n.to_string())).await })
        })
        .collect();
    while rig.fake.calls(Call::Item) < 3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let account = rig.account.clone();
    let add = tokio::spawn(async move { account.add(&magnet(&pack()), true).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    rig.account.suspend(Suspension::Disabled);
    for call in running {
        call.abort();
    }
    rig.account.suspend(Suspension::Plan);
    assert!(!rig.account.resume(), "the user's own switch stays");
    let disabled = Error::Suspended(Suspension::Disabled);
    assert_eq!(add.await.unwrap(), Err(disabled));
    assert_eq!(rig.fake.calls(Call::Add), 0);
}

#[tokio::test]
async fn an_item_under_another_hash_is_found_by_the_one_that_was_added() {
    let rig = Rig::torbox().await;
    let pack = pack();
    rig.fake.hold(&pack, Supply::Cached);
    rig.fake.shape(&pack, Shape::OtherHash);
    let Added::Item(item) = rig.account.add(&magnet(&pack), true).await.unwrap() else {
        panic!("an item without an add");
    };
    rig.fake.advance(MOMENT);
    let found = rig.account.find(hash(&pack)).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, item);
    assert_ne!(found[0].hash, hash(&pack));
    assert!(found[0].is(hash(&pack)));
    // The binding keeps the hash that the account shows.
    let file = bind(&found[0], &pack, 0).unwrap();
    let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
    assert_eq!(reader.read_u8().await.unwrap(), pack.bytes(0, 0..1)[0]);
}

#[tokio::test]
async fn an_add_with_every_slot_taken_waits_in_the_queue() {
    let mut options = Options::torbox();
    options.active_limit = 0;
    let rig = Rig::new(options, ReadLimits::BALANCED).await;
    rig.fake.hold(&pack(), Supply::Download { rate: 1_000 });
    let Added::Item(item) = rig.account.add(&magnet(&pack()), true).await.unwrap() else {
        panic!("an item without an add");
    };
    assert_eq!(rig.item(item.as_str()).await.state, RemoteState::Resolving);
}

/// The user or another program put it there. That is no full account.
#[tokio::test]
async fn an_add_finds_the_torrent_that_waits_in_the_queue_already() {
    let rig = Rig::torbox().await;
    rig.fake.hold(&pack(), Supply::Download { rate: 1_000_000 });
    rig.fake.users_item(&pack(), Stage::Queued);
    let Added::Item(item) = rig.account.add(&magnet(&pack()), true).await.unwrap() else {
        panic!("an item without an add");
    };
    assert!(item.is_queued());
}

/// The limit of 60 an hour counts only adds that may download.
#[tokio::test]
async fn cached_adds_go_on_while_downloads_have_to_pause() {
    let rig = Rig::torbox().await;
    rig.fake.hold(&pack(), Supply::Cached);
    let retry_after = Some(3000);
    rig.fake
        .fault(Call::Add, When::Once, ApiFault::Throttled { retry_after });
    for _ in 0..2 {
        let paused = rig.account.add(&magnet(&pack()), true).await;
        assert!(
            matches!(paused, Err(Error::Throttled { after }) if after.as_secs() > 2900),
            "{paused:?}"
        );
    }
    let cached = rig.account.add(&magnet(&pack()), false).await;
    assert!(matches!(cached, Ok(Added::Item(_))), "{cached:?}");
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
        options.timings.appear = delay;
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
                assert!(matches!(lost, Error::Unavailable(_)), "{fault:?}: {lost:?}");
                assert_eq!(rig.account.find(hash(&pack)).await, Ok(vec![]), "not yet");
                rig.fake.advance(delay);
                let found = rig.account.find(hash(&pack)).await.unwrap();
                let [item] = found.as_slice() else {
                    panic!("{fault:?}: {} items", found.len());
                };
                assert_eq!([item.id.as_str().to_owned()][..], rig.fake.created());
                assert!(item.added_at.is_some());
                let calls: Vec<Call> = rig.fake.log().iter().map(|r| r.call).collect();
                let add = calls.iter().position(|call| *call == Call::Add).unwrap();
                let after = &calls[add + 1..];
                assert!(!after.contains(&Call::Add), "only looked: {calls:?}");
                assert!(after.contains(&Call::List));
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
    let entry = rig.fake.users_item(&pack, Stage::Queued);
    let found = rig.account.find(hash(&pack)).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].state, RemoteState::Resolving);
    assert!(found[0].id.is_queued());
    // An earlier try that failed can still be listed.
    let failed = Stage::Failed("failed (downloading)".to_owned());
    let failed = rig.fake.users_item(&pack, failed);
    let Lookup::Found(still) = rig.account.remote(&found[0].id).await.unwrap() else {
        panic!("gone from the queue");
    };
    assert_eq!(still, found[0]);
    // It starts and gets an item. The old id leads there, also once the entry is gone.
    let item = rig.fake.users_item(&pack, Stage::Ready);
    for gone in [&entry, &failed] {
        let Lookup::Found(started) = rig.account.remote(&found[0].id).await.unwrap() else {
            panic!("gone after it started");
        };
        assert_eq!(started.id.as_str(), item);
        rig.fake.remove_item(gone);
    }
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

/// `TorBox` lists the file with an `and`, and the folder as it is.
#[tokio::test]
async fn a_name_with_an_ampersand_is_the_same_name() {
    for rig in Rig::both().await {
        let pack = Pack::builder("Placeholder & Pack")
            .file("Part One & Two.mkv", 5_000)
            .file("Part Three.mkv", 5_000)
            .build();
        rig.fake.hold(&pack, Supply::Cached);
        rig.fake.users_item(&pack, Stage::Ready);
        let Added::Item(id) = rig.account.add(&torrent(&pack), true).await.unwrap() else {
            panic!("not added")
        };
        let mut item = rig.item(id.as_str()).await;
        if item.state == RemoteState::NeedsSelection {
            let all: Vec<_> = item.files.iter().map(|f| f.id.clone()).collect();
            rig.account.select(&id, &all, true).await.unwrap();
            rig.fake.advance(Duration::from_mins(10));
            item = rig.item(id.as_str()).await;
        }
        let there = |name: &str| item.files.iter().any(|f| f.path.concat().contains(name));
        assert_eq!(there("One and Two"), rig.is_torbox());
        // As a job binds a file: with the path in the torrent.
        let mut file = bind(&item, &pack, 0).unwrap();
        file.path = vec!["Part One & Two.mkv".to_owned()];
        let mut reader = rig.account.open(file, ReadMode::Playback, None).unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), pack.bytes(0, 0..1)[0]);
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
                // The files still look right here. One link is all they have.
                let file = bind(&item, &pack, 0).unwrap();
                let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
                let error = reader.read_u8().await.unwrap_err();
                assert!(error.to_string().contains("one archive"), "{error}");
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
async fn a_selection_that_gives_no_usable_links_is_refused() {
    let rig = Rig::real_debrid().await;
    let pack = Pack::builder("placeholder-pack")
        .file("one/video.mkv", 5_000)
        .file("two/video.mkv", 5_000)
        .file("three/video.mkv", 7_000)
        .file("three/video.srt", 70)
        .build();
    rig.fake.hold(&pack, Supply::Cached);
    let waiting = rig.fake.users_item(&pack, Stage::WaitingForSelection);
    let item = rig.item(&waiting).await;
    let ids = |files: &[u32]| -> Vec<_> {
        let id = |&f: &u32| bind(&item, &pack, f).unwrap().file;
        files.iter().map(id).collect()
    };
    // Twins that no link can tell apart, and a file that turns everything into an archive.
    for files in [&[0, 1][..], &[2, 3], &[3]] {
        let refused = rig.account.select(&item.id, &ids(files), true).await;
        assert!(
            matches!(refused, Err(Error::Refused(_))),
            "{files:?}: {refused:?}"
        );
    }
    assert_eq!(rig.fake.calls(Call::Select), 0);
    rig.account
        .select(&item.id, &ids(&[0, 2]), true)
        .await
        .unwrap();

    // Somebody selected everything, and got one archive for it.
    let packed = rig.fake.users_item_with(&pack, Stage::Ready, &[0, 1, 2, 3]);
    let video = bind(&rig.item(&packed).await, &pack, 2).unwrap();
    let mut reader = rig.account.open(video, ReadMode::Probe, None).unwrap();
    let error = reader.read_u8().await.unwrap_err();
    assert!(error.to_string().contains("archive"), "{error}");

    // Small videos can end in an archive without any other kind of file.
    let clips = Pack::builder("placeholder-clips")
        .file("a.mp4", 3_000_000)
        .file("b.mp4", 2_000_000)
        .build();
    rig.fake.hold(&clips, Supply::Cached);
    rig.fake.shape(&clips, Shape::Rar);
    let packed = rig.fake.users_item_with(&clips, Stage::Ready, &[0, 1]);
    let video = bind(&rig.item(&packed).await, &clips, 0).unwrap();
    let mut reader = rig.account.open(video, ReadMode::Probe, None).unwrap();
    let error = reader.read_u8().await.unwrap_err();
    assert!(error.to_string().contains("archive"), "{error}");

    // In an account that selected twins before, only they are out of reach.
    let twin = rig.file(&pack, 0).await;
    let mut reader = rig.account.open(twin, ReadMode::Probe, None).unwrap();
    let error = reader.read_u8().await.unwrap_err();
    assert!(
        matches!(Error::of(&error), Some(Error::Refused(_))),
        "{error}"
    );
    let video = rig.file(&pack, 2).await;
    let mut reader = rig.account.open(video, ReadMode::Probe, None).unwrap();
    assert_eq!(reader.read_u8().await.unwrap(), pack.bytes(2, 0..1)[0]);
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
        // It also says so when it could not check the token.
        ("AUTH_ERROR", failing),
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
    skip(BETWEEN_ADDS).await;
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
    let begun = std::time::Instant::now();
    for code in ["19", "24", "35", "36"] {
        rig.account.resume();
        rig.fake
            .fault(Call::Link, When::Once, ApiFault::error(code));
        let mut reader = rig
            .account
            .open(file.clone(), ReadMode::Playback, None)
            .unwrap();
        let error = reader.read_u8().await.unwrap_err();
        let error = Error::of(&error).unwrap();
        let right = match code {
            "19" => matches!(error, Error::Unavailable(_)),
            "36" => matches!(error, Error::Quota { .. }),
            _ => matches!(error, Error::Refused(_)),
        };
        assert!(right, "{code}: {error:?}");
    }
    assert!(begun.elapsed() < Duration::from_secs(5));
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
        let file = rig.file(&pack, 0).await;
        let mut reader = rig.account.open(file, ReadMode::Probe, None).unwrap();
        let read = reader.read_u8().await.map_err(|e| Error::of(&e).cloned());
        assert!(
            matches!(read, Ok(_) | Err(Some(Error::Unavailable(_)))),
            "{read:?}"
        );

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
            let right = match stage {
                Stage::Expired if rig.is_torbox() => state == RemoteState::Expired,
                // It goes on saying "downloaded".
                Stage::Expired => state == RemoteState::Complete,
                _ => matches!(state, RemoteState::Failed(_)),
            };
            assert!(right, "{stage:?}: {state:?}");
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
    for rig in Rig::both().await {
        assert_eq!(rig.account.find(hash(&pack())).await, Ok(vec![]));
        assert_eq!(rig.account.page(None).await.unwrap().items, []);
        for fault in [ApiFault::Status(404), ApiFault::Empty, ApiFault::NoWork] {
            rig.fake.fault(Call::List, When::Once, fault.clone());
            // An empty object is what one client saw for an empty list at Real-Debrid.
            let empty = matches!(fault, ApiFault::Empty) && !rig.is_torbox();
            let found = rig.account.find(hash(&pack())).await;
            assert_eq!(found.is_ok(), empty, "{fault:?}");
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
async fn no_token_serves_before_somebody_confirmed_it() {
    let rig = Rig::torbox().await;
    let mut told = rig.accounts.suspensions();
    let file = {
        let pack = pack();
        rig.fake.hold(&pack, Supply::Cached);
        rig.file(&pack, 0).await
    };
    let open = |account: &Account| account.open(file.clone(), ReadMode::Probe, None);
    let suspended = |why| Err(Error::Suspended(why));
    let mut reader = open(&rig.account).unwrap();
    let on = || config(&rig.fake);
    rig.accounts.apply(vec![on()]);
    let read = reader.read_u8().await;
    read.expect("the same settings change nothing");

    let mut off = on();
    off.enabled = false;
    rig.accounts.apply(vec![off]);
    let error = reader.read_u8().await.unwrap_err();
    let disabled = Error::Suspended(Suspension::Disabled);
    assert_eq!(Error::of(&error), Some(&disabled));
    assert!(!rig.account.resume(), "only the settings enable it");
    rig.accounts.apply(vec![on()]);
    assert_eq!(rig.account.suspension(), Some(Suspension::Unchecked));
    assert_eq!(
        open(&rig.account).map(drop),
        suspended(Suspension::Unchecked)
    );
    rig.accounts.apply(vec![on()]);
    assert_eq!(rig.account.suspension(), Some(Suspension::Unchecked));
    rig.account
        .profile()
        .await
        .expect("a check works before that");
    assert!(rig.account.resume());
    let mut reader = open(&rig.account).unwrap();
    reader.read_u8().await.unwrap();

    // Another token is another account behind the same id. The old handle stays out.
    let mut other = on();
    other.token = "placeholder-other-token".into();
    rig.accounts.apply(vec![other]);
    let error = reader.read_u8().await.unwrap_err();
    let replaced = Error::Suspended(Suspension::Replaced);
    assert_eq!(Error::of(&error), Some(&replaced));
    rig.account.suspend(Suspension::Disabled);
    assert!(!rig.account.resume());
    assert_eq!(rig.account.suspension(), Some(Suspension::Replaced));
    let new = rig.accounts.get(ID).unwrap();
    assert_eq!(new.suspension(), Some(Suspension::Unchecked));
    rig.accounts.apply(vec![]);
    assert!(rig.accounts.get(ID).is_none() && !new.resume());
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
async fn a_throttled_path_turns_background_work_away_at_once() {
    for rig in Rig::both().await {
        let retry_after = Some(30);
        rig.fake
            .fault(Call::Item, When::Once, ApiFault::Throttled { retry_after });
        let throttled = |e: &Error| matches!(e, Error::Throttled { after } if after.as_secs() > 25);
        assert!(throttled(&rig.account.remote(&id("1")).await.unwrap_err()));
        let before = rig.fake.log().len();
        assert!(throttled(&rig.account.remote(&id("2")).await.unwrap_err()));
        assert_eq!(rig.fake.log().len(), before);
        // Only that path is closed.
        assert_eq!(rig.account.find(hash(&pack())).await, Ok(vec![]));
    }
}
