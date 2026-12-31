//! What the checks of hosted files and their cleanup find.

use super::{completed, fixtures, held, torrent};
use infinidysk_core::{ByteRange, ItemId};
use infinidysk_db::torrents::{
    AccessCheck, Attention, CheckResult, FailedRead, FaultKind, HOSTED_MISS_GAP_MS, HandoffState,
    HostedState,
};
use infinidysk_db::{Db, HoldEnd};
use uuid::Uuid;

const DAY: i64 = 24 * 60 * 60 * 1000;

async fn check(db: &Db, id: ItemId, at: i64, result: CheckResult<'_>) {
    let generation = file(db, id).await.generation;
    let check = AccessCheck {
        generation,
        started_at: at,
        ended_at: at,
        result,
    };
    let known = db.record_torrent_check(id, &check).await.expect("check");
    assert!(known.is_some(), "a newer lookup is known");
}

async fn fail(db: &Db, id: ItemId, at: i64) {
    let failed = FailedRead {
        generation: file(db, id).await.generation,
        range: Some(ByteRange { start: 0, end: 4 }),
        proof: None,
        kind: FaultKind::Unavailable,
        reason: "timeout",
        at,
    };
    assert!(db.record_torrent_fault(id, &failed).await.expect("fault"));
}

async fn file(db: &Db, id: ItemId) -> infinidysk_db::torrents::TorrentFile {
    db.torrent_file(id).await.expect("query").expect("stored")
}

const UNCLEAR: CheckResult<'_> = CheckResult::Unclear {
    reason: "no answer",
    retry_at: None,
};

/// The counts, the list and the record of one file never disagree about its state.
#[tokio::test]
async fn every_state_is_counted_and_listed_as_its_record_says() {
    use HostedState as S;
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        let names = [
            "available",
            "missing",
            "suspected",
            "failed",
            "unavailable",
            "returned",
            "unknown",
            "unchecked",
            "both",
        ];
        let new = torrent(Some(Uuid::now_v7()), account, 1, 100);
        let (_, out) = completed(db, &new, "Pack", &names).await;
        let ids = out.hosted();
        let later = 1000 + HOSTED_MISS_GAP_MS;
        let unavailable = CheckResult::Unavailable {
            reason: "busy",
            retry_at: None,
        };
        for lost in [ids[1], ids[5]] {
            check(db, lost, 1000, CheckResult::Absent).await;
            check(db, lost, later, CheckResult::Absent).await;
        }
        check(db, ids[5], later + 1, CheckResult::Present).await;
        check(db, ids[2], 1000, CheckResult::Absent).await;
        fail(db, ids[3], 1000).await;
        check(db, ids[4], 1000, unavailable).await;
        check(db, ids[6], 1000, UNCLEAR).await;
        f.exec(&format!(
            "UPDATE torrent_files SET presence = 0 WHERE path = 'Pack/{}'",
            names[7]
        ))
        .await;
        // The absence comes first, and the failed read stays beside it.
        check(db, ids[8], 1000, CheckResult::Absent).await;
        fail(db, ids[8], 1001).await;

        let want = [
            S::Available,
            S::Missing,
            S::Suspected,
            S::ReadFailed,
            S::Unavailable,
            S::Returned,
            S::Unknown,
            S::Unchecked,
            S::Suspected,
        ];
        for (id, want) in ids.iter().zip(want) {
            assert_eq!(file(db, *id).await.state(), want);
        }
        let counts = db.hosted_counts().await.expect("counts");
        for state in want {
            let files = want.iter().filter(|s| **s == state).count() as u64;
            let count = counts.iter().find(|c| c.state == state).expect("counted");
            assert_eq!((count.account, count.files), (account, files), "{state:?}");
        }
        assert_eq!(counts.iter().map(|c| c.files).sum::<u64>(), 9);

        let list = async |account, state| {
            let query = Attention {
                account,
                state,
                limit: 10,
                offset: 0,
            };
            let (files, total) = db.hosted_attention(&query).await.expect("list");
            assert_eq!(files.len() as u64, total);
            for (item, file) in &files {
                assert_eq!(item.id, file.item);
            }
            files.iter().map(|(_, f)| f.state()).collect::<Vec<_>>()
        };
        let worst = [
            S::Missing,
            S::Suspected,
            S::Suspected,
            S::ReadFailed,
            S::Unavailable,
            S::Returned,
            S::Unknown,
        ];
        assert_eq!(list(None, None).await, worst);
        // The count beside an account leaves out what only waits: an outage can put every file
        // there. A failed read counts, unless the file may be gone anyway.
        let files = db.debrid_account_files().await.expect("count");
        assert_eq!((files[0].files, files[0].troubled), (9, 3));
        assert_eq!(list(Some(account), None).await, worst);
        assert_eq!(list(Some(Uuid::now_v7()), None).await, []);
        assert_eq!(list(None, Some(S::Suspected)).await, [S::Suspected; 2]);
        f.close().await;
    }
}

#[tokio::test]
async fn lookups_go_to_what_is_due_and_then_to_what_waited_longest() {
    for f in fixtures().await {
        let db = &f.db;
        let (mine, other) = (Uuid::now_v7(), Uuid::now_v7());
        let new = torrent(Some(Uuid::now_v7()), mine, 1, 100);
        let (_, out) = completed(db, &new, "Pack", &["a", "b", "c"]).await;
        let new = torrent(Some(Uuid::now_v7()), other, 2, 100);
        let (_, theirs) = completed(db, &new, "Other", &["a"]).await;
        let [a, b, c] = out.hosted()[..] else {
            panic!("three files")
        };
        let due = async |now| {
            let due = db.due_account_checks(mine, now, 10).await.expect("due");
            due.iter().map(|f| f.item).collect::<Vec<_>>()
        };
        for (id, at) in [(b, 500), (a, 600), (theirs.hosted()[0], 1)] {
            assert!(db.request_torrent_check(id, at).await.expect("request"));
        }
        assert_eq!(due(499).await, []);
        assert_eq!(due(600).await, [b, a], "and none of another account");

        let stalest = async |before| {
            let file = db.stalest_torrent_file(mine, before).await.expect("query");
            file.map(|f| f.item)
        };
        // Published at the same moment, and each looked at as it was read then.
        assert_eq!(stalest(102).await, None);
        let first = stalest(1000).await.expect("one");
        check(db, first, 2000, CheckResult::Present).await;
        assert_ne!(stalest(1000).await, Some(first), "it had its turn");
        for id in [a, b, c] {
            if id != first {
                check(db, id, 3000, UNCLEAR).await;
            }
        }
        assert_eq!(stalest(1000).await, None);
        assert_eq!(stalest(4000).await, Some(first));
        let watched = async || db.watched_torrent_files(mine).await.expect("count");
        assert_eq!(watched().await, 3);

        // A listing is a look only where it proves something.
        let overdue = async |before, listing| {
            db.overdue_torrent_files(mine, before, listing)
                .await
                .expect("count")
        };
        db.verify_debrid_account(mine, "real_debrid", &"a".repeat(64), &"b".repeat(64), 1)
            .await
            .expect("account");
        assert!(db.begin_account_listing(mine, 5000).await.expect("begin"));
        let named = db
            .note_remotes_listed(mine, 5000, &["remote", "unknown"], 5001)
            .await
            .expect("listed");
        assert_eq!(named, 3);
        assert_eq!(overdue(4000, false).await, 3);
        assert_eq!(overdue(4000, true).await, 0);
        assert_eq!(overdue(2500, false).await, 1);
        let known = file(db, first).await.access;
        assert_eq!(
            (known.listed_at, known.presence_at),
            (Some(5001), Some(2000))
        );
        assert_eq!(
            db.note_remotes_listed(mine, 4999, &["remote"], 5002)
                .await
                .expect("listed"),
            0,
            "another listing replaced it"
        );
        let found = db
            .remote_torrent_files(mine, &["remote", "unknown"])
            .await
            .expect("query");
        assert_eq!(found.len(), 3);

        // A confirmed loss waits for a person: it is neither due nor late.
        for at in [6000, 6000 + HOSTED_MISS_GAP_MS] {
            check(db, first, at, CheckResult::Absent).await;
        }
        assert_eq!(watched().await, 2);
        assert_ne!(stalest(i64::MAX).await, Some(first));
        assert_eq!(overdue(i64::MAX, false).await, 2);
        assert!(db.has_files_at(mine).await.expect("query"));
        assert!(!db.has_files_at(Uuid::now_v7()).await.expect("query"));
        f.close().await;
    }
}

/// Thousands of routine lookups a day say what was known before. Only news wakes the pages.
#[tokio::test]
async fn a_lookup_is_announced_only_when_it_says_something_new() {
    for f in fixtures().await {
        let db = &f.db;
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100);
        let (_, out) = completed(db, &new, "Pack", &["a"]).await;
        let id = out.hosted()[0];
        let mut changes = db.subscribe();
        let mut told = || {
            let told = changes.try_recv().is_ok();
            while changes.try_recv().is_ok() {}
            told
        };
        let other = CheckResult::Unclear {
            reason: "another reason",
            retry_at: None,
        };
        for (at, result, news) in [
            (1000, CheckResult::Present, false),
            (2000, UNCLEAR, true),
            (3000, UNCLEAR, false),
            (4000, other, true),
            (5000, CheckResult::Present, true),
            (6000, CheckResult::Present, false),
            (7000, CheckResult::Absent, true),
        ] {
            check(db, id, at, result).await;
            assert_eq!(told(), news, "{result:?} at {at}");
        }
        f.close().await;
    }
}

#[tokio::test]
async fn cleanup_sees_open_imports_of_detached_jobs_and_files_nothing_needs() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, arr) = (Uuid::now_v7(), Uuid::now_v7());
        let new = torrent(Some(client), Uuid::now_v7(), 1, 100);
        let (job, out) = completed(db, &new, "Pack", &["a", "b", "c"]).await;
        let mut ids = out.hosted();
        ids.sort_unstable_by_key(|id| id.0);
        let [a, b, c] = ids[..] else {
            panic!("three files")
        };
        let open = async |after, before, limit| {
            let files = db.open_torrent_handoffs(after, before, limit).await;
            let files = files.expect("query");
            files.iter().map(|f| f.item).collect::<Vec<_>>()
        };
        let settled = async || {
            let files = db.settled_torrent_files(ItemId::ROOT, 10).await;
            let files = files.expect("query");
            files
                .iter()
                .map(|f| (f.item.id, f.unused))
                .collect::<Vec<_>>()
        };
        assert_eq!(open(ItemId::ROOT, DAY, 10).await, [], "its client has it");
        db.detach_torrents(client, &[job.id], 200)
            .await
            .expect("detach");
        assert_eq!(open(ItemId::ROOT, 200, 10).await, [], "only just");
        assert_eq!(open(ItemId::ROOT, DAY, 2).await, [a, b]);
        assert_eq!(open(b, DAY, 2).await, [c]);

        db.record_owner(arr, a, Some(1), "/tv/a", None)
            .await
            .expect("owner");
        assert_eq!(db.close_torrent_handoffs(&[b]).await.expect("close"), 1);
        assert_eq!(open(ItemId::ROOT, DAY, 10).await, [c]);
        assert_eq!(settled().await, [], "still in history");
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert_eq!(
            settled().await,
            [(b, None)],
            "not the owned or the open one"
        );
        let owner = &db.owners(arr).await.expect("query")[0];
        db.forget_owner(arr, owner).await.expect("forget");

        let note = async |unused: &[ItemId], now, stale| {
            let unused: Vec<_> = unused.iter().map(|id| (*id, job.generation)).collect();
            db.note_unused_torrent_files(&unused, now, stale)
                .await
                .expect("note");
        };
        note(&[a, b, c], 1000, 0).await;
        assert_eq!(
            settled().await,
            [(a, Some((1000, 1000))), (b, Some((1000, 1000)))]
        );
        note(&[a, b], 2000, 1000).await;
        assert_eq!(settled().await[0], (a, Some((1000, 2000))));
        // Used again in between, or not found for too long: the wait starts over.
        note(&[a], 3000, 1000).await;
        assert_eq!(settled().await[1], (b, None));
        note(&[a, b], 9000, 8000).await;
        assert_eq!(
            settled().await,
            [(a, Some((9000, 9000))), (b, Some((9000, 9000)))]
        );
        // What an Arr had since, or somebody holds, starts over, also without a run between.
        db.record_owner(arr, a, Some(2), "/tv/a", None)
            .await
            .expect("owner");
        let owner = &db.owners(arr).await.expect("query")[0];
        db.forget_owner(arr, owner).await.expect("forget");
        let hold = held(db, arr, b, "/tv/b").await.expect("held");
        assert_eq!(settled().await, [(a, None)]);
        let ended = db.end_hold(hold.id, false).await;
        assert_eq!(ended.expect("end"), HoldEnd::Ended);
        assert_eq!(settled().await, [(a, None), (b, None)]);
        f.close().await;
    }
}

/// An Arr that only proves its files by their links holds one that another Arr imported. That
/// alone keeps the file once the other Arr lets it go, until the next look makes it the owner.
#[tokio::test]
async fn a_link_hold_keeps_a_file_that_its_owner_let_go() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, owner, linked) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let new = torrent(Some(client), Uuid::now_v7(), 1, 100);
        let (job, out) = completed(db, &new, "Pack", &["a"]).await;
        let id = out.hosted()[0];
        db.detach_torrents(client, &[job.id], 200)
            .await
            .expect("detach");
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        db.record_owner(owner, id, Some(1), "/tv/a", Some(job.id))
            .await
            .expect("owner");
        let item = db.item(id).await.expect("query").expect("stored");
        let link = async || {
            let link = db.record_link_owner(linked, &item, Some(2), "/shows/a", None);
            link.await.expect("link")
        };
        assert!(!link().await, "the other Arr has it");
        let known = &db.owners(owner).await.expect("query")[0];
        let left = db.forget_owner(owner, known).await.expect("forget");
        assert_eq!(left, Some(id), "nobody owns it now");
        assert_eq!(file(db, id).await.handoff, HandoffState::Released);

        let settled = db.settled_torrent_files(ItemId::ROOT, 10).await;
        assert_eq!(settled.expect("query"), []);
        let generation = file(db, id).await.generation;
        db.note_unused_torrent_files(&[(id, generation)], 1000, 0)
            .await
            .expect("note");
        let gone = db.delete_settled_torrent_file(id, generation, 1000, || false);
        assert!(!gone.await.expect("delete"));

        assert!(link().await);
        assert_eq!(file(db, id).await.handoff, HandoffState::Imported);
        assert_eq!(db.item_link_holds(id).await.expect("query"), []);
        f.close().await;
    }
}
