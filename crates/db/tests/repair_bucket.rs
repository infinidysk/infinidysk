//! The repair bucket catalog. PostgreSQL cases run when `INFINIDYSK_TEST_POSTGRES_URL`
//! points at a server whose user may create databases.

use std::fmt::Write as _;

use infinidysk_core::{
    BlobId, ByteRange, ItemId, ItemKind, PatchId,
    repair::{Patch, Source as Posted},
};
use infinidysk_db::{
    Db, Error, Item,
    repair::{Owner, Source},
    repair_bucket::{
        Articles, Binding, Detach, Estimate, Mode, Object, RecoverySaved, SavedSet, Stored, Summary,
    },
};
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, PgPool, SqliteConnection};

const A: [u8; 32] = [0xa; 32];
const B: [u8; 32] = [0xb; 32];
const SET: [u8; 16] = [1; 16];
const SLICE: u64 = 4096;

struct Fixture {
    db: Db,
    url: String,
    file: Item,
    postgres: Option<(PgPool, String)>,
    path: Option<std::path::PathBuf>,
}

impl Fixture {
    async fn open(
        url: String,
        postgres: Option<(PgPool, String)>,
        path: Option<std::path::PathBuf>,
    ) -> Self {
        let db = Db::connect(&url).await.expect("test database");
        db.set_nzb_retention_days(0);
        let root = db
            .item(ItemId::CONTENT)
            .await
            .expect("test setup")
            .expect("test setup");
        let mut file = Item::child(&root, "source.bin", ItemKind::NzbFile).expect("test setup");
        let (nzb, meta) = (BlobId::new(), BlobId::new());
        file.nzb_blob = Some(nzb);
        file.meta_blob = Some(meta);
        db.insert(&[file.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
            .await
            .expect("test setup");
        Self {
            db,
            url,
            file,
            postgres,
            path,
        }
    }

    async fn source(&self) -> Source {
        self.db
            .repair_source(Owner::Item(self.file.id))
            .await
            .expect("test setup")
            .expect("owned")
    }

    async fn publish(&self, patches: &[Patch]) -> Source {
        let source = self.source().await;
        assert!(
            self.db
                .publish_patches((), &source, patches)
                .await
                .expect("test setup")
        );
        source
    }

    async fn execute(&self, sql: &str) {
        if self.postgres.is_some() {
            let mut conn = PgConnection::connect(&self.url).await.expect("test setup");
            sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                .execute(&mut conn)
                .await
                .expect("test setup");
            conn.close().await.expect("test setup");
        } else {
            let mut conn = SqliteConnection::connect(&self.url)
                .await
                .expect("test setup");
            sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                .execute(&mut conn)
                .await
                .expect("test setup");
            conn.close().await.expect("test setup");
        }
    }

    async fn close(self) {
        self.db.close().await;
        if let Some(path) = self.path {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        }
        if let Some((admin, name)) = self.postgres {
            sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
                .execute(&admin)
                .await
                .expect("test setup");
            admin.close().await;
        }
    }
}

async fn sqlite_fixture() -> Fixture {
    let path = std::env::temp_dir().join(format!("infinidysk-bucket-{}.sqlite", ItemId::new()));
    Fixture::open(format!("sqlite:{}", path.display()), None, Some(path)).await
}

async fn fixtures() -> Vec<Fixture> {
    let mut fixtures = vec![sqlite_fixture().await];
    if let Ok(url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let admin = PgPool::connect(&url).await.expect("test setup");
        let name = format!("infinidysk_bucket_{}", ItemId::new().0.simple());
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("test setup");
        let (base, _) = url.rsplit_once('/').expect("test URL has database");
        fixtures.push(Fixture::open(format!("{base}/{name}"), Some((admin, name)), None).await);
    } else {
        eprintln!("PostgreSQL cases need INFINIDYSK_TEST_POSTGRES_URL");
    }
    fixtures
}

fn patch(start: u64, message_id: &str) -> Patch {
    Patch {
        id: PatchId::new(),
        source: Posted {
            set: SET,
            file: [2; 16],
            range: ByteRange {
                start,
                end: start + 3,
            },
            file_length: 1 << 20,
            message_id: Some(message_id.to_owned()),
            part: Some(u32::try_from(start / 3 + 1).expect("small test offset")),
            total: None,
        },
        sha256: [3; 32],
    }
}

fn object(kind: &str, seed: u8) -> Object {
    let sha256 = [seed; 32];
    let mut key = format!("{kind}0123/");
    if kind != "v1/index/" {
        let _ = write!(key, "{seed}.");
    }
    for byte in sha256 {
        let _ = write!(key, "{byte:02x}");
    }
    Object {
        key,
        sha256,
        encoded_bytes: 100 + u64::from(seed),
    }
}

const fn stored(objects: u64, encoded_bytes: u64) -> Stored {
    Stored {
        objects,
        encoded_bytes,
    }
}

/// Plans `repair`'s copy as `object` and, when `verified`, confirms it.
async fn copy(db: &Db, binding: &Binding, repair: &Patch, object: &Object, verified: bool) {
    let work = db
        .pending_patch_copies(binding, None, 0, 10)
        .await
        .expect("test setup")
        .into_iter()
        .find(|w| w.patch.id == repair.id)
        .expect("pending");
    assert!(
        db.plan_patch_copy(binding, &work, object)
            .await
            .expect("test setup")
    );
    if verified {
        assert!(
            db.confirm_patch_copy(binding, &work, object, 5)
                .await
                .expect("test setup")
        );
    }
}

async fn bind(db: &Db, destination: [u8; 32]) -> Binding {
    db.bind_repair_bucket(destination, "v1/marker/1", [9; 32], Mode::Active, 1)
        .await
        .expect("test setup")
        .expect("unbound")
}

#[tokio::test]
async fn copies_follow_the_binding_and_refuse_stale_writes() {
    for f in fixtures().await {
        let db = &f.db;
        let (repair, other) = (patch(0, "a@test"), patch(3, "b@test"));
        f.publish(&[repair.clone(), other.clone()]).await;
        let defect = infinidysk_db::Defect {
            offset: 0,
            size: 1,
            seen_at: 1,
            source: 7,
        };
        db.set_structural(f.file.id, Some(&defect), true)
            .await
            .unwrap();
        assert_eq!(db.repair_bucket().await.unwrap(), None);

        let active = bind(db, A).await;
        assert!(
            db.bind_repair_bucket(B, "v1/marker/2", [9; 32], Mode::Active, 2)
                .await
                .unwrap()
                .is_none(),
            "one destination per install"
        );
        let stale = Binding {
            revision: active.revision + 1,
            ..active.clone()
        };
        let work = db
            .pending_patch_copies(&active, None, 10, 10)
            .await
            .unwrap();
        assert_eq!(work.len(), 2, "existing repairs start as local copies");
        assert!(work.iter().all(|w| w.copy.is_none()));
        assert_eq!(
            db.pending_patch_copies(&stale, None, 10, 10).await.unwrap(),
            [] as [infinidysk_db::repair_bucket::CopyWork; 0]
        );
        let work = work.into_iter().find(|w| w.patch.id == repair.id).unwrap();
        let planned = object("v1/patch/", 1);
        assert!(!db.plan_patch_copy(&stale, &work, &planned).await.unwrap());
        assert!(db.plan_patch_copy(&active, &work, &planned).await.unwrap());
        assert!(db.plan_patch_copy(&active, &work, &planned).await.unwrap());
        assert!(matches!(
            db.plan_patch_copy(&active, &work, &object("v1/patch/", 2))
                .await,
            Err(Error::RepairConflict)
        ));
        assert!(matches!(
            db.plan_patch_copy(&active, &work, &object("v1/index/", 1))
                .await,
            Err(Error::BucketReference(_))
        ));

        assert!(
            db.fail_patch_copy(&active, repair.id, "timeout", 20, false)
                .await
                .unwrap()
        );
        let due = |now| {
            let db = db.clone();
            let active = active.clone();
            async move {
                db.pending_patch_copies(&active, None, now, 10)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|w| w.patch.id)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(due(19).await, [other.id], "backoff hides the failed copy");
        assert!(due(20).await.contains(&repair.id));
        assert!(
            !db.confirm_patch_copy(&stale, &work, &planned, 30)
                .await
                .unwrap()
        );
        assert!(
            !db.release_patch_copy(&active, &work, &planned, 30)
                .await
                .unwrap(),
            "only a verified copy may leave the disk"
        );
        assert!(
            db.confirm_patch_copy(&active, &work, &planned, 30)
                .await
                .unwrap()
        );
        let copy = db.patch_copy(repair.id).await.unwrap().unwrap();
        assert_eq!(
            (copy.verified_at, copy.on_disk, copy.attempts, copy.error),
            (Some(30), true, 1, None)
        );
        assert_eq!(due(1000).await, [other.id]);
        let verified = db.verified_patch_copies(&active, None, 10).await.unwrap();
        assert_eq!(verified.len(), 1);
        assert_eq!(
            db.verified_patch_copy(&active, repair.id).await.unwrap(),
            verified.first().cloned()
        );
        assert_eq!(
            db.verified_patch_copy(&active, other.id).await.unwrap(),
            None
        );

        // Pausing and turning off stop uploads and eviction; replies from before cannot commit.
        let paused = db
            .revise_repair_bucket(&active, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.revise_repair_bucket(&active, Mode::Active)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.pending_patch_copies(&paused, None, 1000, 10)
                .await
                .unwrap(),
            [] as [infinidysk_db::repair_bucket::CopyWork; 0]
        );
        assert!(
            !db.release_patch_copy(&active, &work, &planned, 40)
                .await
                .unwrap()
        );
        assert!(
            !db.release_patch_copy(&paused, &work, &planned, 40)
                .await
                .unwrap()
        );
        let off = db
            .revise_repair_bucket(&paused, Mode::Off)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db.pending_patch_copies(&off, None, 1000, 10).await.unwrap(),
            [] as [infinidysk_db::repair_bucket::CopyWork; 0]
        );
        assert!(
            !db.fail_patch_copy(&off, repair.id, "forbidden", 50, true)
                .await
                .unwrap()
        );
        let active = db
            .revise_repair_bucket(&off, Mode::Active)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db.repair_bucket().await.unwrap(), Some(active.clone()));

        let health = db.health(f.file.id).await.unwrap();
        let epochs = (db.repair_epoch(), db.blob_epoch());
        assert!(
            db.release_patch_copy(&active, &work, &planned, 40)
                .await
                .unwrap()
        );
        assert!(
            !db.release_patch_copy(&active, &work, &planned, 41)
                .await
                .unwrap(),
            "already released"
        );
        assert_eq!(
            db.verified_patch_copy(&active, repair.id).await.unwrap(),
            None
        );
        assert_eq!(
            db.health(f.file.id).await.unwrap(),
            health,
            "no health reset"
        );
        assert_eq!((db.repair_epoch(), db.blob_epoch()), epochs);
        assert_eq!(
            db.media_probe(f.file.id).await.unwrap().defect,
            Some(defect),
            "defect history stays"
        );
        assert_eq!(
            db.article_repairs("a@test").await.unwrap(),
            std::slice::from_ref(&repair)
        );
        let copy = db.patch_copy(repair.id).await.unwrap().unwrap();
        assert!(!copy.on_disk);
        assert_eq!(copy.verified_at, Some(40));
        let remote = db.bucket_only_patches(None, 10).await.unwrap();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].patch, repair);
        assert_eq!(
            db.verified_patch_copies(&active, None, 10).await.unwrap(),
            [] as [infinidysk_db::repair_bucket::CopyWork; 0]
        );

        // Only one observer of a loss starts a Health recheck. The reference stays.
        assert!(
            !db.record_patch_loss(&stale, repair.id, &copy, "missing", 60)
                .await
                .unwrap()
        );
        let before = db.health(f.file.id).await.unwrap().unwrap().1;
        for changed in [true, false] {
            assert_eq!(
                db.record_patch_loss(&active, repair.id, &copy, "missing", 60)
                    .await
                    .unwrap(),
                changed
            );
            let after = db.health(f.file.id).await.unwrap().unwrap().1;
            assert_eq!(after.repair_request, before.repair_request + 1);
        }
        let copy = db.patch_copy(repair.id).await.unwrap().unwrap();
        assert_eq!((copy.on_disk, copy.verified_at), (false, Some(40)));

        assert!(!db.record_patch_refill(&stale, repair.id, 61).await.unwrap());
        let coverage = db
            .bucket_patch_coverage(work.nzb, work.generation)
            .await
            .unwrap();
        assert_eq!(coverage.len(), 1);
        assert_eq!(
            (
                coverage[0].local_only,
                coverage[0].both,
                coverage[0].bucket_only,
                coverage[0].failed,
                coverage[0].last_verified_at
            ),
            (1, 0, 1, 1, Some(40))
        );
        let summary = db.bucket_summary().await.unwrap();
        assert_eq!(summary.binding, Some(active.clone()));
        assert_eq!(
            (summary.patches.objects, summary.patches.encoded_bytes),
            (1, 101)
        );
        assert_eq!(
            (
                summary.pending,
                summary.failed,
                summary.bucket_only,
                summary.bucket_only_sources
            ),
            (1, 1, 1, 1)
        );

        // Detaching waits until every bucket-only repair is on disk again.
        assert_eq!(
            db.detach_repair_bucket(&active).await.unwrap(),
            Detach::BucketOnly(1)
        );
        assert!(
            db.record_patch_refill(&active, repair.id, 62)
                .await
                .unwrap()
        );
        let healed = db.patch_copy(repair.id).await.unwrap().unwrap();
        assert_eq!(
            (healed.on_disk, healed.verified_at, healed.error),
            (true, Some(62), None)
        );
        // A moved catalog lost the local file. Startup restores the dependency
        // while this bucket is bound, but cannot recreate it after detaching.
        db.record_missing_local_patch(repair.id).await.unwrap();
        let page = db.startup_repairs(None).await.unwrap();
        let row = page.iter().find(|entry| entry.id == repair.id).unwrap();
        assert_eq!(row.on_disk, Some(false));
        assert!(db.mark_patch_local(repair.id).await.unwrap());
        assert_eq!(
            db.detach_repair_bucket(&stale).await.unwrap(),
            Detach::Stale
        );
        assert_eq!(
            db.detach_repair_bucket(&active).await.unwrap(),
            Detach::Detached
        );
        assert_eq!(db.repair_bucket().await.unwrap(), None);
        db.record_missing_local_patch(repair.id).await.unwrap();
        assert!(db.patch_copy(repair.id).await.unwrap().unwrap().on_disk);
        assert!(
            !db.confirm_patch_copy(&active, &work, &planned, 70)
                .await
                .unwrap()
        );
        let rebound = bind(db, B).await;
        assert!(rebound.revision > active.revision, "revisions never repeat");
        let pending = db
            .pending_patch_copies(&rebound, None, 1000, 10)
            .await
            .unwrap();
        assert_eq!(pending.len(), 2, "copies at the old destination start over");
        let moved = object("v1/patch/", 3);
        assert!(db.plan_patch_copy(&rebound, &work, &moved).await.unwrap());
        let copy = db.patch_copy(repair.id).await.unwrap().unwrap();
        assert_eq!(
            (
                copy.destination,
                copy.object,
                copy.verified_at,
                copy.attempts
            ),
            (B, moved, None, 0)
        );
        f.close().await;
    }
}

#[tokio::test]
async fn estimates_follow_where_each_repair_is() {
    for f in fixtures().await {
        let db = &f.db;
        assert_eq!(db.bucket_estimate().await.unwrap(), Estimate::default());
        let (local, both, remote) = (patch(0, "a@test"), patch(3, "b@test"), patch(6, "c@test"));
        f.publish(&[local.clone(), both.clone(), remote.clone()])
            .await;
        let three = Articles {
            count: 3,
            payload_bytes: 9,
        };
        let none = Articles::default();

        // No bucket bound: every local repair would upload; a backup embeds them all.
        let unbound = db.bucket_estimate().await.unwrap();
        assert_eq!(
            (
                unbound.binding,
                unbound.pending,
                unbound.all,
                unbound.bucket_only
            ),
            (None, three, three, none)
        );

        // Local only, on disk and verified in the bucket, and bucket only.
        let active = bind(db, A).await;
        let work = db
            .pending_patch_copies(&active, None, 10, 10)
            .await
            .unwrap();
        for (repair, seed) in [(&both, 1), (&remote, 2)] {
            let work = work.iter().find(|w| w.patch.id == repair.id).unwrap();
            let planned = object("v1/patch/", seed);
            assert!(db.plan_patch_copy(&active, work, &planned).await.unwrap());
            if seed == 2 {
                assert_eq!(
                    db.bucket_estimate().await.unwrap().pending,
                    Articles {
                        count: 2,
                        payload_bytes: 6
                    },
                    "a planned copy still uploads; a verified one does not"
                );
            }
            assert!(
                db.confirm_patch_copy(&active, work, &planned, 30)
                    .await
                    .unwrap()
            );
            if seed == 2 {
                assert!(
                    db.release_patch_copy(&active, work, &planned, 40)
                        .await
                        .unwrap()
                );
            }
        }
        let header = remote.encode().unwrap().len() as u64;
        let bound = db.bucket_estimate().await.unwrap();
        assert_eq!(
            bound,
            Estimate {
                binding: Some(active.clone()),
                pending: Articles {
                    count: 1,
                    payload_bytes: 3
                },
                all: three,
                bucket_only: Articles {
                    count: 1,
                    payload_bytes: 3
                },
                bucket_only_encoded_bytes: 102,
                bucket_only_header_bytes: header,
            }
        );
        // Off keeps the binding and its references: the same uploads wait for it.
        let off = db
            .revise_repair_bucket(&active, Mode::Off)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db.bucket_estimate().await.unwrap().pending, bound.pending);

        // Switching buckets: copies verified at the old one upload again to the new one.
        assert!(db.mark_patch_local(remote.id).await.unwrap());
        assert_eq!(
            db.detach_repair_bucket(&off).await.unwrap(),
            Detach::Detached
        );
        let detached = db.bucket_estimate().await.unwrap();
        assert_eq!(
            (detached.pending, detached.bucket_only),
            (three, none),
            "unbound, every local repair counts"
        );
        bind(db, B).await;
        let switched = db.bucket_estimate().await.unwrap();
        assert_eq!(
            (
                switched.pending,
                switched.all,
                switched.bucket_only,
                switched.bucket_only_encoded_bytes
            ),
            (three, three, none, 0)
        );
        f.close().await;
    }
}

#[tokio::test]
async fn file_coverage_reads_only_eligible_candidates_and_skips_an_unused_bucket() {
    for f in fixtures().await {
        let db = &f.db;
        assert_eq!(
            db.bucket_summary().await.unwrap(),
            Summary::default(),
            "an unbound empty catalog has nothing to count"
        );
        let named = patch(0, "a@test");
        let mut omitted = patch(3, "unused");
        omitted.source.message_id = None;
        omitted.source.part = None;
        let source = f.publish(&[named.clone(), omitted.clone()]).await;

        // Batches of message IDs, duplicates and absent IDs find each candidate once.
        let mut ids: Vec<String> = (0..1200).map(|i| format!("absent-{i}@test")).collect();
        ids.extend(["a@test".into(), "a@test".into(), String::new()]);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let found = db.article_copies(&ids).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((&found[0].patch, &found[0].copy), (&named, &None));
        let found = db
            .omitted_copies(source.nzb(), source.generation())
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].patch, omitted);
        assert_eq!(
            db.omitted_copies(source.nzb(), source.generation() + 1)
                .await
                .unwrap(),
            [] as [infinidysk_db::repair_bucket::CopyWork; 0],
            "another NZB generation has other placeholders"
        );

        let active = bind(db, A).await;
        let work = db
            .pending_patch_copies(&active, None, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|w| w.patch.id == named.id)
            .unwrap();
        let planned = object("v1/patch/", 1);
        assert!(db.plan_patch_copy(&active, &work, &planned).await.unwrap());
        assert!(
            db.confirm_patch_copy(&active, &work, &planned, 5)
                .await
                .unwrap()
        );
        assert!(
            db.release_patch_copy(&active, &work, &planned, 6)
                .await
                .unwrap()
        );
        let found = db.article_copies(&["a@test"]).await.unwrap();
        let copy = found[0].copy.as_ref().unwrap();
        assert_eq!((copy.on_disk, copy.verified_at), (false, Some(6)));

        // Unbound with a bucket-only repair: only what depends on the old bucket counts.
        assert!(db.mark_patch_local(named.id).await.unwrap());
        assert!(
            db.save_bucket_index(&active, &source, SET, SLICE, &object("v1/index/", 3), 5)
                .await
                .unwrap()
        );
        assert!(
            db.release_patch_copy(&active, &work, &planned, 7)
                .await
                .unwrap()
        );
        assert_eq!(
            db.detach_repair_bucket(&active).await.unwrap(),
            Detach::BucketOnly(1)
        );
        // As a forced detach would leave it; the API refuses this while repairs depend on it.
        f.execute(
            "UPDATE repair_bucket SET destination = NULL, marker_key = NULL, \
             marker_sha256 = NULL, bound_at = NULL, mode = 0, revision = revision + 1",
        )
        .await;
        let summary = db.bucket_summary().await.unwrap();
        assert_eq!(
            summary,
            Summary {
                bucket_only: 1,
                bucket_only_sources: 1,
                elsewhere: 1,
                ..Summary::default()
            }
        );

        // The owner leaves: its repairs are no longer candidates.
        db.delete_item(f.file.id).await.unwrap();
        assert_eq!(
            db.article_copies(&["a@test"]).await.unwrap(),
            [] as [infinidysk_db::repair_bucket::CopyWork; 0]
        );
        f.close().await;
    }
}

#[tokio::test]
async fn deleting_repairs_or_their_nzb_releases_bucket_references() {
    for f in fixtures().await {
        let db = &f.db;
        let active = bind(db, A).await;
        let (evicted, kept) = (patch(0, "a@test"), patch(3, "b@test"));
        let source = f.publish(&[evicted.clone(), kept.clone()]).await;
        for work in db.pending_patch_copies(&active, None, 0, 10).await.unwrap() {
            let planned = object("v1/patch/", if work.patch.id == evicted.id { 1 } else { 2 });
            assert!(db.plan_patch_copy(&active, &work, &planned).await.unwrap());
            assert!(
                db.confirm_patch_copy(&active, &work, &planned, 5)
                    .await
                    .unwrap()
            );
        }
        assert!(
            db.save_bucket_index(&active, &source, SET, SLICE, &object("v1/index/", 3), 5)
                .await
                .unwrap()
        );
        assert_eq!(
            db.save_bucket_recovery(
                &active,
                &source,
                SET,
                SLICE,
                0,
                &object("v1/recovery/", 4),
                5
            )
            .await
            .unwrap(),
            RecoverySaved::Saved
        );

        assert_eq!(db.evict_patch(evicted.id).await.unwrap().len(), 1);
        assert_eq!(db.patch_copy(evicted.id).await.unwrap(), None);
        assert!(db.patch_copy(kept.id).await.unwrap().is_some());
        assert_eq!(
            db.bucket_sets(source.nzb(), source.generation())
                .await
                .unwrap()
                .len(),
            1
        );

        db.delete_item(f.file.id).await.unwrap();
        assert_eq!(db.patch_copy(kept.id).await.unwrap(), None);
        assert_eq!(
            db.bucket_sets(source.nzb(), source.generation())
                .await
                .unwrap(),
            [] as [infinidysk_db::repair_bucket::SavedSet; 0]
        );
        assert!(
            !db.save_bucket_index(&active, &source, SET, SLICE, &object("v1/index/", 3), 6)
                .await
                .unwrap(),
            "a removed owner cannot gain references"
        );
        let summary = db.bucket_summary().await.unwrap();
        assert_eq!(
            (
                summary.patches.objects,
                summary.indexes.objects,
                summary.recovery.objects
            ),
            (0, 0, 0)
        );
        f.close().await;
    }
}

#[tokio::test]
async fn indexes_and_recovery_need_a_live_source_and_stay_bounded() {
    for f in fixtures().await {
        let db = &f.db;
        let active = bind(db, A).await;
        let source = f.source().await;
        let stale = Binding {
            revision: active.revision + 1,
            ..active.clone()
        };
        let index = object("v1/index/", 1);
        let recovery = |n: u8| object("v1/recovery/", 10 + n);
        assert_eq!(
            db.save_bucket_recovery(&active, &source, SET, SLICE, 0, &recovery(0), 1)
                .await
                .unwrap(),
            RecoverySaved::NoIndex
        );
        assert!(
            !db.save_bucket_index(&stale, &source, SET, SLICE, &index, 1)
                .await
                .unwrap()
        );
        assert!(matches!(
            db.save_bucket_index(&active, &source, SET, 4095, &index, 1)
                .await,
            Err(Error::BucketReference(_))
        ));
        assert!(
            db.save_bucket_index(&active, &source, SET, SLICE, &index, 1)
                .await
                .unwrap()
        );
        assert!(
            db.save_bucket_index(&active, &source, SET, SLICE, &index, 2)
                .await
                .unwrap()
        );
        assert!(matches!(
            db.save_bucket_index(&active, &source, SET, SLICE, &object("v1/index/", 2), 2)
                .await,
            Err(Error::RepairConflict)
        ));
        assert!(matches!(
            db.save_bucket_index(&active, &source, SET, SLICE * 2, &index, 2)
                .await,
            Err(Error::RepairConflict)
        ));
        assert!(matches!(
            db.save_bucket_recovery(&active, &source, SET, SLICE * 2, 0, &recovery(0), 1)
                .await,
            Err(Error::RepairConflict)
        ));
        assert_eq!(
            db.save_bucket_recovery(&stale, &source, SET, SLICE, 0, &recovery(0), 1)
                .await
                .unwrap(),
            RecoverySaved::Stale
        );
        let exponents: Vec<u32> = (0..15).map(|n| n * 3).chain([u32::MAX]).collect();
        for (n, &exponent) in (0u8..).zip(&exponents) {
            assert_eq!(
                db.save_bucket_recovery(&active, &source, SET, SLICE, exponent, &recovery(n), 3)
                    .await
                    .unwrap(),
                RecoverySaved::Saved
            );
        }
        assert_eq!(
            db.save_bucket_recovery(&active, &source, SET, SLICE, 1, &recovery(20), 3)
                .await
                .unwrap(),
            RecoverySaved::Full
        );
        assert_eq!(
            db.save_bucket_recovery(&active, &source, SET, SLICE, 3, &recovery(1), 4)
                .await
                .unwrap(),
            RecoverySaved::Saved,
            "the same packet again refreshes its verification"
        );
        assert!(matches!(
            db.save_bucket_recovery(&active, &source, SET, SLICE, 3, &recovery(2), 4)
                .await,
            Err(Error::RepairConflict)
        ));
        let sets = db
            .bucket_sets(source.nzb(), source.generation())
            .await
            .unwrap();
        assert_eq!(sets.len(), 1);
        assert_eq!(
            (
                sets[0].set,
                sets[0].slice_size,
                &sets[0].index,
                sets[0].verified_at
            ),
            (SET, SLICE, &index, 2)
        );
        assert!(sets[0].recovery.iter().map(|r| r.exponent).eq(exponents));
        assert_eq!(sets[0].recovery[1].verified_at, 4);

        // A new destination replaces the index; older packets stay where they are.
        let paused = db
            .revise_repair_bucket(&active, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db.detach_repair_bucket(&paused).await.unwrap(),
            Detach::Detached
        );
        let moved = bind(db, B).await;
        let index_b = object("v1/index/", 5);
        assert_eq!(
            db.save_bucket_recovery(&moved, &source, SET, SLICE, 0, &recovery(30), 9)
                .await
                .unwrap(),
            RecoverySaved::NoIndex
        );
        assert!(
            db.save_bucket_index(&moved, &source, SET, SLICE, &index_b, 9)
                .await
                .unwrap()
        );
        // One repeated exponent and 15 new ones leave 31 rows across both buckets.
        for n in 0..16 {
            assert_eq!(
                db.save_bucket_recovery(
                    &moved,
                    &source,
                    SET,
                    SLICE,
                    u32::from(n) * 100,
                    &recovery(30 + n),
                    9
                )
                .await
                .unwrap(),
                RecoverySaved::Saved
            );
        }
        let sets = db
            .bucket_sets(source.nzb(), source.generation())
            .await
            .unwrap();
        assert_eq!((sets[0].destination, &sets[0].index), (B, &index_b));
        assert_eq!(sets[0].recovery.len(), 16);
        assert!(sets[0].recovery.iter().all(|r| r.destination == B));
        let summary = db.bucket_summary().await.unwrap();
        assert_eq!(
            (
                summary.indexes.objects,
                summary.recovery.objects,
                summary.elsewhere
            ),
            (1, 16, 15)
        );
        assert_eq!(summary.last_verified_at, Some(9));

        // Quarantine drops one confirmed unusable packet and nothing else.
        assert!(
            db.record_set_inventory(&moved, &source, &[SET])
                .await
                .unwrap()
        );
        let saved = sets.into_iter().next().unwrap();
        let quarantine = async |binding: &Binding, saved: &SavedSet, exponent: u32| {
            db.quarantine_recovery(binding, &source, saved, exponent)
                .await
                .unwrap()
        };
        let stale_moved = Binding {
            revision: moved.revision + 1,
            ..moved.clone()
        };
        assert!(
            !quarantine(&stale_moved, &saved, 100).await,
            "stale binding"
        );
        assert!(
            !quarantine(&moved, &saved, 3).await,
            "a packet left at the earlier destination was never in this set"
        );
        let mut reverified = saved.clone();
        reverified.recovery[1].verified_at += 1;
        assert!(!quarantine(&moved, &reverified, 100).await, "stale packet");
        let mut other = saved.clone();
        other.index = object("v1/index/", 6);
        assert!(!quarantine(&moved, &other, 100).await, "stale index");
        let mut other = saved.clone();
        other.slice_size *= 2;
        assert!(!quarantine(&moved, &other, 100).await, "stale slice size");
        let paused = db
            .revise_repair_bucket(&moved, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
        assert!(!quarantine(&moved, &saved, 100).await, "revised binding");
        assert!(quarantine(&paused, &saved, 100).await);
        assert!(!quarantine(&paused, &saved, 100).await, "idempotent");
        let sets = db
            .bucket_sets(source.nzb(), source.generation())
            .await
            .unwrap();
        assert_eq!(
            (sets[0].destination, &sets[0].index, sets[0].verified_at),
            (B, &index_b, 9)
        );
        assert!(
            sets[0]
                .recovery
                .iter()
                .map(|r| r.exponent)
                .eq((0..16).map(|n| n * 100).filter(|e| *e != 100)),
            "sibling packets stay"
        );
        assert_eq!(
            db.set_inventory(source.nzb(), source.generation())
                .await
                .unwrap(),
            [SET]
        );
        let summary = db.bucket_summary().await.unwrap();
        assert_eq!(
            (
                summary.indexes.objects,
                summary.recovery.objects,
                summary.elsewhere
            ),
            (1, 15, 15),
            "packets at the earlier destination stay"
        );
        assert_eq!(
            db.unreferenced_bucket_history().await.unwrap(),
            Some(stored(1, 141)),
            "only the quarantined packet"
        );
        let off = db
            .revise_repair_bucket(&paused, Mode::Off)
            .await
            .unwrap()
            .unwrap();
        assert!(!quarantine(&off, &saved, 200).await, "bucket off");
        let paused = db
            .revise_repair_bucket(&off, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
        // The rows stay with the old generation; only the owner check can refuse.
        f.execute("UPDATE blobs SET generation = generation + 1")
            .await;
        assert!(
            !quarantine(&paused, &saved, 200).await,
            "new NZB generation"
        );
        f.close().await;
    }
}

#[tokio::test]
async fn message_id_pages_list_every_stored_article_once() {
    for f in fixtures().await {
        let patches: Vec<Patch> = (0..5).map(|n| patch(n * 3, &format!("{n}@test"))).collect();
        f.publish(&patches).await;
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page =
                f.db.repair_message_id_page(after.as_deref(), 2)
                    .await
                    .unwrap();
            assert!(page.len() <= 2);
            let Some(last) = page.last().cloned() else {
                break;
            };
            seen.extend(page);
            after = Some(last);
        }
        let mut all = f.db.repair_message_ids().await.unwrap();
        all.sort_unstable();
        assert_eq!(seen, all);
        assert_eq!(seen.len(), 5);
        f.close().await;
    }
}

#[tokio::test]
async fn upgrading_keeps_existing_repairs_local_and_rollback_scans_readable() {
    for mut f in fixtures().await {
        let repair = patch(0, "a@test");
        f.publish(std::slice::from_ref(&repair)).await;
        f.db.close().await;
        f.execute(
            "DROP TABLE repair_bucket_recovery; DROP TABLE repair_bucket_sets; \
             DROP TABLE repair_patch_copies; DROP TABLE repair_bucket; \
             DELETE FROM _sqlx_migrations WHERE version = 27;",
        )
        .await;
        f.db = Db::connect(&f.url).await.unwrap();
        assert_eq!(f.db.patch_copy(repair.id).await.unwrap(), None);
        let active = bind(&f.db, A).await;
        let work =
            f.db.pending_patch_copies(&active, None, 0, 10)
                .await
                .unwrap();
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].patch, repair);
        let planned = object("v1/patch/", 1);
        assert!(
            f.db.plan_patch_copy(&active, &work[0], &planned)
                .await
                .unwrap()
        );
        assert!(
            f.db.confirm_patch_copy(&active, &work[0], &planned, 1)
                .await
                .unwrap()
        );
        assert!(
            f.db.release_patch_copy(&active, &work[0], &planned, 2)
                .await
                .unwrap()
        );
        if let Some(path) = &f.path {
            f.db.close().await;
            let mut ids = Vec::new();
            infinidysk_db::repair::rollback_patch_ids(path, |id| {
                ids.push(id);
                true
            })
            .await
            .unwrap();
            assert_eq!(
                ids,
                [repair.id],
                "bucket-only repairs stay claimed by a saved copy"
            );
            f.db = Db::connect(&f.url).await.unwrap();
        }
        f.close().await;
    }
}

/// Runs once on rows the writes recorded and once on rows the migration backfilled.
#[tokio::test]
async fn history_keeps_verified_keys_after_their_last_reference() {
    for backfill in [false, true] {
        for mut f in fixtures().await {
            assert_eq!(f.db.unreferenced_bucket_history().await.unwrap(), None);
            // A second NZB whose repair encodes to the same shared object.
            let root = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
            let mut other = Item::child(&root, "other.bin", ItemKind::NzbFile).unwrap();
            let (nzb, meta) = (BlobId::new(), BlobId::new());
            other.nzb_blob = Some(nzb);
            other.meta_blob = Some(meta);
            f.db.insert(&[other.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
                .await
                .unwrap();
            let owner = Owner::Item(other.id);
            let other_source = f.db.repair_source(owner).await.unwrap().unwrap();
            let (first, planned, twin) =
                (patch(0, "a@test"), patch(3, "b@test"), patch(0, "c@test"));
            let source = f.publish(&[first.clone(), planned.clone()]).await;
            assert!(
                f.db.publish_patches((), &other_source, std::slice::from_ref(&twin))
                    .await
                    .unwrap()
            );

            let active = bind(&f.db, A).await;
            let (shared, index) = (object("v1/patch/", 1), object("v1/index/", 3));
            copy(&f.db, &active, &first, &shared, true).await;
            copy(&f.db, &active, &twin, &shared, true).await;
            copy(&f.db, &active, &planned, &object("v1/patch/", 2), false).await;
            assert!(
                f.db.save_bucket_index(&active, &source, SET, SLICE, &index, 5)
                    .await
                    .unwrap()
            );
            let rejected = object("v1/index/", 9);
            assert!(matches!(
                f.db.save_bucket_index(&active, &source, SET, SLICE, &rejected, 5)
                    .await,
                Err(Error::RepairConflict)
            ));
            let packet = object("v1/recovery/", 4);
            assert_eq!(
                f.db.save_bucket_recovery(&active, &source, SET, SLICE, 0, &packet, 5)
                    .await
                    .unwrap(),
                RecoverySaved::Saved
            );

            if backfill {
                f.db.close().await;
                f.execute(
                    "DROP TABLE repair_bucket_history; \
                     DELETE FROM _sqlx_migrations WHERE version = 30;",
                )
                .await;
                f.db = Db::connect(&f.url).await.unwrap();
                f.db.set_nzb_retention_days(0);
            }
            let db = &f.db;
            let unreferenced = async || db.unreferenced_bucket_history().await.unwrap();
            assert_eq!(unreferenced().await, Some(stored(0, 0)));
            db.delete_item(f.file.id).await.unwrap();
            assert_eq!(
                unreferenced().await,
                Some(stored(2, 207)),
                "the index and packet; the other NZB shares the patch and one was never verified"
            );
            assert_eq!(db.bucket_summary().await.unwrap().patches, stored(1, 101));
            db.evict_patch(twin.id).await.unwrap();
            assert_eq!(unreferenced().await, Some(stored(3, 308)));

            // The key comes back: an unverified plan already references it again.
            let again = patch(0, "c@test");
            let other_source = db.repair_source(owner).await.unwrap().unwrap();
            assert!(
                db.publish_patches((), &other_source, std::slice::from_ref(&again))
                    .await
                    .unwrap()
            );
            copy(db, &active, &again, &shared, false).await;
            assert_eq!(unreferenced().await, Some(stored(2, 207)));

            // Another destination has its own history, even for the same key.
            assert_eq!(
                db.detach_repair_bucket(&active).await.unwrap(),
                Detach::Detached
            );
            assert_eq!(unreferenced().await, None);
            let moved = bind(db, B).await;
            assert!(
                db.save_bucket_index(&moved, &other_source, SET, SLICE, &index, 6)
                    .await
                    .unwrap()
            );
            assert_eq!(unreferenced().await, Some(stored(0, 0)));
            db.delete_item(other.id).await.unwrap();
            assert_eq!(unreferenced().await, Some(stored(1, 103)));
            assert_eq!(
                db.detach_repair_bucket(&moved).await.unwrap(),
                Detach::Detached
            );
            bind(db, A).await;
            assert_eq!(unreferenced().await, Some(stored(3, 308)));
            f.close().await;
        }
    }
}

/// Why the dry run never authorizes a deletion: a saved copy still needs the packets.
#[tokio::test]
async fn a_saved_copy_can_reference_what_the_live_catalog_no_longer_does() {
    let f = sqlite_fixture().await;
    let active = bind(&f.db, A).await;
    let source = f.source().await;
    let (index, packet) = (object("v1/index/", 3), object("v1/recovery/", 4));
    assert!(
        f.db.save_bucket_index(&active, &source, SET, SLICE, &index, 5)
            .await
            .unwrap()
    );
    assert_eq!(
        f.db.save_bucket_recovery(&active, &source, SET, SLICE, 0, &packet, 5)
            .await
            .unwrap(),
        RecoverySaved::Saved
    );
    let path = std::env::temp_dir().join(format!("infinidysk-bucket-{}.sqlite", ItemId::new()));
    f.db.backup_into(&path, || false).await.unwrap();
    f.db.delete_item(f.file.id).await.unwrap();
    assert_eq!(
        f.db.unreferenced_bucket_history().await.unwrap(),
        Some(stored(2, 207))
    );

    let url = format!("sqlite:{}", path.display());
    let saved = Fixture {
        db: Db::connect(&url).await.unwrap(),
        url,
        file: f.file.clone(),
        postgres: None,
        path: Some(path),
    };
    assert_eq!(
        saved.db.unreferenced_bucket_history().await.unwrap(),
        Some(stored(0, 0))
    );
    let sets = saved
        .db
        .bucket_sets(source.nzb(), source.generation())
        .await
        .unwrap();
    assert_eq!(sets[0].index, index);
    assert_eq!(sets[0].recovery[0].object, packet);
    saved.close().await;
    f.close().await;
}
