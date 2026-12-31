//! Lookups, listings, reads and faults of hosted files.

use super::{completed, fixtures, torrent};
use infinidysk_core::{ByteRange, ItemId};
use infinidysk_db::torrents::{
    AccessCheck, CheckResult, FailedRead, FaultKind, HOSTED_MISS_GAP_MS, HOSTED_RETRY_MS,
    HOSTED_UNAVAILABLE_MS, ListedMember, Presence, VerifiedRead,
};
use uuid::Uuid;

const fn range(start: u64, end: u64) -> ByteRange {
    ByteRange { start, end }
}

#[tokio::test]
async fn a_file_is_missing_after_two_lookups_and_back_after_a_read() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        let (job, out) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), account, 1, 100),
            "Pack",
            &["a.mkv", "b.mkv"],
        )
        .await;
        let id = out.hosted()[0];
        let check = async |started_at, result| {
            let check = AccessCheck {
                generation: job.generation,
                started_at,
                ended_at: started_at + 1,
                result,
            };
            db.record_torrent_check(id, &check).await.expect("check")
        };
        let first = check(1000, CheckResult::Absent).await.expect("applied");
        assert_eq!(first.presence, Presence::Suspected);
        assert_eq!(first.next_check_at, Some(1001 + HOSTED_MISS_GAP_MS));
        let early = check(2000, CheckResult::Absent).await.expect("applied");
        assert_eq!(early.presence, Presence::Suspected, "too soon to count");

        // A timeout proves nothing and waits, longer when the service says so.
        let unclear = CheckResult::Unclear {
            reason: "timeout",
            retry_at: Some(i64::MAX),
        };
        let waiting = check(3000, unclear).await.expect("applied");
        assert_eq!(waiting.presence, Presence::Suspected);
        assert_eq!(waiting.check_reason.as_deref(), Some("timeout"));
        assert_eq!(waiting.next_check_at, Some(i64::MAX));

        // Neither a listing nor an old link that still reads ends the absence.
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), 1)
            .await
            .expect("account");
        assert!(
            db.begin_account_listing(account, 4000)
                .await
                .expect("listing")
        );
        let member = ListedMember {
            remote_id: "remote",
            remote_file_id: Some("0"),
        };
        assert_eq!(
            db.note_torrents_listed(account, 4000, &[member], 4001)
                .await
                .expect("listed"),
            1
        );
        let read = async |started_at| {
            let read = VerifiedRead {
                generation: job.generation,
                range: range(0, 10),
                proof: "etag",
                started_at,
                at: started_at + 1,
            };
            db.record_torrent_read(id, &read).await.expect("read")
        };
        assert!(!read(4000).await);
        let known = db
            .torrent_file(id)
            .await
            .expect("query")
            .expect("stored")
            .access;
        assert_eq!(
            (known.presence, known.listed_at),
            (Presence::Suspected, Some(4001))
        );

        let second = 1001 + HOSTED_MISS_GAP_MS;
        // Two lookups ran side by side; the one that proved nothing ended last.
        assert_eq!(check(2500, CheckResult::Present).await, None);
        let missing = check(second, CheckResult::Absent).await.expect("applied");
        assert_eq!(
            (missing.presence, missing.next_check_at),
            (Presence::Missing, None)
        );
        // A slow answer to an earlier lookup is older evidence.
        assert_eq!(check(second - 1, CheckResult::Present).await, None);
        let back = check(second + 10, CheckResult::Present)
            .await
            .expect("applied");
        assert_eq!(back.presence, Presence::Returned);
        let (troubled, total) = db.troubled_torrent_files(10, 0).await.expect("query");
        assert_eq!((troubled[0].0.id, total), (id, 1));
        assert!(!read(second + 5).await, "began before it was found again");
        assert!(read(second + 20).await);
        assert_eq!(
            db.troubled_torrent_files(10, 0).await.expect("query"),
            (vec![], 0)
        );

        // The other file was never touched, and a lookup for an old binding never applies.
        assert_eq!(
            db.torrent_file(out.hosted()[1])
                .await
                .expect("query")
                .expect("stored")
                .access
                .presence,
            Presence::Present
        );
        let old = AccessCheck {
            generation: job.generation - 1,
            started_at: i64::MAX - 1,
            ended_at: i64::MAX,
            result: CheckResult::Absent,
        };
        assert_eq!(
            db.record_torrent_check(id, &old).await.expect("check"),
            None
        );
        f.close().await;
    }
}

#[tokio::test]
async fn a_listing_only_asks_about_what_it_left_out() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), 1)
            .await
            .expect("account");
        let client = Uuid::now_v7();
        let new = torrent(Some(client), account, 1, 100);
        let (job, out) = completed(db, &new, "Pack", &["a.mkv", "b.mkv", "c.mkv"]).await;
        let [a, b, c] = out.hosted()[..] else {
            panic!("three files")
        };
        let close = async || db.close_torrent_handoffs(&[c]).await.expect("close");
        assert_eq!(close().await, 0, "its client is still offered it");
        db.detach_torrents(client, &[job.id], 200)
            .await
            .expect("detach");
        assert_eq!(close().await, 1);
        let member = |file| ListedMember {
            remote_id: "remote",
            remote_file_id: Some(file),
        };
        let list = async |started, files: &[&'static str], now| {
            let members: Vec<_> = files.iter().map(|&f| member(f)).collect();
            db.note_torrents_listed(account, started, &members, now)
                .await
                .expect("listed")
        };
        assert!(db.begin_account_listing(account, 500).await.expect("begin"));
        assert!(
            db.save_account_listing(account, 500, "page 2")
                .await
                .expect("save")
        );
        // Started over: the first listing's late pages and end change nothing.
        assert!(db.begin_account_listing(account, 600).await.expect("begin"));
        assert_eq!(list(500, &["0", "1"], 610).await, 0);
        assert!(
            !db.save_account_listing(account, 500, "page 3")
                .await
                .expect("save")
        );
        assert_eq!(
            db.finish_account_listing(account, 500, 620)
                .await
                .expect("finish"),
            None
        );
        assert_eq!(list(600, &["0"], 630).await, 1);
        assert_eq!(
            db.finish_account_listing(account, 600, 640)
                .await
                .expect("finish"),
            Some(1)
        );
        let due = async |now| {
            let due = db.due_torrent_checks(now, 10).await.expect("due");
            due.into_iter().map(|f| f.item).collect::<Vec<_>>()
        };
        assert_eq!(due(639).await, []);
        assert_eq!(
            due(640).await,
            [b],
            "not the listed one, nor the closed one"
        );
        // Paged, the files of one remote item stay together.
        let mut paged = Vec::new();
        let mut after: Option<(String, ItemId)> = None;
        loop {
            let from = after
                .as_ref()
                .map(|(remote, item)| (remote.as_str(), *item));
            let page = db
                .account_torrent_files(account, from, 2)
                .await
                .expect("page");
            let Some(last) = page.last() else { break };
            after = Some((last.remote_id.clone(), last.item));
            paged.extend(page.into_iter().map(|f| f.item));
        }
        assert_eq!(paged, [a, b, c]);
        let account = db
            .debrid_account(account)
            .await
            .expect("query")
            .expect("stored");
        assert_eq!(
            (account.listed_at, account.listing_started_at),
            (Some(640), None)
        );
        assert!(db.request_torrent_check(a, 700).await.expect("request"));
        assert_eq!(due(700).await, [b, a]);
        f.close().await;
    }
}

#[tokio::test]
async fn a_fault_ends_when_verified_reads_of_one_version_cover_it() {
    for f in fixtures().await {
        let db = &f.db;
        let (job, out) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv"],
        )
        .await;
        let id = out.hosted()[0];
        let fail = async |failed: Option<ByteRange>, proof, kind, at| {
            let failed = FailedRead {
                generation: job.generation,
                range: failed,
                proof,
                kind,
                reason: "no answer",
                at,
            };
            assert!(db.record_torrent_fault(id, &failed).await.expect("fault"));
        };
        let read = async |start, end, proof, at| {
            let read = VerifiedRead {
                generation: job.generation,
                range: range(start, end),
                proof,
                started_at: at,
                at,
            };
            db.record_torrent_read(id, &read).await.expect("read")
        };
        let left = async || {
            let file = db.torrent_file(id).await.expect("query").expect("stored");
            file.fault.map(|f| f.left)
        };
        fail(
            Some(range(100, 200)),
            Some("v1"),
            FaultKind::Unavailable,
            1000,
        )
        .await;
        fail(Some(range(300, 400)), None, FaultKind::Unavailable, 1001).await;
        assert_eq!(left().await, Some(vec![range(100, 200), range(300, 400)]));
        assert!(
            !read(100, 200, "v1", 999).await,
            "it began before the failure"
        );
        assert!(!read(200, 300, "v1", 1100).await, "bytes that never failed");
        assert!(read(90, 150, "v1", 1100).await);
        assert_eq!(left().await, Some(vec![range(150, 200), range(300, 400)]));
        // Another version of the file: what was read before does not add up with it.
        assert!(read(150, 400, "v2", 1200).await);
        assert_eq!(left().await, Some(vec![range(100, 150)]));
        assert!(read(100, 150, "v2", 1300).await);
        assert_eq!(left().await, None);

        // Without a known range only the publication probes end it.
        fail(None, None, FaultKind::Invalid, 2000).await;
        read(0, u64::MAX, "v2", 2100).await;
        assert_eq!(left().await, Some(vec![]));
        assert!(
            !db.clear_torrent_fault(id, job.generation, 1999)
                .await
                .expect("clear")
        );
        assert!(
            db.clear_torrent_fault(id, job.generation, 2100)
                .await
                .expect("clear")
        );
        assert_eq!(left().await, None);
        let counts = db.debrid_account_files().await.expect("query");
        assert_eq!((counts[0].files, counts[0].troubled), (1, 0));
        // An inconclusive lookup waits the usual time.
        let unclear = AccessCheck {
            generation: job.generation,
            started_at: 3000,
            ended_at: 3000,
            result: CheckResult::Unclear {
                reason: "busy",
                retry_at: None,
            },
        };
        let access = db
            .record_torrent_check(id, &unclear)
            .await
            .expect("check")
            .expect("applied");
        assert_eq!(access.next_check_at, Some(3000 + HOSTED_RETRY_MS));
        f.close().await;
    }
}

/// A service that cannot serve a file says the same during an outage, so only a whole day
/// of that answer counts, and any other answer starts the day over.
#[tokio::test]
async fn a_file_nobody_can_serve_for_a_day_is_missing() {
    for f in fixtures().await {
        let db = &f.db;
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100);
        let (job, out) = completed(db, &new, "Pack", &["a.mkv"]).await;
        let id = out.hosted()[0];
        let check = async |at, result| {
            let check = AccessCheck {
                generation: job.generation,
                started_at: at,
                ended_at: at,
                result,
            };
            let access = db.record_torrent_check(id, &check).await.expect("check");
            access.expect("applied")
        };
        let no = CheckResult::Unavailable {
            reason: "link refused",
        };
        let first = check(1000, no).await;
        assert_eq!(
            (first.presence, first.unavailable_at),
            (Presence::Present, Some(1000))
        );
        assert_eq!(first.next_check_at, Some(1000 + HOSTED_RETRY_MS));
        assert_eq!(first.check_reason.as_deref(), Some("link refused"));
        let almost = 1000 + HOSTED_UNAVAILABLE_MS - 1;
        assert_eq!(check(almost, no).await.presence, Presence::Present);
        let unclear = CheckResult::Unclear {
            reason: "timeout",
            retry_at: None,
        };
        assert_eq!(check(almost + 1, unclear).await.unavailable_at, None);
        let again = almost + 2;
        assert_eq!(
            check(again, no).await.presence,
            Presence::Present,
            "from the start"
        );
        let missing = check(again + HOSTED_UNAVAILABLE_MS, no).await;
        assert_eq!(
            (missing.presence, missing.next_check_at),
            (Presence::Missing, None)
        );
        let back = check(again + 2 * HOSTED_UNAVAILABLE_MS, CheckResult::Present).await;
        assert_eq!(back.presence, Presence::Returned);
        f.close().await;
    }
}

/// Reports come from many readers and in any order. Older ones add what they know and take
/// nothing back.
#[tokio::test]
async fn late_reports_never_turn_the_evidence_back() {
    for f in fixtures().await {
        let db = &f.db;
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100);
        let (job, out) = completed(db, &new, "Pack", &["a.mkv"]).await;
        let id = out.hosted()[0];
        let fail = async |failed, proof, reason, at| {
            let failed = FailedRead {
                generation: job.generation,
                range: failed,
                proof,
                kind: FaultKind::Unavailable,
                reason,
                at,
            };
            assert!(db.record_torrent_fault(id, &failed).await.expect("fault"));
        };
        let read = async |start, end, proof, at| {
            let read = VerifiedRead {
                generation: job.generation,
                range: range(start, end),
                proof,
                started_at: at,
                at,
            };
            db.record_torrent_read(id, &read).await.expect("read")
        };
        let known = async || db.torrent_file(id).await.expect("query").expect("stored");

        fail(Some(range(0, 100)), Some("v2"), "new", 5000).await;
        assert!(read(0, 50, "v2", 6000).await);
        fail(Some(range(200, 300)), Some("v1"), "old", 4000).await;
        let file = known().await;
        let fault = file.fault.expect("a fault");
        assert_eq!(
            (fault.reason.as_str(), fault.at, fault.seen_at),
            ("new", 4000, 5000)
        );
        assert_eq!(
            fault.left,
            [range(50, 100), range(200, 300)],
            "what v2 proved stands"
        );
        assert_eq!(file.access.read_ok_at, Some(6000));

        // A slow read of the version before counts for nothing; one of this version does.
        assert!(!read(0, 300, "v1", 5500).await);
        assert!(read(200, 300, "v2", 5500).await);
        let file = known().await;
        assert_eq!(file.fault.expect("a fault").left, [range(50, 100)]);
        assert_eq!(file.access.read_ok_at, Some(6000));
        assert_eq!(file.access.proof.as_deref(), Some("v2"));

        // A failure without a range takes the ranges with it, and no later one brings the
        // end of it within reach of a read.
        fail(None, None, "nothing at all", 7000).await;
        fail(Some(range(0, 10)), Some("v2"), "again", 8000).await;
        assert_eq!(known().await.fault.expect("a fault").found, []);
        read(0, u64::MAX, "v2", 9000).await;
        assert!(known().await.fault.is_some());
        let clear = db.clear_torrent_fault(id, job.generation, 9000);
        assert!(clear.await.expect("clear"));
        assert_eq!(known().await.fault, None);
        f.close().await;
    }
}
