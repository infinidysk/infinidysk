//! The real repair worker on a source whose posted PAR2 articles have expired, with the
//! set index and recovery packets this install saved in the loopback bucket.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, NzbFile, Segment, Segments, blob};
use infinidysk_db::Item;
use infinidysk_db::repair::Owner;
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_testkit::{LoopbackServer, post};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::super::collect;
use super::activation::{ON, activate, connector, off, save};
use super::{lock, server};
use crate::config::Par2Bucket;
use crate::repair::tests::{Fixture, posted};
use crate::repair::{Publisher, install_with, worker};

const INDEX: &[u8] = include_bytes!("../../../../tests/fixtures/repair.par2");
const VOLUME: &[u8] = include_bytes!("../../../../tests/fixtures/repair.vol0+3.par2");

fn connect(nntp: &LoopbackServer) -> Arc<Client> {
    let pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            nntp.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(3),
        )
        .unwrap(),
        PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(32),
    )
    .unwrap();
    Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]))
}

/// Article 3 is missing. When the provider still has parity, repair should
/// copy the packets it used. Otherwise only a previous collection can help.
async fn repair(provider_parity: bool) {
    let f = Fixture::new().await;
    let a = post("parity-a", "a.bin", &posted(100_000), 7000);
    let b = post("parity-b", "b.bin", &posted(8192), 3000);
    let index = post("parity-p", "proof.par2", INDEX, 7000);
    let volume = post("parity-v", "proof.vol0+3.par2", VOLUME, 7000);
    let mut xml = "<nzb>".to_owned();
    for (name, articles) in [
        ("a.mkv", &a),
        ("b.bin", &b),
        ("proof.par2", &index),
        ("proof.vol0+3.par2", &volume),
    ] {
        write!(xml, "<file subject=\"{name}\"><segments>").unwrap();
        for (i, article) in articles.iter().enumerate() {
            write!(
                xml,
                "<segment bytes=\"1\" number=\"{}\">{}</segment>",
                i + 1,
                article.message_id
            )
            .unwrap();
        }
        xml.push_str("</segments></file>");
    }
    xml.push_str("</nzb>");
    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&parent, "expired-parity.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    item.size = Some(100_000);
    let metadata = blob::encode_meta(&FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: a
                .iter()
                .enumerate()
                .map(|(i, article)| Segment {
                    id: article.message_id.clone(),
                    size: u32::try_from((100_000 - i * 7000).min(7000)).unwrap(),
                    number: None,
                    fallbacks: vec![],
                })
                .collect(),
            sizes_trusted: true,
            missing: vec![3],
            corrupt: vec![],
        },
        proof: None,
    }))
    .unwrap();
    f.db.insert(
        &[item.clone()],
        &[
            (nzb, &blob::encode_nzb(xml.as_bytes()).unwrap()),
            (meta, &metadata),
        ],
    )
    .await
    .unwrap();
    let missing = a[3].message_id.clone();
    let parity = if provider_parity {
        [index.clone(), volume.clone()].concat()
    } else {
        Vec::new()
    };
    let nntp = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3).then_some(article))
            .chain(b)
            .chain(parity),
    )
    .await
    .unwrap();
    let client = connect(&nntp);

    // The bucket experiment and PAR2 repair on, through the runtime's own session.
    let bucket = server().await;
    let shutdown = CancellationToken::new();
    let repairs = install_with(
        &client,
        f.db.clone(),
        f.root.join("repairs"),
        connector(&bucket),
        ON,
    );
    repairs.bucket().start(&off(&bucket), shutdown.clone());
    activate(&bucket, repairs.bucket()).await;
    let saving = Par2Bucket {
        save_recovery: true,
        ..bucket.settings()
    };
    save(
        repairs.bucket(),
        &bucket.settings(),
        &saving,
        uuid::Uuid::new_v4(),
    )
    .await
    .unwrap_or_else(|_| panic!("save recovery data"));
    let session = repairs.bucket_session().unwrap();
    assert!(session.save_recovery);
    let source =
        f.db.repair_source(Owner::Item(item.id))
            .await
            .unwrap()
            .unwrap();

    if !provider_parity {
        // Collection saw the original articles. This client and server go away
        // before repair starts, so even a cached provider connection cannot help.
        let original = LoopbackServer::start(index.into_iter().chain(volume))
            .await
            .unwrap();
        let allowance = Arc::new(infinidysk_nntp::RunBudget::new(100_000_000));
        let saved = collect::source(
            &f.db,
            &connect(&original),
            &session,
            &source,
            &allowance,
            &shutdown,
        )
        .await
        .unwrap_or_else(|_| panic!("collection failed"));
        assert_eq!((saved.indexes, saved.packets), (1, 3));
        assert!(allowance.spent() > 0 && allowance.spent() < 100_000_000);
        // A catalog entry cannot stand in for the missing index. Collection
        // can restore it while the provider still has the original posting.
        let key = bucket
            .fake
            .keys()
            .into_iter()
            .find(|k| k.contains("/v1/index/"))
            .unwrap();
        let bytes = lock(&bucket.fake.objects).remove(&key).unwrap();
        let restored = collect::source(
            &f.db,
            &connect(&original),
            &session,
            &source,
            &allowance,
            &shutdown,
        )
        .await
        .unwrap_or_else(|_| panic!("index recovery failed"));
        assert_eq!((restored.indexes, restored.packets), (1, 0));
        assert_eq!(lock(&bucket.fake.objects)[&key], bytes);
        assert!(f.db.par2_jobs().await.unwrap().is_empty());
    }

    let vfs = Arc::new(
        infinidysk_vfs::Vfs::new(
            f.db.clone(),
            Arc::clone(&client),
            infinidysk_stream::Budget::new(1_000_000),
            0,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_settings_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health =
        infinidysk_health::Health::new(f.db.clone(), Arc::clone(&client), arr, settings).unwrap();
    f.db.request_par2(Owner::Item(item.id), false, 0)
        .await
        .unwrap()
        .unwrap();
    let job = f.db.claim_par2(1).await.unwrap().unwrap();
    let outcome = repairs
        .perform(
            &client,
            &publisher,
            &health,
            &job,
            &CancellationToken::new(),
            &worker::Progress::default(),
        )
        .await;
    assert!(
        matches!(outcome, Ok(worker::Outcome::Repaired { hash_only: false })),
        "{outcome:?}"
    );

    // The optional writer starts after publication. Its first confirmed
    // recovery packet proves it stored and checked the matching index, too.
    let set = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let saved = f.db.bucket_sets(nzb, source.generation()).await.unwrap();
            if let [saved] = &saved[..]
                && !saved.recovery.is_empty()
            {
                break saved.set;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        f.db.set_inventory(nzb, source.generation()).await.unwrap(),
        [set]
    );

    // Published: the file is whole and proven, and the article reads back exactly.
    let FileMeta::Nzb(file) = blob::decode_meta(&f.db.blob(meta).await.unwrap().unwrap()).unwrap()
    else {
        panic!("plain file")
    };
    assert_eq!(file.proof.unwrap().set_id, Some(set));
    assert_eq!(file.segments.missing, [] as [u32; 0]);
    let patch = f.db.article_repairs(&missing).await.unwrap().pop().unwrap();
    assert_eq!(patch.source.set, set);
    assert_eq!(
        repairs
            .store(1_000_000)
            .unwrap()
            .read(&patch)
            .unwrap()
            .data
            .as_ref(),
        &posted(100_000)[21_000..28_000]
    );
    shutdown.cancel();
    drop((session, publisher, health, repairs, client));
    f.close().await;
}

#[tokio::test]
async fn expired_posted_parity_repairs_from_the_saved_index_and_recovery_packets() {
    repair(false).await;
}

#[tokio::test]
async fn repair_copies_verified_parity_without_a_collection_job() {
    repair(true).await;
}
