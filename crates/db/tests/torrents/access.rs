//! Lookups, listings, reads and faults of hosted files.

use super::{completed, fixtures, torrent};
use infinidysk_core::{ByteRange, ItemId};
use infinidysk_db::torrents::{
    AccessCheck, Attention, CheckResult, FailedRead, FaultKind, HOSTED_MISS_GAP_MS,
    HOSTED_RETRY_MS, HOSTED_UNAVAILABLE_MS, ListedMember, Presence, VerifiedRead,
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
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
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
        let trouble = async || {
            let query = Attention {
                limit: 10,
                ..Attention::default()
            };
            let (files, total) = db.hosted_attention(&query).await.expect("query");
            assert_eq!(files.len() as u64, total);
            files.iter().map(|(item, _)| item.id).collect::<Vec<_>>()
        };
        assert_eq!(trouble().await, [id]);
        assert!(!read(second + 5).await, "began before it was found again");
        assert!(read(second + 20).await);
        assert_eq!(trouble().await, []);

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
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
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
            let due = db.due_account_checks(account, now, 10).await.expect("due");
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

        // Nothing was asked for, so nothing failed.
        let empty = FailedRead {
            generation: job.generation,
            range: Some(range(5, 5)),
            proof: None,
            kind: FaultKind::Invalid,
            reason: "nothing",
            at: 1900,
        };
        assert!(!db.record_torrent_fault(id, &empty).await.expect("fault"));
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
            retry_at: None,
        };
        let later = |at| CheckResult::Unavailable {
            reason: "link refused",
            retry_at: Some(at),
        };
        let first = check(1000, no).await;
        assert_eq!(
            (first.presence, first.unavailable_at),
            (Presence::Present, Some(1000))
        );
        assert_eq!(first.next_check_at, Some(1000 + HOSTED_RETRY_MS));
        assert_eq!(first.check_reason.as_deref(), Some("link refused"));
        assert_eq!(
            check(1001, later(1002)).await.next_check_at,
            Some(1001 + HOSTED_RETRY_MS),
            "never sooner"
        );
        let spread = 1002 + 4 * HOSTED_RETRY_MS;
        assert_eq!(check(1002, later(spread)).await.next_check_at, Some(spread));
        let almost = 1000 + HOSTED_UNAVAILABLE_MS - 1;
        assert_eq!(check(almost, no).await.presence, Presence::Present);
        let unclear = CheckResult::Unclear {
            reason: "timeout",
            retry_at: None,
        };
        let outage = check(almost + 1, unclear).await;
        assert_eq!(outage.unavailable_at, Some(1000), "no answer ends nothing");
        // A good answer does, and so does one that it is gone.
        let served = check(almost + 2, CheckResult::Present).await;
        assert_eq!(served.unavailable_at, None);
        let again = almost + 3;
        assert_eq!(check(again, no).await.presence, Presence::Present);
        let missing = check(again + HOSTED_UNAVAILABLE_MS, no).await;
        assert_eq!(
            (missing.presence, missing.next_check_at),
            (Presence::Missing, None)
        );
        let still = check(again + HOSTED_UNAVAILABLE_MS + 1, unclear).await;
        assert_eq!(still.presence, Presence::Missing);
        assert_eq!(still.next_check_at, None, "a confirmed loss needs a person");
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

/// What a finished listing asks for, beside the files it left out: nothing that is set
/// already, nothing that was closed, and the doubts nobody looks after.
#[tokio::test]
async fn a_listing_keeps_every_wait_and_picks_up_what_was_dropped() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account, arr) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let new = torrent(Some(client), account, 1, 100);
        let paths = ["a.mkv", "b.mkv", "c.mkv"];
        let (job, out) = completed(db, &new, "Pack", &paths).await;
        let [waits, looked_at, closed] = out.hosted()[..] else {
            panic!("three files")
        };
        let check = async |id, at, result| {
            let check = AccessCheck {
                generation: job.generation,
                started_at: at,
                ended_at: at,
                result,
            };
            let access = db.record_torrent_check(id, &check).await.expect("check");
            access.expect("applied")
        };
        let listing = async |started| {
            assert!(
                db.begin_account_listing(account, started)
                    .await
                    .expect("begin")
            );
            db.finish_account_listing(account, started, started + 10)
                .await
                .expect("finish")
        };
        let next = async |id| {
            let file = db.torrent_file(id).await.expect("query").expect("stored");
            file.access.next_check_at
        };
        db.detach_torrents(client, &[job.id], 200)
            .await
            .expect("detach");

        // The service asked to be left alone until then.
        let busy = CheckResult::Unclear {
            reason: "busy",
            retry_at: Some(i64::MAX),
        };
        check(waits, 1000, busy).await;
        check(closed, 1000, CheckResult::Absent).await;
        assert_eq!(
            db.close_torrent_handoffs(&[closed]).await.expect("close"),
            1
        );
        // A closed file is still looked at when someone asks, and never on its own.
        let access = check(closed, 1100, busy).await;
        assert_eq!(
            (access.presence, access.next_check_at),
            (Presence::Suspected, None)
        );
        assert!(
            !db.request_torrent_check(closed, 1100)
                .await
                .expect("request")
        );
        f.exec("UPDATE torrent_files SET next_check_at = 1 WHERE handoff_state = 3")
            .await;
        assert_eq!(
            db.due_account_checks(account, 2000, 10).await.expect("due"),
            []
        );
        f.exec("UPDATE torrent_files SET next_check_at = NULL WHERE handoff_state = 3")
            .await;

        assert_eq!(
            listing(2000).await,
            Some(1),
            "only the one nobody looked at"
        );
        assert_eq!(next(waits).await, Some(i64::MAX));
        assert_eq!(next(looked_at).await, Some(2010));
        assert_eq!(next(closed).await, None);
        // A lookup during the listing answered already.
        db.begin_account_listing(account, 3000)
            .await
            .expect("begin");
        check(looked_at, 3005, CheckResult::Present).await;
        let finished = db.finish_account_listing(account, 3000, 3010).await;
        assert_eq!(finished.expect("finish"), Some(0));

        // So did an inconclusive one of a file that was closed then and imported since.
        let close = db.close_torrent_handoffs(&[looked_at]).await;
        assert_eq!(close.expect("close"), 1);
        db.begin_account_listing(account, 3200)
            .await
            .expect("begin");
        assert_eq!(check(looked_at, 3205, busy).await.next_check_at, None);
        db.record_owner(arr, looked_at, Some(2), "/tv/b.mkv", Some(job.id))
            .await
            .expect("owner");
        let finished = db.finish_account_listing(account, 3200, 3210).await;
        assert_eq!(finished.expect("finish"), Some(0));
        assert_eq!(listing(3300).await, Some(1), "the next one asks");

        // Imported after all, the closed file still carries its first miss, and that it is
        // listed does not end it.
        db.record_owner(arr, closed, Some(1), "/tv/c.mkv", Some(job.id))
            .await
            .expect("owner");
        db.begin_account_listing(account, 3400)
            .await
            .expect("begin");
        let member = ListedMember {
            remote_id: "remote",
            remote_file_id: Some("2"),
        };
        let named = db
            .note_torrents_listed(account, 3400, &[member], 3405)
            .await;
        assert_eq!(named.expect("listed"), 1);
        let finished = db.finish_account_listing(account, 3400, 3410).await;
        assert_eq!(finished.expect("finish"), Some(1));
        assert_eq!(next(closed).await, Some(3410));

        // A listing speaks for the time it started, not for lookups that ran meanwhile.
        f.exec("UPDATE torrent_files SET presence = 0, presence_at = NULL, checked_at = NULL")
            .await;
        db.begin_account_listing(account, 5000)
            .await
            .expect("begin");
        let member = ListedMember {
            remote_id: "remote",
            remote_file_id: Some("0"),
        };
        assert_eq!(
            db.note_torrents_listed(account, 5000, &[member], 5100)
                .await
                .expect("listed"),
            1
        );
        assert_eq!(
            check(waits, 5050, CheckResult::Absent).await.presence,
            Presence::Suspected
        );
        f.close().await;
    }
}

/// Nobody looks after a file while it is closed as unowned, so that time says nothing about
/// it. An outage right after a late import is a new one.
#[tokio::test]
async fn the_time_a_file_was_closed_does_not_count_as_an_outage() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let new = torrent(Some(client), Uuid::now_v7(), 1, 100);
        let (job, out) = completed(db, &new, "Pack", &["a.mkv"]).await;
        let id = out.hosted()[0];
        let refused = async |at| {
            let check = AccessCheck {
                generation: job.generation,
                started_at: at,
                ended_at: at,
                result: CheckResult::Unavailable {
                    reason: "link refused",
                    retry_at: None,
                },
            };
            let access = db.record_torrent_check(id, &check).await.expect("check");
            access.expect("applied")
        };
        assert_eq!(refused(1000).await.unavailable_at, Some(1000));
        db.detach_torrents(client, &[job.id], 1100)
            .await
            .expect("detach");
        assert_eq!(db.close_torrent_handoffs(&[id]).await.expect("close"), 1);
        let closed = db.torrent_file(id).await.expect("query").expect("stored");
        assert_eq!(closed.access.unavailable_at, None);
        assert_eq!(refused(2000).await.unavailable_at, None, "asked by hand");

        let later = 2000 + 3 * HOSTED_UNAVAILABLE_MS;
        db.record_owner(Uuid::now_v7(), id, Some(1), "/tv/a.mkv", Some(job.id))
            .await
            .expect("owner");
        let first = refused(later).await;
        assert_eq!(
            (first.presence, first.unavailable_at),
            (Presence::Present, Some(later))
        );
        f.close().await;
    }
}

/// A listing of a large account ends in several steps. One that stops in between is still
/// under way, and running it again asks for the rest.
#[tokio::test]
async fn a_listing_that_stopped_while_it_ended_goes_on_when_run_again() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let names: Vec<String> = (0..600).map(|n| format!("{n}.mkv")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (_, out) = completed(db, &torrent(None, account, 1, 100), "Pack", &names).await;
        let mut ids = out.hosted();
        ids.sort_unstable_by_key(|id| id.0);
        assert!(
            db.begin_account_listing(account, 1000)
                .await
                .expect("begin")
        );

        // Something fails at one file of the second batch.
        let sqlite = f.url.starts_with("sqlite:");
        if sqlite {
            f.exec(&format!(
                "CREATE TRIGGER stop BEFORE UPDATE ON torrent_files \
                 WHEN OLD.item_id = X'{}' BEGIN SELECT RAISE(ABORT, 'stop'); END",
                ids[550].0.simple()
            ))
            .await;
        } else {
            f.exec(&format!(
                "CREATE FUNCTION stop() RETURNS TRIGGER LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'stop'; END $$; \
                 CREATE TRIGGER stop BEFORE UPDATE ON torrent_files FOR EACH ROW \
                 WHEN (OLD.item_id = '{}') EXECUTE FUNCTION stop()",
                ids[550]
            ))
            .await;
        }
        let stopped = db.finish_account_listing(account, 1000, 1100).await;
        assert!(stopped.is_err(), "{stopped:?}");
        let stored = async || {
            let account = db.debrid_account(account).await.expect("query");
            let account = account.expect("stored");
            (account.listing_started_at, account.listed_at)
        };
        assert_eq!(stored().await, (Some(1000), None), "still under way");
        let due = db
            .due_account_checks(account, 1100, 1000)
            .await
            .expect("due");
        let due: Vec<ItemId> = due.into_iter().map(|f| f.item).collect();
        assert_eq!(due, ids[..500], "the first batch stands");

        f.exec(if sqlite {
            "DROP TRIGGER stop"
        } else {
            "DROP TRIGGER stop ON torrent_files"
        })
        .await;
        let finished = db.finish_account_listing(account, 1000, 1200).await;
        assert_eq!(finished.expect("finish"), Some(100));
        assert_eq!(stored().await, (None, Some(1200)));
        f.close().await;
    }
}
