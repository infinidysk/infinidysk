//! Paging and dry run of the Fetch recovery data job. PostgreSQL cases run when
//! `INFINIDYSK_TEST_POSTGRES_URL` points at a server whose user may create databases.

use std::fmt::Write as _;

use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{
    Db, Item, QueueEntry,
    repair::Owner,
    repair_bucket::{
        Binding, CollectionEstimate, CollectionPage, Cursor, Mode, Object, Phase, RecoverySaved,
    },
};
use sqlx::{AssertSqlSafe, PgPool};

const A: [u8; 32] = [0xa; 32];
const B: [u8; 32] = [0xb; 32];
const SLICE: u64 = 4096;
const PACKET: u64 = SLICE + 68;

struct Fixture {
    db: Db,
    root: Item,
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
        Self {
            db,
            root,
            postgres,
            path,
        }
    }

    /// A file item imported at `at`, of a new NZB or of `shared`.
    async fn import(&self, name: &str, at: i64, shared: Option<BlobId>) -> (ItemId, BlobId) {
        let mut file = Item::child(&self.root, name, ItemKind::NzbFile).expect("test setup");
        let (nzb, meta) = (shared.unwrap_or_default(), BlobId::new());
        file.nzb_blob = Some(nzb);
        file.meta_blob = Some(meta);
        file.created_at = at;
        let blobs: Vec<(BlobId, &[u8])> = if shared.is_some() {
            vec![(meta, b"meta")]
        } else {
            vec![(nzb, b"nzb"), (meta, b"meta")]
        };
        self.db
            .insert(&[file.clone()], &blobs)
            .await
            .expect("test setup");
        (file.id, nzb)
    }

    async fn page(&self, destination: [u8; 32], cursor: &Cursor, limit: usize) -> CollectionPage {
        self.db
            .collection_page(&destination, cursor, limit)
            .await
            .expect("page")
    }

    /// Records `sets` for the owner's source and indexes `indexed` with `packets` packets.
    async fn collect(
        &self,
        binding: &Binding,
        owner: ItemId,
        sets: &[[u8; 16]],
        indexed: [u8; 16],
        packets: u32,
    ) {
        let source = self
            .db
            .repair_source(Owner::Item(owner))
            .await
            .expect("test setup")
            .expect("owned");
        assert!(
            self.db
                .record_set_inventory(binding, &source, sets)
                .await
                .expect("test setup")
        );
        let index = object("v1/index/", indexed[0]);
        assert!(
            self.db
                .save_bucket_index(binding, &source, indexed, SLICE, &index, 1)
                .await
                .expect("test setup")
        );
        for exponent in 0..packets {
            let packet = object("v1/recovery/", u8::try_from(exponent + 20).expect("small"));
            assert_eq!(
                self.db
                    .save_bucket_recovery(binding, &source, indexed, SLICE, exponent, &packet, 1)
                    .await
                    .expect("test setup"),
                RecoverySaved::Saved
            );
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

async fn fixtures() -> Vec<Fixture> {
    let path = std::env::temp_dir().join(format!("infinidysk-collection-{}.sqlite", ItemId::new()));
    let mut fixtures =
        vec![Fixture::open(format!("sqlite:{}", path.display()), None, Some(path)).await];
    if let Ok(url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let admin = PgPool::connect(&url).await.expect("test setup");
        let name = format!("infinidysk_collection_{}", ItemId::new().0.simple());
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

fn queued(nzb: BlobId) -> QueueEntry {
    QueueEntry {
        id: JobId::new(),
        created_at: 900,
        file_name: "input.nzb".into(),
        job_name: "input".into(),
        category: String::new(),
        priority: 0,
        post_processing: 3,
        nzb_blob: nzb,
        nzb_size: 3,
        total_bytes: 100,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    }
}

fn nzbs(page: &CollectionPage) -> Vec<(BlobId, Phase)> {
    page.candidates.iter().map(|c| (c.nzb, c.phase)).collect()
}

#[tokio::test]
async fn pages_put_new_imports_first_and_resume_the_older_pass() {
    for fx in fixtures().await {
        let (_, old) = fx.import("old.bin", 100, None).await;
        let (_, shared) = fx.import("shared-1.bin", 150, None).await;
        let (newest_owner, _) = fx.import("shared-2.bin", 200, Some(shared)).await;
        let (covered_owner, covered) = fx.import("covered.bin", 250, None).await;
        let (_, recent) = fx.import("recent.bin", 300, None).await;
        fx.db
            .enqueue(&queued(BlobId::new()), b"nzb")
            .await
            .expect("test setup");
        let binding = fx
            .db
            .bind_repair_bucket(A, "v1/marker/1", [9; 32], Mode::Active, 1)
            .await
            .expect("test setup")
            .expect("unbound");
        fx.collect(&binding, covered_owner, &[[1; 16]], [1; 16], 16)
            .await;

        // A fresh cursor walks down from the newest source. A shared NZB is one source,
        // owned by its newest file; queue jobs and covered sources are left out.
        let mut cursor = Cursor::default();
        let page = fx.page(A, &cursor, 2).await;
        assert_eq!(
            nzbs(&page),
            [(recent, Phase::Older), (shared, Phase::Older)]
        );
        assert!(!page.older_end);
        assert_eq!(page.candidates[1].owner, Owner::Item(newest_owner));
        assert_eq!(page.candidates[1].imported_at, 200);
        // Coverage belongs to one destination.
        assert_eq!(
            nzbs(&fx.page(B, &cursor, 10).await),
            [
                (recent, Phase::Older),
                (covered, Phase::Older),
                (shared, Phase::Older),
                (old, Phase::Older)
            ]
        );

        // Only the caller moves the cursor; it survives as text and its rows going away.
        for candidate in &page.candidates {
            cursor.advance(candidate);
        }
        assert_eq!(
            fx.page(A, &Cursor::default(), 1).await.candidates[0].nzb,
            recent
        );
        let mut cursor: Cursor = cursor.to_string().parse().expect("round trip");
        for name in ["shared-1.bin", "shared-2.bin"] {
            let item = fx
                .db
                .item_by_path(&format!("/content/{name}"))
                .await
                .expect("test setup")
                .expect("present");
            fx.db.delete_item(item.id).await.expect("test setup");
        }
        let (_, fresh) = fx.import("fresh.bin", 400, None).await;
        let page = fx.page(A, &cursor, 10).await;
        assert_eq!(nzbs(&page), [(fresh, Phase::New), (old, Phase::Older)]);
        assert!(page.older_end);
        for candidate in &page.candidates {
            cursor.advance(candidate);
        }
        let page = fx.page(A, &cursor, 10).await;
        assert!(page.candidates.is_empty() && page.older_end);

        // A new pass starts at the newest finished source.
        cursor.rewind();
        assert_eq!(
            nzbs(&fx.page(A, &cursor, 10).await),
            [
                (fresh, Phase::Older),
                (recent, Phase::Older),
                (old, Phase::Older)
            ]
        );
        fx.close().await;
    }
}

#[tokio::test]
async fn dry_run_counts_what_each_destination_still_needs() {
    for fx in fixtures().await {
        let binding = fx
            .db
            .bind_repair_bucket(A, "v1/marker/1", [9; 32], Mode::Active, 1)
            .await
            .expect("test setup")
            .expect("unbound");
        fx.import("unknown.bin", 100, None).await;
        let (covered, _) = fx.import("covered.bin", 200, None).await;
        let (partial, _) = fx.import("partial.bin", 300, None).await;
        fx.db
            .enqueue(&queued(BlobId::new()), b"nzb")
            .await
            .expect("test setup");
        fx.collect(&binding, covered, &[[1; 16]], [1; 16], 16).await;
        fx.collect(&binding, partial, &[[2; 16], [3; 16]], [2; 16], 3)
            .await;

        let here = fx.db.collection_estimate(&A).await.expect("estimate");
        assert_eq!(
            here,
            CollectionEstimate {
                sources: 3,
                covered_sources: 1,
                unknown_inventory_sources: 1,
                sets: 3,
                complete_sets: 1,
                unindexed_sets: 1,
                packets: 13,
                packet_bytes: 13 * PACKET,
                unsized_sets: 1,
                unsized_packets: 16,
            }
        );
        // Elsewhere every index is missing and no packet counts; slice sizes stay known.
        let elsewhere = fx.db.collection_estimate(&B).await.expect("estimate");
        assert_eq!(
            elsewhere,
            CollectionEstimate {
                sources: 3,
                covered_sources: 0,
                unknown_inventory_sources: 1,
                sets: 3,
                complete_sets: 0,
                unindexed_sets: 3,
                packets: 32,
                packet_bytes: 32 * PACKET,
                unsized_sets: 1,
                unsized_packets: 16,
            }
        );
        fx.close().await;
    }
}
