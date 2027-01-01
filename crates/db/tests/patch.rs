use std::slice;

use infinidysk_core::{
    BlobId, ByteRange, ItemId, ItemKind, JobId, PatchId,
    repair::{Patch, Source as Posted},
};
use infinidysk_db::{
    Db, Error, Item, QueueEntry,
    repair::{MAX_PATCHES, Owner, Source},
    repair_jobs::{Claim, Settlement},
};
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, PgPool, SqliteConnection};

enum Cleanup {
    Sqlite(std::path::PathBuf),
    Postgres(PgPool, String),
}

struct Fixture {
    db: Db,
    url: String,
    file: Item,
    nzb: BlobId,
    meta: BlobId,
    cleanup: Cleanup,
}

macro_rules! connection {
    ($fixture:expr, $conn:ident => $body:block) => {
        match &$fixture.cleanup {
            Cleanup::Sqlite(_) => {
                let mut $conn = SqliteConnection::connect(&$fixture.url)
                    .await
                    .expect("raw connection");
                let result = async { $body }.await;
                $conn.close().await.expect("close raw connection");
                result
            }
            Cleanup::Postgres(_, _) => {
                let mut $conn = PgConnection::connect(&$fixture.url)
                    .await
                    .expect("raw connection");
                let result = async { $body }.await;
                $conn.close().await.expect("close raw connection");
                result
            }
        }
    };
}

impl Fixture {
    async fn execute(&self, sqlite: &str, postgres: &str) {
        let sql = match &self.cleanup {
            Cleanup::Sqlite(_) => sqlite,
            Cleanup::Postgres(_, _) => postgres,
        };
        connection!(self, conn => {
            sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut conn).await.expect("test SQL");
        });
    }

    async fn open(url: String, cleanup: Cleanup) -> Self {
        let db = Db::connect(&url).await.expect("test database");
        let root = db
            .item(ItemId::CONTENT)
            .await
            .expect("query")
            .expect("content");
        let mut file = Item::child(&root, "source.bin", ItemKind::NzbFile).expect("path");
        let (nzb, meta) = (BlobId::new(), BlobId::new());
        file.nzb_blob = Some(nzb);
        file.meta_blob = Some(meta);
        db.insert(&[file.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
            .await
            .expect("seed");
        Self {
            db,
            url,
            file,
            nzb,
            meta,
            cleanup,
        }
    }

    async fn source(&self) -> Source {
        self.db
            .repair_source(Owner::Item(self.file.id))
            .await
            .expect("source")
            .expect("exists")
    }

    async fn close(self) {
        self.db.close().await;
        match self.cleanup {
            Cleanup::Sqlite(path) => {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
                }
            }
            Cleanup::Postgres(admin, name) => {
                sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
                    .execute(&admin)
                    .await
                    .expect("drop test database");
                admin.close().await;
            }
        }
    }
}

async fn fixtures() -> Vec<Fixture> {
    let path = std::env::temp_dir().join(format!("infinidysk-patch-db-{}.sqlite", ItemId::new()));
    let mut fixtures =
        vec![Fixture::open(format!("sqlite:{}", path.display()), Cleanup::Sqlite(path)).await];
    if let Ok(url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let admin = PgPool::connect(&url).await.expect("test admin database");
        let name = format!("infinidysk_patch_{}", ItemId::new().0.simple());
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create test database");
        let (base, _) = url.rsplit_once('/').expect("test URL has database");
        fixtures.push(
            Fixture::open(
                format!("{base}/{name}?options=-c%20synchronous_commit%3Doff"),
                Cleanup::Postgres(admin, name),
            )
            .await,
        );
    } else {
        eprintln!("PostgreSQL cases need INFINIDYSK_TEST_POSTGRES_URL");
    }
    fixtures
}

fn patch() -> Patch {
    Patch {
        id: PatchId::new(),
        source: Posted {
            set: [1; 16],
            file: [2; 16],
            range: ByteRange { start: 0, end: 3 },
            file_length: 3,
            message_id: Some("patch@loopback".to_owned()),
            part: None,
            total: None,
        },
        sha256: [3; 32],
    }
}

#[tokio::test]
async fn retirement_checks_usage_after_the_postgres_row_lock() {
    for fixture in fixtures().await {
        if matches!(fixture.cleanup, Cleanup::Postgres(_, _)) {
            fixture
                .db
                .write_config(
                    &[
                        ("legacy.repair.enabled", "1"),
                        ("legacy.repair.last_used_ms", "1"),
                    ],
                    &[],
                )
                .await
                .unwrap();
            let mut conn = PgConnection::connect(&fixture.url).await.unwrap();
            let mut hit = conn.begin().await.unwrap();
            sqlx::query("SELECT key FROM config WHERE key = 'legacy.repair.enabled' FOR UPDATE")
                .execute(&mut *hit)
                .await
                .unwrap();
            sqlx::query("UPDATE config SET value = '100' WHERE key = 'legacy.repair.last_used_ms'")
                .execute(&mut *hit)
                .await
                .unwrap();
            let db = fixture.db.clone();
            let retire =
                tokio::spawn(async move { db.disable_legacy_repairs(50, 101).await.unwrap() });
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)))").fetch_one(&mut *hit).await.unwrap();
                    if blocked { break; }
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            hit.commit().await.unwrap();
            assert!(!retire.await.unwrap());
            conn.close().await.unwrap();
        }
        fixture.close().await;
    }
}

#[tokio::test]
async fn legacy_retirement_requires_the_whole_candidate_range() {
    use sha2::{Digest as _, Sha256};
    for range in [
        ByteRange { start: 0, end: 1 },
        ByteRange { start: 1, end: 3 },
    ] {
        for fixture in fixtures().await {
            let hash = "A".repeat(64);
            fixture
                .db
                .write_config(&[("legacy.repair.enabled", "1")], &[])
                .await
                .unwrap();
            fixture
                .db
                .stage_legacy_repair(&hash, b"header", b"abc", &Sha256::digest(b"abc"), |_, _| {
                    true
                })
                .await
                .unwrap();
            assert!(
                fixture
                    .db
                    .legacy_repair_used(&hash, "patch@loopback", 1)
                    .await
                    .unwrap()
            );
            let mut partial = patch();
            partial.source.range = range;
            partial.source.part = Some(if range.start == 0 { 1 } else { 3 });
            partial.source.total = Some(3);
            fixture
                .db
                .publish_patches((), &fixture.source().await, &[partial])
                .await
                .unwrap();
            assert_eq!(
                fixture
                    .db
                    .retire_legacy_repairs(|_, length| Some(ByteRange {
                        start: 0,
                        end: length as u64
                    }))
                    .await
                    .unwrap(),
                1
            );
            fixture
                .execute("DELETE FROM repair_patches", "DELETE FROM repair_patches")
                .await;
            fixture
                .db
                .publish_patches((), &fixture.source().await, &[patch()])
                .await
                .unwrap();
            assert_eq!(
                fixture
                    .db
                    .retire_legacy_repairs(|_, length| Some(ByteRange {
                        start: 0,
                        end: length as u64
                    }))
                    .await
                    .unwrap(),
                0
            );
            fixture.close().await;
        }
    }
}

#[tokio::test]
async fn backup_inspection_rejects_catalog_mismatches_even_with_valid_payloads() {
    use sha2::{Digest as _, Sha256};
    for change in [
        "message_id = 'wrong@loopback'",
        "set_id = zeroblob(16)",
        "file_id = zeroblob(16)",
        "start_byte = 1",
        "end_byte = 4",
        "id = randomblob(16)",
    ] {
        let path = std::env::temp_dir().join(format!("backup-{}.db", uuid::Uuid::new_v4()));
        let source_path = path.with_extension("source.sqlite");
        let fixture = Fixture::open(
            format!("sqlite:{}", source_path.display()),
            Cleanup::Sqlite(source_path),
        )
        .await;
        let mut patch = patch();
        patch.sha256 = Sha256::digest(b"abc").into();
        fixture
            .db
            .publish_patches((), &fixture.source().await, slice::from_ref(&patch))
            .await
            .unwrap();
        fixture
            .db
            .set_repair_payload(&patch, Some(b"abc"))
            .await
            .unwrap();
        fixture.db.backup_into(&path, || false).await.unwrap();
        let check = infinidysk_db::check_file(&path, || false).await.unwrap();
        assert_eq!(check.problems, Vec::<String>::new());
        // The restored file: the header the store writes, then the article.
        assert_eq!(
            (check.repair_files, check.repair_bytes),
            (1, patch.encode().unwrap().len() as u64 + 3)
        );
        let mut conn = SqliteConnection::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!("UPDATE repair_patches SET {change}")))
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        assert!(
            !infinidysk_db::check_file(&path, || false)
                .await
                .unwrap()
                .problems
                .is_empty(),
            "{change}"
        );
        fixture.close().await;
        std::fs::remove_file(path).unwrap();
    }
}

#[tokio::test]
async fn omitted_reads_require_the_exact_owned_nzb_generation_set_file_and_range() {
    use infinidysk_core::repair::Omitted;
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let mut patch = patch();
        patch.source.message_id = None;
        fixture
            .db
            .publish_patches((), &source, slice::from_ref(&patch))
            .await
            .unwrap();
        let key = Omitted {
            nzb: fixture.nzb,
            generation: 0,
            set: patch.source.set,
            file: patch.source.file,
            range: patch.source.range,
            file_length: 3,
        };
        assert_eq!(
            fixture.db.omitted_patch(&key).await.unwrap(),
            Some(patch.clone())
        );
        for wrong in [
            Omitted {
                nzb: BlobId::new(),
                ..key
            },
            Omitted {
                generation: 1,
                ..key
            },
            Omitted {
                set: [9; 16],
                ..key
            },
            Omitted {
                file: [9; 16],
                ..key
            },
            Omitted {
                range: ByteRange { start: 1, end: 3 },
                ..key
            },
        ] {
            assert!(fixture.db.omitted_patch(&wrong).await.unwrap().is_none());
        }
        assert!(
            fixture
                .db
                .omitted_patch(&Omitted {
                    file_length: 4,
                    ..key
                })
                .await
                .is_err()
        );
        assert_eq!(
            fixture
                .db
                .repair_metadata(fixture.file.id, fixture.meta, fixture.nzb)
                .await
                .unwrap(),
            Some((0, b"meta".to_vec()))
        );
        assert!(
            fixture
                .db
                .repair_metadata(fixture.file.id, BlobId::new(), fixture.nzb)
                .await
                .unwrap()
                .is_none()
        );
        fixture
            .db
            .update_blob(fixture.nzb, b"changed NZB")
            .await
            .unwrap();
        assert!(fixture.db.omitted_patch(&key).await.unwrap().is_none());
        let key = Omitted {
            generation: 1,
            ..key
        };
        patch.id = PatchId::new();
        assert!(
            fixture
                .db
                .publish_patches((), &fixture.source().await, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        assert_eq!(fixture.db.omitted_patch(&key).await.unwrap(), Some(patch));
        fixture.db.delete_item(fixture.file.id).await.unwrap();
        assert!(fixture.db.blob(fixture.nzb).await.unwrap().is_some());
        assert!(
            fixture
                .db
                .repair_metadata(fixture.file.id, fixture.meta, fixture.nzb)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .db
                .omitted_patch(&Omitted {
                    generation: 1,
                    ..key
                })
                .await
                .unwrap()
                .is_none()
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn publication_invalidates_after_commit_attempt_including_commit_errors() {
    use std::time::Duration;
    for metadata in [false, true] {
        for fail in [false, true] {
            for fixture in fixtures().await {
                if !matches!(fixture.cleanup, Cleanup::Postgres(_, _)) {
                    fixture.close().await;
                    continue;
                }
                let table = if metadata { "blobs" } else { "repair_patches" };
                let event = if metadata { "UPDATE" } else { "INSERT" };
                let failure = if fail {
                    "RAISE EXCEPTION 'test commit failure';"
                } else {
                    ""
                };
                fixture.execute("", &format!("CREATE FUNCTION block_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(1930); {failure} RETURN NEW; END $$; CREATE CONSTRAINT TRIGGER block_commit AFTER {event} ON {table} DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION block_commit();")).await;
                let mut lock = PgConnection::connect(&fixture.url).await.unwrap();
                sqlx::query("SELECT pg_advisory_lock(1930)")
                    .execute(&mut lock)
                    .await
                    .unwrap();
                let db = fixture.db.clone();
                let source = fixture.source().await;
                let before = db.blob_epoch();
                let publication = tokio::spawn(async move {
                    if metadata {
                        db.publish_repair_metadata(&source, b"new-meta", None).await
                    } else {
                        db.publish_patches((), &source, &[patch()]).await
                    }
                });
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))").fetch_one(&mut lock).await.unwrap();
                        if waiting { break; }
                        tokio::task::yield_now().await;
                    }
                }).await.unwrap();
                let during = fixture.db.blob_epoch();
                assert_eq!(
                    fixture.db.blob(fixture.meta).await.unwrap().unwrap(),
                    b"meta"
                );
                sqlx::query("SELECT pg_advisory_unlock(1930)")
                    .execute(&mut lock)
                    .await
                    .unwrap();
                let result = publication.await.unwrap();
                assert_eq!(result.is_err(), fail);
                assert_eq!(during, before, "epoch advanced before commit completed");
                assert!(
                    fixture.db.blob_epoch() > before,
                    "commit attempts must invalidate even on error"
                );
                lock.close().await.unwrap();
                fixture.close().await;
            }
        }
    }
}

#[tokio::test]
async fn publishes_references_only_for_the_unchanged_source_and_survives_reopening() {
    for mut fixture in fixtures().await {
        let source = fixture.source().await;
        let db = &fixture.db;
        let patch = patch();
        assert!(!db.may_have_repairs());
        assert!(
            db.article_patch(&source, "patch@loopback")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.publish_patches((), &source, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        assert!(db.may_have_repairs());
        assert_eq!(
            db.article_repairs("patch@loopback").await.unwrap(),
            std::slice::from_ref(&patch)
        );
        assert_eq!(
            db.article_patch(&source, "patch@loopback").await.unwrap(),
            Some(patch.clone())
        );
        db.close().await;
        fixture.db = Db::connect(&fixture.url).await.unwrap();
        let db = &fixture.db;
        assert!(db.may_have_repairs());
        assert_eq!(
            db.article_patch(&source, "patch@loopback").await.unwrap(),
            Some(patch.clone())
        );
        db.update_blob(fixture.nzb, b"replacement NZB")
            .await
            .unwrap();
        assert!(!db.publish_patches((), &source, &[patch]).await.unwrap());
        assert_eq!(
            db.article_repairs("patch@loopback").await.unwrap(),
            [] as [Patch; 0]
        );
        assert!(
            db.article_patch(&source, "patch@loopback")
                .await
                .unwrap()
                .is_none()
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn metadata_and_nzb_aba_changes_reject_stale_publication() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let first = patch();
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&first))
                .await
                .unwrap()
        );
        fixture
            .db
            .update_blob(fixture.meta, b"changed metadata")
            .await
            .unwrap();
        fixture.db.update_blob(fixture.meta, b"meta").await.unwrap();
        assert!(
            !fixture
                .db
                .publish_patches((), &source, &[patch()])
                .await
                .unwrap()
        );
        assert_eq!(
            fixture
                .db
                .article_patch(&source, "patch@loopback")
                .await
                .unwrap(),
            Some(first)
        );
        let refreshed = fixture.source().await;
        assert_ne!(source, refreshed);
        fixture
            .db
            .update_blob(fixture.nzb, b"changed NZB")
            .await
            .unwrap();
        fixture.db.update_blob(fixture.nzb, b"nzb").await.unwrap();
        assert!(
            !fixture
                .db
                .publish_patches((), &refreshed, &[patch()])
                .await
                .unwrap()
        );
        assert!(
            fixture
                .db
                .article_patch(&source, "patch@loopback")
                .await
                .unwrap()
                .is_none()
        );
        let refreshed = fixture.source().await;
        let fresh = patch();
        assert!(
            fixture
                .db
                .publish_patches((), &refreshed, slice::from_ref(&fresh))
                .await
                .unwrap()
        );
        assert_eq!(
            fixture
                .db
                .article_patch(&refreshed, "patch@loopback")
                .await
                .unwrap(),
            Some(fresh)
        );
        fixture.close().await;
    }
}

fn range_patch(start: u64, end: u64) -> Patch {
    let mut patch = patch();
    patch.source.range = ByteRange { start, end };
    patch.source.file_length = 100;
    patch.source.message_id = None;
    patch
}

#[tokio::test]
async fn idempotent_batches_reject_conflicting_ids_articles_and_overlapping_ranges_atomically() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let first = range_patch(0, 10);
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&first))
                .await
                .unwrap()
        );
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&first))
                .await
                .unwrap()
        );
        let second = range_patch(10, 20);
        let conflict = range_patch(5, 15);
        assert!(matches!(
            fixture
                .db
                .publish_patches((), &source, &[second, conflict])
                .await,
            Err(Error::RepairConflict)
        ));
        let range = ByteRange { start: 0, end: 100 };
        assert_eq!(
            fixture
                .db
                .range_patches(&source, [1; 16], [2; 16], range)
                .await
                .unwrap(),
            slice::from_ref(&first)
        );
        let mut conflict = range_patch(10, 20);
        conflict.id = first.id;
        assert!(matches!(
            fixture.db.publish_patches((), &source, &[conflict]).await,
            Err(Error::RepairConflict)
        ));
        let mut identified = range_patch(10, 20);
        identified.source.message_id = Some("identified@loopback".into());
        identified.source.part = Some(2);
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&identified))
                .await
                .unwrap()
        );
        let mut duplicate = identified.clone();
        duplicate.id = PatchId::new();
        duplicate.source.file = [4; 16];
        assert!(matches!(
            fixture.db.publish_patches((), &source, &[duplicate]).await,
            Err(Error::RepairConflict)
        ));
        assert_eq!(
            fixture
                .db
                .article_patch(&source, "identified@loopback")
                .await
                .unwrap(),
            Some(identified)
        );
        assert!(
            fixture
                .db
                .article_patch(&source, "")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fixture
                .db
                .range_patches(&source, [1; 16], [2; 16], ByteRange { start: 9, end: 10 })
                .await
                .unwrap(),
            [first]
        );
        assert_eq!(
            fixture
                .db
                .range_patches(&source, [9; 16], [2; 16], range)
                .await
                .unwrap(),
            [] as [Patch; 0]
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn shared_references_survive_one_owner_but_disappear_with_the_last_owner() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let patch = patch();
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        let root = fixture.db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let mut other = Item::child(&root, "other.bin", ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        other.nzb_blob = Some(fixture.nzb);
        other.meta_blob = Some(meta);
        fixture
            .db
            .insert(&[other.clone()], &[(meta, b"metadata")])
            .await
            .unwrap();
        fixture.db.delete_item(fixture.file.id).await.unwrap();
        assert!(
            !fixture
                .db
                .publish_patches((), &source, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        let shared = fixture
            .db
            .repair_source(Owner::Item(other.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fixture
                .db
                .article_patch(&shared, "patch@loopback")
                .await
                .unwrap(),
            Some(patch)
        );
        fixture.db.delete_item(other.id).await.unwrap();
        assert!(
            fixture.db.blob(fixture.nzb).await.unwrap().is_some(),
            "NZB retention keeps bytes"
        );
        assert!(
            fixture
                .db
                .article_patch(&shared, "patch@loopback")
                .await
                .unwrap()
                .is_none()
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn source_and_lookup_bounds_reject_invalid_work_without_publication() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        assert!(
            fixture
                .db
                .repair_source(Owner::Item(ItemId::CONTENT))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .db
                .repair_source(Owner::Item(ItemId::new()))
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            fixture.db.publish_patches((), &source, &[]).await,
            Err(Error::RepairBounds(_))
        ));
        assert!(matches!(
            fixture
                .db
                .publish_patches((), &source, &vec![patch(); MAX_PATCHES + 1])
                .await,
            Err(Error::RepairBounds(_))
        ));
        let mut invalid = patch();
        invalid.source.range = ByteRange {
            start: i64::MAX as u64,
            end: i64::MAX as u64 + 1,
        };
        invalid.source.file_length = invalid.source.range.end;
        assert!(matches!(
            fixture.db.publish_patches((), &source, &[invalid]).await,
            Err(Error::RepairBounds(_))
        ));
        invalid = patch();
        invalid.source.message_id = Some(String::new());
        assert!(matches!(
            fixture.db.publish_patches((), &source, &[invalid]).await,
            Err(Error::RepairDescriptor(_))
        ));
        assert!(
            fixture
                .db
                .range_patches(&source, [1; 16], [2; 16], ByteRange { start: 10, end: 5 })
                .await
                .is_err()
        );
        assert!(
            fixture
                .db
                .article_patch(&source, "patch@loopback")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fixture.db.repair_files(None).await.unwrap(), []);
        fixture.close().await;
    }
}

#[tokio::test]
async fn concurrent_publications_choose_one_immutable_article() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let (first, second) = (patch(), patch());
        let a = [first.clone()];
        let b = [second.clone()];
        let (a, b) = tokio::join!(
            fixture.db.publish_patches((), &source, &a),
            fixture.db.publish_patches((), &source, &b)
        );
        let expected = match (a, b) {
            (Ok(true), Err(Error::RepairConflict)) => first,
            (Err(Error::RepairConflict), Ok(true)) => second,
            results => panic!("one publication must win: {results:?}"),
        };
        assert_eq!(
            fixture
                .db
                .article_patch(&source, "patch@loopback")
                .await
                .unwrap(),
            Some(expected)
        );
        fixture.close().await;
    }
}

const fn settlement(claim: Claim) -> Settlement {
    Settlement {
        claim,
        reason: "hash only",
        verified: 1,
        transferred: 2,
        stored: 3,
        completed_requests: 5,
        missing_requests: 4,
    }
}

fn queue_entry() -> QueueEntry {
    QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "input.nzb".into(),
        job_name: "input".into(),
        category: String::new(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: 3,
        total_bytes: 100,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: Some("wrapper".into()),
    }
}

#[tokio::test]
async fn queued_sources_publish_before_import_and_stop_when_the_job_disappears() {
    for fixture in fixtures().await {
        let job = queue_entry();
        fixture.db.enqueue(&job, b"nzb").await.unwrap();
        let source = fixture
            .db
            .repair_source(Owner::Queue(job.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.nzb(), job.nzb_blob);
        assert_eq!(
            fixture
                .db
                .queued_repair_nzb(job.id, job.nzb_blob)
                .await
                .unwrap(),
            Some((source.clone(), b"nzb".to_vec()))
        );
        assert!(
            fixture
                .db
                .queued_repair_nzb(job.id, BlobId::new())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .db
                .queued_repair_nzb(JobId::new(), job.nzb_blob)
                .await
                .unwrap()
                .is_none()
        );
        let patch = patch();
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        assert_eq!(
            fixture
                .db
                .article_patch(&source, "patch@loopback")
                .await
                .unwrap(),
            Some(patch.clone())
        );
        fixture
            .db
            .update_blob(job.nzb_blob, b"new NZB")
            .await
            .unwrap();
        let (changed, raw) = fixture
            .db
            .queued_repair_nzb(job.id, job.nzb_blob)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(changed.generation(), 1);
        assert_eq!(raw, b"new NZB");
        assert_ne!(changed, source);
        assert!(
            fixture
                .db
                .replace_queued_repair_nzb(&source, b"inner NZB", 9, 200, "inner.nzb")
                .await
                .unwrap()
                .is_none()
        );
        let promoted = fixture
            .db
            .replace_queued_repair_nzb(&changed, b"inner NZB", 9, 200, "inner.nzb")
            .await
            .unwrap();
        let queued = fixture.db.queue().await.unwrap();
        let current = queued.iter().find(|queued| queued.id == job.id).unwrap();
        assert_eq!(promoted, Some(current.nzb_blob));
        assert_ne!(current.nzb_blob, job.nzb_blob);
        assert_eq!(current.file_name, "inner.nzb");
        assert_eq!(current.total_bytes, 200);
        assert_eq!(current.nzb_size, 9);
        assert_eq!(
            fixture.db.job_with_content("wrapper").await.unwrap(),
            Some(job.id),
            "a resubmitted wrapper must still find the promoted job"
        );
        let (inner, bytes) = fixture
            .db
            .queued_repair_nzb(job.id, current.nzb_blob)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"inner NZB");
        assert_eq!(inner.nzb(), current.nzb_blob);
        assert_eq!(inner.generation(), 0);
        assert!(
            fixture
                .db
                .replace_queued_repair_nzb(&changed, b"stale replacement", 17, 300, "stale.nzb")
                .await
                .unwrap()
                .is_none()
        );
        let mut live = patch.clone();
        live.id = PatchId::new();
        assert!(
            fixture
                .db
                .publish_patches((), &inner, slice::from_ref(&live))
                .await
                .unwrap()
        );
        assert_eq!(
            fixture
                .db
                .article_patch(&inner, "patch@loopback")
                .await
                .unwrap(),
            Some(live)
        );
        fixture
            .execute("DELETE FROM queue", "DELETE FROM queue")
            .await;
        assert!(
            fixture
                .db
                .queued_repair_nzb(job.id, current.nzb_blob)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !fixture
                .db
                .publish_patches((), &inner, &[range_patch(10, 20)])
                .await
                .unwrap()
        );
        assert!(
            fixture
                .db
                .article_patch(&inner, "patch@loopback")
                .await
                .unwrap()
                .is_none()
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn commit_failure_rolls_back_every_reference_and_retry_stays_safe() {
    for fixture in fixtures().await {
        fixture.execute(
            "CREATE TABLE repair_commit_guard (id BLOB REFERENCES blobs(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER repair_commit_failure AFTER INSERT ON repair_patches BEGIN
             INSERT INTO repair_commit_guard VALUES (X'ffffffffffffffffffffffffffffffff'); END;",
            "CREATE TABLE repair_commit_guard (id UUID REFERENCES blobs(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE FUNCTION repair_commit_fail() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO repair_commit_guard VALUES ('ffffffff-ffff-ffff-ffff-ffffffffffff');
             RETURN NEW; END $$;
             CREATE TRIGGER repair_commit_failure AFTER INSERT ON repair_patches FOR EACH ROW EXECUTE FUNCTION repair_commit_fail();",
        ).await;
        let source = fixture.source().await;
        let patches = [range_patch(0, 10), range_patch(10, 20)];
        assert!(
            fixture
                .db
                .publish_patches((), &source, &patches)
                .await
                .is_err()
        );
        let owner = Owner::Item(fixture.file.id);
        fixture.db.request_par2(owner, false, 0).await.unwrap();
        let job = fixture.db.claim_par2(1).await.unwrap().unwrap();
        let result = Some(settlement(job.claim()));
        assert!(
            fixture
                .db
                .publish_replacements((), &source, &patches, vec![], vec![], result)
                .await
                .is_err()
        );
        let saved = fixture.db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!((saved.state, saved.transferred_bytes), (1, 0));
        let range = ByteRange { start: 0, end: 100 };
        assert_eq!(
            fixture
                .db
                .range_patches(&source, [1; 16], [2; 16], range)
                .await
                .unwrap(),
            [] as [Patch; 0]
        );
        fixture
            .execute(
                "DROP TRIGGER repair_commit_failure",
                "DROP TRIGGER repair_commit_failure ON repair_patches",
            )
            .await;
        assert!(
            fixture
                .db
                .publish_patches((), &source, &patches)
                .await
                .unwrap()
        );
        assert_eq!(
            fixture
                .db
                .range_patches(&source, [1; 16], [2; 16], range)
                .await
                .unwrap(),
            patches
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn publication_uses_durable_commit_even_when_regular_connections_do_not() {
    for fixture in fixtures().await {
        fixture.execute(
            "CREATE TRIGGER repair_require_sync BEFORE INSERT ON repair_patches BEGIN
             SELECT CASE WHEN (SELECT synchronous FROM pragma_synchronous) <> 2
             THEN RAISE(ABORT, 'repair requires FULL durability') END; END;",
            "CREATE FUNCTION repair_require_sync() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN IF current_setting('synchronous_commit') <> 'on' THEN
             RAISE EXCEPTION 'repair requires synchronous commit'; END IF; RETURN NEW; END $$;
             CREATE TRIGGER repair_require_sync BEFORE INSERT ON repair_patches FOR EACH ROW EXECUTE FUNCTION repair_require_sync();",
        ).await;
        assert!(
            fixture
                .db
                .publish_patches((), &fixture.source().await, &[patch()])
                .await
                .unwrap()
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn waiting_publications_recheck_changes_and_progress_after_caller_drop() {
    for fixture in fixtures().await {
        for cancel in [false, true] {
            let source = fixture.source().await;
            connection!(fixture, conn => {
                let mut tx = conn.begin().await.unwrap();
                sqlx::query("UPDATE blobs SET data = $2, generation = generation + 1 WHERE id = $1")
                    .bind(fixture.meta.0).bind(b"changed metadata".as_slice()).execute(&mut *tx).await.unwrap();
                let patches = [patch()];
                let (guard, mut released) = tokio::sync::oneshot::channel::<()>();
                let mut running = Box::pin(fixture.db.publish_patches(guard, &source, &patches));
                assert!(tokio::time::timeout(std::time::Duration::from_millis(50), &mut running).await.is_err());
                // SQLite cannot show the wait; PostgreSQL must report it before the commit.
                if matches!(fixture.cleanup, Cleanup::Postgres(_, _)) {
                    let mut probe = PgConnection::connect(&fixture.url).await.unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        loop {
                            let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock')").fetch_one(&mut probe).await.unwrap();
                            if waiting { break; }
                            assert!(tokio::time::timeout(std::time::Duration::from_millis(10), &mut running).await.is_err());
                        }
                    }).await.unwrap();
                    probe.close().await.unwrap();
                }
                if cancel {
                    drop(running);
                    assert!(matches!(released.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
                    tx.commit().await.unwrap();
                    assert!(tokio::time::timeout(std::time::Duration::from_secs(3), released).await.unwrap().is_err());
                    let source = fixture.source().await;
                    assert!(tokio::time::timeout(std::time::Duration::from_secs(3), fixture.db.publish_patches((), &source, &[patch()])).await.unwrap().unwrap());
                    assert!(fixture.db.patch_nzb(patches[0].id).await.unwrap().is_none());
                } else {
                    tx.commit().await.unwrap();
                    assert!(!tokio::time::timeout(std::time::Duration::from_secs(3), running).await.unwrap().unwrap());
                    assert!(fixture.db.article_patch(&source, "patch@loopback").await.unwrap().is_none());
                }
            });
        }
        fixture.close().await;
    }
}

#[tokio::test]
async fn deleting_the_nzb_cascades_references_and_corrupt_indexes_never_supply_descriptors() {
    for fixture in fixtures().await {
        fixture.db.set_nzb_retention_days(0);
        let source = fixture.source().await;
        assert!(
            fixture
                .db
                .publish_patches((), &source, &[patch()])
                .await
                .unwrap()
        );
        fixture
            .execute(
                "UPDATE repair_patches SET message_id = 'wrong@loopback'",
                "UPDATE repair_patches SET message_id = 'wrong@loopback'",
            )
            .await;
        assert!(
            fixture
                .db
                .article_patch(&source, "wrong@loopback")
                .await
                .is_err()
        );
        fixture.db.delete_item(fixture.file.id).await.unwrap();
        assert!(fixture.db.blob(fixture.nzb).await.unwrap().is_none());
        connection!(fixture, conn => {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repair_patches").fetch_one(&mut conn).await.unwrap();
            assert_eq!(count, 0);
        });
        fixture.close().await;
    }
}

#[tokio::test]
async fn exhausted_generations_fail_without_reusing_a_source_version() {
    for fixture in fixtures().await {
        fixture
            .execute(
                "UPDATE blobs SET generation = 9223372036854775807",
                "UPDATE blobs SET generation = 9223372036854775807",
            )
            .await;
        let source = fixture.source().await;
        assert!(
            fixture
                .db
                .update_blob(fixture.meta, b"must not replace metadata")
                .await
                .is_err()
        );
        assert_eq!(
            fixture.db.blob(fixture.meta).await.unwrap().unwrap(),
            b"meta"
        );
        assert_eq!(source, fixture.source().await);
        fixture.close().await;
    }
}

#[tokio::test]
async fn sibling_changes_before_or_after_settlement_require_a_new_check() {
    for fixture in fixtures().await {
        let db = &fixture.db;
        let owner = Owner::Item(fixture.file.id);
        let mut sibling = fixture.file.clone();
        sibling.id = ItemId::new();
        sibling.name = "sibling.bin".into();
        sibling.path = "/content/sibling.bin".into();
        let meta = BlobId::new();
        sibling.meta_blob = Some(meta);
        let other = Owner::Item(sibling.id);
        db.insert(&[sibling], &[(meta, b"initial")]).await.unwrap();
        let id = db.request_par2(owner, false, 0).await.unwrap().unwrap();
        let job = db.claim_par2(1).await.unwrap().unwrap();
        let original = fixture.source().await;
        let batch = |sibling| {
            vec![
                (original.clone(), b"first".to_vec()),
                (sibling, b"second".to_vec()),
            ]
        };
        let patches = [patch()];
        let stale = db.repair_source(other).await.unwrap().unwrap();
        db.update_blob(meta, b"during verification").await.unwrap();
        assert!(
            !db.publish_replacements(
                (),
                &original,
                &patches,
                batch(stale),
                vec![],
                Some(settlement(job.claim()))
            )
            .await
            .unwrap()
        );
        assert_eq!(fixture.source().await, original);
        assert_eq!(db.repair_files(None).await.unwrap(), []);
        // Valid articles alone still publish; the changed sibling defers the claim, keeps
        // its import waiting and counts the attempt.
        let waiting = queue_entry();
        db.enqueue(&waiting, b"nzb").await.unwrap();
        let share =
            "UPDATE queue SET nzb_blob = (SELECT nzb_blob FROM items WHERE name = 'source.bin')";
        fixture.execute(share, share).await;
        db.retry_job_after_par2(waiting.id, id, i64::MAX, "waiting for repair")
            .await
            .unwrap();
        let parked = async || db.queue().await.unwrap()[0].retry_at;
        let article = [range_patch(10, 20)];
        // The deferred claim needs a fresh pass, so its replay is no success.
        for published in [true, false] {
            let result = Some(settlement(job.claim()));
            assert_eq!(
                db.publish_replacements((), &original, &article, vec![], vec![], result)
                    .await
                    .unwrap(),
                published
            );
            assert_eq!(db.repair_files(None).await.unwrap(), article);
            let deferred = db.par2_result(owner, false).await.unwrap().unwrap();
            assert_eq!((deferred.state, deferred.attempts), (4, 1));
        }
        assert_eq!(parked().await, Some(i64::MAX));
        let job = db.claim_par2(i64::MAX).await.unwrap().unwrap();
        let fresh = db.repair_source(other).await.unwrap().unwrap();
        // A lost commit reply can replay the identical two-file publication.
        for _ in 0..2 {
            assert!(
                db.publish_replacements(
                    (),
                    &original,
                    &patches,
                    batch(fresh.clone()),
                    vec![],
                    Some(settlement(job.claim()))
                )
                .await
                .unwrap()
            );
        }
        assert_eq!(db.blob(meta).await.unwrap().unwrap(), b"second");
        assert_eq!(db.blob(fixture.meta).await.unwrap().unwrap(), b"first");
        assert_eq!(
            db.par2_result(owner, false).await.unwrap().unwrap().state,
            3
        );
        assert_eq!(parked().await, None);
        db.update_blob(meta, b"after settlement").await.unwrap();
        assert!(db.par2_result(owner, false).await.unwrap().is_none());
        assert_eq!(db.request_par2(owner, false, 5).await.unwrap(), Some(id));
        assert!(db.claim_par2(6).await.unwrap().is_none(), "six hours apart");
        assert_eq!(db.claim_par2(i64::MAX).await.unwrap().unwrap().id, id);
        fixture.close().await;
    }
}

#[tokio::test]
async fn additive_migration_keeps_existing_files_and_starts_their_generation_at_zero() {
    for mut fixture in fixtures().await {
        fixture.db.close().await;
        let old_schema = "DROP TABLE torrent_files;
            DROP TABLE torrent_sources;
            DROP TABLE torrent_jobs;
            DROP TABLE torrent_manifests;
            DROP TABLE debrid_accounts;
            DROP TABLE retired_hosted_items;
            DROP TABLE replacement_holds;
            DROP TABLE repair_bucket_history;
            DROP TABLE arr_link_holds;
            DROP TABLE repair_bucket_inventory;
            DROP TABLE repair_bucket_recovery;
            DROP TABLE repair_bucket_sets;
            DROP TABLE repair_patch_copies;
            DROP TABLE repair_bucket;
            DROP TABLE cache_pins;
            DROP TABLE legacy_job_ids;
            DROP TABLE legacy_paths;
            DROP TABLE replacement_reports;
            DROP TABLE replacement_imports;
            DROP TABLE replacement_results;
            DROP TABLE replacement_media;
            DROP TABLE replacement_attempts;
            ALTER TABLE search_reservations DROP COLUMN reservation_id;
            DROP TABLE unlinked_files;
            DROP INDEX items_health_work;
            DROP INDEX items_parent_folded;
            DROP INDEX items_unfolded;
            DROP INDEX history_unfolded;
            DROP INDEX health_checks_unfolded;
            ALTER TABLE items DROP COLUMN name_folded;
            ALTER TABLE items DROP COLUMN path_folded;
            ALTER TABLE history DROP COLUMN job_name_folded;
            ALTER TABLE history DROP COLUMN file_name_folded;
            ALTER TABLE health_checks DROP COLUMN path_folded;
            DROP TABLE repair_coverage;
            DROP TABLE repair_jobs;
            DROP TABLE legacy_repair_articles;
            DROP TABLE repair_patches;
            ALTER TABLE blobs DROP COLUMN generation;
            ALTER TABLE items DROP COLUMN blocklist_arr;
            ALTER TABLE items DROP COLUMN blocklist_since;
            ALTER TABLE items DROP COLUMN reset_repair_request;
            ALTER TABLE items DROP COLUMN repair_request;
            ALTER TABLE items DROP COLUMN last_read_at;
            DROP INDEX items_user_action;
            ALTER TABLE items DROP COLUMN user_action;
            ALTER TABLE items DROP COLUMN user_action_at;
            ALTER TABLE items DROP COLUMN unread_consent;
            ALTER TABLE queue DROP COLUMN unread_consent;
            ALTER TABLE queue DROP COLUMN waiting_par2_job;
            DELETE FROM _sqlx_migrations WHERE version >= 10;";
        fixture
            .execute(
                "DROP TRIGGER items_retire_hosted",
                "DROP TRIGGER items_retire_hosted ON items; DROP FUNCTION retire_hosted_item()",
            )
            .await;
        fixture.execute(old_schema, old_schema).await;
        fixture.db = Db::connect(&fixture.url).await.unwrap();
        assert_eq!(
            fixture.db.item(fixture.file.id).await.unwrap(),
            Some(fixture.file.clone())
        );
        let parent = fixture.file.parent.unwrap();
        assert!(
            fixture
                .db
                .has_child_named(parent, &fixture.file.name.to_uppercase())
                .await
                .unwrap(),
            "the upgrade folds names written before it"
        );
        assert_eq!(fixture.db.blob(fixture.nzb).await.unwrap().unwrap(), b"nzb");
        assert_eq!(
            fixture.db.blob(fixture.meta).await.unwrap().unwrap(),
            b"meta"
        );
        connection!(fixture, conn => {
            let version: i64 = sqlx::query_scalar("SELECT generation FROM blobs WHERE id = $1")
                .bind(fixture.nzb.0).fetch_one(&mut conn).await.unwrap();
            assert_eq!(version, 0);
        });
        assert!(
            fixture
                .db
                .publish_patches((), &fixture.source().await, &[patch()])
                .await
                .unwrap()
        );
        fixture.close().await;
    }
}

async fn sqlite_fixture() -> Fixture {
    let path = std::env::temp_dir().join(format!("infinidysk-patch-db-{}.sqlite", ItemId::new()));
    Fixture::open(format!("sqlite:{}", path.display()), Cleanup::Sqlite(path)).await
}

#[tokio::test]
async fn a_publication_dropped_after_commit_still_invalidates_cached_metadata() {
    use std::future::Future as _;
    let fixture = sqlite_fixture().await;
    let source = fixture.source().await;
    let before = fixture.db.blob_epoch();
    let mut publication = Box::pin(fixture.db.publish_repair_metadata(&source, b"next", None));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fixture.db.blob(fixture.meta).await.unwrap().as_deref() != Some(b"next") {
            if publication.as_mut().poll(&mut cx).is_ready() {
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(publication);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fixture.db.blob_epoch() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("committed metadata must change the epoch");
    fixture.close().await;
}

#[tokio::test]
async fn a_backup_must_carry_every_repair_it_references() {
    use sha2::{Digest as _, Sha256};
    let fixture = sqlite_fixture().await;
    let mut repair = patch();
    repair.sha256 = Sha256::digest(b"abc").into();
    assert!(
        fixture
            .db
            .publish_patches((), &fixture.source().await, slice::from_ref(&repair))
            .await
            .unwrap()
    );
    let backup =
        std::env::temp_dir().join(format!("infinidysk-patch-backup-{}.sqlite", ItemId::new()));
    fixture.db.backup_into(&backup, || false).await.unwrap();
    let missing = infinidysk_db::check_file(&backup, || false).await.unwrap();
    let copy = Db::connect(&format!("sqlite:{}", backup.display()))
        .await
        .unwrap();
    copy.set_repair_payload(&repair, Some(b"abc"))
        .await
        .unwrap();
    copy.close().await;
    let embedded = infinidysk_db::check_file(&backup, || false).await.unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", backup.display()));
    }
    fixture.close().await;
    assert!(
        missing.failure().is_some(),
        "a backup without repair bytes was accepted"
    );
    assert_eq!(embedded.failure(), None);
}

#[tokio::test]
async fn evicting_a_live_repair_rechecks_its_items_and_invalidates_caches() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let repair = patch();
        let defect = infinidysk_db::Defect {
            offset: 0,
            size: 1,
            seen_at: 1,
            source: 7,
        };
        fixture
            .db
            .set_structural(fixture.file.id, Some(&defect), true)
            .await
            .unwrap();
        let published = fixture.db.repair_epoch();
        assert!(
            fixture
                .db
                .publish_patches((), &source, slice::from_ref(&repair))
                .await
                .unwrap()
        );
        assert!(fixture.db.repair_epoch() > published);
        let probe = fixture.db.media_probe(fixture.file.id).await.unwrap();
        assert_eq!(probe.defect, None, "publication starts the evidence over");
        assert!(probe.structural_hold);
        fixture
            .db
            .set_structural(fixture.file.id, Some(&defect), true)
            .await
            .unwrap();
        let mut status = fixture.db.health(fixture.file.id).await.unwrap().unwrap().1;
        let marker = Some(infinidysk_db::Blocklisted {
            arr: uuid::Uuid::now_v7(),
            since: 9,
        });
        let id = fixture.file.id;
        let none = infinidysk_db::Recheck::None;
        assert!(
            !fixture.db.set_blocklisted(id, marker).await.unwrap(),
            "only a repairing file takes a marker"
        );
        status.state = infinidysk_db::HealthState::Repairing;
        fixture.db.set_health(id, &status, none).await.unwrap();
        assert!(fixture.db.set_blocklisted(id, marker).await.unwrap());
        // A write from a status read before the marker was stored.
        fixture.db.set_health(id, &status, none).await.unwrap();
        status = fixture.db.health(id).await.unwrap().unwrap().1;
        assert_eq!(
            status.blocklisted, marker,
            "a repairing file keeps its marker"
        );
        let before = fixture.db.blob_epoch();
        let evicted = fixture.db.repair_epoch();
        let observation = fixture.db.repair_observation(evicted).unwrap();
        let writer = fixture.db.clone();
        let eviction = tokio::spawn(async move { writer.evict_patch(repair.id).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while fixture.db.repair_observation(evicted).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!eviction.is_finished());
        assert_eq!(
            fixture.db.repair_epoch(),
            evicted,
            "a queued writer does not advance the epoch while an observation is held"
        );
        drop(observation);
        assert_eq!(
            eviction.await.unwrap().unwrap(),
            vec![(fixture.file.id, fixture.file.path.clone())]
        );
        assert!(fixture.db.repair_observation(evicted).is_none());
        assert!(fixture.db.blob_epoch() > before);
        assert!(fixture.db.repair_epoch() > evicted);
        assert_eq!(
            fixture
                .db
                .media_probe(fixture.file.id)
                .await
                .unwrap()
                .defect,
            None,
            "eviction starts the evidence over"
        );
        assert_eq!(
            fixture
                .db
                .article_patch(&source, "patch@loopback")
                .await
                .unwrap(),
            None
        );
        let status = fixture.db.health(fixture.file.id).await.unwrap().unwrap().1;
        assert_eq!(status.state, infinidysk_db::HealthState::Unchecked);
        assert_ne!(status.recheck, infinidysk_db::Recheck::None);
        assert_eq!(status.blocklisted, None, "new metadata starts a new repair");
        assert_eq!(fixture.db.evict_patch(repair.id).await.unwrap(), []);
        // A repair that read its status before the eviction writes after it.
        let id = fixture.file.id;
        let none = infinidysk_db::Recheck::None;
        let marker = Some(infinidysk_db::Blocklisted {
            arr: uuid::Uuid::now_v7(),
            since: 9,
        });
        assert!(
            !fixture.db.set_blocklisted(id, marker).await.unwrap(),
            "the reset ended that repair"
        );
        let stale = infinidysk_db::HealthStatus {
            state: infinidysk_db::HealthState::Repairing,
            blocklisted: marker,
            ..status
        };
        fixture.db.set_health(id, &stale, none).await.unwrap();
        let stored = fixture.db.health(id).await.unwrap().unwrap().1;
        assert_eq!(
            stored.blocklisted, None,
            "a health write never brings a marker back"
        );
        assert!(fixture.db.set_blocklisted(id, marker).await.unwrap());
        let healthy = infinidysk_db::HealthStatus {
            state: infinidysk_db::HealthState::Healthy,
            ..stale
        };
        fixture.db.set_health(id, &healthy, none).await.unwrap();
        let stored = fixture.db.health(id).await.unwrap().unwrap().1;
        assert_eq!(stored.blocklisted, None, "the end of a repair clears it");
        fixture.close().await;
    }
}

#[tokio::test]
async fn repeated_patch_resets_keep_the_arr_response_but_supersede_checks() {
    use infinidysk_db::{Finish, HealthState, Recheck};

    for fixture in fixtures().await {
        let (db, id) = (&fixture.db, fixture.file.id);
        let repair = patch();
        assert!(
            db.publish_patches((), &fixture.source().await, slice::from_ref(&repair))
                .await
                .unwrap()
        );
        let finish = Finish {
            from_repair: true,
            ..Finish::default()
        };
        let complete = |status| async move {
            db.finish_health(id, &status, Recheck::None, Recheck::None, finish)
                .await
                .unwrap()
        };
        // New requests still supersede a repair that a reset interrupted.
        assert!(db.request_repair(id, 1).await.unwrap());
        let (_, first) = db.health(id).await.unwrap().unwrap();
        db.recheck_missing_repair(repair.id).await.unwrap();
        assert!(db.request_repair(id, 2).await.unwrap());
        assert!(!complete(first).await);
        let (_, second) = db.health(id).await.unwrap().unwrap();
        db.recheck_missing_repair(repair.id).await.unwrap();
        assert!(db.report_playback(id, None).await.unwrap());
        assert!(!complete(second).await);

        assert!(db.request_repair(id, 3).await.unwrap());
        let (_, mut arr) = db.health(id).await.unwrap().unwrap();
        assert_eq!(arr.state, HealthState::Repairing);
        db.recheck_missing_repair(repair.id).await.unwrap();
        let (_, mut check) = db.health(id).await.unwrap().unwrap();
        assert_eq!(check.state, HealthState::Unchecked);
        assert_eq!(db.evict_patch(repair.id).await.unwrap().len(), 1);
        check.state = HealthState::Healthy;
        assert!(!db.set_health(id, &check, check.recheck).await.unwrap());
        db.wake_par2(fixture.nzb, 4).await.unwrap();
        let (_, late) = db.health(id).await.unwrap().unwrap();
        arr.state = HealthState::Hidden;
        assert!(!db.set_health(id, &arr, Recheck::None).await.unwrap());
        assert!(complete(arr).await);
        assert!(!complete(arr).await, "the response can only commit once");
        assert!(!db.set_health(id, &late, late.recheck).await.unwrap());
        assert_eq!(
            db.health(id).await.unwrap().unwrap().1.state,
            HealthState::Hidden
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn playback_after_a_patch_reset_keeps_the_arr_acknowledgment_once() {
    use infinidysk_db::{
        Finish, HealthCheck, HealthMetadata, HealthResult, HealthState, Recheck, Repair,
        replacements::Admission,
    };

    for suspect in [false, true] {
        for fixture in fixtures().await {
            let (db, id) = (&fixture.db, fixture.file.id);
            let patch = patch();
            assert!(
                db.publish_patches((), &fixture.source().await, slice::from_ref(&patch))
                    .await
                    .unwrap()
            );
            let (arr, other_arr) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            let Admission::Allowed { attempt: older, .. } = db
                .begin_waiting_replacement(id, &fixture.file.path, other_arr, "episode", &[1], 1)
                .await
                .unwrap()
            else {
                panic!("earlier waiting attempt must be admitted");
            };
            if !suspect {
                assert!(db.request_repair(id, 1).await.unwrap());
            }
            let (_, mut response) = db.health(id).await.unwrap().unwrap();
            let admission = if suspect {
                // An automatic repair can start at revision zero.
                assert_eq!(response.repair_request, 0);
                response.state = HealthState::Repairing;
                assert!(db.set_health(id, &response, Recheck::None).await.unwrap());
                db.begin_waiting_replacement(id, &fixture.file.path, arr, "episode", &[1], 2)
                    .await
                    .unwrap()
            } else {
                db.begin_replacement(id, &fixture.file.path, arr, "episode", &[1], true, 2)
                    .await
                    .unwrap()
            };
            let Admission::Allowed { attempt, .. } = admission else {
                panic!("first replacement must be admitted");
            };
            if !suspect {
                db.await_download(attempt, Some("queued")).await.unwrap();
            }
            db.evict_patch(patch.id).await.unwrap();
            let observed = if suspect {
                let (meta, generation) = db.item_meta_generation(id).await.unwrap().unwrap();
                Some(HealthMetadata {
                    id: meta,
                    generation,
                    changed: None,
                })
            } else {
                None
            };
            assert!(db.report_playback(id, observed).await.unwrap());
            // Repeating the report must keep the same interrupted request.
            assert!(db.report_playback(id, observed).await.unwrap());
            let (_, reported) = db.health(id).await.unwrap().unwrap();
            assert_eq!(
                (reported.state, reported.recheck),
                (
                    if suspect {
                        HealthState::Suspect
                    } else {
                        HealthState::Unchecked
                    },
                    Recheck::Playback
                )
            );

            response.state = HealthState::Hidden;
            response.hidden_until = Some(123);
            let request = HealthCheck {
                created_at: 3,
                item_id: id,
                path: fixture.file.path.clone(),
                result: HealthResult::Missing,
                repair: Repair::ReplacementRequested,
                message: None,
            };
            let finish = Finish {
                from_repair: true,
                check: Some(&request),
                replaced: Some((attempt, 3)),
                ..Finish::default()
            };
            let accept =
                || db.finish_health(id, &response, response.recheck, Recheck::None, finish);
            assert!(accept().await.unwrap());
            assert!(!accept().await.unwrap());
            // A check started before the reply cannot write the old budget back.
            assert!(
                !db.set_health(id, &reported, reported.recheck)
                    .await
                    .unwrap()
            );
            let mut expected = reported;
            expected.hidden_until = response.hidden_until;
            expected.repair_attempts += 1;
            expected.repair_request += 1;
            assert_eq!(db.health(id).await.unwrap().unwrap().1, expected);
            let queued = |arr, at, key| db.queued_replacement(id, arr, "episode", at, Some(key));
            assert_eq!(
                queued(arr, 3, "QUEUED").await.unwrap(),
                (!suspect).then_some(attempt)
            );
            assert_eq!(queued(arr, 3, "different").await.unwrap(), None);
            assert_eq!(queued(arr, 2, "queued").await.unwrap(), None);
            assert_eq!(queued(other_arr, 3, "queued").await.unwrap(), None);
            assert_eq!(db.waiting_replacement(id, arr).await.unwrap(), None);
            assert_eq!(
                db.hiding_replacement(id, arr, 3).await.unwrap(),
                Some(attempt)
            );
            assert_eq!(
                db.waiting_replacement(id, other_arr).await.unwrap(),
                None,
                "acknowledging closes other unfinished attempts"
            );
            assert_eq!(
                db.hiding_replacement(id, other_arr, 1).await.unwrap(),
                Some(older)
            );
            assert_eq!(db.item_checks(id, 10).await.unwrap(), [request]);
            fixture.close().await;
        }
    }

    // A manual repair after a playback report keeps `recheck_requested = Playback`,
    // yet must refuse the old repair's acknowledgment so it can resume the attempt.
    for fixture in fixtures().await {
        let (db, id) = (&fixture.db, fixture.file.id);
        let patch = patch();
        assert!(
            db.publish_patches((), &fixture.source().await, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        let arr = uuid::Uuid::now_v7();
        assert!(db.request_repair(id, 1).await.unwrap());
        let (_, mut response) = db.health(id).await.unwrap().unwrap();
        let Admission::Allowed { attempt, .. } = db
            .begin_replacement(id, &fixture.file.path, arr, "episode", &[1], true, 2)
            .await
            .unwrap()
        else {
            panic!("first replacement must be admitted");
        };
        db.recheck_missing_repair(patch.id).await.unwrap();
        assert!(db.report_playback(id, None).await.unwrap());
        assert!(db.request_repair(id, 3).await.unwrap());
        let (_, manual) = db.health(id).await.unwrap().unwrap();
        assert_eq!(
            (manual.state, manual.recheck),
            (HealthState::Repairing, Recheck::Playback)
        );

        response.state = HealthState::Hidden;
        let request = HealthCheck {
            created_at: 4,
            item_id: id,
            path: fixture.file.path.clone(),
            result: HealthResult::Missing,
            repair: Repair::ReplacementRequested,
            message: None,
        };
        let finish = Finish {
            from_repair: true,
            check: Some(&request),
            replaced: Some((attempt, 4)),
            ..Finish::default()
        };
        let accept = || db.finish_health(id, &response, response.recheck, Recheck::None, finish);
        assert!(!accept().await.unwrap());
        assert_eq!(db.health(id).await.unwrap().unwrap().1, manual);
        // Another reset makes the file checkable with the same playback flag.
        // The newer manual repair still owns the attempt.
        assert_eq!(db.evict_patch(patch.id).await.unwrap().len(), 1);
        assert!(!accept().await.unwrap());
        assert!(db.report_playback(id, None).await.unwrap());
        assert!(!accept().await.unwrap());
        assert_eq!(db.hiding_replacement(id, arr, 1).await.unwrap(), None);
        assert_eq!(db.item_checks(id, 10).await.unwrap(), []);
        fixture.close().await;
    }
}

/// A patch reset starts a file that needed action over on its own, so the request the
/// user made for it before no longer waits or shows.
#[tokio::test]
async fn a_patch_reset_forgets_the_request_for_a_file_that_needed_action() {
    use infinidysk_db::{Guarded, HealthState, HealthStatus, Recheck, UserAction};
    for fixture in fixtures().await {
        let (db, id) = (&fixture.db, fixture.file.id);
        let source = fixture.source().await;
        let repair = patch();
        assert!(
            db.publish_patches((), &source, slice::from_ref(&repair))
                .await
                .unwrap()
        );
        let requested_then_gave_up = || async {
            let needs_action = || async {
                let (_, current) = db.health(id).await.unwrap().unwrap();
                let status = HealthStatus {
                    state: HealthState::ActionNeeded,
                    ..current
                };
                assert!(db.set_health(id, &status, Recheck::None).await.unwrap());
            };
            needs_action().await;
            assert_eq!(
                db.restart_action_needed(id, Some(UserAction::Recheck))
                    .await
                    .unwrap(),
                Guarded::Applied
            );
            needs_action().await;
            assert_eq!(
                db.action_needed(10, 0).await.unwrap().files[0]
                    .requested
                    .map(|r| r.action),
                Some(UserAction::Recheck)
            );
        };
        requested_then_gave_up().await;
        db.recheck_missing_repair(repair.id).await.unwrap();
        assert_eq!(
            db.health(id).await.unwrap().unwrap().1.state,
            HealthState::Unchecked
        );
        assert_eq!(db.awaiting_user_action().await.unwrap(), 0);
        requested_then_gave_up().await;
        // A check that already read the patch must not clear the eviction recheck.
        let (_, mut late) = db.health(id).await.unwrap().unwrap();
        late.state = HealthState::Healthy;
        assert_eq!(
            db.evict_patch(repair.id).await.unwrap(),
            [(id, fixture.file.path.clone())]
        );
        assert!(!db.set_health(id, &late, Recheck::User).await.unwrap());
        let (_, reset) = db.health(id).await.unwrap().unwrap();
        assert_eq!(
            (reset.state, reset.recheck),
            (HealthState::Unchecked, Recheck::User)
        );
        assert_eq!(db.awaiting_user_action().await.unwrap(), 0);
        fixture.close().await;
    }
}

#[tokio::test]
async fn an_idempotent_publication_retry_keeps_later_defect_evidence() {
    for fixture in fixtures().await {
        let defect = infinidysk_db::Defect {
            offset: 8,
            size: 4,
            seen_at: 50,
            source: 1,
        };
        let id = fixture.file.id;
        let patch = patch();
        fixture
            .db
            .set_structural(id, Some(&defect), true)
            .await
            .unwrap();
        assert!(
            fixture
                .db
                .publish_patches((), &fixture.source().await, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        assert_eq!(fixture.db.media_probe(id).await.unwrap().defect, None);
        // Seen after the first publication; replaying the same patch adds no bytes.
        fixture
            .db
            .set_structural(id, Some(&defect), true)
            .await
            .unwrap();
        assert!(
            fixture
                .db
                .publish_patches((), &fixture.source().await, slice::from_ref(&patch))
                .await
                .unwrap()
        );
        assert_eq!(
            fixture.db.media_probe(id).await.unwrap().defect,
            Some(defect)
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn a_replay_after_an_uncertain_commit_finds_exactly_its_own_publication() {
    for fixture in fixtures().await {
        let source = fixture.source().await;
        let first = patch();
        let publish = |patches: Vec<Patch>, metadata: &'static [u8]| {
            let (db, source) = (fixture.db.clone(), source.clone());
            async move {
                db.publish_repair((), &source, &patches, Some(metadata))
                    .await
            }
        };
        assert!(publish(vec![first.clone()], b"repaired").await.unwrap());
        // The same batch again, as after a COMMIT whose result was lost.
        assert!(
            publish(vec![first.clone()], b"repaired").await.unwrap(),
            "a replay of a committed publication succeeds"
        );
        let mut other = patch();
        other.source.message_id = Some("other@loopback".to_owned());
        assert!(
            !publish(vec![other], b"repaired").await.unwrap(),
            "another batch for the old source is stale"
        );
        assert!(
            !publish(vec![first.clone()], b"other metadata")
                .await
                .unwrap(),
            "other metadata for the old source is stale"
        );
        fixture
            .db
            .update_blob(fixture.meta, b"repaired")
            .await
            .unwrap();
        assert!(
            !publish(vec![first], b"repaired").await.unwrap(),
            "a later metadata write is not this publication"
        );
        fixture.close().await;
    }
}

/// The reply is discarded and the process stops before anything else is saved.
#[tokio::test]
async fn a_publication_settles_its_claim_even_when_the_reply_is_lost() {
    for (patched, refreshed) in [(true, false), (false, true), (true, true)] {
        for mut fixture in fixtures().await {
            let db = &fixture.db;
            let waiting = queue_entry();
            // Articles alone repair a parked import; metadata needs a file.
            let owner = if refreshed {
                Owner::Item(fixture.file.id)
            } else {
                db.enqueue(&waiting, b"nzb").await.unwrap();
                Owner::Queue(waiting.id)
            };
            let id = db.request_par2(owner, false, 1).await.unwrap().unwrap();
            if !refreshed {
                db.retry_job_after_par2(waiting.id, id, i64::MAX, "waiting for repair")
                    .await
                    .unwrap();
            }
            let started = infinidysk_db::now_ms();
            let job = db.claim_par2(started).await.unwrap().unwrap();
            let source = db.repair_source(owner).await.unwrap().unwrap();
            let patches: Vec<_> = patched.then(patch).into_iter().collect();
            let metadata = refreshed
                .then(|| (source.clone(), b"repaired".to_vec()))
                .into_iter()
                .collect();
            let checks = db
                .health(fixture.file.id)
                .await
                .unwrap()
                .unwrap()
                .1
                .repair_request;
            let _ = db
                .publish_replacements(
                    (),
                    &source,
                    &patches,
                    metadata,
                    vec![],
                    Some(settlement(job.claim())),
                )
                .await;
            let mut settled = None;
            for _ in 0..2 {
                fixture.db.close().await;
                fixture.db = Db::connect(&fixture.url).await.unwrap();
                let db = &fixture.db;
                db.resume_par2(infinidysk_db::now_ms()).await.unwrap();
                assert!(
                    db.claim_par2(i64::MAX).await.unwrap().is_none(),
                    "no second attempt"
                );
                // Late writes of the lost attempt.
                db.update_par2_progress(job.claim(), 0, 0, 0).await.unwrap();
                db.finish_par2(job.claim(), 5, "late failure", 0, 0, 0, None, 0)
                    .await
                    .unwrap();
                db.cancel_par2(id, 0).await.unwrap();
                let saved = db.par2_result(owner, false).await.unwrap().unwrap();
                assert_eq!(saved.claim(), job.claim());
                assert_eq!(
                    (saved.state, saved.attempts, saved.outcome),
                    (if patched { 3 } else { 2 }, 1, 0)
                );
                assert_eq!(saved.started_at, None);
                assert_eq!(saved.reason, "hash only");
                assert_eq!(
                    (
                        saved.verified_bytes,
                        saved.transferred_bytes,
                        saved.stored_bytes
                    ),
                    (1, 2, 3)
                );
                assert_eq!((saved.completed_requests, saved.missing_requests), (5, 4));
                assert!(saved.updated_at >= started);
                assert_eq!(saved.duration_ms, saved.updated_at - started);
                assert_eq!(*settled.get_or_insert(saved.updated_at), saved.updated_at);
                assert_eq!(db.repair_files(None).await.unwrap(), patches);
                if refreshed {
                    assert_eq!(db.blob(fixture.meta).await.unwrap().unwrap(), b"repaired");
                    let file = db.health(fixture.file.id).await.unwrap().unwrap().1;
                    assert_eq!(file.repair_request, checks + 1, "one health check");
                } else {
                    let queue = db.queue().await.unwrap();
                    assert_eq!(queue[0].retry_at, None, "the parked import is due");
                }
            }
            fixture.close().await;
        }
    }
}

#[tokio::test]
async fn only_the_running_claim_of_the_same_repair_publishes_and_replays_its_batch() {
    for fixture in fixtures().await {
        let db = &fixture.db;
        let owner = Owner::Item(fixture.file.id);
        let source = fixture.source().await;
        let first = patch();
        let publish = async |source: &Source, patches: &[Patch], claim| {
            let result = Some(settlement(claim));
            db.publish_replacements((), source, patches, vec![], vec![], result)
                .await
                .unwrap()
        };
        // A check never publishes articles.
        db.request_par2(owner, true, 0).await.unwrap().unwrap();
        let check = db.claim_par2(1).await.unwrap().unwrap().claim();
        assert!(!publish(&source, slice::from_ref(&first), check).await);
        db.finish_par2(check, 2, "", 0, 0, 1, None, 0)
            .await
            .unwrap();

        let id = db.request_par2(owner, false, 0).await.unwrap().unwrap();
        let cancelled = db.claim_par2(1).await.unwrap().unwrap().claim();
        db.cancel_par2(id, 1).await.unwrap();
        assert!(!publish(&source, slice::from_ref(&first), cancelled).await);
        db.restart_par2(id, 1).await.unwrap();
        let running = db.claim_par2(1).await.unwrap().unwrap().claim();
        assert!(!publish(&source, slice::from_ref(&first), cancelled).await);

        // This claim repairs another NZB.
        let elsewhere = queue_entry();
        db.enqueue(&elsewhere, b"nzb").await.unwrap();
        let other = db
            .repair_source(Owner::Queue(elsewhere.id))
            .await
            .unwrap()
            .unwrap();
        assert!(!publish(&other, slice::from_ref(&first), running).await);
        assert_eq!(db.repair_files(None).await.unwrap(), []);
        assert_eq!(
            db.par2_result(owner, false).await.unwrap().unwrap().state,
            1
        );

        assert!(publish(&source, slice::from_ref(&first), running).await);
        let checks = db
            .health(fixture.file.id)
            .await
            .unwrap()
            .unwrap()
            .1
            .repair_request;
        assert!(
            publish(&source, slice::from_ref(&first), running).await,
            "exact replay"
        );
        let mixed = [first.clone(), range_patch(10, 20)];
        assert!(!publish(&source, &mixed, running).await);
        assert!(!publish(&source, slice::from_ref(&first), cancelled).await);
        assert_eq!(
            db.repair_files(None).await.unwrap(),
            slice::from_ref(&first)
        );
        assert_eq!(
            db.health(fixture.file.id)
                .await
                .unwrap()
                .unwrap()
                .1
                .repair_request,
            checks,
            "a replay writes nothing"
        );

        // A later claim that published nothing takes no credit for the saved patch.
        db.restart_par2(id, 1).await.unwrap();
        let later = db.claim_par2(1).await.unwrap().unwrap().claim();
        db.finish_par2(later, 2, "", 0, 0, 1, None, 0)
            .await
            .unwrap();
        let saved = db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!((saved.claim(), saved.state), (later, 2));
        assert!(!publish(&source, slice::from_ref(&first), later).await);

        // Another writer's identical metadata must not leave a running claim unsettled.
        db.restart_par2(id, 1).await.unwrap();
        let running = db.claim_par2(1).await.unwrap().unwrap().claim();
        assert!(
            db.publish_repair_metadata(&source, b"same", None)
                .await
                .unwrap()
        );
        let same = vec![(source.clone(), b"same".to_vec())];
        let result = Some(settlement(running));
        assert!(
            !db.publish_replacements((), &source, &[], same, vec![], result)
                .await
                .unwrap()
        );
        fixture.close().await;
    }
}
