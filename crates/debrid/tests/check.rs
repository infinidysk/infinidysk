//! `Account::check`: whether a file is still there, without a delivery link.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

mod common;

use common::{Rig, bind};
use infinidysk_debrid::{Error, FileRef, FileState, RemoteFile, RemoteFileId};
use infinidysk_testkit::debrid::{ApiFault, Call, Pack, Shape, Supply, When};

fn pack(episodes: u32) -> Pack {
    Pack::season("placeholder-pack", episodes, 5_000)
}

#[tokio::test]
async fn a_failure_is_no_answer_and_only_the_service_says_missing() {
    for rig in Rig::both().await {
        let pack = pack(3);
        rig.fake.hold(&pack, Supply::Cached);
        let file = rig.file(&pack, 0).await;
        let health = rig.account.for_health();
        assert_eq!(health.check(&file).await, Ok(FileState::Present));
        for fault in [
            ApiFault::Status(404),
            ApiFault::Status(500),
            ApiFault::NoWork,
        ] {
            rig.fake.fault(Call::Item, When::Once, fault.clone());
            assert!(health.check(&file).await.is_err(), "{fault:?}");
        }
        // A member that is not among the files of the item any more.
        let mut other = file.clone();
        other.file = RemoteFileId::from("99".to_owned());
        assert_eq!(health.check(&other).await, Ok(FileState::Missing));

        let expired = rig.file(&pack, 0).await;
        rig.fake.expire_item(expired.remote.as_str());
        let lost = health.check(&expired).await.unwrap();
        // Real-Debrid still calls the item complete. Its dead links tell.
        let right = if rig.is_torbox() {
            lost == FileState::Missing
        } else {
            matches!(lost, FileState::Missing | FileState::Unavailable)
        };
        assert!(right, "{lost:?}");

        rig.fake.shape(&pack, Shape::Resized);
        let resized = rig.item(file.remote.as_str()).await;
        let same = |f: &&RemoteFile| f.id == file.file;
        assert_ne!(resized.files.iter().find(same).unwrap().size, file.size);
        assert_eq!(health.check(&file).await, Err(Error::Changed));
        rig.fake.remove_item(file.remote.as_str());
        assert_eq!(health.check(&file).await, Ok(FileState::Missing));
        assert_eq!(rig.fake.calls(Call::Link), 0);
    }
}

/// What the links of a pack say about the second of its three files. The link that should
/// be its own is asked about first, then the others in order.
#[tokio::test]
async fn a_dead_link_counts_only_when_every_other_leads_elsewhere() {
    let gone = || Some(ApiFault::error("24"));
    let aged = || Some(ApiFault::error("19"));
    let blocked = || Some(ApiFault::error("35"));
    let page = || Some(ApiFault::Status(503));
    let (present, missing) = (FileState::Present, FileState::Missing);
    let (unavailable, unknown) = (FileState::Unavailable, FileState::Unknown);
    let rig = Rig::real_debrid().await;
    let pack = pack(3);
    rig.fake.hold(&pack, Supply::Cached);
    let item = rig.item(&rig.ready(&pack)).await;
    let file = bind(&item, &pack, 2).unwrap();
    for (faults, state) in [
        (vec![], present),
        (vec![gone(), None, None], missing),
        (vec![aged(), None, None], unavailable),
        (vec![blocked(), None, None], unavailable),
        (vec![page(), None, None], unknown),
        // Any of the dead links may be this file's, so the weakest statement counts.
        (vec![gone(), aged(), None], unavailable),
        (vec![gone(), aged(), page()], unknown),
    ] {
        for fault in faults.iter().flatten() {
            rig.fake.fault(Call::Check, When::Once, fault.clone());
        }
        assert_eq!(rig.account.check(&file).await, Ok(state), "{faults:?}");
        rig.fake.clear_faults();
        common::skip(std::time::Duration::from_secs(3)).await;
    }
    let throttled = ApiFault::Throttled { retry_after: None };
    rig.fake.fault(Call::Check, When::Once, throttled);
    let error = rig.account.check(&file).await.unwrap_err();
    assert!(matches!(error, Error::Throttled { .. }), "{error:?}");
    assert_eq!(rig.account.suspension(), None);
}

/// One scan of the links tells about every file of the item. A living link says so for its
/// own file, whatever the others say.
#[tokio::test]
async fn one_scan_of_dead_links_answers_for_the_whole_item() {
    let rig = Rig::real_debrid().await;
    let pack = pack(4);
    rig.fake.hold(&pack, Supply::Cached);
    let item = rig.item(&rig.ready(&pack)).await;
    let videos = item.files.iter().filter(|f| f.selected);
    let files: Vec<_> = videos.map(|f| FileRef::new(&item, f)).collect();
    assert_eq!(files.len(), 4);
    let (present, unavailable) = (
        Some(Ok(FileState::Present)),
        Some(Ok(FileState::Unavailable)),
    );
    let asked = rig.fake.calls(Call::Check);
    let says = rig.account.check_item(&files).await.unwrap();
    assert_eq!(says, [present.clone(), None, None, None]);
    assert_eq!(rig.fake.calls(Call::Check), asked + 1, "it needed no more");

    // The first two links are dead, the others live.
    rig.fake
        .fault(Call::Check, When::Times(2), ApiFault::error("19"));
    let says = rig.account.check_item(&files).await.unwrap();
    let living = says.iter().filter(|s| **s == present).count();
    let dead = says.iter().filter(|s| **s == unavailable).count();
    assert_eq!((says[0].clone(), living, dead), (unavailable, 2, 2));
    assert_eq!(rig.fake.calls(Call::Check), asked + 1 + 4);
    assert_eq!(rig.fake.calls(Call::Link), 0);

    // A member that the item does not have, and an item that is gone.
    let mut strange = files.clone();
    strange[1].file = RemoteFileId::from("99".to_owned());
    rig.fake
        .fault(Call::Check, When::Times(1), ApiFault::error("24"));
    let says = rig.account.check_item(&strange).await.unwrap();
    assert_eq!(says[1], Some(Ok(FileState::Missing)));
    rig.fake.remove_item(files[0].remote.as_str());
    let says = rig.account.check_item(&files).await.unwrap();
    assert_eq!(says, vec![Some(Ok(FileState::Missing)); 4]);
}

#[tokio::test]
async fn links_in_another_order_or_very_many_need_other_rules() {
    let rig = Rig::real_debrid().await;
    let reversed = pack(3);
    rig.fake.hold(&reversed, Supply::Cached);
    rig.fake.shape(&reversed, Shape::LinksReversed);
    let file = rig.file(&reversed, 0).await;
    assert_eq!(rig.account.check(&file).await, Ok(FileState::Present));
    assert_eq!(rig.fake.calls(Call::Check), 3, "it was in the last place");

    // A proof would take a call for each link, so a dead one stays a suspicion.
    let large = pack(70);
    rig.fake.hold(&large, Supply::Cached);
    let file = rig.file(&large, 0).await;
    let before = rig.fake.calls(Call::Check);
    let gone = ApiFault::error("24");
    rig.fake.fault(Call::Check, When::Once, gone);
    assert_eq!(rig.account.check(&file).await, Ok(FileState::Unavailable));
    assert_eq!(rig.account.check(&file).await, Ok(FileState::Present));
    assert_eq!(rig.fake.calls(Call::Check), before + 2);
}
