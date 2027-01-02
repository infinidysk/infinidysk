//! Files held for a replacement, and replacements that a torrent brings.

use std::sync::Arc;

use super::*;
use infinidysk_db::replacements::{Awaited, Download};
use infinidysk_db::torrents::{
    AccessCheck, AccountState, CheckResult, FailedRead, FaultKind, HandoffState, Presence,
};
use infinidysk_db::{
    ArrOwner, HELD_AS_MISSING, HELD_BY_REPAIR, HELD_FOR_UPGRADE, HealthState, HealthStatus,
    HoldEnd, OwnedFile, Recheck, Superseded, UnownedDelete,
};

const fn why(media: &[i64], at: i64) -> Superseded<'_> {
    Superseded {
        kind: "episode",
        media,
        reason: "upgrade",
        at,
    }
}

async fn owner(db: &Db, arr: Uuid, item: ItemId) -> ArrOwner {
    let owners = db.owners(arr).await.expect("owners");
    let found = owners.into_iter().find(|o| o.item == item);
    found.expect("owned")
}

/// An owner turns into a hold in one step, once for each Arr and item, however often and in
/// whatever order the events come.
#[tokio::test]
async fn an_owner_becomes_one_hold() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (entry, items) = nzb_download(db, &tv, "Old").await;
        let (arr, other, old) = (Uuid::now_v7(), Uuid::now_v7(), items[1].id);
        for arr in [arr, other] {
            db.record_owner(arr, old, Some(7), "/tv/old.mkv", Some(entry.id))
                .await
                .expect("own");
        }
        assert!(!db.has_torrent_work(arr).await.expect("query"));
        let read = owner(db, arr, old).await;
        let hold = db
            .hold_owner(arr, &read, Some(entry.id), &why(&[2, 1, 2], 5))
            .await;
        let hold = hold.expect("hold").expect("held");
        assert_eq!(
            (hold.media.as_slice(), hold.file_id),
            (&[1, 2][..], Some(7))
        );
        assert_eq!(db.owners(arr).await.expect("owners"), []);
        assert_eq!(db.owner_instances(old).await.expect("owners"), [other]);
        assert!(db.has_torrent_work(arr).await.expect("query"));

        // The event again finds nothing. Another one adds what it knows.
        let again = db.hold_owner(arr, &read, None, &why(&[3], 6)).await;
        assert_eq!(again.expect("hold"), None);
        let before = db.hold_before(arr, &read, None, &why(&[3], 6)).await;
        assert_eq!(before.expect("hold").expect("held").id, hold.id);
        let kept = db.replacement_holds(None, Some(arr)).await.expect("holds");
        assert_eq!(kept.len(), 1);
        assert_eq!(
            (kept[0].media.as_slice(), kept[0].created_at),
            (&[1, 2, 3][..], 5)
        );
        assert!(
            !db.release_covered(&hold, &[]).await.expect("release"),
            "it changed"
        );

        // An owner that changed since it was read is not the one the event meant.
        let read = owner(db, other, old).await;
        let moved = db
            .rewrite_owner(other, &read, Some(7), "/tv/new name.mkv")
            .await;
        assert!(moved.expect("rename"));
        let late = db.hold_owner(other, &read, None, &why(&[1], 7)).await;
        assert_eq!(late.expect("hold"), None);
        assert_eq!(db.owner_instances(old).await.expect("owners"), [other]);
        let deleted = db.delete_unowned_exact(old, true, None).await;
        assert_eq!(deleted.expect("delete"), UnownedDelete::Owned);
        f.close().await;
    }
}

/// A repair that asked for a file has nothing to wait for once the Arr replaced it. A file the
/// Arr has after all needs no hold, unless a repair can still take it.
#[tokio::test]
async fn a_hold_follows_what_the_arr_did() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (entry, items) = nzb_download(db, &tv, "Old").await;
        let (arr, old) = (Uuid::now_v7(), items[1].id);
        db.record_owner(arr, old, Some(1), "/tv/old.mkv", Some(entry.id))
            .await
            .expect("own");
        let read = owner(db, arr, old).await;
        let hold = async |reason| {
            let why = Superseded {
                reason,
                ..why(&[1], 5)
            };
            let hold = db.hold_before(arr, &read, None, &why).await;
            hold.expect("hold").expect("held")
        };
        assert_eq!(hold(HELD_BY_REPAIR).await.reason, HELD_BY_REPAIR);
        assert_eq!(hold(HELD_AS_MISSING).await.reason, HELD_BY_REPAIR);
        assert_eq!(hold(HELD_FOR_UPGRADE).await.reason, HELD_FOR_UPGRADE);
        let last = hold(HELD_BY_REPAIR).await;
        assert_eq!(last.reason, HELD_FOR_UPGRADE);
        let kept = db.replacement_holds(Some(old), None).await.expect("holds");
        assert_eq!(kept, std::slice::from_ref(&last));

        let end = async || db.end_idle_hold(&last).await.expect("end");
        for (state, ends) in [
            (HealthState::Repairing, false),
            (HealthState::Hidden, false),
            (HealthState::Healthy, true),
        ] {
            let status = HealthStatus {
                state,
                ..HealthStatus::default()
            };
            db.set_health(old, &status, Recheck::None)
                .await
                .expect("health");
            if ends {
                db.forget_owner(arr, &read).await.expect("forget");
                assert!(!end().await, "the Arr does not have it");
                db.record_owner(arr, old, Some(1), "/tv/old.mkv", None)
                    .await
                    .expect("own");
            }
            assert_eq!(end().await, ends, "{state:?}");
        }
        assert!(!db.is_held(old).await.expect("query"));
        f.close().await;
    }
}

/// A link puts the records right: one owner has the id of a library file, at its path.
#[tokio::test]
async fn a_link_decides_whose_a_library_file_is() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (entry, items) = nzb_download(db, &tv, "One").await;
        let (_, others) = nzb_download(db, &tv, "Two").await;
        let (arr, one, two) = (Uuid::now_v7(), items[1].id, others[1].id);
        db.record_owner(arr, one, Some(2), "/tv/a.mkv", Some(entry.id))
            .await
            .expect("own");
        db.record_owner(arr, two, Some(77), "/tv/a.mkv", None)
            .await
            .expect("own");
        let link = async |item, file| {
            db.link_owner(arr, item, file, "/tv/b.mkv", None)
                .await
                .expect("link")
        };
        assert!(link(one, 77).await);
        let first = owner(db, arr, one).await;
        assert_eq!((first.file_id, &*first.path), (Some(77), "/tv/b.mkv"));
        let kept = db.owner_jobs(one).await.expect("query");
        assert_eq!(kept, [(arr, entry.id)], "what is known of it stays");
        let second = owner(db, arr, two).await;
        assert_eq!((second.file_id, &*second.path), (None, "/tv/a.mkv"));
        // Another Arr has ids of its own.
        let other = Uuid::now_v7();
        db.record_owner(other, two, Some(77), "/tv/c.mkv", None)
            .await
            .expect("own");
        assert!(link(one, 78).await);
        assert_eq!(owner(db, other, two).await.file_id, Some(77));
        // While a conversion waits for the new id of a file, only that may give it one.
        db.move_owner(arr, two, None, "/tv/a.mkv", "/tv/b.mkv", true)
            .await
            .expect("move");
        assert!(!link(one, 79).await);
        assert_eq!(owner(db, arr, one).await.file_id, Some(78));
        f.close().await;
    }
}

/// Owners that left the settings go from the torrent files another Arr has, and from no other
/// file.
#[tokio::test]
async fn an_arr_that_is_gone_loses_the_torrent_files_of_another() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (_, items) = nzb_download(db, &tv, "Usenet").await;
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 1000);
        let (_, out) = completed(db, &new, "New", &["a.mkv", "b.mkv"]).await;
        let (shared, lone) = (out.hosted()[0], out.hosted()[1]);
        let (arr, off, gone) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        for (instance, item) in [
            (arr, shared),
            (off, shared),
            (gone, shared),
            (gone, lone),
            (arr, items[1].id),
            (gone, items[1].id),
        ] {
            db.record_owner(instance, item, Some(1), "/tv/a.mkv", None)
                .await
                .expect("own");
        }
        let known = [arr, off].into();
        for forgotten in [1, 0] {
            let done = db.forget_gone_owners(arr, &known).await;
            assert_eq!(done.expect("forget"), forgotten);
        }
        let owners = async |item| {
            let owners = db.owner_instances(item).await.expect("query");
            owners
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(owners(shared).await, [arr, off].into());
        assert_eq!(owners(lone).await, [gone].into(), "nobody else has it");
        assert_eq!(owners(items[1].id).await, [arr, gone].into());
        let state = db.torrent_file(shared).await.expect("query").expect("file");
        assert_eq!(state.handoff, HandoffState::Imported);
        f.close().await;
    }
}

/// An event names a file by its id, and by its path where the owner has none.
#[tokio::test]
async fn owners_are_found_by_file_and_path() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (entry, items) = nzb_download(db, &tv, "One").await;
        let (_, others) = nzb_download(db, &tv, "Two").await;
        let (arr, one, two) = (Uuid::now_v7(), items[1].id, others[1].id);
        db.record_owner(arr, one, Some(1), "/tv/a/1.mkv", Some(entry.id))
            .await
            .expect("own");
        db.record_owner(arr, two, None, "/tv/a b/2.mkv", None)
            .await
            .expect("own");
        let named = async |which| {
            let found = db.owners_named(arr, &which).await.expect("query");
            let found = found.into_iter().map(|(owner, job)| (owner.item, job));
            found.collect::<Vec<_>>()
        };
        let file = |id, path: &str| OwnedFile::File {
            id,
            path: path.to_owned(),
        };
        assert_eq!(named(file(1, "/moved.mkv")).await, [(one, Some(entry.id))]);
        assert_eq!(named(file(9, "/tv/a/1.mkv")).await, [], "another file");
        assert_eq!(named(file(9, "/tv/a b/2.mkv")).await, [(two, None)]);
        let path = |path: &str| OwnedFile::Path(path.to_owned());
        assert_eq!(named(path("/tv/a/1.mkv")).await, [(one, Some(entry.id))]);
        let under = OwnedFile::Under("/tv/a".to_owned());
        assert_eq!(named(under).await, [(one, Some(entry.id))]);
        assert_eq!(
            db.owners_named(Uuid::now_v7(), &path("/tv/a/1.mkv"))
                .await
                .expect("query"),
            []
        );
        f.close().await;
    }
}

/// A person can end a hold, but not while a repair of its file runs. Whoever shows the holds
/// hears of each change.
#[tokio::test]
async fn a_person_ends_a_hold_unless_a_repair_runs() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (entry, items) = nzb_download(db, &tv, "Old").await;
        let (arr, old) = (Uuid::now_v7(), items[1].id);
        db.record_owner(arr, old, Some(7), "/tv/old.mkv", Some(entry.id))
            .await
            .expect("own");
        let read = owner(db, arr, old).await;
        let mut changes = db.subscribe();
        let mut told = move || std::iter::from_fn(|| changes.try_recv().ok()).count();
        let hold = db.hold_before(arr, &read, None, &why(&[1], 5)).await;
        let hold = hold.expect("hold").expect("held");
        assert_eq!(told(), 1);
        let end = async |in_repair| db.end_hold(hold.id, in_repair).await.expect("end");
        for state in [HealthState::Repairing, HealthState::Hidden] {
            let status = HealthStatus {
                state,
                ..HealthStatus::default()
            };
            db.set_health(old, &status, Recheck::None)
                .await
                .expect("health");
            told();
            assert_eq!(end(false).await, HoldEnd::Repairing, "{state:?}");
            assert!(db.is_held(old).await.expect("query"));
            assert_eq!(told(), 0);
        }
        let status = HealthStatus {
            state: HealthState::ActionNeeded,
            ..HealthStatus::default()
        };
        db.set_health(old, &status, Recheck::None)
            .await
            .expect("health");
        told();
        assert_eq!(end(false).await, HoldEnd::Ended);
        assert_eq!(told(), 1);
        assert_eq!(end(false).await, HoldEnd::Unknown, "once");
        assert!(exists(db, old).await, "the Arr has it");
        f.close().await;
    }
}

/// A hold ends only with proof that still stands when it ends, and takes the superseded
/// reference with it.
#[tokio::test]
async fn a_hold_ends_with_covers_that_still_hold() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (entry, items) = nzb_download(db, &tv, "Old").await;
        let (arr, old) = (Uuid::now_v7(), items[1].id);
        let account = Uuid::now_v7();
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let new = torrent(Some(Uuid::now_v7()), account, 1, 1000);
        let (job, out) = published(db, &new, "New", &["a.mkv"]).await;
        let file = out.hosted()[0];
        db.record_owner(arr, old, Some(1), "/tv/old.mkv", Some(entry.id))
            .await
            .expect("own");
        let read = owner(db, arr, old).await;
        let hold = db
            .hold_before(arr, &read, Some(entry.id), &why(&[1], 5))
            .await;
        let hold = hold.expect("hold").expect("held");
        let release = async |covers: &[(ItemId, i64)]| {
            db.release_covered(&hold, covers).await.expect("release")
        };
        assert!(!release(&[(file, 2)]).await, "not the Arr's");
        db.record_owner(arr, file, Some(2), "/tv/new.mkv", Some(job.id))
            .await
            .expect("own");
        assert_eq!(db.hosted_owned(arr).await.expect("query").len(), 1);
        assert!(!release(&[(file, 3)]).await, "another file of the Arr");
        assert!(!release(&[(old, 1)]).await, "a file cannot replace itself");
        assert!(
            !release(&[(file, 2)]).await,
            "its job did not read it back yet"
        );
        assert!(db.finish_torrent(&job, 1003).await.expect("finish"));
        let failed = FailedRead {
            generation: job.generation,
            range: None,
            proof: None,
            kind: FaultKind::Invalid,
            reason: "short",
            at: 2000,
        };
        assert!(db.record_torrent_fault(file, &failed).await.expect("fault"));
        assert!(!release(&[(file, 2)]).await, "it cannot be read");
        assert!(
            db.clear_torrent_fault(file, job.generation, 3000)
                .await
                .expect("clear")
        );
        let check = async |at, result| {
            let check = AccessCheck {
                generation: job.generation,
                started_at: at,
                ended_at: at,
                result,
            };
            let access = db.record_torrent_check(file, &check).await.expect("check");
            assert_eq!(access.expect("applied").presence, Presence::Present);
        };
        let refused = CheckResult::Unavailable {
            reason: "link refused",
            retry_at: None,
        };
        check(4000, refused).await;
        assert!(!release(&[(file, 2)]).await, "its service refuses it now");
        check(5000, CheckResult::Present).await;
        let account_is = async |state| {
            let changed = db.set_debrid_account_state(account, state, None, None, 6000);
            assert!(changed.await.expect("state"));
        };
        account_is(AccountState::Disabled).await;
        assert!(!release(&[(file, 2)]).await, "its account is switched off");
        account_is(AccountState::Ready).await;
        assert_eq!(
            db.owners(arr).await.expect("owners").len(),
            2,
            "so far nothing went"
        );
        assert!(release(&[(file, 2)]).await);
        assert!(!release(&[(file, 2)]).await, "once");
        let left = db.owners(arr).await.expect("owners");
        assert_eq!((left.len(), left[0].item), (1, file));
        assert!(db.delete_unowned(old).await.expect("delete"));
        let state = db.torrent_file(file).await.expect("query").expect("file");
        assert_eq!(state.handoff, HandoffState::Imported);
        f.close().await;
    }
}

/// The hold and an automatic delete meet: the item stays exactly when the hold was first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hold_and_a_delete_never_both_win() {
    for f in fixtures().await {
        let db = Arc::new(f.db.clone());
        let tv = category(&db, "tv").await;
        for n in 1..=12 {
            let (entry, items) = nzb_download(&db, &tv, &format!("Old {n}")).await;
            let (arr, old) = (Uuid::now_v7(), items[1].id);
            db.record_owner(arr, old, Some(1), "/tv/old.mkv", Some(entry.id))
                .await
                .expect("own");
            let read = owner(&db, arr, old).await;
            let media = [1];
            let because = why(&media, 5);
            let (held, gone) =
                tokio::join!(db.hold_owner(arr, &read, Some(entry.id), &because), async {
                    db.forget_owner(arr, &read).await.expect("forget");
                    db.delete_unowned(old).await.expect("delete")
                });
            let held = held.expect("hold").is_some();
            assert_ne!(held, gone, "round {n}");
            assert_eq!(exists(&db, old).await, held);
        }
        drop(db);
        f.close().await;
    }
}

/// Two jobs of one torrent share the id the Arr sends. The import of one does not settle an
/// attempt that waits for the other.
#[tokio::test]
async fn an_attempt_waits_for_one_job_of_a_torrent() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (_, items) = nzb_download(db, &tv, "Broken").await;
        let (arr, broken) = (Uuid::now_v7(), items[1].id);
        let hash = hash(1).to_string().to_uppercase();
        let (first, second) = (JobId::new(), JobId::new());
        let of = |job| Download {
            id: &hash,
            job: Some(job),
        };
        let track = async |job: Option<JobId>, now| {
            let awaited = match job {
                Some(job) => Awaited(Some(of(job))),
                None => Some(hash.as_str()).into(),
            };
            db.track_replacement(broken, "/b", arr, "episode", &[1], awaited, now)
                .await
                .expect("track")
        };
        let attempt = track(Some(second), 1000).await;
        assert_eq!(track(Some(second), 1001).await, attempt, "the same wait");
        assert_eq!(
            db.awaited_torrent(attempt).await.expect("query"),
            Some(second)
        );
        for (job, waited) in [(second, true), (first, false)] {
            let found = db.waited_for_torrent(broken, arr, job).await;
            assert_eq!(found.expect("query"), waited);
        }

        let import = async |job: Option<JobId>, successor| {
            let download = job.map_or_else(|| Download::from(&hash), of);
            db.link_replacement(arr, "episode", &[1], successor, 2000, download)
                .await
                .expect("link")
                .len()
        };
        assert_eq!(
            import(Some(first), ItemId::new()).await,
            0,
            "the earlier job"
        );
        assert_eq!(
            import(None, ItemId::new()).await,
            0,
            "nobody knows which job"
        );
        let successor = ItemId::new();
        assert_eq!(import(Some(second), successor).await, 1);
        let linked = db.replacement_successor(attempt).await.expect("query");
        assert_eq!(linked, Some(successor));

        // A fallback waits for no download any more, neither by id nor by job.
        let (_, items) = nzb_download(db, &tv, "Broken too").await;
        let broken = items[1].id;
        let attempt = db
            .track_replacement(
                broken,
                "/c",
                arr,
                "episode",
                &[2],
                Awaited(Some(of(first))),
                3000,
            )
            .await
            .expect("track");
        db.start_fallback(attempt, 4000).await.expect("fallback");
        assert_eq!(db.awaited_torrent(attempt).await.expect("query"), None);
        let linked = db.link_replacement(arr, "episode", &[2], ItemId::new(), 5000, of(second));
        assert_eq!(linked.await.expect("link").len(), 1);
        f.close().await;
    }
}

/// A hash in an Arr's queue means the one job it is still offered.
#[tokio::test]
async fn a_queued_hash_means_the_offered_job() {
    for f in fixtures().await {
        let db = &f.db;
        let (arr, account) = (Uuid::now_v7(), Uuid::now_v7());
        let of = |client| NewTorrentJob {
            arr_instance: Some(arr),
            ..torrent(Some(client), account, 1, 1000)
        };
        let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
        let queued = async || {
            db.torrent_in_queue(arr, hash(1))
                .await
                .expect("query")
                .map(|j| j.id)
        };
        assert_eq!(queued().await, None);
        let first = created(db, &of(one)).await;
        db.detach_torrents(one, &[first.id], 1001)
            .await
            .expect("detach");
        assert_eq!(queued().await, None);
        let again = created(db, &of(one)).await;
        assert_eq!(queued().await, Some(again.id));
        created(db, &of(two)).await;
        assert_eq!(queued().await, None, "two clients of that Arr have it");
        let other = db.torrent_in_queue(Uuid::now_v7(), hash(1)).await;
        assert_eq!(other.expect("query"), None);
        let jobs = db.arr_torrents(arr).await.expect("query");
        assert_eq!(jobs.len(), 3);
        assert!(jobs.contains(&(first.id, hash(1))));
        f.close().await;
    }
}
