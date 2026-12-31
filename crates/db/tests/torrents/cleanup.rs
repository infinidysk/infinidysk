//! Every cleanup made for Usenet leaves hosted files alone, and a person's own delete does
//! not.

use super::{
    Fixture, category, completed, created, exists, fixtures, job, nzb_download, published,
    reserved, torrent,
};
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::torrents::HandoffState;
use infinidysk_db::{
    Change, Db, Error, FileQuery, Guarded, Handoff, HealthCheck, HealthResult, HealthState,
    HealthStatus, Item, Recheck, Repair, ReplacementHold, UnownedDelete,
};
use uuid::Uuid;

/// Far enough ahead that nothing is too new to go.
const LATER: i64 = i64::MAX - 1;

/// Runs every automatic Usenet cleanup against `items`, as if each had been picked.
async fn run_cleanups(db: &Db, items: &[ItemId]) {
    // Remove unlinked files, then its empty folders.
    db.note_unlinked(items, items, 10, 0).await.expect("note");
    for &id in items {
        let went = db.delete_unlinked(id, 10, 10).await.expect("delete");
        assert!(!went, "remove unlinked files took a kept file");
    }
    while db.delete_empty_dirs(LATER).await.expect("delete") > 0 {}
    // Remove unread downloads.
    for root in db.unread_roots(LATER).await.expect("query") {
        let members = db.unread_members(&root).await.expect("query");
        db.delete_unread_download(&root, &members, LATER)
            .await
            .expect("delete");
    }
    // An Arr let the file go, or replaced it.
    for &id in items {
        assert!(!db.delete_unowned(id).await.expect("delete"));
        assert!(!db.delete_replaced(id).await.expect("delete"));
    }
    // Health gave up on it.
    for &id in items {
        let item = db.item(id).await.expect("query").expect("stored");
        let check = HealthCheck {
            created_at: 1,
            item_id: id,
            path: item.path,
            result: HealthResult::Missing,
            repair: Repair::Deleted,
            message: None,
        };
        let request = db
            .health(id)
            .await
            .expect("query")
            .expect("stored")
            .1
            .repair_request;
        assert!(
            !db.delete_after_check(&check, request, || None)
                .await
                .expect("delete")
        );
    }
}

/// Two bindings with one category and torrent, an NZB job with an imported alias, and
/// same-name files in different folders. Clears, retries and expires NZB history, deletes
/// one member and cleans up.
#[tokio::test]
async fn hosted_files_survive_everything_that_happens_to_usenet_history() {
    for f in fixtures().await {
        let db = &f.db;
        let account = Uuid::now_v7();
        let paths = ["one/episode.mkv", "two/episode.mkv"];
        let (a, first) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), account, 1, 100),
            "Pack",
            &paths,
        )
        .await;
        let (b, second) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), account, 1, 110),
            "Pack (2)",
            &paths,
        )
        .await;
        let tv = category(db, "tv").await;
        let (sab, nzb) = nzb_download(db, &tv, "nzb-job").await;
        db.import_legacy_job_ids(&[("SABnzbd_nzo_1".to_owned(), sab.id)])
            .await
            .expect("alias");
        db.record_handoffs(&[Handoff {
            path: "/mnt/tv/nzb-job/episode.strm".into(),
            item: nzb[1].id,
            job: Some(sab.id),
            size: None,
        }])
        .await
        .expect("handoff");

        // Neither source answers to the other's ids.
        assert_eq!(db.history_ids(false).await.expect("query"), [sab.id]);
        assert_eq!(
            db.history_entry(a.id).await.expect("query"),
            None,
            "no retry from history"
        );
        assert!(!db.remove_job(a.id).await.expect("remove"));
        assert_eq!(db.torrent_job(sab.id).await.expect("query"), None);
        assert_eq!(db.delete_history(&[a.id, b.id]).await.expect("delete"), 0);
        let hosted: Vec<ItemId> = first.hosted().into_iter().chain(second.hosted()).collect();
        assert!(
            db.unread_roots(LATER)
                .await
                .expect("query")
                .iter()
                .all(|r| r.dir == nzb[0].id)
        );

        // One member goes at a person's wish; its sibling and its namesakes stay.
        db.delete_item(hosted[0]).await.expect("delete");
        let left = &hosted[1..];
        assert_eq!(db.torrent_file(hosted[0]).await.expect("query"), None);
        assert_eq!(db.retired_hosted_items().await.expect("query"), [hosted[0]]);

        // All NZB history goes: by hand, then by age.
        assert_eq!(db.delete_history(&[sab.id]).await.expect("delete"), 1);
        db.prune_history(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        let outside = db.files_outside_history(LATER).await.expect("query");
        assert_eq!(
            outside.iter().map(|i| i.id).collect::<Vec<_>>(),
            [nzb[1].id]
        );
        let stale = db.stale_handoffs().await.expect("query");
        assert_eq!(stale.len(), 1, "only the NZB job's");
        assert_eq!(stale[0].job, Some(sab.id));
        assert_eq!(db.stale_torrent_handoffs().await.expect("query"), []);
        run_cleanups(db, left).await;

        // The unread cleanup took the NZB download, as before.
        assert!(!exists(db, nzb[0].id).await);
        assert_eq!(
            db.legacy_job_id_by_external("SABnzbd_nzo_1")
                .await
                .expect("query"),
            Some(sab.id)
        );
        for (&id, publication) in left.iter().zip([&first, &second, &second]) {
            let file = db.torrent_file(id).await.expect("query").expect("kept");
            assert_eq!(file.handoff, HandoffState::Pending);
            assert!(exists(db, id).await && exists(db, publication.dir().id).await);
        }
        for (job_id, publication) in [(a.id, &first), (b.id, &second)] {
            let kept = job(db, job_id).await;
            assert_eq!(kept.download_dir, Some(publication.dir().id));
            assert!(
                db.is_completed_dir(publication.dir().id)
                    .await
                    .expect("query")
            );
        }
        assert_eq!(
            db.handoff_item(&second.handoffs[1].path)
                .await
                .expect("query"),
            Some(second.hosted()[1])
        );
        f.close().await;
    }
}

/// The folder a person emptied by hand stays below its job, and the job folder goes with
/// its last file. A folder of an NZB job without its NZB stays, as it always did.
#[tokio::test]
async fn an_emptied_job_folder_goes_with_its_last_hosted_file() {
    for f in fixtures().await {
        let db = &f.db;
        let (done, out) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100),
            "Pack",
            &["one/a.mkv", "b.mkv"],
        )
        .await;
        let [a, b] = out.hosted()[..] else {
            panic!("two files")
        };
        let sub = out.items[1].id;
        db.delete_item(a).await.expect("delete");
        assert!(exists(db, sub).await && exists(db, out.dir().id).await);
        assert_eq!(
            db.delete_empty_dirs(LATER).await.expect("delete"),
            0,
            "a hosted folder"
        );
        db.delete_item(b).await.expect("delete");
        // The empty folder is not a file, but it keeps its parent from being empty.
        assert!(exists(db, out.dir().id).await);
        db.delete_item(sub).await.expect("delete");
        assert!(!exists(db, out.dir().id).await);
        let tv = category(db, "tv").await;
        let after = job(db, done.id).await;
        assert_eq!((after.download_dir, after.client_visible), (None, true));
        assert_eq!(f.count("SELECT COUNT(*) FROM torrent_files").await, 0);

        // An NZB job folder that carries its job but no NZB.
        let (_, nzb) = nzb_download(db, &tv, "nzb-job").await;
        db.delete_item(nzb[1].id).await.expect("delete");
        assert!(exists(db, nzb[0].id).await);

        // Deleting a whole tree records every hosted file in it.
        let (_, out) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 2, 100),
            "More",
            &["one/a.mkv", "b.mkv"],
        )
        .await;
        db.delete_item(out.dir().id).await.expect("delete");
        let mut want: Vec<_> = out.hosted().into_iter().chain([a, b]).collect();
        let mut retired = db.retired_hosted_items().await.expect("query");
        want.sort_unstable_by_key(|id| id.0);
        retired.sort_unstable_by_key(|id| id.0);
        assert_eq!(retired, want);
        assert_eq!(f.count("SELECT COUNT(*) FROM torrent_files").await, 0);
        f.close().await;
    }
}

#[tokio::test]
async fn nothing_is_deleted_from_under_a_publication() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let tv = category(db, "tv").await;
        let new = created(db, &torrent(Some(client), Uuid::now_v7(), 1, 100)).await;
        let folder = Item::child(&tv, "Pack", ItemKind::Directory).expect("valid");
        reserved(db, &new, &folder, 110).await;
        let publishing = |r: Result<bool, Error>| matches!(r, Err(Error::Publishing));
        assert!(
            publishing(db.delete_without_files(tv.id).await),
            "its category"
        );
        assert_eq!(
            db.delete_unowned_exact(tv.id, false, None)
                .await
                .expect("delete"),
            UnownedDelete::Protected
        );
        assert!(!db.delete_replaced(tv.id).await.expect("delete"));

        let (stamp, out) = published(
            db,
            &torrent(Some(client), Uuid::now_v7(), 2, 100),
            "Two",
            &["a.mkv"],
        )
        .await;
        let file = out.hosted()[0];
        for id in [file, out.dir().id, tv.id] {
            assert!(matches!(db.delete_item(id).await, Err(Error::Publishing)));
            assert!(publishing(db.delete_item_holding(id, 1).await));
        }
        assert!(db.finish_torrent(&stamp, 300).await.expect("finish"));
        assert!(
            db.delete_item_holding(out.dir().id, 1)
                .await
                .expect("delete")
        );
        assert!(!exists(db, file).await);
        f.close().await;
    }
}

#[tokio::test]
async fn a_client_deletes_a_hosted_file_only_once_nothing_needs_it() {
    for f in fixtures().await {
        let db = &f.db;
        let (client, arr) = (Uuid::now_v7(), Uuid::now_v7());
        let (done, out) = completed(
            db,
            &torrent(Some(client), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv", "b.mkv"],
        )
        .await;
        let [a, b] = out.hosted()[..] else {
            panic!("two files")
        };
        let delete = async |id, recursive| {
            db.delete_unowned_exact(id, recursive, None)
                .await
                .expect("delete")
        };
        for id in [a, out.dir().id] {
            assert_eq!(
                delete(id, true).await,
                UnownedDelete::Protected,
                "still offered"
            );
        }
        db.detach_torrents(client, &[done.id], 200)
            .await
            .expect("detach");
        assert_eq!(
            delete(a, true).await,
            UnownedDelete::Protected,
            "may still be imported"
        );
        db.record_owner(arr, a, Some(1), "/tv/a.mkv", None)
            .await
            .expect("owner");
        assert_eq!(delete(a, true).await, UnownedDelete::Owned);
        let owner = &db.owners(arr).await.expect("query")[0];
        assert_eq!(db.forget_owner(arr, owner).await.expect("forget"), Some(a));
        assert!(
            !db.delete_unowned(a).await.expect("delete"),
            "but never on its own"
        );
        assert_eq!(delete(a, true).await, UnownedDelete::Removed);
        assert_eq!(
            delete(out.dir().id, true).await,
            UnownedDelete::Protected,
            "the other one"
        );
        assert_eq!(db.close_torrent_handoffs(&[b]).await.expect("close"), 1);
        assert_eq!(delete(out.dir().id, false).await, UnownedDelete::NotEmpty);
        assert_eq!(delete(out.dir().id, true).await, UnownedDelete::Removed);
        assert_eq!(db.torrent_job_files(done.id).await.expect("query"), []);
        f.close().await;
    }
}

#[tokio::test]
async fn hosted_cleanup_takes_only_what_every_reference_let_go() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let (done, out) = completed(
            db,
            &torrent(Some(client), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv"],
        )
        .await;
        let id = out.hosted()[0];
        let delete = async |generation, open: bool| {
            db.delete_settled_torrent_file(id, generation, 1000, || open)
                .await
                .expect("delete")
        };
        assert!(
            !delete(done.generation, false).await,
            "offered, pending and in history"
        );
        db.detach_torrents(client, &[done.id], 200)
            .await
            .expect("detach");
        assert!(
            !delete(done.generation, false).await,
            "pending and in history"
        );
        db.close_torrent_handoffs(&[id]).await.expect("close");
        assert!(!delete(done.generation, false).await, "in history");
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert!(
            db.torrent_job(done.id).await.expect("query").is_some(),
            "it has a file"
        );
        assert!(
            !delete(done.generation, false).await,
            "nobody found it unused"
        );
        let found = async |at| {
            db.note_unused_torrent_files(&[(id, done.generation)], at, 0)
                .await
                .expect("note");
        };
        found(1001).await;
        assert!(
            !delete(done.generation, false).await,
            "only later than asked"
        );
        // An Arr had it in between, so what was found before does not count.
        db.note_unused_torrent_files(&[], 1001, 0)
            .await
            .expect("note");
        found(900).await;
        let arr = Uuid::now_v7();
        db.record_owner(arr, id, Some(1), "/tv/a.mkv", None)
            .await
            .expect("owner");
        let owner = &db.owners(arr).await.expect("query")[0];
        db.forget_owner(arr, owner).await.expect("forget");
        assert!(!delete(done.generation, false).await, "it starts over");
        found(1000).await;
        assert!(!delete(done.generation - 1, false).await, "another binding");
        assert!(!delete(done.generation, true).await, "a reader has it open");
        assert!(delete(done.generation, false).await);
        assert!(!exists(db, out.dir().id).await);
        // The job stays while the path of a handoff names it.
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert!(db.torrent_job(done.id).await.expect("query").is_some());
        db.forget_exact_handoffs(&out.handoffs)
            .await
            .expect("forget");
        db.prune_torrents(Some(i64::MAX), i64::MAX)
            .await
            .expect("prune");
        assert_eq!(db.torrent_job(done.id).await.expect("query"), None);
        f.close().await;
    }
}

fn hold(item: ItemId, path: &str) -> ReplacementHold {
    ReplacementHold {
        id: Uuid::now_v7(),
        instance: Uuid::now_v7(),
        item,
        file_id: Some(7),
        path: path.to_owned(),
        job: Some(JobId::new()),
        kind: "episode".to_owned(),
        media: vec![11, 12],
        reason: "upgrade".to_owned(),
        created_at: 5,
    }
}

/// A hold keeps an NZB file as well, from every automatic delete and a client's, and from
/// nothing a person does. Without one, everything goes as before.
#[tokio::test]
async fn a_held_usenet_file_stays_until_its_replacement_is_proved() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let (held_job, held) = nzb_download(db, &tv, "held").await;
        let (free_job, free) = nzb_download(db, &tv, "free").await;
        let hold = hold(held[1].id, "/tv/a.mkv");
        assert!(db.hold_for_replacement(&hold).await.expect("hold"));
        assert_eq!(
            db.replacement_holds(Some(held[1].id)).await.expect("query"),
            std::slice::from_ref(&hold)
        );
        assert!(db.is_held(held[1].id).await.expect("query"));
        db.delete_history(&[held_job.id, free_job.id])
            .await
            .expect("history");

        let outside = db.files_outside_history(LATER).await.expect("query");
        assert_eq!(
            outside.iter().map(|i| i.id).collect::<Vec<_>>(),
            [free[1].id]
        );
        run_cleanups(db, &[held[1].id]).await;
        for id in [held[0].id, held[1].id] {
            assert_eq!(
                db.delete_unowned_exact(id, true, None)
                    .await
                    .expect("delete"),
                UnownedDelete::Protected
            );
            assert!(exists(db, id).await);
        }
        assert!(!exists(db, free[1].id).await, "nothing kept the other one");

        assert!(db.release_hold(hold.id).await.expect("release"));
        assert!(db.delete_unowned(held[1].id).await.expect("delete"));
        assert!(
            !db.hold_for_replacement(&hold).await.expect("hold"),
            "it is gone"
        );
        f.close().await;
    }
}

/// Damaged files without an owner are deleted by health; a hold postpones it.
#[tokio::test]
async fn health_deletes_a_broken_file_but_not_a_held_one() {
    for f in fixtures().await {
        let db = &f.db;
        let tv = category(db, "tv").await;
        let mut ids = Vec::new();
        for name in ["a.mkv", "b.mkv"] {
            let blob = BlobId::new();
            let mut item = Item::child(&tv, name, ItemKind::NzbFile).expect("valid");
            item.meta_blob = Some(blob);
            db.insert(std::slice::from_ref(&item), &[(blob, b"meta")])
                .await
                .expect("insert");
            let broken = HealthStatus {
                state: HealthState::Repairing,
                ..HealthStatus::default()
            };
            db.set_health(item.id, &broken, Recheck::None)
                .await
                .expect("health");
            ids.push(item);
        }
        db.hold_for_replacement(&hold(ids[0].id, "/tv/a.mkv"))
            .await
            .expect("hold");
        for (item, goes) in ids.iter().zip([false, true]) {
            let check = HealthCheck {
                created_at: 1,
                item_id: item.id,
                path: item.path.clone(),
                result: HealthResult::Missing,
                repair: Repair::Deleted,
                message: None,
            };
            assert_eq!(
                db.delete_after_check(&check, 0, || None)
                    .await
                    .expect("delete"),
                goes
            );
        }
        let (_, waiting) = db.health(ids[0].id).await.expect("query").expect("kept");
        assert!(
            waiting
                .next_check
                .is_some_and(|at| at > infinidysk_db::now_ms())
        );
        assert_eq!(db.item_checks(ids[0].id, 5).await.expect("query"), []);
        // A person's delete from the Health page still works.
        assert_eq!(
            db.delete_item_in_state(ids[0].id, HealthState::Repairing)
                .await
                .expect("delete"),
            Guarded::Applied
        );
        f.close().await;
    }
}

/// Health, repair, pins and media analysis work on articles, and a hosted file has none.
#[tokio::test]
async fn article_health_never_sees_a_hosted_file() {
    for f in fixtures().await {
        let db = &f.db;
        let (_, out) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv"],
        )
        .await;
        let id = out.hosted()[0];
        db.request_recheck(id, Recheck::User)
            .await
            .expect("recheck");
        db.report_playback(id, None).await.expect("report");
        assert!(!db.request_media_probe(id, 1).await.expect("probe"));
        assert_eq!(db.next_media_probe().await.expect("query"), None);
        assert!(!db.request_repair(id, 1).await.expect("repair"));
        assert_eq!(
            db.item_meta_generation(id).await.expect("query"),
            None,
            "nothing to pin"
        );
        assert_eq!(
            db.request_par2(infinidysk_db::repair::Owner::Item(id), false, 1)
                .await
                .expect("par2"),
            None
        );
        let (_, status) = db.health(id).await.expect("query").expect("stored");
        assert_eq!(status, HealthStatus::default(), "untouched");
        assert_eq!(
            db.due_health_work(LATER, true, 10).await.expect("query"),
            []
        );
        assert_eq!(db.health_schedule(0, true, 10).await.expect("query"), []);
        assert_eq!(db.health_summary().await.expect("query"), []);

        // It is a file for every count and list but the health filters.
        let files = |q: FileQuery<'static>| async move {
            let q = FileQuery {
                files_only: true,
                limit: 10,
                ..q
            };
            db.files(&q).await.expect("query").1
        };
        assert_eq!(files(FileQuery::default()).await, 1);
        let kind = Some(ItemKind::TorrentFile);
        assert_eq!(
            files(FileQuery {
                kind,
                ..FileQuery::default()
            })
            .await,
            1
        );
        let state = Some(HealthState::Unchecked);
        assert_eq!(
            files(FileQuery {
                state,
                ..FileQuery::default()
            })
            .await,
            0
        );
        let result = Some(HealthResult::Healthy);
        assert_eq!(
            files(FileQuery {
                result,
                ..FileQuery::default()
            })
            .await,
            0
        );
        assert_eq!(
            db.subtree_stats(out.dir().id).await.expect("query").files,
            1
        );
        assert_eq!(db.catalogue(0).await.expect("query").bytes, 10);
        f.close().await;
    }
}

/// Each guard holds by itself: a hosted file outside any job folder, and a Usenet file in
/// one, are both left to a person.
#[tokio::test]
async fn a_stray_file_is_kept_by_its_kind_or_by_its_folder() {
    for f in fixtures().await {
        let db = &f.db;
        let new = torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100);
        let (_, out) = completed(db, &new, "Pack", &["a.mkv"]).await;
        let tv = category(db, "tv").await;
        let mut dir = Item::child(&tv, "stray", ItemKind::Directory).expect("valid");
        dir.created_at = 1;
        let mut hosted = Item::child(&dir, "a.mkv", ItemKind::TorrentFile).expect("valid");
        hosted.created_at = 1;
        let mut usenet = Item::child(out.dir(), "b.mkv", ItemKind::NzbFile).expect("valid");
        usenet.created_at = 1;
        db.insert(&[dir, hosted.clone(), usenet.clone()], &[])
            .await
            .expect("insert");
        assert_eq!(db.files_outside_history(LATER).await.expect("query"), []);
        for item in [&hosted, &usenet] {
            db.note_unlinked(&[item.id], &[item.id], 10, 0)
                .await
                .expect("note");
            assert!(!db.delete_unlinked(item.id, 10, 10).await.expect("delete"));
        }
        assert!(!db.delete_unowned(hosted.id).await.expect("delete"));
        assert_eq!(
            db.delete_unowned_exact(hosted.id, true, None)
                .await
                .expect("delete"),
            UnownedDelete::Protected,
            "nobody knows what it is for"
        );
        f.close().await;
    }
}

/// A hosted handoff whose job is unknown stays, whatever the NZB rule would say, and so
/// does one of a torrent job whose item is unknown.
#[tokio::test]
async fn an_ambiguous_handoff_is_kept() {
    for f in fixtures().await {
        let Fixture { db, .. } = &f;
        let (done, out) = completed(
            db,
            &torrent(Some(Uuid::now_v7()), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv"],
        )
        .await;
        let id = out.hosted()[0];
        let unknown = Handoff {
            path: "/mnt/unknown.strm".into(),
            item: id,
            job: Some(JobId::new()),
            size: None,
        };
        let gone = Handoff {
            path: "/mnt/gone.strm".into(),
            item: ItemId::new(),
            job: Some(JobId::new()),
            size: None,
        };
        let of_torrent = Handoff {
            path: "/mnt/torrent.strm".into(),
            job: Some(done.id),
            ..gone.clone()
        };
        db.record_handoffs(&[unknown, of_torrent, gone.clone()])
            .await
            .expect("record");
        assert_eq!(
            db.stale_handoffs().await.expect("query"),
            std::slice::from_ref(&gone)
        );
        // Also once a person deleted the file: its job decides about its outputs.
        db.delete_item(id).await.expect("delete");
        assert_eq!(db.stale_handoffs().await.expect("query"), [gone]);
        assert!(job(db, done.id).await.client_visible);
        f.close().await;
    }
}

/// Lists of torrents follow a delete that took one of their files, and only such a one.
#[tokio::test]
async fn a_delete_of_a_hosted_file_is_announced_to_the_torrent_lists() {
    for f in fixtures().await {
        let db = &f.db;
        let client = Uuid::now_v7();
        let new = torrent(Some(client), Uuid::now_v7(), 1, 100);
        let paths = ["a.mkv", "b.mkv", "c.mkv"];
        let (done, out) = completed(db, &new, "Pack", &paths).await;
        let [a, b, c] = out.hosted()[..] else {
            panic!("three files")
        };
        db.detach_torrents(client, &[done.id], 200)
            .await
            .expect("detach");
        db.close_torrent_handoffs(&[c]).await.expect("close");
        let tv = category(db, "tv").await;
        let (_, nzb) = nzb_download(db, &tv, "nzb-job").await;

        let mut changes = db.subscribe();
        let mut announced = || {
            let sent: Vec<Change> = std::iter::from_fn(|| changes.try_recv().ok()).collect();
            sent.contains(&Change::Torrents)
        };
        db.delete_item(a).await.expect("delete");
        assert!(announced());
        assert!(db.delete_item_holding(b, 1).await.expect("delete"));
        assert!(announced());
        let deleted = db.delete_unowned_exact(c, true, None).await;
        assert_eq!(deleted.expect("delete"), UnownedDelete::Removed);
        assert!(announced());
        db.delete_item(nzb[0].id).await.expect("delete");
        assert!(!announced(), "no torrent lost anything");
        f.close().await;
    }
}
