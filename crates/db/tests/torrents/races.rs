//! Writers that meet: each pair may end either way, but never in between.

use super::{Publication, category, created, exists, fixtures, job, published, reserved, torrent};
use infinidysk_db::torrents::{TorrentChange, TorrentClaim, TorrentState};
use infinidysk_db::{Db, Error};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

const ROUNDS: u8 = 12;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_and_a_commit_leave_a_cancelled_job_or_a_published_one() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let tv = category(db, "tv").await;
        for n in 1..=ROUNDS {
            let new = created(db, &torrent(Some(client), Uuid::now_v7(), n, 100)).await;
            let out = Publication::new(&tv, &format!("Pack {n}"), new.id, &["a.mkv"]);
            let stamp = reserved(db, &new, out.dir(), 110).await;
            let output = out.output();
            let (committed, removed, category_gone) = tokio::join!(
                db.publish_torrent(&stamp, &output, 120),
                async {
                    if n % 2 == 0 {
                        tokio::task::yield_now().await;
                    }
                    db.detach_torrents(client, &[new.id], 120).await
                },
                db.delete_without_files(tv.id),
            );
            assert_eq!(removed.expect("detach").len(), 1);
            // Refused while the folder is reserved, and not empty once it is committed.
            // Without either, the cancelled job still holds its reservation.
            assert!(!matches!(category_gone, Ok(true)));
            let after = job(db, new.id).await;
            assert!(!after.client_visible);
            if committed.expect("publish") {
                assert_eq!(after.state, TorrentState::Publishing);
                assert!(exists(db, out.hosted()[0]).await);
                assert!(db.finish_torrent(&stamp, 130).await.expect("finish"));
            } else {
                assert_eq!(after.state, TorrentState::Cancelled);
                assert!(!exists(db, out.dir().id).await);
                assert_eq!(db.torrent_job_files(new.id).await.expect("query"), []);
            }
        }
        f.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_deleting_the_folder_waits_for_the_read_back() {
    for f in fixtures().await {
        let db = &f.db;
        for n in 1..=ROUNDS {
            let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), n, 100);
            let (stamp, out) = published(db, &new, &format!("Pack {n}"), &["a.mkv"]).await;
            let (finished, deleted) =
                tokio::join!(db.finish_torrent(&stamp, 200), db.delete_item(out.dir().id));
            assert!(finished.expect("finish"), "never from under it");
            assert_eq!(job(db, stamp.id).await.state, TorrentState::Completed);
            match deleted {
                Ok(()) => assert!(!exists(db, out.hosted()[0]).await),
                Err(Error::Publishing) => assert!(exists(db, out.hosted()[0]).await),
                Err(error) => panic!("{error}"),
            }
        }
        f.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_send_one_add() {
    for f in fixtures().await {
        let db = &f.db;
        let add = TorrentChange::Add { known: &[] };
        for n in 1..=ROUNDS {
            let account = Uuid::now_v7();
            let one = created(db, &torrent(Some(Uuid::now_v7()), account, n, 100)).await;
            let (stamp, other) = (one.stamp(), one.stamp());
            let (a, b) = tokio::join!(
                db.begin_torrent_change(&stamp, add, 200),
                db.begin_torrent_change(&other, add, 200),
            );
            let (a, b) = (a.expect("begin"), b.expect("begin"));
            let taken = [a, b]
                .into_iter()
                .filter(|c| matches!(c, TorrentClaim::Taken(_)))
                .count();
            assert_eq!(taken, 1, "{a:?} {b:?}");

            // Two clients with the same torrent, in one go with their submission.
            let account = Uuid::now_v7();
            let mut left = torrent(Some(Uuid::now_v7()), account, n, 100);
            let mut right = torrent(Some(Uuid::now_v7()), account, n, 100);
            (left.change, right.change) = (Some(add), Some(add));
            let (left, right) = tokio::join!(created(db, &left), created(db, &right));
            let claims = [&left, &right]
                .iter()
                .filter(|j| j.intent.is_some())
                .count();
            assert_eq!(claims, 1);

            // One client twice: one job.
            let client = Uuid::now_v7();
            let (left, right) = (
                torrent(Some(client), account, 100 + n, 100),
                torrent(Some(client), account, 100 + n, 100),
            );
            let (left, right) = tokio::join!(db.submit_torrent(&left), db.submit_torrent(&right));
            left.expect("submit");
            right.expect("submit");
            assert_eq!(db.client_torrents(client).await.expect("query").len(), 1);
        }
        f.close().await;
    }
}

/// Forwards connections to PostgreSQL. Once armed it passes the next COMMIT on and then
/// cuts that connection before the answer.
async fn proxy(server: String, armed: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut upstream = TcpStream::connect(&server).await.expect("server");
            let armed = Arc::clone(&armed);
            tokio::spawn(async move {
                let (mut up, mut down) = (vec![0; 65536], vec![0; 65536]);
                loop {
                    tokio::select! {
                        read = client.read(&mut up) => {
                            let Ok(n @ 1..) = read else { return };
                            let commit = up[..n].windows(6).any(|w| w == b"COMMIT");
                            if upstream.write_all(&up[..n]).await.is_err() {
                                return;
                            }
                            if commit && armed.swap(false, Ordering::SeqCst) {
                                // The server commits; its answer goes nowhere.
                                let _ = upstream.read(&mut down).await;
                                return;
                            }
                        }
                        read = upstream.read(&mut down) => {
                            let Ok(n @ 1..) = read else { return };
                            if client.write_all(&down[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_whose_reply_is_lost_is_found_again() {
    for f in fixtures().await {
        if f.url.starts_with("sqlite:") {
            // Its driver commits in this process: no reply can get lost.
            f.close().await;
            continue;
        }
        let armed = Arc::new(AtomicBool::new(false));
        let (_, rest) = f.url.split_once('@').expect("user@host");
        let (server, _) = rest.split_once('/').expect("host/database");
        let through = proxy(server.to_owned(), Arc::clone(&armed)).await;
        let db = Db::connect(&f.url.replace(server, &through))
            .await
            .expect("connect");
        let tv = category(&db, "tv").await;
        let new = created(&db, &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100)).await;
        let out = Publication::new(&tv, "Pack", new.id, &["a.mkv"]);
        let stamp = reserved(&db, &new, out.dir(), 110).await;

        armed.store(true, Ordering::SeqCst);
        assert!(
            db.publish_torrent(&stamp, &out.output(), 120)
                .await
                .expect("found")
        );
        assert!(!armed.load(Ordering::SeqCst), "the reply was lost");
        assert!(exists(&db, out.hosted()[0]).await);
        armed.store(true, Ordering::SeqCst);
        assert!(db.finish_torrent(&stamp, 130).await.expect("found"));
        assert!(!armed.load(Ordering::SeqCst), "the reply was lost");
        assert_eq!(job(&db, new.id).await.state, TorrentState::Completed);
        assert_eq!(
            db.pending_refreshes().await.expect("query"),
            [("tv".to_owned(), 1)]
        );
        db.close().await;
        f.close().await;
    }
}

/// A COMMIT that fails: the caller hears whether its outputs may be saved.
#[tokio::test]
async fn a_failed_commit_says_whether_it_rolled_back() {
    for f in fixtures().await {
        let db = &f.db;
        if !f.url.starts_with("sqlite:") {
            f.close().await;
            continue;
        }
        let tv = category(db, "tv").await;
        let new = created(db, &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100)).await;
        let out = Publication::new(&tv, "Pack", new.id, &["a.mkv"]);
        let stamp = reserved(db, &new, out.dir(), 110).await;
        // The missing parent refuses the COMMIT, not the statement.
        f.exec(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (id INTEGER REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail AFTER INSERT ON torrent_files BEGIN INSERT INTO child VALUES (1); END;",
        )
        .await;
        assert!(
            matches!(
                db.publish_torrent(&stamp, &out.output(), 120).await,
                Err(Error::Sqlx(_))
            ),
            "rolled back"
        );
        assert!(job(db, new.id).await.reserved);
        assert!(!exists(db, out.dir().id).await);
        f.exec(
            "CREATE TRIGGER checked BEFORE UPDATE ON torrent_jobs WHEN NEW.attempts = OLD.attempts \
             AND NEW.updated_at = OLD.updated_at AND NEW.download_dir IS OLD.download_dir \
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .await;
        assert!(
            matches!(
                db.publish_torrent(&stamp, &out.output(), 120).await,
                Err(Error::CommitUnconfirmed(_))
            ),
            "not known"
        );
        f.exec("DROP TRIGGER fail; DROP TRIGGER checked;").await;
        assert!(
            db.publish_torrent(&stamp, &out.output(), 130)
                .await
                .expect("publish")
        );
        f.close().await;
    }
}
