//! Reserving a folder, committing it and completing the job, with what each step shows.

use super::{
    Publication, category, completed, created, exists, fixtures, hash, job, published, reserved,
    torrent,
};
use infinidysk_core::{ByteRange, ItemId, ItemKind, JobId};
use infinidysk_db::torrents::{
    AccountState, HandoffState, Presence, Reserved, TorrentState, VerifiedRead,
};
use infinidysk_db::{Error, Item, ListingChange};
use uuid::Uuid;

#[tokio::test]
async fn a_publication_shows_its_folder_before_it_completes_and_refreshes_the_arr_after() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let tv = category(db, "tv").await;
        let mut listings = db.subscribe_listings();
        let (stamp, out) = published(
            db,
            &torrent(Some(client), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv", "sub/b.mkv"],
        )
        .await;
        let at_commit = job(db, stamp.id).await;
        assert_eq!(at_commit.state, TorrentState::Publishing);
        assert_eq!(at_commit.download_dir, Some(out.dir().id));
        assert_eq!(at_commit.storage.as_deref(), Some("/mnt/tv/Pack"));
        assert!(!at_commit.reserved);
        assert_eq!(
            db.torrent_reservation(stamp.id)
                .await
                .expect("query")
                .as_deref(),
            Some(&b"plan"[..]),
            "the record of the outputs stays"
        );
        assert!(matches!(listings.try_recv(), Ok(ListingChange::Items(items)) if items.len() == 4));

        // The consumer's path works now; no Arr is told yet.
        assert!(db.is_completed_dir(out.dir().id).await.expect("query"));
        let listed = db.completed_dirs(tv.id).await.expect("query");
        assert_eq!(
            listed.iter().map(|i| i.id).collect::<Vec<_>>(),
            [out.dir().id]
        );
        assert_eq!(db.pending_refreshes().await.expect("query"), []);
        assert_eq!(
            db.job_at(&out.dir().path).await.expect("query"),
            Some((stamp.id, "Pack".to_owned()))
        );

        let files = db.torrent_job_files(stamp.id).await.expect("query");
        assert_eq!(
            files.iter().map(|f| f.item).collect::<Vec<_>>(),
            out.hosted()
        );
        let file = &files[1];
        assert_eq!(
            (file.path.as_str(), file.size, file.index),
            ("Pack/sub/b.mkv", 10, Some(1))
        );
        assert_eq!(file.generation, stamp.generation);
        assert_eq!(file.handoff, HandoffState::Pending);
        assert_eq!(file.access.presence, Presence::Present);
        assert_eq!(file.access.proof.as_deref(), Some("etag"));
        assert_eq!(db.torrent_file(out.dir().id).await.expect("query"), None);
        let mut both = db.torrent_files_of(&out.hosted()).await.expect("query");
        both.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(both, files);
        assert_eq!(file.info_hash, hash(0xee), "as the account files it");
        let (stored, layout) = db
            .torrent_manifest(file.manifest)
            .await
            .expect("query")
            .expect("stored");
        assert_eq!((stored, layout.as_slice()), (hash(1), &b"layout"[..]));

        // Asked again, as after a commit nobody confirmed: it is saved. Nothing is written
        // twice, and another folder is another matter.
        let before = job(db, stamp.id).await;
        assert!(
            db.publish_torrent(&stamp, &out.output(), 200)
                .await
                .expect("publish")
        );
        assert_eq!(job(db, stamp.id).await, before);
        let other = Publication::new(&tv, "Other", stamp.id, &["a.mkv"]);
        assert!(
            !db.publish_torrent(&stamp, &other.output(), 200)
                .await
                .expect("publish")
        );
        assert!(db.finish_torrent(&stamp, 300).await.expect("finish"));
        assert!(!db.finish_torrent(&stamp, 301).await.expect("finish"));
        assert_eq!(
            db.pending_refreshes().await.expect("query"),
            [("tv".to_owned(), 1)]
        );
        assert_eq!(job(db, stamp.id).await.finished_at, Some(300));
        assert!(db.is_completed_dir(out.dir().id).await.expect("query"));

        // Its client removes it: the folder leaves the list, files and history stay.
        db.detach_torrents(client, &[stamp.id], 400)
            .await
            .expect("detach");
        assert!(!db.is_completed_dir(out.dir().id).await.expect("query"));
        assert_eq!(db.completed_dirs(tv.id).await.expect("query"), []);
        assert!(!db.torrent_offered(stamp.id).await.expect("query"));
        let after = job(db, stamp.id).await;
        assert_eq!(after.state, TorrentState::Completed);
        assert!(after.history_visible && exists(db, out.hosted()[0]).await);
        f.close().await;
    }
}

#[tokio::test]
async fn a_job_removed_after_its_commit_completes_quietly() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let (stamp, out) = published(
            db,
            &torrent(Some(client), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv"],
        )
        .await;
        let detached = db
            .detach_torrents(client, &[stamp.id], 200)
            .await
            .expect("detach");
        assert_eq!(
            detached[0].stamp(),
            stamp,
            "not cancelled: its files are committed"
        );
        assert!(db.finish_torrent(&stamp, 300).await.expect("finish"));
        assert_eq!(
            db.pending_refreshes().await.expect("query"),
            [],
            "nobody waits for it"
        );
        assert!(exists(db, out.hosted()[0]).await);
        f.close().await;
    }
}

#[tokio::test]
async fn a_reserved_folder_is_taken_for_both_publishers() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        let tv = category(db, "tv").await;
        let first = created(db, &torrent(Some(Uuid::now_v7()), account, 1, 100)).await;
        let folder = Item::child(&tv, "Straße Pack", ItemKind::Directory).expect("valid");
        let stamp = reserved(db, &first, &folder, 110).await;
        assert!(job(db, first.id).await.reserved);
        // Compared as the tree compares names, whatever the case.
        assert!(
            db.folder_reserved(tv.id, "STRASSE PACK")
                .await
                .expect("query")
                || db
                    .folder_reserved(tv.id, "STRAßE PACK")
                    .await
                    .expect("query")
        );
        assert!(!db.folder_reserved(tv.id, "Pack").await.expect("query"));
        assert!(
            !db.folder_reserved(ItemId::CONTENT, "Straße Pack")
                .await
                .expect("query")
        );

        let second = created(db, &torrent(Some(Uuid::now_v7()), account, 2, 100)).await;
        let own = Item::child(&tv, "Own", ItemKind::Directory).expect("valid");
        let other = reserved(db, &second, &own, 120).await;
        let taken = Item::child(&tv, "straße pack", ItemKind::Directory).expect("valid");
        assert_eq!(
            db.reserve_torrent_folder(&other, &taken, b"plan", 130)
                .await
                .expect("reserve"),
            Reserved::Taken
        );
        // The same job may plan its own folder again, and give it up.
        assert_eq!(
            db.reserve_torrent_folder(&stamp, &folder, b"new plan", 130)
                .await
                .expect("reserve"),
            Reserved::Done(stamp)
        );
        let back = db
            .clear_torrent_reservation(&stamp, 140)
            .await
            .expect("clear")
            .expect("reserved");
        assert_eq!(back.state, TorrentState::Verifying);
        assert!(
            !db.folder_reserved(tv.id, "Straße Pack")
                .await
                .expect("query")
        );
        assert!(matches!(
            db.reserve_torrent_folder(&other, &taken, b"plan", 150)
                .await
                .expect("reserve"),
            Reserved::Done(_)
        ));
        // A folder that exists is taken as well.
        db.insert(std::slice::from_ref(&own), &[])
            .await
            .expect("insert");
        assert_eq!(
            db.reserve_torrent_folder(&back, &own, b"plan", 160)
                .await
                .expect("reserve"),
            Reserved::Taken
        );
        f.close().await;
    }
}

#[tokio::test]
async fn a_cancelled_publication_keeps_its_reservation_until_it_is_cleaned() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let tv = category(db, "tv").await;
        let new = created(db, &torrent(Some(client), Uuid::now_v7(), 1, 100)).await;
        let out = Publication::new(&tv, "Pack", new.id, &["a.mkv"]);
        let stamp = reserved(db, &new, out.dir(), 110).await;
        let cancelled = db
            .detach_torrents(client, &[new.id], 120)
            .await
            .expect("detach");
        assert_eq!(cancelled[0].state, TorrentState::Cancelled);
        assert!(
            !db.publish_torrent(&stamp, &out.output(), 130)
                .await
                .expect("publish")
        );
        assert!(!exists(db, out.dir().id).await, "nothing was written");
        assert_eq!(
            db.handoff_item(&out.handoffs[0].path).await.expect("query"),
            None
        );
        assert!(db.folder_reserved(tv.id, "Pack").await.expect("query"));
        db.remove_torrents(&[new.id], 140).await.expect("remove");
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        let unsettled = db.unsettled_torrents(i64::MAX).await.expect("query");
        assert_eq!(unsettled.len(), 1);
        db.clear_torrent_reservation(&unsettled[0].stamp(), 150)
            .await
            .expect("clear")
            .expect("reserved");
        assert_eq!(db.unsettled_torrents(i64::MAX).await.expect("query"), []);
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert_eq!(db.torrent_job(new.id).await.expect("query"), None);
        assert_eq!(f.count("SELECT COUNT(*) FROM torrent_manifests").await, 0);
        f.close().await;
    }
}

#[tokio::test]
async fn an_inconsistent_publication_is_refused_before_it_writes() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let new = created(db, &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100)).await;
        let good = || Publication::new(&tv, "Pack", new.id, &["a.mkv", "b.mkv"]);
        let stamp = reserved(db, &new, good().dir(), 110).await;
        let mut cases = Vec::new();
        let mut bad = good();
        bad.files.pop();
        cases.push(("a hosted item without its record", bad));
        let mut bad = good();
        bad.files[1] = bad.files[0].clone();
        cases.push(("one record twice", bad));
        let mut bad = good();
        bad.items[1].kind = ItemKind::NzbFile;
        cases.push(("a Usenet item", bad));
        let mut bad = good();
        bad.items[1].size = None;
        cases.push(("no size", bad));
        let mut bad = good();
        bad.items[1].nzb_blob = Some(infinidysk_core::BlobId::new());
        cases.push(("an NZB", bad));
        let mut bad = good();
        bad.handoffs[0].job = Some(JobId::new());
        cases.push(("another job's handoff", bad));
        for (case, bad) in &cases {
            assert!(
                matches!(
                    db.publish_torrent(&stamp, &bad.output(), 120).await,
                    Err(Error::TorrentOutput(_))
                ),
                "{case}"
            );
        }
        // Not the folder it reserved.
        let mut other = good();
        other.items[0].name = "Other".to_owned();
        assert!(
            !db.publish_torrent(&stamp, &other.output(), 120)
                .await
                .expect("publish")
        );
        assert_eq!(db.children(tv.id).await.expect("query"), []);
        assert!(
            db.publish_torrent(&stamp, &good().output(), 130)
                .await
                .expect("publish")
        );
        f.close().await;
    }
}

#[tokio::test]
async fn an_import_a_release_and_a_late_import_move_the_handoff_with_the_owner() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, arr, other) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (done, out) = completed(
            db,
            &torrent(Some(client), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv", "b.mkv", "c.mkv"],
        )
        .await;
        let [a, b, c] = out.hosted()[..] else {
            panic!("three files")
        };
        let state = async |id| {
            db.torrent_file(id)
                .await
                .expect("query")
                .expect("stored")
                .handoff
        };
        let stale = async || {
            let mut stale = db.stale_torrent_handoffs(None).await.expect("query");
            stale.sort_by(|x, y| x.path.cmp(&y.path));
            stale
        };
        db.record_owner(arr, a, Some(1), "/tv/a.mkv", Some(done.id))
            .await
            .expect("owner");
        assert!(
            db.adopt_owner(arr, b, 2, "/tv/b.mkv", Some(done.id))
                .await
                .expect("adopt")
        );
        assert_eq!(
            (state(a).await, state(b).await),
            (HandoffState::Imported, HandoffState::Imported)
        );

        // Detached, one member still pending: a late event can name any of its paths.
        db.detach_torrents(client, &[done.id], 200)
            .await
            .expect("detach");
        assert_eq!(stale().await, []);
        assert_eq!(
            db.stale_handoffs().await.expect("query"),
            [],
            "never by the NZB rule"
        );

        // A second owner keeps the first file imported; the last one leaving releases it.
        db.record_owner(other, a, Some(9), "/uhd/a.mkv", None)
            .await
            .expect("owner");
        let owners = db.owners(arr).await.expect("query");
        let of = |id| owners.iter().find(|o| o.item == id).expect("owned");
        assert_eq!(db.forget_owner(arr, of(a)).await.expect("forget"), None);
        assert_eq!(state(a).await, HandoffState::Imported);
        assert_eq!(db.forget_owner(arr, of(b)).await.expect("forget"), Some(b));
        assert_eq!(state(b).await, HandoffState::Released);
        db.record_owner(arr, b, Some(3), "/tv/b.mkv", Some(done.id))
            .await
            .expect("owner");
        assert_eq!(
            state(b).await,
            HandoffState::Imported,
            "a late import counts again"
        );

        // A pointer at the same path that now leads elsewhere releases the old file.
        let item = db.item(c).await.expect("query").expect("stored");
        assert!(
            db.record_link_owner(arr, &item, Some(3), "/tv/b.mkv", Some(done.id))
                .await
                .expect("link")
        );
        assert_eq!(
            (state(b).await, state(c).await),
            (HandoffState::Released, HandoffState::Imported)
        );

        // Every member settled: exactly its files are due.
        let due = stale().await;
        assert_eq!(due, out.handoffs);
        for (job, handoffs) in [(done.id, 3), (JobId::new(), 0)] {
            let of_job = db.stale_torrent_handoffs(Some(job)).await;
            assert_eq!(of_job.expect("query").len(), handoffs);
        }
        let mut moved = due.clone();
        moved[0].item = b;
        assert_eq!(
            db.forget_exact_handoffs(&moved[..1]).await.expect("forget"),
            0
        );
        assert_eq!(db.forget_exact_handoffs(&due).await.expect("forget"), 3);
        assert_eq!(stale().await, []);
        f.close().await;
    }
}

/// A publication that failed after its reservation is in history and with its client, which
/// is where a retry comes from. Once neither has it, someone has to clean the folder.
#[tokio::test]
async fn a_failed_publication_nobody_lists_is_cleaned_up() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let new = created(db, &torrent(None, Uuid::now_v7(), 1, 100)).await;
        let folder = Item::child(&tv, "Pack", ItemKind::Directory).expect("valid");
        let stamp = reserved(db, &new, &folder, 110).await;
        assert!(
            db.fail_torrent(&stamp, "disk full", false, 120)
                .await
                .expect("fail")
        );
        let unsettled = async |now| db.unsettled_torrents(now).await.expect("query");
        assert_eq!(unsettled(i64::MAX).await, [], "it can be retried");
        db.prune_torrents(None, i64::MAX).await.expect("prune");
        let left = unsettled(i64::MAX).await;
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].id, left[0].state), (new.id, TorrentState::Failed));
        let stamp = left[0].stamp();
        assert!(
            db.delay_torrent(&stamp, 500, "disk still full", 400)
                .await
                .expect("delay")
        );
        assert_eq!(unsettled(499).await, []);
        let cleared = db.clear_torrent_reservation(&stamp, 500).await;
        assert!(cleared.expect("clear").is_some());
        db.prune_torrents(None, i64::MAX).await.expect("prune");
        assert_eq!(db.torrent_job(new.id).await.expect("query"), None);
        f.close().await;
    }
}

#[tokio::test]
async fn a_failed_read_back_and_its_retry_change_what_is_listed() {
    for f in fixtures().await {
        let db = &f.db;
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100);
        let (stamp, out) = published(db, &new, "Pack", &["a.mkv"]).await;
        let listed = async || db.is_completed_dir(out.dir().id).await.expect("query");
        let mut listings = db.subscribe_listings();
        assert!(
            db.fail_torrent(&stamp, "read failed", false, 200)
                .await
                .expect("fail")
        );
        assert!(!listed().await);
        assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
        assert!(
            db.retry_torrent(stamp.id, 300)
                .await
                .expect("retry")
                .is_some()
        );
        assert!(listed().await);
        assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
        f.close().await;
    }
}

/// A committed job that is taken off its lists has nobody left to resume it, so it always
/// ends: it finishes, or fails when its account cannot be read from. Its folder can go then.
#[tokio::test]
async fn a_committed_job_ends_whatever_happened_before_it_was_removed() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, account) = (Uuid::now_v7(), Uuid::now_v7());
        db.verify_debrid_account(account, "torbox", &"a".repeat(64), &"f".repeat(64), 1)
            .await
            .expect("account");
        let mut paused = Vec::new();
        for n in 1..=4 {
            let new = torrent(Some(client), account, n, 100);
            let (stamp, out) = published(db, &new, &format!("Pack {n}"), &["a.mkv"]).await;
            assert_eq!(
                db.pause_torrents(&[stamp.id], true, 200)
                    .await
                    .expect("pause"),
                1
            );
            paused.push((stamp, out));
        }
        let due = async || {
            let due = db.due_torrents(i64::MAX, 10).await.expect("due");
            due.into_iter().map(|j| j.id).collect::<Vec<_>>()
        };
        assert_eq!(due().await, []);
        let [(first, _), (second, _), (third, out), (fourth, late)] = &paused[..] else {
            panic!("four jobs")
        };
        db.detach_torrents(client, &[first.id], 300)
            .await
            .expect("detach");
        let removed = db.remove_torrents(&[second.id], 300).await.expect("remove");
        assert_eq!(
            (removed[0].state, removed[0].paused),
            (TorrentState::Publishing, false)
        );
        assert_eq!(due().await, [first.id, second.id]);
        assert!(db.finish_torrent(first, 310).await.expect("finish"));
        assert!(db.finish_torrent(second, 310).await.expect("finish"));
        db.remove_torrents(&[fourth.id], 320).await.expect("remove");
        assert_eq!(due().await, [fourth.id]);

        // Without its account it cannot be read back.
        db.set_debrid_account_state(account, AccountState::Plan, None, None, 400)
            .await
            .expect("state");
        db.delete_item(late.dir().id).await.expect("it ended");
        let folder = out.dir().id;
        assert!(matches!(
            db.delete_item(folder).await,
            Err(Error::Publishing)
        ));
        let removed = db.remove_torrents(&[third.id], 410).await.expect("remove");
        assert_eq!(removed[0].state, TorrentState::Failed);
        assert_eq!(removed[0].finished_at, Some(410));
        assert!(!db.finish_torrent(third, 420).await.expect("finish"));
        assert!(exists(db, out.hosted()[0]).await, "a removal takes no file");
        db.delete_item(folder)
            .await
            .expect("nothing holds it anymore");

        // The same for an account that is not known at all.
        let new = torrent(None, Uuid::now_v7(), 4, 100);
        let (stamp, _) = published(db, &new, "Pack 4", &["a.mkv"]).await;
        let removed = db.remove_torrents(&[stamp.id], 500).await.expect("remove");
        assert_eq!(removed[0].state, TorrentState::Failed);
        f.close().await;
    }
}

/// Only some files of a large pack are read before it is published. The others are listed,
/// and nothing says that their bytes ever arrived.
#[tokio::test]
async fn a_file_that_was_not_read_is_published_as_such() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let new = created(db, &torrent(None, Uuid::now_v7(), 1, 100)).await;
        let mut out = Publication::new(&tv, "Pack", new.id, &["a.mkv", "b.mkv"]);
        out.files[1].proof = None;
        let stamp = reserved(db, &new, out.dir(), 110).await;
        assert!(
            db.publish_torrent(&stamp, &out.output(), 120)
                .await
                .expect("publish")
        );
        let files = db.torrent_job_files(new.id).await.expect("query");
        let seen: Vec<_> = files
            .iter()
            .map(|f| {
                (
                    f.access.presence,
                    f.access.read_ok_at,
                    f.access.proof.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (Presence::Present, Some(120), Some("etag")),
                (Presence::Present, None, None),
            ]
        );
        // Its first read is noted, also right after the publication.
        let read = VerifiedRead {
            generation: stamp.generation,
            range: ByteRange { start: 0, end: 10 },
            proof: "etag",
            started_at: 121,
            at: 122,
        };
        let id = out.hosted()[1];
        db.record_torrent_read(id, &read).await.expect("read");
        let file = db.torrent_file(id).await.expect("query").expect("stored");
        assert_eq!(file.access.read_ok_at, Some(122));
        f.close().await;
    }
}
