//! The known PAR2 set inventory of an NZB generation. PostgreSQL cases run when
//! `INFINIDYSK_TEST_POSTGRES_URL` points at a server whose user may create databases.

use infinidysk_core::{BlobId, ItemId, ItemKind};
use infinidysk_db::{
    Db, Error, Item,
    repair::{Owner, Source},
    repair_bucket::{Binding, Mode, Object},
};
use sqlx::{AssertSqlSafe, PgPool};

const A: [u8; 16] = [1; 16];
const B: [u8; 16] = [2; 16];
const C: [u8; 16] = [3; 16];
const MAX_SETS: u16 = 1024;

struct Fixture {
    db: Db,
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
    let path = std::env::temp_dir().join(format!("infinidysk-inventory-{}.sqlite", ItemId::new()));
    let mut fixtures =
        vec![Fixture::open(format!("sqlite:{}", path.display()), None, Some(path)).await];
    if let Ok(url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") {
        let admin = PgPool::connect(&url).await.expect("test setup");
        let name = format!("infinidysk_inventory_{}", ItemId::new().0.simple());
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

async fn bind(db: &Db) -> Binding {
    db.bind_repair_bucket([0xa; 32], "v1/marker/1", [9; 32], Mode::Active, 1)
        .await
        .expect("test setup")
        .expect("unbound")
}

fn index() -> Object {
    let mut key = "v1/index/0123/".to_owned();
    for _ in 0..32 {
        key.push_str("05");
    }
    Object {
        key,
        sha256: [5; 32],
        encoded_bytes: 9,
    }
}

fn many(from: u16, count: u16) -> Vec<[u8; 16]> {
    (from..from + count)
        .map(|n| {
            let mut set = [0; 16];
            set[..2].copy_from_slice(&n.to_be_bytes());
            set
        })
        .collect()
}

#[tokio::test]
async fn inventory_only_grows_and_stays_apart_from_indexes() {
    for f in fixtures().await {
        let db = &f.db;
        let active = bind(db).await;
        let source = f.source().await;
        let known = || db.set_inventory(source.nzb(), source.generation());
        assert_eq!(known().await.unwrap(), [] as [[u8; 16]; 0], "unknown");
        assert!(
            db.save_bucket_index(&active, &source, A, 4096, &index(), 1)
                .await
                .unwrap()
        );
        assert_eq!(
            known().await.unwrap(),
            [] as [[u8; 16]; 0],
            "an index alone does not make the inventory known"
        );
        assert!(
            db.record_set_inventory(&active, &source, &[C, A, C])
                .await
                .unwrap()
        );
        assert_eq!(known().await.unwrap(), [A, C]);
        assert!(
            db.record_set_inventory(&active, &source, &[B])
                .await
                .unwrap()
        );
        assert_eq!(
            known().await.unwrap(),
            [A, B, C],
            "a pass that misses sets keeps them"
        );
        let indexed = db
            .bucket_sets(source.nzb(), source.generation())
            .await
            .unwrap();
        assert_eq!(indexed.len(), 1, "the inventory adds no index");
        f.close().await;
    }
}

#[tokio::test]
async fn stale_binding_owner_or_generation_records_nothing() {
    for f in fixtures().await {
        let db = &f.db;
        let active = bind(db).await;
        let source = f.source().await;
        let paused = db
            .revise_repair_bucket(&active, Mode::Paused)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !db.record_set_inventory(&active, &source, &[A])
                .await
                .unwrap(),
            "stale revision"
        );
        assert!(
            !db.record_set_inventory(&paused, &source, &[A])
                .await
                .unwrap(),
            "paused"
        );
        let active = db
            .revise_repair_bucket(&paused, Mode::Active)
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.record_set_inventory(&active, &source, &[A])
                .await
                .unwrap()
        );

        db.update_blob(source.nzb(), b"changed nzb").await.unwrap();
        assert!(
            !db.record_set_inventory(&active, &source, &[B])
                .await
                .unwrap(),
            "older generation"
        );
        assert_eq!(
            db.set_inventory(source.nzb(), source.generation())
                .await
                .unwrap(),
            [] as [[u8; 16]; 0],
            "another generation is unknown"
        );
        let current = f.source().await;
        assert!(
            db.record_set_inventory(&active, &current, &[B])
                .await
                .unwrap()
        );
        assert_eq!(
            db.set_inventory(current.nzb(), current.generation())
                .await
                .unwrap(),
            [B]
        );

        db.delete_item(f.file.id).await.unwrap();
        assert!(
            !db.record_set_inventory(&active, &current, &[C])
                .await
                .unwrap(),
            "a removed owner cannot gain an inventory"
        );
        assert_eq!(
            db.set_inventory(current.nzb(), current.generation())
                .await
                .unwrap(),
            [] as [[u8; 16]; 0],
            "deleting the NZB drops its inventory"
        );
        f.close().await;
    }
}

#[tokio::test]
async fn inventory_stays_within_the_set_bound() {
    for f in fixtures().await {
        let db = &f.db;
        let active = bind(db).await;
        let source = f.source().await;
        assert!(matches!(
            db.record_set_inventory(&active, &source, &[]).await,
            Err(Error::BucketReference(_))
        ));
        assert!(matches!(
            db.record_set_inventory(&active, &source, &many(0, MAX_SETS + 1))
                .await,
            Err(Error::RepairBounds(_))
        ));
        let full = many(0, MAX_SETS - 1);
        assert!(
            db.record_set_inventory(&active, &source, &full)
                .await
                .unwrap()
        );
        assert!(matches!(
            db.record_set_inventory(&active, &source, &many(MAX_SETS - 1, 2))
                .await,
            Err(Error::RepairBounds(_))
        ));
        assert_eq!(
            db.set_inventory(source.nzb(), source.generation())
                .await
                .unwrap(),
            full,
            "a rejected pass changes nothing"
        );
        assert!(
            db.record_set_inventory(&active, &source, &many(MAX_SETS - 2, 2))
                .await
                .unwrap(),
            "known sets do not count twice"
        );
        assert_eq!(
            db.set_inventory(source.nzb(), source.generation())
                .await
                .unwrap(),
            many(0, MAX_SETS)
        );
        f.close().await;
    }
}
