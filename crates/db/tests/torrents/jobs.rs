//! Submitting, moving, pausing, removing and listing jobs.

use super::{begin, category, completed, created, fixtures, hash, job, published, torrent};
use infinidysk_core::ItemId;
use infinidysk_db::torrents::{
    AccountBinding, AccountState, TORRENT_LEASE_MS, TorrentChange, TorrentClaim, TorrentIntent,
    TorrentList, TorrentQuery, TorrentState, TorrentStep, TorrentSubmission, TorrentWork,
};
use infinidysk_db::{Change, Error, Handoff, ListingChange};
use uuid::Uuid;

#[tokio::test]
async fn a_client_is_offered_a_torrent_once_until_it_removes_it() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        assert!(db.is_fresh().await.expect("query"));
        let mut new = torrent(Some(client), account, 1, 100);
        new.selection = Some(&[3, 1, 3]);
        let first = created(db, &new).await;
        assert!(!db.is_fresh().await.expect("query"), "a job is not nothing");
        assert_eq!(first.state, TorrentState::Submitted);
        assert_eq!(first.selection, Some(vec![1, 3]));
        assert_eq!((first.client_visible, first.history_visible), (true, true));
        assert_eq!(
            db.torrent_source(first.id).await.expect("query").as_deref(),
            Some(&b"source"[..])
        );

        let mut again = torrent(Some(client), account, 1, 200);
        again.selection = Some(&[1, 3]);
        assert_eq!(
            db.submit_torrent(&again).await.expect("submit"),
            TorrentSubmission::Existing(first.clone())
        );
        again.selection = None;
        assert_eq!(
            db.submit_torrent(&again).await.expect("submit"),
            TorrentSubmission::Conflict(first.clone())
        );
        // A reply that got lost: the same id again, whatever happened to the job since.
        assert_eq!(
            db.submit_torrent(&new).await.expect("submit"),
            TorrentSubmission::Existing(first.clone())
        );
        // Another client and a person each get a job of their own for the same content.
        let other = created(db, &torrent(Some(Uuid::now_v7()), account, 1, 200)).await;
        let manual = created(db, &torrent(None, account, 1, 200)).await;
        assert_eq!(
            db.submit_torrent(&torrent(None, Uuid::now_v7(), 1, 201))
                .await
                .expect("submit"),
            TorrentSubmission::Conflict(manual.clone()),
            "by hand, another account is another wish"
        );
        assert_eq!(
            db.offered_torrent(None, hash(1)).await.expect("query"),
            Some(manual)
        );

        // Only the client's own job goes, and the same removal again finds nothing.
        let ids = [first.id, other.id];
        let gone = db.detach_torrents(client, &ids, 300).await.expect("detach");
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].state, TorrentState::Cancelled);
        assert!(gone[0].generation > first.generation);
        assert_eq!(
            db.submit_torrent(&new).await.expect("submit"),
            TorrentSubmission::Existing(gone[0].clone())
        );
        assert_eq!(gone[0].finished_at, Some(300));
        assert_eq!(
            db.detach_torrents(client, &ids, 301).await.expect("detach"),
            []
        );
        assert!(job(db, other.id).await.client_visible);
        assert_eq!(
            db.offered_torrent(Some(client), hash(1))
                .await
                .expect("query"),
            None
        );

        // Added again it is a new job of a newer generation, also at the same time.
        let second = created(db, &torrent(Some(client), account, 1, 100)).await;
        assert!(second.generation > gone[0].generation);
        f.close().await;
    }
}

#[tokio::test]
async fn a_write_with_an_old_stamp_changes_nothing_and_says_so() {
    for f in fixtures().await {
        let db = &f.db;
        let old = created(db, &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100)).await;
        let stamp = begin(db, &old.stamp(), 200).await;
        assert_eq!(stamp.state, TorrentState::Adding);
        assert!(stamp.generation > old.generation);
        let before = job(db, old.id).await;
        assert_eq!(before.intent, Some((TorrentIntent::Add, 200)));

        // The state is current but the generation is not, then the other way round.
        let mut generation = stamp;
        generation.generation = old.generation;
        let mut state = stamp;
        state.state = TorrentState::Submitted;
        for stale in [old.stamp(), generation, state] {
            let step = TorrentStep::to(TorrentWork::Downloading);
            assert_eq!(
                db.advance_torrent(&stale, &step, 300)
                    .await
                    .expect("advance"),
                None
            );
            assert!(
                !db.delay_torrent(&stale, 900, "late", 300)
                    .await
                    .expect("delay")
            );
            assert!(
                !db.fail_torrent(&stale, "late", false, 300)
                    .await
                    .expect("fail")
            );
            assert!(!db.settle_torrent_change(&stale).await.expect("settle"));
            assert!(
                !db.note_torrent_progress(&stale, 1, 2, 300)
                    .await
                    .expect("progress")
            );
            assert!(!db.finish_torrent(&stale, 300).await.expect("finish"));
            assert_eq!(
                db.clear_torrent_reservation(&stale, 300)
                    .await
                    .expect("clear"),
                None
            );
            assert_eq!(
                db.begin_torrent_change(&stale, TorrentChange::Select, 300)
                    .await
                    .expect("begin"),
                TorrentClaim::Stale
            );
        }
        assert_eq!(job(db, old.id).await, before);

        // Waking the account leaves the change that was just sent its lease.
        let wake = |account| db.wake_account_torrents(account);
        let sent = before.intent.expect("just sent").1;
        assert_eq!(before.retry_at, Some(sent + TORRENT_LEASE_MS));
        assert_eq!(wake(before.account).await.expect("wake"), 0);
        assert_eq!(job(db, old.id).await, before);

        // A wait keeps the unanswered change; its answer ends both.
        assert!(
            db.delay_torrent(&stamp, 900, "timeout", 300)
                .await
                .expect("delay")
        );
        let waiting = job(db, old.id).await;
        assert_eq!((waiting.attempts, waiting.retry_at), (1, Some(900)));
        assert_eq!(waiting.last_error.as_deref(), Some("timeout"));
        assert!(waiting.intent.is_some());
        // An account that serves again ends the waits of its own jobs and nothing else.
        assert_eq!(wake(Uuid::now_v7()).await.expect("wake"), 0);
        assert_eq!(job(db, old.id).await, waiting);
        assert_eq!(wake(waiting.account).await.expect("wake"), 1);
        assert_eq!(wake(waiting.account).await.expect("wake"), 0);
        let woken = super::TorrentJob {
            retry_at: None,
            ..waiting
        };
        assert_eq!(job(db, old.id).await, woken);
        let step = TorrentStep {
            remote_id: Some("r1"),
            name: Some("Näme"),
            ..TorrentStep::to(TorrentWork::Downloading)
        };
        let stamp = db
            .advance_torrent(&stamp, &step, 400)
            .await
            .expect("advance")
            .expect("current");
        let moved = job(db, old.id).await;
        assert_eq!(moved.stamp(), stamp);
        assert_eq!(
            (moved.intent, moved.retry_at, moved.attempts),
            (None, None, 0)
        );
        assert_eq!((moved.last_error, moved.progress_at), (None, Some(400)));
        assert_eq!(moved.name, "Näme");

        // Only a download that grows moves its clock, and paused time does not count.
        assert!(
            db.note_torrent_progress(&stamp, 5, 10, 500)
                .await
                .expect("progress")
        );
        assert!(
            db.note_torrent_progress(&stamp, 5, 10, 600)
                .await
                .expect("progress")
        );
        assert_eq!(job(db, old.id).await.progress_at, Some(500));
        assert_eq!(
            db.pause_torrents(&[old.id], true, 700)
                .await
                .expect("pause"),
            1
        );
        assert_eq!(
            db.pause_torrents(&[old.id], false, 800)
                .await
                .expect("resume"),
            1
        );
        assert_eq!(job(db, old.id).await.progress_at, Some(800));

        // A paused job sends nothing new.
        db.pause_torrents(&[old.id], true, 900)
            .await
            .expect("pause");
        assert_eq!(
            db.begin_torrent_change(&stamp, TorrentChange::Select, 900)
                .await
                .expect("begin"),
            TorrentClaim::Stale
        );
        f.close().await;
    }
}

#[tokio::test]
async fn one_job_at_a_time_changes_a_torrent_on_an_account() {
    for f in fixtures().await {
        let db = &f.db;
        let (a, b, account) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let first = created(db, &torrent(Some(a), account, 1, 100)).await;
        let known = TorrentChange::Add {
            known: &["user's own", "older"],
        };
        let begun = db.begin_torrent_change(&first.stamp(), known, 105).await;
        assert!(matches!(begun, Ok(TorrentClaim::Taken(_))));
        let first = job(db, first.id).await;
        assert_eq!(first.state, TorrentState::Adding);
        assert_eq!(first.intent, Some((TorrentIntent::Add, 105)));
        assert_eq!(first.known_remotes, ["user's own", "older"]);

        // The second client's job is stored, but its add has to wait.
        let second = created(db, &torrent(Some(b), account, 1, 110)).await;
        let begin_second = async || {
            db.begin_torrent_change(&second.stamp(), TorrentChange::Add { known: &[] }, 120)
                .await
                .expect("begin")
        };
        assert_eq!(begin_second().await, TorrentClaim::Held(first.id));
        // The same torrent on another account is not held.
        let elsewhere = created(db, &torrent(Some(b), Uuid::now_v7(), 2, 110)).await;
        begin(db, &elsewhere.stamp(), 120).await;

        // Cancelled, removed and pruned, the unanswered add still holds the torrent.
        db.detach_torrents(a, &[first.id], 130)
            .await
            .expect("detach");
        db.remove_torrents(&[first.id], 131).await.expect("remove");
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert_eq!(begin_second().await, TorrentClaim::Held(first.id));
        let unsettled = db.unsettled_torrents(i64::MAX).await.expect("query");
        assert_eq!(
            unsettled.iter().map(|j| j.id).collect::<Vec<_>>(),
            [first.id]
        );
        assert!(
            db.settle_torrent_change(&unsettled[0].stamp())
                .await
                .expect("settle")
        );
        assert!(matches!(begin_second().await, TorrentClaim::Taken(_)));
        // Nothing keeps the first one now.
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert_eq!(db.torrent_job(first.id).await.expect("query"), None);
        assert_eq!(db.torrent_source(first.id).await.expect("query"), None);
        f.close().await;
    }
}

#[tokio::test]
async fn a_failed_job_resumes_at_the_furthest_point_and_a_refused_one_is_hidden() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        let refused = created(db, &torrent(Some(client), account, 1, 100)).await;
        assert!(
            db.fail_torrent(&refused.stamp(), "not cached", true, 110)
                .await
                .expect("fail")
        );
        let refused = job(db, refused.id).await;
        assert_eq!(
            (refused.client_visible, refused.history_visible),
            (false, true)
        );
        assert_eq!(refused.last_error.as_deref(), Some("not cached"));
        assert_eq!(
            db.retry_torrent(refused.id, 120)
                .await
                .expect("retry")
                .map(|j| j.state),
            Some(TorrentState::Submitted)
        );
        assert_eq!(
            db.retry_torrent(refused.id, 121).await.expect("retry"),
            None
        );

        // An add without an answer is looked for first, not sent again.
        let adding = created(db, &torrent(Some(client), account, 2, 100)).await;
        let stamp = begin(db, &adding.stamp(), 110).await;
        assert!(
            db.fail_torrent(&stamp, "no answer", false, 120)
                .await
                .expect("fail")
        );
        assert!(
            job(db, adding.id).await.client_visible,
            "the Arr was told yes"
        );
        let retried = db
            .retry_torrent(adding.id, 130)
            .await
            .expect("retry")
            .expect("failed");
        assert_eq!(retried.state, TorrentState::Adding);
        assert!(retried.intent.is_some() && retried.generation > stamp.generation);

        // With a committed folder it keeps the generation its files carry.
        let (stamp, _) =
            published(db, &torrent(Some(client), account, 3, 100), "c", &["a.mkv"]).await;
        assert!(
            db.fail_torrent(&stamp, "read failed", false, 120)
                .await
                .expect("fail")
        );
        let retried = db
            .retry_torrent(stamp.id, 130)
            .await
            .expect("retry")
            .expect("failed");
        assert_eq!(retried.stamp(), stamp);
        f.close().await;
    }
}

#[tokio::test]
async fn due_jobs_wait_with_their_account() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        assert_eq!(
            db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
                .await
                .expect("verify"),
            AccountBinding::Bound
        );
        let new = created(db, &torrent(Some(client), account, 1, 100)).await;
        let running = created(db, &torrent(Some(client), account, 2, 101)).await;
        let stamp = begin(db, &running.stamp(), 102).await;
        db.advance_torrent(&stamp, &TorrentStep::to(TorrentWork::Downloading), 103)
            .await
            .expect("advance");
        let due = async |now| {
            let jobs = db.due_torrents(now, 10).await.expect("due");
            jobs.into_iter().map(|j| j.id).collect::<Vec<_>>()
        };
        assert_eq!(due(200).await, [new.id, running.id]);
        let set = async |state, retry_at, now| {
            db.set_debrid_account_state(account, state, Some("why"), retry_at, now)
                .await
                .expect("state")
        };
        assert!(set(AccountState::Quota, Some(500), 200).await);
        assert!(
            !set(AccountState::Quota, Some(600), 210).await,
            "one outage"
        );
        assert_eq!(
            due(200).await,
            [running.id],
            "no new download without quota"
        );
        assert_eq!(due(600).await, [new.id, running.id], "the quota came back");
        assert!(set(AccountState::Unauthorized, Some(301), 300).await);
        assert_eq!(due(i64::MAX).await, []);
        assert!(set(AccountState::Ready, None, 400).await);
        assert_eq!(due(400).await, [new.id, running.id]);
        assert_eq!(
            job(db, running.id).await.progress_at,
            Some(400),
            "held time does not count as standing still"
        );
        assert!(
            db.delay_torrent(&new.stamp(), 900, "busy", 400)
                .await
                .expect("delay")
        );
        db.pause_torrents(&[running.id], true, 400)
            .await
            .expect("pause");
        assert_eq!(due(899).await, []);
        assert_eq!(due(900).await, [new.id]);
        f.close().await;
    }
}

#[tokio::test]
async fn an_account_keeps_its_id_and_its_user() {
    for f in fixtures().await {
        let db = &f.db;
        let (id, user) = (Uuid::now_v7(), "a".repeat(64));
        let verify = async |id, user: &str, now| {
            db.verify_debrid_account(id, "torbox", user, &format!("{now:064}"), now)
                .await
                .expect("verify")
        };
        assert_eq!(verify(id, &user, 1).await, AccountBinding::Bound);
        db.set_debrid_account_state(id, AccountState::Unauthorized, Some("token"), None, 2)
            .await
            .expect("state");
        assert_eq!(verify(id, &user, 3).await, AccountBinding::Bound);
        let account = db.debrid_account(id).await.expect("query").expect("stored");
        assert_eq!((account.verified_at, account.state_at), (3, 2));
        let digest = format!("{:064}", 3);
        assert_eq!(account.token_digest.as_deref(), Some(digest.as_str()));
        assert!(
            !format!("{account:?}").contains(&digest),
            "it stays out of logs"
        );
        assert_eq!(
            account.state,
            AccountState::Unauthorized,
            "the caller ends the hold"
        );
        assert_eq!(
            verify(id, &"b".repeat(64), 4).await,
            AccountBinding::OtherUser
        );
        assert_eq!(
            verify(Uuid::now_v7(), &user, 5).await,
            AccountBinding::Known(id),
            "the same user under a new settings entry"
        );
        let other = Uuid::now_v7();
        assert_eq!(
            verify(other, &"c".repeat(64), 6).await,
            AccountBinding::Bound
        );
        assert_eq!(
            verify(id, &"c".repeat(64), 7).await,
            AccountBinding::OtherUser,
            "also when that user has an account of their own"
        );
        let stored = db.debrid_account(id).await.expect("query");
        assert_eq!(stored, Some(account));
        assert!(
            !db.is_fresh().await.expect("query"),
            "an account is not nothing"
        );
        f.close().await;
    }
}

#[tokio::test]
async fn lists_page_search_and_forget() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        let mut ids = Vec::new();
        for n in 1..=5_u8 {
            let name = format!("Pack {n} 100%");
            let mut new = torrent(Some(client), account, n, i64::from(n) * 100);
            new.name = &name;
            new.category = if n % 2 == 0 { "tv" } else { "movies" };
            ids.push(created(db, &new).await.id);
        }
        let page = async |q: TorrentQuery<'_>| {
            let (jobs, total) = db.torrent_page(&q).await.expect("page");
            (jobs.into_iter().map(|j| j.id).collect::<Vec<_>>(), total)
        };
        let all = TorrentQuery {
            limit: 2,
            offset: 1,
            ..TorrentQuery::default()
        };
        assert_eq!(page(all).await, (vec![ids[1], ids[2]], 5));
        let some = TorrentQuery {
            limit: 10,
            ..TorrentQuery::default()
        };
        let tv = TorrentQuery {
            category: Some("tv"),
            ..some
        };
        assert_eq!(page(tv).await, (vec![ids[1], ids[3]], 2));
        let named = TorrentQuery {
            search: Some("PACK 3 100%"),
            ..some
        };
        assert_eq!(page(named).await, (vec![ids[2]], 1));
        assert_eq!(
            db.set_torrent_category(&[ids[0]], "tv", 600)
                .await
                .expect("category"),
            1
        );
        let moved = job(db, ids[0]).await;
        assert_eq!(
            (moved.category.as_str(), moved.submitted_category.as_str()),
            ("tv", "movies")
        );
        assert_eq!(page(tv).await.1, 3);

        for (n, &id) in ids[..3].iter().enumerate() {
            let at = 1000 + i64::try_from(n).expect("small");
            let stamp = job(db, id).await.stamp();
            assert!(
                db.fail_torrent(&stamp, "no", false, at)
                    .await
                    .expect("fail")
            );
        }
        let finished = TorrentQuery {
            list: TorrentList::Finished,
            ..some
        };
        assert_eq!(page(finished).await, (vec![ids[2], ids[1], ids[0]], 3));
        assert_eq!(page(some).await, (vec![ids[3], ids[4]], 2));

        // The history keeps what the client is still offered, whatever its age.
        assert_eq!(db.prune_torrents(None, 1002).await.expect("prune"), 0);
        assert_eq!(page(finished).await.1, 3);
        assert_eq!(db.client_torrents(client).await.expect("query").len(), 5);
        let mut changes = db.subscribe();
        db.detach_torrents(client, &ids, 1100)
            .await
            .expect("detach");
        assert_eq!(changes.try_recv(), Ok(Change::Torrents));
        assert_eq!(db.client_torrents(client).await.expect("query"), []);
        assert_eq!(db.prune_torrents(None, 1002).await.expect("prune"), 2);
        assert_eq!(db.torrent_job(ids[0]).await.expect("query"), None);
        assert!(db.torrent_job(ids[2]).await.expect("query").is_some());
        f.close().await;
    }
}

#[tokio::test]
async fn jobs_are_counted_as_the_lists_show_them() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        assert_eq!(db.torrent_counts().await.expect("counts"), []);
        for n in 1..=4_u8 {
            let new = torrent(Some(client), account, n, i64::from(n) * 100);
            let stamp = created(db, &new).await.stamp();
            // Two stay open, one fails and one is refused.
            if n > 2 {
                let ended = db.fail_torrent(&stamp, "no", n == 4, 1000).await;
                assert!(ended.expect("fail"));
            }
        }
        let counts = db.torrent_counts().await.expect("counts");
        assert_eq!(
            counts,
            [(TorrentState::Submitted, 2), (TorrentState::Failed, 1)]
        );
        let failed = TorrentQuery {
            list: TorrentList::Finished,
            refused: Some(false),
            ..TorrentQuery::default()
        };
        assert_eq!(db.torrent_page(&failed).await.expect("page").1, 1);
        f.close().await;
    }
}

/// Nobody can remove what was offered to a login that is gone from the settings.
#[tokio::test]
async fn offers_end_with_their_login() {
    for f in fixtures().await {
        let db = &f.db;
        let (kept, gone, account) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (theirs, _) = completed(db, &torrent(Some(kept), account, 1, 100), "a", &["a"]).await;
        let (ended, _) = completed(db, &torrent(Some(gone), account, 1, 100), "b", &["b"]).await;
        let (by_hand, _) = completed(db, &torrent(None, account, 1, 100), "c", &["c"]).await;
        let failed = created(db, &torrent(Some(gone), account, 2, 100)).await;
        let fail = db.fail_torrent(&failed.stamp(), "no", false, 200).await;
        assert!(fail.expect("fail"));
        let running = created(db, &torrent(Some(gone), account, 3, 100)).await;

        let mut listings = db.subscribe_listings();
        let end = async || db.withdraw_torrents_without_login(&[kept], 300).await;
        assert_eq!(end().await.expect("withdraw"), 2);
        assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
        assert_eq!(end().await.expect("withdraw"), 0);
        for (id, offered) in [
            (theirs.id, true),
            (ended.id, false),
            (by_hand.id, true),
            (failed.id, false),
            (running.id, true),
        ] {
            let job = job(db, id).await;
            assert_eq!((job.client_visible, job.history_visible), (offered, true));
            assert!(!job.is_refused(), "it was accepted");
        }
        let tv = category(db, "tv").await;
        let dirs = db.completed_dirs(tv.id).await.expect("query");
        let mut names: Vec<_> = dirs.iter().map(|d| d.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["a", "c"]);

        // Only what a login of the settings is offered stays in the history for ever.
        let pruned = db.prune_torrents(Some(i64::MAX), i64::MAX).await;
        assert_eq!(pruned.expect("prune"), 3);
        assert!(job(db, theirs.id).await.history_visible);
        let by_hand = job(db, by_hand.id).await;
        assert!(!by_hand.history_visible && !by_hand.client_visible);
        assert_eq!(db.torrent_job(failed.id).await.expect("query"), None);
        f.close().await;
    }
}

#[tokio::test]
async fn an_arr_event_finds_one_job_or_none() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account, arr) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let find = async |path: Option<&str>| {
            // As an Arr sends it.
            let id = hash(0xab).to_string().to_uppercase();
            db.torrent_for_arr(arr, id.parse().expect("hash"), path)
                .await
                .expect("query")
                .map(|j| j.id)
        };
        let (old, first) = completed(
            db,
            &torrent(Some(client), account, 0xab, 100),
            "one",
            &["a.mkv"],
        )
        .await;
        assert_eq!(find(None).await, None, "no Arr is known for it");
        assert_eq!(db.set_torrent_arr(client, arr).await.expect("arr"), 1);
        assert_eq!(find(None).await, Some(old.id));

        db.detach_torrents(client, &[old.id], 200)
            .await
            .expect("detach");
        assert_eq!(
            job(db, old.id).await.arr_instance,
            Some(arr),
            "kept for late events"
        );
        let mut again = torrent(Some(client), account, 0xab, 300);
        again.arr_instance = Some(arr);
        let new = created(db, &again).await;
        assert_eq!(
            find(None).await,
            Some(old.id),
            "only one of them has a folder"
        );
        db.remove_torrents(&[new.id], 310).await.expect("remove");
        let mut again = torrent(Some(client), account, 0xab, 400);
        again.arr_instance = Some(arr);
        let (new, _) = completed(db, &again, "two", &["a.mkv"]).await;
        assert_eq!(find(None).await, None, "both can be meant");
        assert_eq!(find(Some("/elsewhere/a.mkv")).await, None);
        assert_eq!(find(Some("/mnt/tv/one/a.mkv.strm")).await, Some(old.id));
        assert_eq!(find(Some("/mnt/tv/two")).await, Some(new.id));
        assert_eq!(
            find(Some("/mnt/tv/one/a.mkv")).await,
            Some(old.id),
            "below its folder"
        );
        // An Arr that sees our folder somewhere else names the same end of the path.
        for (path, job) in [
            ("/downloads/tv/one/a.mkv", Some(old.id)),
            ("T:\\downloads\\tv\\two\\a.mkv", Some(new.id)),
            ("/downloads/tv/two", Some(new.id)),
            ("/downloads/tv/one more/a.mkv", None),
            ("/downloads/movies/one/a.mkv", None),
        ] {
            assert_eq!(find(Some(path)).await, job, "{path}");
        }
        // A path another job handed off is none of theirs.
        db.record_handoffs(&[Handoff {
            path: "/mnt/tv/other.strm".into(),
            item: first.hosted()[0],
            job: Some(infinidysk_core::JobId::new()),
            size: None,
        }])
        .await
        .expect("handoff");
        assert_eq!(find(Some("/mnt/tv/other.strm")).await, None);
        f.close().await;
    }
}

/// What the worker records about a remote item outside the normal steps.
#[tokio::test]
async fn a_lost_item_is_forgotten_and_a_late_one_is_kept_for_the_next_job() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        let job = created(db, &torrent(None, account, 1, 100)).await;
        let change = TorrentChange::Add { known: &[] };
        let taken = db.begin_torrent_change(&job.stamp(), change, 200).await;
        let TorrentClaim::Taken(stamp) = taken.expect("claim") else {
            panic!("nobody else holds it")
        };
        assert!(
            !db.settle_ended_torrent(job.id, 200, Some("7"))
                .await
                .expect("query"),
            "the job goes on"
        );
        let step = TorrentStep {
            remote_id: Some("7"),
            ..TorrentStep::to(TorrentWork::Downloading)
        };
        let stamp = db.advance_torrent(&stamp, &step, 300).await.expect("query");
        db.restart_torrent_clocks(400).await.expect("query");
        assert_eq!(super::job(db, job.id).await.progress_at, Some(400));
        assert!(
            db.lose_torrent(&stamp.expect("it did not move"), "gone", 500)
                .await
                .expect("query")
        );
        let lost = super::job(db, job.id).await;
        assert_eq!((lost.state, lost.remote_id), (TorrentState::Failed, None));
        assert_eq!(lost.last_error.as_deref(), Some("gone"));
        let again = db
            .retry_torrent(job.id, 600)
            .await
            .expect("query")
            .expect("it failed");
        assert_eq!(again.state, TorrentState::Submitted, "it asks anew");

        // The reply to an add arrives after the job was cancelled.
        let taken = db.begin_torrent_change(&again.stamp(), change, 700).await;
        assert!(matches!(taken.expect("claim"), TorrentClaim::Taken(_)));
        db.remove_torrents(&[job.id], 800).await.expect("query");
        assert!(
            !db.settle_ended_torrent(job.id, 200, Some("8"))
                .await
                .expect("query"),
            "another change"
        );
        assert!(
            db.settle_ended_torrent(job.id, 700, Some("9"))
                .await
                .expect("query")
        );
        let ended = super::job(db, job.id).await;
        assert_eq!((ended.state, ended.intent), (TorrentState::Cancelled, None));
        assert!(db.remote_is_ours(account, "9").await.expect("query"));
        f.close().await;
    }
}

/// While the call that sent a change still waits for its answer, nobody else sends it, not
/// for a job that ended meanwhile either.
#[tokio::test]
async fn a_change_that_was_just_sent_is_not_sent_again() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let due = async |now| {
            let jobs = db.due_torrents(now, 10).await.expect("due");
            jobs.into_iter().map(|j| j.id).collect::<Vec<_>>()
        };
        let unsettled = async |now| {
            let jobs = db.unsettled_torrents(now).await.expect("query");
            jobs.into_iter().map(|j| j.id).collect::<Vec<_>>()
        };
        let sent = created(db, &torrent(Some(client), account, 1, 1000)).await;
        assert_eq!(due(1000).await, [sent.id]);
        let stamp = begin(db, &sent.stamp(), 2000).await;
        assert_eq!(due(61_999).await, []);
        assert_eq!(due(62_000).await, [sent.id], "its caller is gone");
        let step = TorrentStep::to(TorrentWork::Resolving);
        let stamp = db
            .advance_torrent(&stamp, &step, 2100)
            .await
            .expect("advance");
        assert_eq!(due(2100).await, [sent.id], "answered");

        // Settled without a step, only the lease ends; a delay stored since stays.
        let stamp = begin(db, &stamp.expect("current"), 3000).await;
        assert!(db.settle_torrent_change(&stamp).await.expect("settle"));
        assert_eq!(due(3000).await, [sent.id]);
        let stamp = begin(db, &stamp, 4000).await;
        assert!(
            db.delay_torrent(&stamp, 9000, "busy", 4100)
                .await
                .expect("delay")
        );
        assert!(db.settle_torrent_change(&stamp).await.expect("settle"));
        assert_eq!(due(8999).await, []);

        // Cancelled while the call runs: the search for its outcome waits as long.
        let stamp = begin(db, &stamp, 10_000).await;
        db.detach_torrents(client, &[stamp.id], 10_001)
            .await
            .expect("detach");
        let lease = 70_000;
        assert_eq!(unsettled(lease - 1).await, []);
        assert_eq!(unsettled(lease).await, [sent.id]);
        let ended = job(db, sent.id).await.stamp();
        assert!(
            db.delay_torrent(&ended, 99_000, "not found", lease)
                .await
                .expect("delay")
        );
        assert_eq!(unsettled(98_999).await, []);
        assert_eq!(job(db, sent.id).await.last_error.as_deref(), Some("busy"));
        // It needs the account, whatever time that names for its next look.
        let hold = AccountState::Unauthorized;
        db.set_debrid_account_state(account, hold, None, Some(1), 20_000)
            .await
            .expect("state");
        assert_eq!(unsettled(i64::MAX).await, []);
        db.set_debrid_account_state(account, AccountState::Quota, None, None, 20_000)
            .await
            .expect("state");
        assert_eq!(
            unsettled(99_000).await,
            [sent.id],
            "a search costs no quota"
        );
        assert!(
            db.settle_ended_torrent(sent.id, 10_000, None)
                .await
                .expect("settle")
        );
        assert_eq!(unsettled(i64::MAX).await, []);
        assert!(
            !db.delay_torrent(&ended, 1, "late", 1).await.expect("delay"),
            "settled"
        );
        f.close().await;
    }
}

/// The worker meets an empty quota at any time. That says nothing about an account someone
/// switched off or the service refused.
#[tokio::test]
async fn a_quota_never_replaces_another_hold() {
    for f in fixtures().await {
        let db = &f.db;
        let id = Uuid::now_v7();
        db.verify_debrid_account(id, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let mut changes = db.subscribe();
        let hold = async |until, now| {
            db.hold_account_for_quota(id, "no slots", until, now)
                .await
                .expect("hold")
        };
        let stored = async || db.debrid_account(id).await.expect("query").expect("stored");
        assert!(hold(Some(500), 100).await);
        assert_eq!(changes.try_recv(), Ok(Change::Torrents));
        assert!(!hold(None, 200).await, "the same outage");
        assert!(changes.try_recv().is_err());
        let account = stored().await;
        assert_eq!(
            (account.state, account.state_at),
            (AccountState::Quota, 100)
        );
        assert_eq!(
            (account.state_reason.as_deref(), account.retry_at),
            (Some("no slots"), None)
        );
        for state in [
            AccountState::Unauthorized,
            AccountState::Plan,
            AccountState::Disabled,
        ] {
            db.set_debrid_account_state(id, state, Some("why"), Some(9), 300)
                .await
                .expect("state");
            let before = stored().await;
            assert!(!hold(Some(500), 400).await);
            assert_eq!(stored().await, before);
        }
        assert!(
            !db.hold_account_for_quota(Uuid::now_v7(), "no slots", None, 400)
                .await
                .expect("hold"),
            "no such account"
        );
        f.close().await;
    }
}

/// A refusal is told apart from a failure the client let go of later, in the list and by
/// the job itself.
#[tokio::test]
async fn refused_submissions_are_listed_apart_from_failures() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        let mut ids = Vec::new();
        for n in 1..=3_u8 {
            let new = torrent(Some(client), account, n, 100);
            ids.push(created(db, &new).await.id);
        }
        for (id, refused, at) in [(ids[0], true, 200), (ids[1], false, 300)] {
            let stamp = job(db, id).await.stamp();
            let failed = db.fail_torrent(&stamp, "no", refused, at).await;
            assert!(failed.expect("fail"));
        }
        // The client removes the failed one: now neither is offered any more.
        db.detach_torrents(client, &ids[..2], 400)
            .await
            .expect("detach");
        assert!(job(db, ids[0]).await.is_refused());
        assert!(!job(db, ids[1]).await.is_refused());
        assert!(!job(db, ids[2]).await.is_refused(), "it still runs");
        let list = async |list, refused| {
            let query = TorrentQuery {
                list,
                refused,
                limit: 10,
                ..TorrentQuery::default()
            };
            let (jobs, total) = db.torrent_page(&query).await.expect("page");
            assert_eq!(jobs.len() as u64, total);
            jobs.into_iter().map(|job| job.id).collect::<Vec<_>>()
        };
        let finished = TorrentList::Finished;
        assert_eq!(list(finished, None).await, [ids[1], ids[0]]);
        assert_eq!(list(finished, Some(true)).await, [ids[0]]);
        assert_eq!(list(finished, Some(false)).await, [ids[1]]);
        assert_eq!(list(TorrentList::Active, Some(true)).await, []);
        assert_eq!(list(TorrentList::Active, Some(false)).await, [ids[2]]);
        // The worker looks after every job, whatever people are shown.
        assert_eq!(list(TorrentList::Unfinished, None).await, [ids[2]]);

        // Folders by id; one that is gone is left out.
        let tv = category(db, "tv").await;
        let gone = ItemId::new();
        let paths = db.torrent_folders(&[tv.id, gone]).await.expect("paths");
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[&tv.id], "/content/tv");
        assert!(db.torrent_folders(&[]).await.expect("none").is_empty());
        f.close().await;
    }
}

/// A refused torrent that a person tries again is in the list like any other, so the same one
/// cannot be published twice.
#[tokio::test]
async fn a_retry_offers_what_was_added_by_hand_again() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        let refuse = async |id| {
            let stamp = job(db, id).await.stamp();
            let failed = db.fail_torrent(&stamp, "no", true, 200).await;
            assert!(failed.expect("fail"));
        };
        let by_hand = created(db, &torrent(None, account, 1, 100)).await.id;
        refuse(by_hand).await;
        let again = db.retry_torrent(by_hand, 300).await.expect("retry");
        let again = again.expect("it failed");
        assert!(again.client_visible && !again.is_refused());
        let same = db.submit_torrent(&torrent(None, account, 1, 400)).await;
        assert!(
            matches!(same.expect("submit"), TorrentSubmission::Existing(job) if job.id == by_hand)
        );

        // Added a second time after the refusal: only one of the two can run.
        let first = created(db, &torrent(None, account, 2, 100)).await.id;
        refuse(first).await;
        let second = created(db, &torrent(None, account, 2, 500)).await.id;
        assert!(matches!(
            db.retry_torrent(first, 600).await,
            Err(Error::TorrentListed)
        ));
        assert!(job(db, first).await.is_refused(), "nothing changed");
        assert_eq!(job(db, second).await.state, TorrentState::Submitted);

        // The app of a refused one took another release and must not see it come back.
        let sent = created(db, &torrent(Some(client), account, 3, 100))
            .await
            .id;
        refuse(sent).await;
        let again = db.retry_torrent(sent, 300).await.expect("retry");
        assert!(!again.expect("it failed").client_visible);
        f.close().await;
    }
}

/// Removed while it is published: people no longer see the job, and the worker finishes it.
#[tokio::test]
async fn a_job_removed_while_it_publishes_leaves_the_list_and_still_finishes() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let new = torrent(None, account, 1, 100);
        let (stamp, _) = published(db, &new, "Pack", &["one.mkv"]).await;
        db.remove_torrents(&[stamp.id], 900).await.expect("remove");
        let total = async |list| {
            let query = TorrentQuery {
                list,
                ..TorrentQuery::default()
            };
            db.torrent_page(&query).await.expect("page").1
        };
        assert_eq!(total(TorrentList::Active).await, 0);
        assert_eq!(total(TorrentList::Unfinished).await, 1);
        // A pause that comes after it would hold the job where nobody can resume it.
        let paused = db.pause_torrents(&[stamp.id], true, 950).await;
        assert_eq!(paused.expect("pause"), 0);
        assert!(!job(db, stamp.id).await.paused);

        // Without an account to read from it ends as failed at once. It was not refused.
        let new = torrent(None, Uuid::now_v7(), 2, 100);
        let (stamp, _) = published(db, &new, "Other", &["one.mkv"]).await;
        db.remove_torrents(&[stamp.id], 900).await.expect("remove");
        let ended = job(db, stamp.id).await;
        assert_eq!(ended.state, TorrentState::Failed);
        assert!(!ended.is_refused());
        let again = db.retry_torrent(stamp.id, 950).await;
        assert_eq!(again.expect("retry"), None, "no list shows it");
        f.close().await;
    }
}

/// The clock of a step starts with it, and time in which nobody worked does not count.
#[tokio::test]
async fn a_clock_starts_with_each_state_and_after_each_hold() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"b".repeat(64), 1)
            .await
            .expect("bind");
        let job = created(db, &torrent(None, account, 1, 100)).await;
        let clock = async || super::job(db, job.id).await.progress_at;
        let mut stamp = begin(db, &job.stamp(), 200).await;
        for (to, now) in [
            (TorrentWork::Resolving, 300),
            (TorrentWork::Downloading, 400),
            (TorrentWork::Resolving, 500),
        ] {
            let moved = db.advance_torrent(&stamp, &TorrentStep::to(to), now).await;
            stamp = moved.expect("query").expect("it did not move");
            assert_eq!(clock().await, Some(now));
        }
        // Waiting moves neither the clock nor the count of failures.
        assert!(
            db.wait_torrent(&stamp, 600, "waits", 550)
                .await
                .expect("query")
        );
        let waiting = super::job(db, job.id).await;
        assert_eq!((waiting.progress_at, waiting.attempts), (Some(500), 0));
        assert_eq!(
            (waiting.retry_at, waiting.last_error.as_deref()),
            (Some(600), Some("waits"))
        );

        db.restart_torrent_clocks(700).await.expect("query");
        assert_eq!(clock().await, Some(700));
        for (state, now) in [(AccountState::Plan, 800), (AccountState::Ready, 900)] {
            db.set_debrid_account_state(account, state, None, None, now)
                .await
                .expect("query");
        }
        assert_eq!(clock().await, Some(900));
        for (paused, now) in [(true, 1000), (false, 1100)] {
            db.pause_torrents(&[job.id], paused, now)
                .await
                .expect("query");
        }
        assert_eq!(clock().await, Some(1100));
        f.close().await;
    }
}

/// The first good answer ends what earlier failures left behind.
#[tokio::test]
async fn an_answer_clears_what_failed_before() {
    for f in fixtures().await {
        let db = &f.db;
        let job = created(db, &torrent(None, Uuid::now_v7(), 1, 100)).await;
        let mut stamp = begin(db, &job.stamp(), 200).await;
        for to in [TorrentWork::Resolving, TorrentWork::Downloading] {
            let moved = db.advance_torrent(&stamp, &TorrentStep::to(to), 300).await;
            stamp = moved.expect("query").expect("current");
            assert!(
                db.delay_torrent(&stamp, 900, "down", 400)
                    .await
                    .expect("query")
            );
            let noted = db.note_torrent_progress(&stamp, 0, 10, 500).await;
            assert!(noted.expect("query"));
            let now = super::job(db, job.id).await;
            assert_eq!(
                (now.retry_at, now.attempts, now.last_error),
                (None, 0, None)
            );
            assert_eq!(now.progress_at, Some(300), "nothing new arrived");
        }
        f.close().await;
    }
}
