//! What the apps that submit torrents need beside their jobs.

use super::*;
use infinidysk_db::torrents::{TorrentList, TorrentQuery};

/// A refusal before a job existed is kept for people alone, and counts with the refusals of
/// the service.
#[tokio::test]
async fn a_refused_torrent_is_kept_for_people_only() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, other, account) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let at = 1_000_000;
        let refused = torrent(Some(client), account, 1, at);
        db.refuse_torrent(&refused, "seeding")
            .await
            .expect("refuse");
        let kept = job(db, refused.id).await;
        assert_eq!(kept.state, TorrentState::Failed);
        assert_eq!(kept.last_error.as_deref(), Some("seeding"));
        assert!(kept.history_visible && !kept.client_visible);
        assert_eq!(db.client_torrents(client).await.expect("list"), []);
        assert_eq!(db.due_torrents(i64::MAX, 10).await.expect("due"), []);

        // The same torrent is a new job once nothing speaks against it, and it can be
        // refused by the service as well, however long that takes.
        let again = created(db, &torrent(Some(client), account, 1, at + 10)).await;
        assert!(
            db.fail_torrent(&again.stamp(), "not cached", true, at + 60_000)
                .await
                .expect("fail")
        );
        // Neither a failure the client let go of later nor one it still sees is a refusal.
        for (n, after) in [(2, 70_000), (3, 5)] {
            let accepted = created(db, &torrent(Some(client), account, n, at)).await;
            assert!(
                db.fail_torrent(&accepted.stamp(), "gone", false, at + after)
                    .await
                    .expect("fail")
            );
            if n == 2 {
                db.detach_torrents(client, &[accepted.id], at + after + 1)
                    .await
                    .expect("detach");
            }
        }
        // One refusal for each torrent, the last one.
        assert_eq!(db.torrent_job(refused.id).await.expect("query"), None);
        let own = created(db, &torrent(Some(other), account, 1, at)).await;
        assert!(own.state.is_active());
        let counts = db.refused_torrents(at).await.expect("count");
        let counts: Vec<_> = counts.iter().map(|r| (r.client, r.count, r.last)).collect();
        assert_eq!(counts, [(client, 1, at + 60_000)]);
        assert_eq!(db.refused_torrents(at + 60_001).await.expect("count"), []);
        f.close().await;
    }
}

/// An app sends a refused release again with every look at its feed. The last refusal takes the
/// place of the earlier ones, unless something still needs them.
#[tokio::test]
async fn a_refusal_takes_the_place_of_earlier_ones() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, other, account) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let refuse = async |client, n, at| {
            let new = torrent(client, account, n, at);
            db.refuse_torrent(&new, "no").await.expect("refuse");
            new.id
        };
        // Refused only after the service had it as item `remote`.
        let refuse_late = async |remote: &str, at| {
            let job = created(db, &torrent(Some(client), account, 1, at)).await;
            let stamp = begin(db, &job.stamp(), at + 1).await;
            let step = TorrentStep {
                remote_id: Some(remote),
                ..TorrentStep::to(TorrentWork::Resolving)
            };
            let stamp = db.advance_torrent(&stamp, &step, at + 2).await;
            let stamp = stamp.expect("advance").expect("current");
            let failed = db.fail_torrent(&stamp, "no video", true, at + 3).await;
            assert!(failed.expect("fail"));
            job.id
        };
        let mut left = vec![
            refuse(Some(client), 2, 100).await,
            refuse(Some(other), 1, 100).await,
            // Added by hand.
            refuse(None, 1, 100).await,
            refuse(None, 1, 200).await,
        ];
        for at in 1..=3 {
            refuse(Some(client), 1, at * 1000).await;
        }
        let first = refuse_late("r1", 4000).await;
        let list = async || {
            let all = TorrentQuery {
                list: TorrentList::Finished,
                limit: 100,
                ..TorrentQuery::default()
            };
            let (jobs, count) = db.torrent_page(&all).await.expect("page");
            assert_eq!(jobs.len() as u64, count);
            let ids: std::collections::BTreeSet<_> = jobs.iter().map(|j| j.id.0).collect();
            ids
        };
        let with = |more: &[JobId]| left.iter().chain(more).map(|id| id.0).collect();
        assert_eq!(list().await, with(&[first]));
        // It alone tells that this item of the account is ours.
        let next = refuse(Some(client), 1, 5000).await;
        assert_eq!(list().await, with(&[first, next]));
        assert!(db.remote_is_ours(account, "r1").await.expect("query"));
        let last = refuse_late("r1", 6000).await;
        assert_eq!(list().await, with(&[last]));
        assert!(db.remote_is_ours(account, "r1").await.expect("query"));

        // A failure the client saw is no refusal.
        let failed = created(db, &torrent(Some(client), account, 1, 7000)).await;
        let ended = db.fail_torrent(&failed.stamp(), "gone", false, 7001).await;
        assert!(ended.expect("fail"));
        db.detach_torrents(client, &[failed.id], 7002)
            .await
            .expect("detach");
        assert_eq!(list().await, with(&[last, failed.id]));
        let next = refuse(Some(client), 1, 8000).await;
        left.push(failed.id);
        let with = |more: &[JobId]| left.iter().chain(more).map(|id| id.0).collect();
        assert_eq!(list().await, with(&[last, next]));
        f.close().await;
    }
}
