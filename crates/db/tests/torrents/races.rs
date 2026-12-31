//! Writers that meet: each pair may end either way, but never in between.

use super::{Publication, category, created, exists, fixtures, job, published, reserved, torrent};
use infinidysk_core::ItemId;
use infinidysk_db::torrents::{TorrentChange, TorrentClaim, TorrentState};
use infinidysk_db::{Db, Error, OwnedFile, ReplacementHold};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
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

            // The jobs of two clients with the same torrent.
            let account = Uuid::now_v7();
            let left = torrent(Some(Uuid::now_v7()), account, n, 100);
            let right = torrent(Some(Uuid::now_v7()), account, n, 100);
            let (left, right) = tokio::join!(created(db, &left), created(db, &right));
            let (left, right) = (left.stamp(), right.stamp());
            let (a, b) = tokio::join!(
                db.begin_torrent_change(&left, add, 200),
                db.begin_torrent_change(&right, add, 200),
            );
            let (a, b) = (a.expect("begin"), b.expect("begin"));
            let one = matches!(
                (a, b),
                (TorrentClaim::Taken(_), TorrentClaim::Held(_))
                    | (TorrentClaim::Held(_), TorrentClaim::Taken(_))
            );
            assert!(one, "{a:?} {b:?}");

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

/// What [`proxy`] does.
const PASS: u8 = 0;
/// Passes the next COMMIT on, then cuts that connection before the answer.
const CUT: u8 = 1;
/// The same, and the server stays [`AWAY`].
const CUT_FOR_LONG: u8 = 2;
/// Cuts every connection, new or old.
const AWAY: u8 = 3;

/// Forwards connections to PostgreSQL as `mode` says.
async fn proxy(server: String, mode: Arc<AtomicU8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            if mode.load(Ordering::SeqCst) == AWAY {
                continue;
            }
            let mut upstream = TcpStream::connect(&server).await.expect("server");
            let mode = Arc::clone(&mode);
            tokio::spawn(async move {
                let (mut up, mut down) = (vec![0; 65536], vec![0; 65536]);
                loop {
                    tokio::select! {
                        read = client.read(&mut up) => {
                            let Ok(n @ 1..) = read else { return };
                            let now = mode.load(Ordering::SeqCst);
                            if now == AWAY {
                                return;
                            }
                            let commit = up[..n].windows(6).any(|w| w == b"COMMIT");
                            if upstream.write_all(&up[..n]).await.is_err() {
                                return;
                            }
                            if commit && now != PASS {
                                // The server commits; its answer goes nowhere.
                                let _ = upstream.read(&mut down).await;
                                let after = if now == CUT { PASS } else { AWAY };
                                mode.store(after, Ordering::SeqCst);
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
        let mode = Arc::new(AtomicU8::new(PASS));
        let (_, rest) = f.url.split_once('@').expect("user@host");
        let (server, _) = rest.split_once('/').expect("host/database");
        let through = proxy(server.to_owned(), Arc::clone(&mode)).await;
        let db = Db::connect(&f.url.replace(server, &through))
            .await
            .expect("connect");
        let tv = category(&db, "tv").await;
        let new = created(&db, &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100)).await;
        let out = Publication::new(&tv, "Pack", new.id, &["a.mkv"]);
        let stamp = reserved(&db, &new, out.dir(), 110).await;

        mode.store(CUT, Ordering::SeqCst);
        assert!(
            db.publish_torrent(&stamp, &out.output(), 120)
                .await
                .expect("found")
        );
        assert_eq!(mode.load(Ordering::SeqCst), PASS, "the reply was lost");
        assert!(exists(&db, out.hosted()[0]).await);
        mode.store(CUT, Ordering::SeqCst);
        assert!(db.finish_torrent(&stamp, 130).await.expect("found"));
        assert_eq!(mode.load(Ordering::SeqCst), PASS, "the reply was lost");
        assert_eq!(job(&db, new.id).await.state, TorrentState::Completed);
        assert_eq!(
            db.pending_refreshes().await.expect("query"),
            [("tv".to_owned(), 1)]
        );

        // The server stays away: nobody can say what became of the commit. The outputs stay,
        // and asking again finds them saved.
        let new = created(&db, &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 2, 100)).await;
        let out = Publication::new(&tv, "Two", new.id, &["a.mkv"]);
        let stamp = reserved(&db, &new, out.dir(), 110).await;
        mode.store(CUT_FOR_LONG, Ordering::SeqCst);
        let unknown = db.publish_torrent(&stamp, &out.output(), 120).await;
        assert!(
            matches!(unknown, Err(Error::CommitUnconfirmed(_))),
            "{unknown:?}"
        );
        assert_eq!(mode.load(Ordering::SeqCst), AWAY);
        mode.store(PASS, Ordering::SeqCst);
        assert!(
            db.publish_torrent(&stamp, &out.output(), 130)
                .await
                .expect("saved")
        );
        assert!(exists(&db, out.hosted()[0]).await);
        db.close().await;
        f.close().await;
    }
}

/// A COMMIT that fails and rolls back: the caller may remove its outputs.
#[tokio::test]
async fn a_failed_commit_that_rolled_back_says_so() {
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
        f.exec("DROP TRIGGER fail").await;
        assert!(
            db.publish_torrent(&stamp, &out.output(), 130)
                .await
                .expect("publish")
        );
        f.close().await;
    }
}

/// Imports, releases and deletes of the same files at once: they may wait for each other,
/// never in a circle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owners_and_deletes_do_not_deadlock() {
    for f in fixtures().await {
        let db = &f.db;
        let (arr, other) = (Uuid::now_v7(), Uuid::now_v7());
        for n in 1..=ROUNDS {
            let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), n, 100);
            let names = ["a.mkv", "b.mkv", "c.mkv", "d.mkv"];
            let (_, out) = super::completed(db, &new, &format!("Pack {n}"), &names).await;
            let ids = out.hosted();
            let under = OwnedFile::Under("/tv".to_owned());
            for (arr, order) in [(arr, [0, 1, 2, 3]), (other, [3, 2, 1, 0])] {
                for i in order {
                    db.record_owner(arr, ids[i], None, &format!("/tv/{n}/{i}"), None)
                        .await
                        .expect("owner");
                }
            }
            let import = async |arr, order: [usize; 4]| {
                for i in order {
                    let done = db
                        .record_owner(arr, ids[i], None, &format!("/tv/{n}/{i}"), None)
                        .await;
                    // The delete won: there is nothing to own.
                    assert!(done.as_ref().is_ok_or_gone(), "{done:?}");
                }
            };
            let (first, second, deleted, (), ()) = tokio::join!(
                db.forget_owners(arr, &under),
                db.forget_owners(other, &under),
                db.delete_item(out.dir().id),
                import(arr, [0, 1, 2, 3]),
                import(other, [3, 2, 1, 0]),
            );
            first.expect("no deadlock");
            second.expect("no deadlock");
            deleted.expect("no deadlock");
        }
        f.close().await;
    }
}

trait OkOrGone {
    /// Fine, or refused because the item is gone.
    fn is_ok_or_gone(&self) -> bool;
}

impl OkOrGone for Result<&(), &Error> {
    fn is_ok_or_gone(&self) -> bool {
        match self {
            Ok(()) => true,
            Err(Error::Sqlx(sqlx::Error::Database(e))) => e.is_foreign_key_violation(),
            Err(_) => false,
        }
    }
}

/// The items of a folder are not always stored in the order of their ids, and a delete must
/// not take their files in another order than a listing does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listing_and_a_delete_do_not_deadlock() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let tv = category(db, "tv").await;
        let names: Vec<String> = (0..60).map(|n| format!("{n}.mkv")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        for n in 1..=ROUNDS {
            let new = created(db, &torrent(None, account, n, 100)).await;
            let mut out = Publication::new(&tv, &format!("Pack {n}"), new.id, &names);
            out.items[1..].reverse();
            let stamp = reserved(db, &new, out.dir(), 110).await;
            assert!(
                db.publish_torrent(&stamp, &out.output(), 120)
                    .await
                    .expect("publish")
            );
            assert!(db.finish_torrent(&stamp, 130).await.expect("finish"));
            let started = 1000 * i64::from(n);
            assert!(
                db.begin_account_listing(account, started)
                    .await
                    .expect("begin")
            );
            let files: Vec<_> = out
                .hosted()
                .iter()
                .map(|id| (*id, stamp.generation))
                .collect();
            let (listed, deleted) = tokio::join!(
                db.note_torrents_listed(account, started, &files, started + 1),
                db.delete_item(out.dir().id),
            );
            listed.expect("no deadlock");
            deleted.expect("no deadlock");
        }
        f.close().await;
    }
}

/// Waits until a statement in this database waits for a lock.
async fn blocked(raw: &sqlx::PgPool) {
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
         WHERE datname = current_database() AND wait_event_type = 'Lock')";
    let wait = async {
        while !sqlx::query_scalar::<_, bool>(waiting)
            .fetch_one(raw)
            .await
            .expect("query")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("nothing waits");
}

/// What another connection does between a read and the lock, step by step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owners_and_holds_wait_for_the_item_and_leave_newcomers_alone() {
    for f in fixtures().await {
        if f.url.starts_with("sqlite:") {
            // It has one writer: nothing can come in between.
            f.close().await;
            continue;
        }
        let db = &f.db;
        let raw = sqlx::PgPool::connect(&f.url).await.expect("open");
        let arr = Uuid::now_v7();
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100);
        let paths = ["a.mkv", "b.mkv", "c.mkv"];
        let (_, out) = super::completed(db, &new, "Pack", &paths).await;
        let [first, newcomer, linked] = out.hosted()[..] else {
            panic!("three files")
        };
        let own = "INSERT INTO arr_owners (instance_id, item_id, path) VALUES ($1, $2, '/tv/x')";
        let hold_item = async |id: ItemId, how: &str| {
            let mut tx = raw.begin().await.expect("begin");
            let sql = format!("SELECT id FROM items WHERE id = $1 {how}");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(id.0)
                .execute(&mut *tx)
                .await
                .expect("lock");
            tx
        };
        let owned = async || {
            let mut owned: Vec<ItemId> = db
                .owners(arr)
                .await
                .expect("query")
                .into_iter()
                .map(|o| o.item)
                .collect();
            owned.sort_unstable_by_key(|id| id.0);
            owned
        };

        // The Arr's file at this path goes while another import takes the path over.
        db.record_owner(arr, first, None, "/tv/x", None)
            .await
            .expect("owner");
        let which = OwnedFile::Path("/tv/x".to_owned());
        let tx = hold_item(first, "FOR UPDATE").await;
        let (forgotten, ()) = tokio::join!(db.forget_owners(arr, &which), async {
            blocked(&raw).await;
            sqlx::query(own)
                .bind(arr)
                .bind(newcomer.0)
                .execute(&raw)
                .await
                .expect("insert");
            tx.commit().await.expect("commit");
        });
        assert_eq!(forgotten.expect("forget"), [first]);
        assert_eq!(owned().await, [newcomer], "it came later");

        // The same for a link that takes a path.
        let item = db.item(linked).await.expect("query").expect("stored");
        let tx = hold_item(linked, "FOR UPDATE").await;
        let (recorded, ()) = tokio::join!(
            db.record_link_owner(arr, &item, None, "/tv/x", None),
            async {
                blocked(&raw).await;
                sqlx::query(own)
                    .bind(arr)
                    .bind(first.0)
                    .execute(&raw)
                    .await
                    .expect("insert");
                tx.commit().await.expect("commit");
            }
        );
        assert!(recorded.expect("record"));
        assert_eq!(owned().await, [first, linked]);

        // A hold waits for whoever changes the owners of its item or closes it.
        let hold = ReplacementHold {
            id: Uuid::now_v7(),
            instance: arr,
            item: newcomer,
            file_id: None,
            path: "/tv/x".to_owned(),
            job: None,
            kind: "episode".to_owned(),
            media: vec![1],
            reason: "upgrade".to_owned(),
            created_at: 1,
        };
        let tx = hold_item(newcomer, "FOR KEY SHARE").await;
        let (held, ()) = tokio::join!(db.hold_for_replacement(&hold), async {
            blocked(&raw).await;
            tx.commit().await.expect("commit");
        });
        assert!(held.expect("hold"));
        raw.close().await;
        f.close().await;
    }
}
