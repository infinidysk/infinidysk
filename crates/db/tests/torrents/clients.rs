//! What the apps that submit torrents need beside their jobs.

use super::*;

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
        let own = created(db, &torrent(Some(other), account, 1, at)).await;
        assert!(own.state.is_active());
        let counts = db.refused_torrents(at).await.expect("count");
        let counts: Vec<_> = counts.iter().map(|r| (r.client, r.count, r.last)).collect();
        assert_eq!(counts, [(client, 2, at + 60_000)]);
        assert_eq!(db.refused_torrents(at + 60_001).await.expect("count"), []);
        f.close().await;
    }
}
