mod integrity;

use infinidysk_core::{
    BlobId, ByteRange, FileMeta, FilePart, ItemId, ItemKind, MultipartFile, Par2Proof, PatchId,
    Segment, Segments, blob,
    repair::{Patch, Source as Posted},
};
use infinidysk_db::{
    Item,
    repair::{Owner, Source},
};
use infinidysk_nntp::Workload;
use sha2::{Digest, Sha256};

use super::*;

pub(super) const DATA: &[u8] = b"repaired article";

/// The deterministic source bytes `tests/fixtures/repair.par2` and its volume protect:
/// `a.bin` is 100,000 bytes, `b.bin` 8192.
pub(super) fn posted(length: usize) -> Vec<u8> {
    let mut data = (0..length)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect::<Vec<_>>();
    if length == 100_000 {
        data[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    }
    data
}

#[tokio::test]
async fn invalid_descriptor_schedules_a_recheck_without_stopping_startup() {
    use sqlx::Connection as _;
    let fixture = Fixture::new().await;
    fixture.publish().await;
    let mut connection =
        sqlx::SqliteConnection::connect(&crate::app::sqlite_url(&fixture.root.join("data.sqlite")))
            .await
            .unwrap();
    sqlx::query("UPDATE repair_patches SET descriptor = zeroblob(length(descriptor))")
        .execute(&mut connection)
        .await
        .unwrap();
    let client = Client::new([]);
    let repairs = install(&client, fixture.db.clone(), fixture.root.join("repairs"));
    repairs.restore_embedded().await.unwrap();
    let item = fixture
        .db
        .item_by_path("/content/source.bin")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture
            .db
            .health(item.id)
            .await
            .unwrap()
            .unwrap()
            .1
            .next_check,
        Some(0)
    );
    connection.close().await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn missing_claim_coverage_rolls_back_metadata_and_articles() {
    use sqlx::Connection as _;
    let fixture = Fixture::new().await;
    let item = fixture
        .db
        .item_by_path("/content/source.bin")
        .await
        .unwrap()
        .unwrap();
    fixture
        .db
        .request_par2(Owner::Item(item.id), false, 10)
        .await
        .unwrap()
        .unwrap();
    let job = fixture.db.claim_par2(11).await.unwrap().unwrap();
    let mut connection =
        sqlx::SqliteConnection::connect(&crate::app::sqlite_url(&fixture.root.join("data.sqlite")))
            .await
            .unwrap();
    sqlx::query("DELETE FROM repair_coverage")
        .execute(&mut connection)
        .await
        .unwrap();
    let published = fixture
        .db
        .publish_replacements(
            (),
            &fixture.source,
            std::slice::from_ref(&fixture.patch),
            vec![(fixture.source.clone(), b"changed".to_vec())],
            Vec::new(),
            Some(infinidysk_db::repair_jobs::Settlement {
                claim: job.claim(),
                reason: "",
                verified: 0,
                transferred: 0,
                stored: 0,
                completed_requests: 0,
                missing_requests: 0,
            }),
        )
        .await
        .unwrap();
    assert!(!published);
    assert_eq!(fixture.db.repair_files(None).await.unwrap(), []);
    assert_eq!(
        fixture
            .db
            .repair_source(Owner::Item(item.id))
            .await
            .unwrap()
            .as_ref(),
        Some(&fixture.source)
    );
    connection.close().await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn ready_jobs_do_not_wait_for_the_idle_poll_between_attempts() {
    use tokio::sync::watch;
    let f = Fixture::new().await;
    let client = Arc::new(infinidysk_nntp::Client::new([]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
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
    let (_health_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health = Arc::new(
        infinidysk_health::Health::new(f.db.clone(), client.clone(), arr, settings).unwrap(),
    );
    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    for n in 0..2 {
        let mut item =
            Item::child(&parent, &format!("pending-{n}.bin"), ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        item.meta_blob = Some(meta);
        let data = blob::encode_meta(&FileMeta::Nzb(infinidysk_core::NzbFile {
            segments: Segments {
                items: vec![],
                sizes_trusted: true,
                missing: vec![],
                corrupt: vec![],
            },
            proof: None,
        }))
        .unwrap();
        f.db.insert(&[item.clone()], &[(meta, &data)])
            .await
            .unwrap();
        assert!(
            f.db.request_par2(Owner::Item(item.id), true, infinidysk_db::now_ms())
                .await
                .unwrap()
                .is_some(),
            "each file queues its own check"
        );
    }
    assert_eq!(f.db.par2_pending().await.unwrap(), 2);
    let stop = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(repairs.run(client, publisher, health, stop.clone()));
    let drained = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while f.db.par2_pending().await.unwrap() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    stop.cancel();
    task.await.unwrap();
    assert!(
        drained.is_ok(),
        "queued work should start immediately after the previous job finishes"
    );
    f.close().await;
}

#[tokio::test]
async fn shutdown_defers_a_claimed_check_without_consuming_a_retry() {
    use tokio::sync::watch;
    let f = Fixture::new().await;
    let client = Arc::new(infinidysk_nntp::Client::new([]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let vfs = Arc::new(
        infinidysk_vfs::Vfs::new(
            f.db.clone(),
            client.clone(),
            infinidysk_stream::Budget::new(1_000_000),
            0,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let publisher = Publisher::new(repairs.clone(), vfs).unwrap();
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_health_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health = Arc::new(
        infinidysk_health::Health::new(f.db.clone(), client.clone(), arr, settings).unwrap(),
    );
    let root = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&root, "interrupted.bin", ItemKind::NzbFile).unwrap();
    let meta = BlobId::new();
    item.meta_blob = Some(meta);
    let raw = blob::encode_meta(&FileMeta::Nzb(infinidysk_core::NzbFile {
        segments: Segments::default(),
        proof: None,
    }))
    .unwrap();
    f.db.insert(&[item.clone()], &[(meta, &raw)]).await.unwrap();
    let id =
        f.db.request_par2(Owner::Item(item.id), true, 0)
            .await
            .unwrap()
            .unwrap();
    let paused = f.db.pause_writes().await;
    let stop = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(repairs.run(client, publisher, health, stop.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while f
            .db
            .par2_result(Owner::Item(item.id), true)
            .await
            .unwrap()
            .unwrap()
            .state
            != 1
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    drop(paused);
    task.await.unwrap();
    let saved =
        f.db.par2_jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|job| job.id == id)
            .unwrap();
    assert_eq!(saved.state, 4);
    assert_eq!(
        saved.attempts, 0,
        "application shutdown must not consume a provider retry"
    );
    f.close().await;
}

#[tokio::test]
async fn raising_capacity_reuses_the_store_lease_without_retaining_the_old_limit() {
    let f = Fixture::new().await;
    let client = infinidysk_nntp::Client::new(vec![]);
    let repairs = install(&client, f.db.clone(), f.root.join("capacity"));
    let small = repairs.store(1).unwrap();
    assert!(small.write(&f.patch, DATA, || false).is_err());
    let raised = repairs.store(1_000_000).unwrap();
    let receipt = raised.write(&f.patch, DATA, || false).unwrap();
    assert_eq!(raised.read(&f.patch).unwrap().data.as_ref(), DATA);
    assert!(small.used_bytes().unwrap() > 1);
    drop(receipt);
    drop(raised);
    drop(small);
    drop(repairs);
    f.close().await;
}

#[tokio::test]
async fn durable_worker_recovers_a_missing_article_and_upgrades_existing_proofs() {
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{LoopbackServer, post};
    use std::fmt::Write as _;
    use std::time::Duration;
    use tokio::sync::watch;
    let f = Fixture::new().await;
    let data = posted;
    let a = post("worker-a", "a.bin", &data(100_000), 7000);
    let b = post("worker-b", "b.bin", &data(8192), 3000);
    // Independent par2cmdline packets protect these deterministic source bytes.
    let index = post(
        "worker-p",
        "proof.par2",
        include_bytes!("../../tests/fixtures/repair.par2"),
        7000,
    );
    let volume = post(
        "worker-v",
        "proof.vol0+3.par2",
        include_bytes!("../../tests/fixtures/repair.vol0+3.par2"),
        7000,
    );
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
    let mut item = Item::child(&parent, "existing.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    item.size = Some(100_000);
    let metadata = blob::encode_meta(&FileMeta::Nzb(infinidysk_core::NzbFile {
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
    let missing_article = a[3].message_id.clone();
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3).then_some(article))
            .chain(b)
            .chain(index)
            .chain(volume),
    )
    .await
    .unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(32),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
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
    let publisher = Publisher::new(Arc::clone(&repairs), Arc::clone(&vfs)).unwrap();
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_settings_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health =
        infinidysk_health::Health::new(f.db.clone(), Arc::clone(&client), arr, settings).unwrap();
    let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
    queue.enable_par2();
    queue.update_rules(|rules| rules.check_percent = 100);
    let importing = queue
        .enqueue(
            &infinidysk_queue::Submission {
                file_name: "input.nzb",
                category: "test",
                priority: 0,
                post_processing: 0,
            },
            xml.as_bytes(),
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    assert!(f.db.history_entry(importing).await.unwrap().is_none());
    assert_eq!(
        f.db.par2_result(Owner::Queue(importing), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        0
    );
    let repair_job = f.db.claim_par2(i64::MAX).await.unwrap().unwrap();
    let mut limited = worker::Progress::default();
    limited.memory = 16_000_000;
    let error = repairs
        .perform(
            &client,
            &publisher,
            &health,
            &repair_job,
            &tokio_util::sync::CancellationToken::new(),
            &limited,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("memory"), "{error}");
    assert_eq!(f.db.article_repairs(&missing_article).await.unwrap(), []);
    let (state, ..) = settle(
        repairs
            .perform(
                &client,
                &publisher,
                &health,
                &repair_job,
                &tokio_util::sync::CancellationToken::new(),
                &worker::Progress::default(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(state, 3);
    // The worker saved its own result with the patch; nothing else completes this claim.
    let saved =
        f.db.par2_result(Owner::Queue(importing), false)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(saved.claim(), repair_job.claim());
    // Rebuilding 21000..28000 recovers the 4096-byte slices over 20480..28672, which touch
    // three posted articles of 7000 bytes.
    assert_eq!((saved.state, saved.stored_bytes), (3, 3 * 7_000));
    assert!(saved.verified_bytes > 0);
    assert!(saved.transferred_bytes > 0);
    assert!(saved.completed_requests > 0);
    assert!(queue.process_next().await);
    let imported = f.db.history_entry(importing).await.unwrap().unwrap();
    assert_eq!(
        imported.status,
        infinidysk_db::JobStatus::Completed,
        "{:?}",
        imported.fail_message
    );
    f.db.request_par2(Owner::Item(item.id), false, 0)
        .await
        .unwrap()
        .unwrap();
    let job = f.db.claim_par2(1).await.unwrap().unwrap();
    let mut sibling = Item::child(&parent, "same-source.bin", ItemKind::NzbFile).unwrap();
    let sibling_meta = BlobId::new();
    sibling.nzb_blob = Some(nzb);
    sibling.meta_blob = Some(sibling_meta);
    sibling.size = item.size;
    f.db.insert(&[sibling.clone()], &[(sibling_meta, &metadata)])
        .await
        .unwrap();
    f.db.request_par2(Owner::Item(sibling.id), true, infinidysk_db::now_ms() - 1)
        .await
        .unwrap();
    let (state, ..) = settle(
        repairs
            .perform(
                &client,
                &publisher,
                &health,
                &job,
                &tokio_util::sync::CancellationToken::new(),
                &worker::Progress::default(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(state, 2);
    let FileMeta::Nzb(file) = blob::decode_meta(&f.db.blob(meta).await.unwrap().unwrap()).unwrap()
    else {
        panic!("plain file")
    };
    assert!(file.proof.unwrap().set_id.is_some());
    assert_eq!(file.segments.missing, [] as [u32; 0]);
    let patch =
        f.db.article_repairs(&file.segments.items[3].id)
            .await
            .unwrap()
            .pop()
            .unwrap();
    assert_eq!(
        repairs
            .store(1_000_000)
            .unwrap()
            .read(&patch)
            .unwrap()
            .data
            .as_ref(),
        &data(100_000)[21_000..28_000]
    );
    // The sibling added after the claim needs a fresh pass.
    let saved =
        f.db.par2_result(Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(saved.claim(), job.claim());
    assert_eq!((saved.state, saved.attempts), (4, 1));
    let other_owner =
        f.db.par2_owner(BlobId(repair_job.nzb_blob.unwrap()))
            .await
            .unwrap()
            .unwrap();
    let other =
        f.db.request_par2(other_owner, false, 0)
            .await
            .unwrap()
            .unwrap();
    f.db.restart_par2(other, 0).await.unwrap();
    let interleaved =
        f.db.claim_par2(infinidysk_db::now_ms())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(interleaved.id, other);
    let (state, reason, retry, outcome) = settle(
        repairs
            .perform(
                &client,
                &publisher,
                &health,
                &interleaved,
                &tokio_util::sync::CancellationToken::new(),
                &worker::Progress::default(),
            )
            .await
            .unwrap(),
    );
    f.db.finish_par2(
        interleaved.claim(),
        state,
        &reason,
        0,
        0,
        infinidysk_db::now_ms(),
        retry,
        outcome,
    )
    .await
    .unwrap();
    let alias_job =
        f.db.claim_par2(infinidysk_db::now_ms())
            .await
            .unwrap()
            .unwrap();
    let before = server.body_commands();
    let (state, reason, retry, outcome) = settle(
        repairs
            .perform(
                &client,
                &publisher,
                &health,
                &alias_job,
                &tokio_util::sync::CancellationToken::new(),
                &worker::Progress::default(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(state, 2);
    assert!(reason.contains("Articles are available"), "{reason}");
    assert!(
        server.body_commands() <= before + 3,
        "a manual availability check reads only spot checks"
    );
    f.db.finish_par2(
        alias_job.claim(),
        state,
        &reason,
        0,
        0,
        infinidysk_db::now_ms(),
        retry,
        outcome,
    )
    .await
    .unwrap();
    let mut uncovered = Item::child(&parent, "uncovered.bin", ItemKind::NzbFile).unwrap();
    let uncovered_meta = BlobId::new();
    uncovered.nzb_blob = Some(nzb);
    uncovered.meta_blob = Some(uncovered_meta);
    uncovered.size = Some(7000);
    let raw = blob::encode_meta(&FileMeta::Nzb(infinidysk_core::NzbFile {
        segments: Segments {
            items: vec![Segment {
                id: "uncovered@loopback".into(),
                size: 7000,
                number: None,
                fallbacks: vec![],
            }],
            sizes_trusted: true,
            missing: vec![],
            corrupt: vec![],
        },
        proof: None,
    }))
    .unwrap();
    f.db.insert(&[uncovered.clone()], &[(uncovered_meta, &raw)])
        .await
        .unwrap();
    let whole =
        f.db.request_par2(Owner::Item(item.id), false, 0)
            .await
            .unwrap()
            .unwrap();
    f.db.restart_par2(whole, 0).await.unwrap();
    let whole_job =
        f.db.claim_par2(infinidysk_db::now_ms())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(whole_job.id, whole);
    let error = repairs
        .perform(
            &client,
            &publisher,
            &health,
            &whole_job,
            &tokio_util::sync::CancellationToken::new(),
            &worker::Progress::default(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("every file in this release"),
        "a sibling's proof cannot verify an uncovered file: {error:#}"
    );
    let (state, reason, retry, outcome) = settle(worker::Outcome::Unavailable(error.to_string()));
    f.db.finish_par2(
        whole_job.claim(),
        state,
        &reason,
        0,
        0,
        infinidysk_db::now_ms(),
        retry,
        outcome,
    )
    .await
    .unwrap();
    assert_ne!(
        f.db.par2_result(Owner::Item(uncovered.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        2,
        "the uncovered file is not reported verified"
    );
    // Each stalled BODY costs a 3 s request timeout, so an attempt that ignores
    // cancellation keeps the lane for well over the wait below.
    let stalled = &file.segments.items[0].id;
    server.stall_article(stalled, 8, Duration::from_secs(10));
    let verification =
        f.db.request_par2(Owner::Item(item.id), true, infinidysk_db::now_ms())
            .await
            .unwrap()
            .unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let running = tokio::spawn(Arc::clone(&repairs).run(
        Arc::clone(&client),
        publisher,
        Arc::new(health),
        stop.clone(),
    ));
    let shown = async || {
        let status = api::par2_status(&repairs, &vfs, item.id.0)
            .await
            .ok()
            .unwrap();
        serde_json::to_value(status).unwrap()["verification"].take()
    };
    let current = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let current = shown().await;
            if current["checked_articles"].as_i64() > Some(0) {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("article progress is saved before completion");
    assert_eq!(current["state"], "running");
    assert_eq!(current["phase"], "Checking article availability");
    assert!(
        current["progress"].is_null(),
        "an availability check has no repair step to count"
    );
    assert_eq!(current["reason"], "", "the live phase is not saved");
    // The worker must not poll between the cancel and the restart.
    let gate = repairs.poll_gate.lock().await;
    let mut other =
        f.db.par2_result(Owner::Item(item.id), true)
            .await
            .unwrap()
            .unwrap();
    other.claim_generation += 1;
    let view = serde_json::to_value(api::job_status(&repairs, &vfs, other)).unwrap();
    assert_eq!(view["state"], "running");
    assert!(
        view["phase"].is_null(),
        "another claim never shows this attempt's phase"
    );
    f.db.cancel_par2(verification, infinidysk_db::now_ms())
        .await
        .unwrap();
    let running_claim =
        f.db.par2_jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|job| job.id == verification)
            .unwrap()
            .claim();
    let cancelled = shown().await;
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled["phase"].is_null(), "a cancelled job has no phase");
    // A restart before the worker polls requeues the job; this attempt still stops.
    f.db.restart_par2(verification, infinidysk_db::now_ms())
        .await
        .unwrap();
    assert!(f.db.par2_cancelled(running_claim).await.unwrap());
    let restarted = shown().await;
    assert_eq!(restarted["state"], "queued");
    assert!(
        restarted["phase"].is_null(),
        "the stopping attempt's phase does not move to the new request"
    );
    let claim = async || {
        f.db.par2_jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|job| job.id == verification)
            .unwrap()
            .claim()
    };
    let requeued = claim().await;
    drop(gate);
    // One verify lane: any later claim proves the old attempt returned.
    tokio::time::timeout(Duration::from_secs(6), async {
        while claim().await == requeued {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the cancelled attempt stops at its next poll and frees its lane");
    server.stall_article(stalled, 0, Duration::ZERO);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let current =
                f.db.par2_result(Owner::Item(item.id), true)
                    .await
                    .unwrap()
                    .unwrap();
            if current.state == 2 {
                assert!(current.checked_articles > 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a restarted check runs again");
    stop.cancel();
    running.await.unwrap();
    drop(vfs);
    drop(repairs);
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn metadata_publication_retires_readers_and_rejects_a_stale_source() {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    let f = Fixture::new().await;
    f.publish().await;
    let (repairs, vfs, mut reader) = delivery(&f).await;
    let mut data = vec![0; DATA.len()];
    reader.read_exact(&mut data).await.unwrap();
    assert_eq!(data, DATA);
    let publisher = Publisher::new(repairs, vfs).unwrap();
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let meta = item.meta_blob.unwrap();
    let raw = f.db.blob(meta).await.unwrap().unwrap();
    // Name an article with no stored repair: an open reader that follows this metadata
    // reads the gap filler instead of the repaired bytes.
    let mut renamed = blob::decode_meta_limited(&raw, 16_000_000).unwrap();
    let FileMeta::Multipart(file) = &mut renamed else {
        panic!("fixture is multipart");
    };
    file.parts[0].segments.items[0].id = "renamed@loopback".into();
    let renamed = blob::encode_meta(&renamed).unwrap();
    assert!(
        publisher
            .publish(
                f.source.clone(),
                Vec::new(),
                Some(renamed.clone()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap()
    );
    reader.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    reader.read_exact(&mut data).await.unwrap();
    assert_eq!(
        data,
        vec![0; DATA.len()],
        "the open reader follows the published metadata"
    );
    f.db.update_blob(meta, &raw).await.unwrap();
    assert!(
        !publisher
            .publish(
                f.source.clone(),
                Vec::new(),
                Some(renamed),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap()
    );
    drop(reader);
    f.close().await;
}

#[tokio::test]
async fn cleanup_preserves_owned_repairs_then_removes_unowned_bytes_without_breaking_buffers() {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    let f = Fixture::new().await;
    f.publish().await;
    let (repairs, vfs, mut reader) = delivery(&f).await;
    let stopped = tokio_util::sync::CancellationToken::new();
    assert_eq!(repairs.cleanup(&vfs, &stopped).await.unwrap(), 0);
    let mut bytes = vec![0; DATA.len()];
    reader.read_exact(&mut bytes).await.unwrap();
    assert_eq!(bytes, DATA);
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    f.db.delete_item(item.id).await.unwrap();
    assert_eq!(repairs.cleanup(&vfs, &stopped).await.unwrap(), 0);
    bytes.fill(0);
    reader.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    reader.read_exact(&mut bytes).await.unwrap();
    assert_eq!(bytes, DATA, "the open handle still delivers the repair");
    drop(reader);
    let rollback = f.root.join(crate::database::PRE_POSTGRES);
    std::fs::write(&rollback, b"retained SQLite copy").unwrap();
    assert_eq!(repairs.cleanup(&vfs, &stopped).await.unwrap(), 0);
    std::fs::remove_file(rollback).unwrap();
    assert_eq!(repairs.cleanup(&vfs, &stopped).await.unwrap(), 1);
    assert_eq!(repairs.store(u64::MAX).unwrap().used_bytes().unwrap(), 0);
    drop(vfs);
    drop(repairs);
    f.close().await;
}

#[tokio::test]
async fn database_backup_embeds_verified_patches_and_restores_without_the_original_store() {
    use sqlx::Connection as _;
    let f = Fixture::new().await;
    f.publish().await;
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    // URL metacharacters in the directory must not change which file is opened.
    let dir = f.root.join("backup?dir%41");
    std::fs::create_dir(&dir).unwrap();
    let backup = dir.join("backup.sqlite");
    repairs
        .backup_into(&backup, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert!(
        infinidysk_db::check_file(&backup, || false)
            .await
            .unwrap()
            .failure()
            .is_none()
    );
    let corrupt = f.root.join("corrupt.sqlite");
    std::fs::copy(&backup, &corrupt).unwrap();
    let mut conn = sqlx::SqliteConnection::connect(&crate::app::sqlite_url(&corrupt))
        .await
        .unwrap();
    sqlx::query("UPDATE repair_patches SET backup_payload = zeroblob(length(backup_payload))")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    assert!(
        infinidysk_db::check_file(&corrupt, || false)
            .await
            .unwrap()
            .failure()
            .is_some()
    );
    drop(repairs);
    drop(client);
    std::fs::remove_dir_all(f.root.join("repairs")).unwrap();
    let restored = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, restored.clone(), f.root.join("repairs"));
    repairs.restore_embedded().await.unwrap();
    assert_eq!(
        client
            .repaired("repair@loopback", None)
            .await
            .unwrap()
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    drop(repairs);
    drop(client);
    restored.close().await;
    f.close().await;
}

#[tokio::test]
async fn a_restore_that_cannot_write_keeps_the_embedded_bytes_for_the_next_start() {
    let f = Fixture::new().await;
    f.publish().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let backup = f.root.join("backup.sqlite");
    repairs
        .backup_into(&backup, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    drop((repairs, client));
    let restored = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    let dir = f.root.join("restored");
    // Another owner holds the new store, so the restore cannot write the file.
    let held = Store::open(&dir, u64::MAX).unwrap();
    let client = Client::new([]);
    let repairs = install(&client, restored.clone(), dir.clone());
    repairs.restore_embedded().await.unwrap();
    assert_eq!(
        restored
            .repair_payload(f.patch.id)
            .await
            .unwrap()
            .as_deref(),
        Some(DATA),
        "the backup's bytes stay until their file is durable"
    );
    drop((repairs, client, held));

    // The next start restores the file and only then lets the embedded bytes go.
    let client = Client::new([]);
    let repairs = install(&client, restored.clone(), dir);
    repairs.restore_embedded().await.unwrap();
    assert!(restored.repair_payload(f.patch.id).await.unwrap().is_none());
    assert_eq!(
        client
            .repaired("repair@loopback", None)
            .await
            .unwrap()
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    drop((repairs, client));
    restored.close().await;
    f.close().await;
}

#[tokio::test]
async fn startup_reconciles_bucket_copies_offline_without_resetting_health() {
    use infinidysk_db::{
        HealthState, Recheck,
        repair_bucket::{Mode, Object},
    };
    let f = Fixture::new().await;
    f.publish().await;
    let db = &f.db;
    let item = db
        .item_by_path("/content/source.bin")
        .await
        .unwrap()
        .unwrap();
    let (_, mut health) = db.health(item.id).await.unwrap().unwrap();
    health.state = HealthState::Healthy;
    db.set_health(item.id, &health, Recheck::None)
        .await
        .unwrap();
    let before = db.health(item.id).await.unwrap();
    let binding = db
        .bind_repair_bucket([1; 32], "marker/1", [2; 32], Mode::Active, 1)
        .await
        .unwrap()
        .unwrap();
    let work = db
        .pending_patch_copies(&binding, None, 1, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let envelope = bucket::format::Envelope::patch(&f.patch, DATA).unwrap();
    let object = Object {
        key: envelope.key(),
        sha256: *envelope.digest(),
        encoded_bytes: envelope.object_len(),
    };
    assert!(db.plan_patch_copy(&binding, &work, &object).await.unwrap());
    assert!(
        db.confirm_patch_copy(&binding, &work, &object, 2)
            .await
            .unwrap()
    );
    // A stop after the commit but before the unlink leaves a verified file.
    assert!(
        db.release_patch_copy(&binding, &work, &object, 3)
            .await
            .unwrap()
    );
    db.revise_repair_bucket(&binding, Mode::Off)
        .await
        .unwrap()
        .unwrap();
    let client = Client::new([]);
    let repairs = install(&client, db.clone(), f.root.join("repairs"));
    let id = f.patch.id;
    repairs.restore_embedded().await.unwrap();
    assert!(db.patch_copy(id).await.unwrap().unwrap().on_disk);
    drop((repairs, client));

    // A moved database may be missing a local copy. On the next startup the
    // absence is expected. In both cases only the bucket can provide the bytes.
    let client = Client::new([]);
    let moved = install(&client, db.clone(), f.root.join("moved"));
    for _ in 0..2 {
        moved.restore_embedded().await.unwrap();
        assert!(!db.patch_copy(id).await.unwrap().unwrap().on_disk);
        assert_eq!(db.health(item.id).await.unwrap(), before);
    }
    // An offline SQLite restore repairs the same record without bucket access.
    db.set_repair_payload(&f.patch, Some(DATA)).await.unwrap();
    moved.restore_embedded().await.unwrap();
    assert!(db.patch_copy(id).await.unwrap().unwrap().on_disk);
    assert!(db.repair_payload(id).await.unwrap().is_none());
    assert_eq!(
        moved
            .store(u64::MAX)
            .unwrap()
            .read(&f.patch)
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    assert_eq!(db.health(item.id).await.unwrap(), before);
    drop((moved, client));
    f.close().await;
}

#[tokio::test]
async fn moving_the_database_without_its_repair_directory_requests_a_recheck() {
    use infinidysk_db::{HealthState, Recheck};

    let f = Fixture::new().await;
    f.publish().await;
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let (_, mut health) = f.db.health(item.id).await.unwrap().unwrap();
    health.state = HealthState::Healthy;
    f.db.set_health(item.id, &health, Recheck::None)
        .await
        .unwrap();
    // A file of another NZB with no damaged repair keeps its health.
    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut other = Item::child(&parent, "other.bin", ItemKind::Multipart).unwrap();
    let other_nzb = BlobId::new();
    other.nzb_blob = Some(other_nzb);
    f.db.insert(&[other.clone()], &[(other_nzb, b"other nzb")])
        .await
        .unwrap();
    f.db.set_health(other.id, &health, Recheck::None)
        .await
        .unwrap();
    let moved = f.root.join("moved");
    std::fs::create_dir(&moved).unwrap();
    let database = moved.join("data.sqlite");
    f.db.backup_into(&database, || false).await.unwrap();
    let db = Db::connect(&crate::app::sqlite_url(&database))
        .await
        .unwrap();
    let client = Client::new([]);
    let repairs = install(&client, db.clone(), moved.join("repairs"));
    repairs.restore_embedded().await.unwrap();
    let (_, health) = db.health(item.id).await.unwrap().unwrap();
    assert_eq!(health.state, HealthState::Unchecked);
    assert_eq!(health.next_check, Some(0));
    let (_, health) = db.health(other.id).await.unwrap().unwrap();
    assert_eq!(
        health.state,
        HealthState::Healthy,
        "an undamaged NZB is not rechecked"
    );
    assert!(client.repaired("repair@loopback", None).await.is_err());
    drop(repairs);
    drop(client);
    let original = f.client();
    assert_eq!(
        original
            .repaired("repair@loopback", None)
            .await
            .unwrap()
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    drop(original);
    db.close().await;
    f.close().await;
}

/// Removes a test directory even when setup or an assertion fails.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct Fixture {
    pub(super) root: PathBuf,
    pub(super) db: Db,
    pub(super) source: Source,
    pub(super) patch: Patch,
    _scratch: Scratch,
}

impl Fixture {
    pub(super) async fn new() -> Self {
        Self::seed(false).await
    }

    pub(super) async fn seed(omitted: bool) -> Self {
        let root = std::env::temp_dir().join(format!("infinidysk-repair-read-{}", ItemId::new()));
        std::fs::create_dir(&root).expect("parent");
        let scratch = Scratch(root.clone());
        let db = Db::connect(&crate::app::sqlite_url(&root.join("data.sqlite")))
            .await
            .expect("database");
        let parent = db
            .item(ItemId::CONTENT)
            .await
            .expect("query")
            .expect("content");
        let (nzb, meta) = (BlobId::new(), BlobId::new());
        let mut file = Item::child(&parent, "source.bin", ItemKind::Multipart).expect("file");
        file.nzb_blob = Some(nzb);
        file.meta_blob = Some(meta);
        file.size = Some(DATA.len() as u64);
        let metadata = blob::encode_meta(&FileMeta::Multipart(MultipartFile {
            parts: vec![FilePart {
                segments: Segments {
                    items: vec![Segment {
                        id: if omitted {
                            String::new()
                        } else {
                            "repair@loopback".into()
                        },
                        size: u32::try_from(DATA.len()).expect("small article"),
                        number: None,
                        fallbacks: vec![],
                    }],
                    sizes_trusted: true,
                    missing: vec![0],
                    corrupt: vec![],
                },
                offset: 7000,
                data: ByteRange {
                    start: 7000,
                    end: 7000 + DATA.len() as u64,
                },
                split_after: false,
                proof: omitted.then_some(Par2Proof {
                    set_id: Some([1; 16]),
                    file_id: [2; 16],
                    file_length: 20_000_000_000,
                    slice_size: 4,
                    slice_md5: vec![],
                    slice_crc32: vec![],
                    file_md5: [3; 16],
                    md5_16k: [4; 16],
                }),
            }],
            crypt: None,
        }))
        .expect("metadata");
        db.insert(&[file.clone()], &[(nzb, b"nzb"), (meta, &metadata)])
            .await
            .expect("seed");
        let source = db
            .repair_source(Owner::Item(file.id))
            .await
            .expect("query")
            .expect("source");
        let patch = Patch {
            id: PatchId::new(),
            source: Posted {
                set: [1; 16],
                file: [2; 16],
                range: ByteRange {
                    start: 7000,
                    end: 7000 + DATA.len() as u64,
                },
                file_length: 20_000_000_000,
                message_id: (!omitted).then(|| "repair@loopback".into()),
                part: Some(2),
                total: Some(1000),
            },
            sha256: Sha256::digest(DATA).into(),
        };
        let store = Store::open(&root.join("repairs"), 1_000_000).expect("store");
        store
            .write(&patch, DATA, || false)
            .expect("file durability");
        drop(store);
        Self {
            root,
            db,
            source,
            patch,
            _scratch: scratch,
        }
    }

    pub(super) fn client(&self) -> Client {
        let client = Client::new([]);
        install(&client, self.db.clone(), self.root.join("repairs"));
        client
    }

    pub(super) async fn publish(&self) {
        assert!(
            self.db
                .publish_patches((), &self.source, std::slice::from_ref(&self.patch))
                .await
                .expect("publish")
        );
    }

    /// Closes the database before `Scratch` removes its directory.
    pub(super) async fn close(self) {
        self.db.close().await;
    }
}

async fn delivery(
    f: &Fixture,
) -> (
    Arc<Repairs>,
    Arc<infinidysk_vfs::Vfs>,
    infinidysk_vfs::Handle,
) {
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let vfs = Arc::new(
        infinidysk_vfs::Vfs::new(
            f.db.clone(),
            client,
            infinidysk_stream::Budget::new(1_000_000),
            0,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let reader = vfs
        .open(
            &infinidysk_vfs::Node::Item(item),
            infinidysk_vfs::Origin {
                delivery: infinidysk_vfs::Delivery::WebDav,
                client: "test".into(),
                player: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    (repairs, vfs, reader)
}

#[tokio::test]
async fn publication_refreshes_an_open_reader_after_draining_observations() {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let f = Fixture::new().await;
    let (repairs, vfs, mut reader) = delivery(&f).await;
    let mut data = vec![0; DATA.len()];
    reader.read_exact(&mut data).await.unwrap();
    assert_eq!(data, vec![0; DATA.len()]);
    let receipt = repairs
        .store(1_000_000)
        .unwrap()
        .write(&f.patch, DATA, || false)
        .unwrap();
    let publisher = Publisher::new(repairs, vfs).unwrap();
    let observing = f.db.write_permit().await;
    let running = tokio_util::sync::CancellationToken::new();
    let mut publishing =
        Box::pin(publisher.publish(f.source.clone(), vec![receipt], None, &running));
    // The first poll starts the publication; it cannot finish while an observation runs.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), &mut publishing)
            .await
            .is_err()
    );
    // The publication has queued for the write pause once a new observation must wait.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(5), f.db.write_permit())
                .await
            {
                Err(_) => break,
                Ok(permit) => drop(permit),
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("publication reaches the write pause");
    assert_eq!(
        f.db.article_repairs("repair@loopback").await.unwrap(),
        Vec::<Patch>::new()
    );
    // Dropping the request cannot abandon an accepted transaction or its fences.
    drop(publishing);
    drop(observing);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if !f
                .db
                .article_repairs("repair@loopback")
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let finalized = f.db.pause_writes().await;
    reader.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    reader.read_exact(&mut data).await.unwrap();
    assert_eq!(data, DATA);
    drop(finalized);
    f.close().await;
}

#[tokio::test]
async fn stopping_a_publication_that_waits_for_readers_publishes_nothing_and_allows_a_retry() {
    use tokio::io::AsyncReadExt;
    let f = Fixture::new().await;
    let (repairs, vfs, mut reader) = delivery(&f).await;
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let fence = vfs.read_fence(item.id);
    let before = fence.version();
    let lease = fence.try_read().unwrap();
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    let stage = || {
        repairs
            .store(1_000_000)
            .unwrap()
            .write(&f.patch, DATA, || false)
            .unwrap()
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let stop = tokio_util::sync::CancellationToken::new();
        let (stopped, ()) = tokio::join!(
            publisher.publish(f.source.clone(), vec![stage()], None, &stop),
            async {
                // New reads fail once the publication queues its writer behind `lease`.
                while fence.try_read().is_ok() {
                    let visible = f.db.article_repairs("repair@loopback").await.unwrap();
                    assert_eq!(visible, []);
                }
                stop.cancel();
            }
        );
        assert_eq!(
            stopped.unwrap_err().to_string(),
            "repair stopped before publication"
        );
        let visible = f.db.article_repairs("repair@loopback").await.unwrap();
        assert_eq!(visible, []);
        assert!(
            before.try_read().is_some(),
            "a stopped publication keeps the original reader valid"
        );
        drop(lease);

        let running = tokio_util::sync::CancellationToken::new();
        assert!(
            publisher
                .publish(f.source.clone(), vec![stage()], None, &running)
                .await
                .unwrap()
        );
        assert!(!before.is_current());
        let mut data = vec![0; DATA.len()];
        reader.read_exact(&mut data).await.unwrap();
        assert_eq!(data, DATA);
    })
    .await
    .expect("the publication stops, then the retry finishes");
    f.close().await;
}

#[tokio::test]
async fn publication_refresh_blocks_manual_repair_but_preserves_result_and_verification() {
    let f = Fixture::new().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let owner = Owner::Item(item.id);
    f.db.request_par2(owner, false, 10).await.unwrap().unwrap();
    let job = f.db.claim_par2(11).await.unwrap().unwrap();
    f.db.finish_par2(job.claim(), 3, "", 100, 50, 12, None, 0)
        .await
        .unwrap();
    let publication = vfs.begin_publication(f.source.nzb(), &[]).unwrap();
    let mut writers = publication.writers().await;
    let refresh = infinidysk_vfs::WriteLease::arm(&mut writers)
        .retire()
        .unwrap()
        .defer_refresh(&publication)
        .unwrap()
        .acknowledge_after(async { Ok(()) });
    assert!(
        matches!(api::enqueue(&repairs, &vfs, item.id.0, false).await,
        Err(crate::admin::Fail::Conflict(reason)) if reason.contains("refresh"))
    );
    let saved = f.db.par2_result(owner, false).await.unwrap().unwrap();
    assert_eq!((saved.id, saved.state, saved.attempts), (job.id, 3, 1));
    let view = serde_json::to_value(api::job_status(&repairs, &vfs, saved)).unwrap();
    assert_eq!(view["refresh_pending"], true);
    assert_eq!(view["state"], "repaired");
    assert_eq!(
        view["reason"],
        "Repair saved. Waiting for the FUSE mount to refresh."
    );
    let mut hash_only = f.db.par2_result(owner, false).await.unwrap().unwrap();
    hash_only.reason = "No slice checksums.".into();
    let view = serde_json::to_value(api::job_status(&repairs, &vfs, hash_only)).unwrap();
    assert_eq!(
        view["reason"],
        "Repair saved. Waiting for the FUSE mount to refresh. No slice checksums."
    );
    let mut running = f.db.par2_result(owner, false).await.unwrap().unwrap();
    running.state = 1;
    running.reason = "source read failed".into();
    let view = serde_json::to_value(api::job_status(&repairs, &vfs, running)).unwrap();
    assert_eq!(view["refresh_pending"], true);
    assert_eq!(view["state"], "running");
    assert_eq!(
        view["reason"],
        "Waiting for the FUSE mount to refresh. Previous attempt · source read failed"
    );
    // File details keep reporting the refresh, also when stale coverage hides the job.
    let status = api::par2_status(&repairs, &vfs, item.id.0)
        .await
        .ok()
        .unwrap();
    assert_eq!(
        serde_json::to_value(status).unwrap()["refresh_pending"],
        true
    );
    let mut failed = job;
    failed.state = 5;
    failed.outcome = infinidysk_db::repair_jobs::EXHAUSTED;
    failed.reason = "Commit error".into();
    let view = serde_json::to_value(api::job_status(&repairs, &vfs, failed)).unwrap();
    assert_eq!(view["refresh_pending"], true);
    assert_eq!(view["state"], "failed");
    assert_eq!(
        view["reason"],
        "Waiting for the FUSE mount to refresh. Commit error"
    );
    assert!(matches!(
        api::enqueue(&repairs, &vfs, item.id.0, true).await,
        Ok(axum::http::StatusCode::ACCEPTED)
    ));
    refresh.await.unwrap();
    drop(writers);
    drop(publication);
    let status = api::par2_status(&repairs, &vfs, item.id.0)
        .await
        .ok()
        .unwrap();
    assert_eq!(
        serde_json::to_value(status).unwrap()["refresh_pending"],
        false
    );
    assert!(matches!(
        api::enqueue(&repairs, &vfs, item.id.0, false).await,
        Ok(axum::http::StatusCode::ACCEPTED)
    ));
    f.close().await;
}

#[tokio::test]
async fn publication_conflict_defers_and_refunds_even_the_last_attempt() {
    use tokio::sync::watch;
    let f = Fixture::new().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    let client = Arc::new(Client::new([]));
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_health_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health = Arc::new(
        infinidysk_health::Health::new(f.db.clone(), client.clone(), arr, settings).unwrap(),
    );
    let publisher = Publisher::new(repairs.clone(), vfs.clone()).unwrap();
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let owner = Owner::Item(item.id);
    f.db.request_par2(owner, false, 1).await.unwrap().unwrap();
    for now in 1..=2 {
        let job = f.db.claim_par2(now).await.unwrap().unwrap();
        f.db.finish_par2(job.claim(), 4, "retry", 0, 0, now, Some(now + 1), 0)
            .await
            .unwrap();
    }
    let job = f.db.claim_par2(3).await.unwrap().unwrap();
    assert_eq!(job.attempts, 3);
    let publication = vfs.begin_publication(f.source.nzb(), &[]).unwrap();
    let mut writers = publication.writers().await;
    let refresh = infinidysk_vfs::WriteLease::arm(&mut writers)
        .retire()
        .unwrap()
        .defer_refresh(&publication)
        .unwrap()
        .acknowledge_after(async { Ok(()) });
    let cancel = tokio_util::sync::CancellationToken::new();
    let conflict = publisher
        .publish(f.source.clone(), vec![], Some(vec![0]), &cancel)
        .await
        .unwrap_err();
    assert!(conflict.is::<publish::RefreshBusy>());
    let start = infinidysk_db::now_ms();
    repairs
        .attempt(&client, &publisher, &health, &job, &cancel)
        .await;
    let saved = f.db.par2_result(owner, false).await.unwrap().unwrap();
    assert_eq!((saved.state, saved.attempts, saved.outcome), (4, 2, 0));
    assert!(saved.next_at >= start + 60_000);
    assert!(saved.next_at <= infinidysk_db::now_ms() + 60_000);
    assert!(f.db.claim_par2(saved.next_at - 1).await.unwrap().is_none());
    refresh.await.unwrap();
    drop(writers);
    drop(publication);
    let retry = f.db.claim_par2(saved.next_at).await.unwrap().unwrap();
    assert_eq!((retry.id, retry.attempts), (job.id, 3));
    f.close().await;
}

#[tokio::test]
async fn a_repair_storage_outage_defers_both_lanes_with_a_refund_and_backoff() {
    use tokio::sync::watch;
    let f = Fixture::new().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    // Every stored repair sits behind unreadable storage, and no provider has a copy.
    let client = Arc::new(Client::new([]));
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async {
            Err(infinidysk_nntp::Error::RepairUnavailable)
        }))
    }));
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_health_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health = Arc::new(
        infinidysk_health::Health::new(f.db.clone(), client.clone(), arr, settings).unwrap(),
    );
    let publisher = Publisher::new(repairs.clone(), vfs).unwrap();
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    // Discovery reads the PAR2 index first, through the same outage.
    let xml = "<nzb>\
        <file subject=\"source.bin\"><segments>\
        <segment bytes=\"10\" number=\"1\">repair@loopback</segment>\
        </segments></file>\
        <file subject=\"set.par2\"><segments>\
        <segment bytes=\"10\" number=\"1\">index@loopback</segment>\
        </segments></file></nzb>";
    f.db.update_blob(
        item.nzb_blob.unwrap(),
        &blob::encode_nzb(xml.as_bytes()).unwrap(),
    )
    .await
    .unwrap();
    let owner = Owner::Item(item.id);
    let cancel = tokio_util::sync::CancellationToken::new();
    for verify in [true, false] {
        f.db.request_par2(owner, verify, 1).await.unwrap().unwrap();
        let mut due = 1;
        let mut waits = Vec::new();
        for _ in 0..2 {
            let job =
                f.db.claim_par2_lane(due, verify, false)
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(job.attempts, 1);
            repairs
                .attempt(&client, &publisher, &health, &job, &cancel)
                .await;
            let saved = f.db.par2_result(owner, verify).await.unwrap().unwrap();
            assert_eq!(
                (saved.state, saved.attempts, saved.outcome),
                (4, 0, 0),
                "deferred with the attempt refunded and no verdict: {saved:?}"
            );
            assert_eq!(saved.reason, "Waiting for repair storage; retrying later.");
            waits.push(saved.next_at - saved.updated_at);
            due = saved.next_at;
        }
        assert!(
            (55_000..=60_000).contains(&waits[0]) && (115_000..=120_000).contains(&waits[1]),
            "the wait doubles: {waits:?}"
        );
    }
    f.close().await;
}

#[tokio::test]
async fn publication_retires_readers_when_commit_returns_an_error() {
    use sqlx::Connection as _;
    let f = Fixture::new().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let fence = vfs.read_fence(item.id);
    let before = fence.version();
    let receipt = repairs
        .store(1_000_000)
        .unwrap()
        .write(&f.patch, DATA, || false)
        .unwrap();
    // Delay a constraint error until COMMIT. An error reaching the publisher
    // does not prove rollback, so readers must discard their old buffers.
    let mut connection =
        sqlx::SqliteConnection::connect(&crate::app::sqlite_url(&f.root.join("data.sqlite")))
            .await
            .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE missing(id INTEGER PRIMARY KEY);
        CREATE TABLE delayed(id INTEGER REFERENCES missing(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER defer_error AFTER INSERT ON repair_patches
        BEGIN INSERT INTO delayed VALUES (1); END;",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    connection.close().await.unwrap();
    let publisher = Publisher::new(repairs, vfs).unwrap();
    let error = publisher
        .publish(
            f.source.clone(),
            vec![receipt],
            None,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("FOREIGN KEY"));
    assert!(!before.is_current());
    assert!(fence.try_read().is_ok());
    assert_eq!(
        f.db.article_repairs("repair@loopback").await.unwrap(),
        Vec::<Patch>::new()
    );
    f.close().await;
}

#[tokio::test]
async fn publication_rejects_changed_sources_without_losing_durable_files() {
    let f = Fixture::new().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    let receipt = repairs
        .store(1_000_000)
        .unwrap()
        .write(&f.patch, DATA, || false)
        .unwrap();
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let id = item.meta_blob.unwrap();
    let same = f.db.blob(id).await.unwrap().unwrap();
    f.db.update_blob(id, &same).await.unwrap();
    let before = vfs.read_fence(item.id).version();
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    assert!(
        !publisher
            .publish(
                f.source.clone(),
                vec![receipt],
                None,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap()
    );
    assert!(
        before.try_read().is_some(),
        "a clean rollback keeps the original reader valid"
    );
    assert_eq!(
        f.db.article_repairs("repair@loopback").await.unwrap(),
        Vec::<Patch>::new()
    );
    assert_eq!(
        repairs
            .store(1_000_000)
            .unwrap()
            .read(&f.patch)
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    f.close().await;
}

#[tokio::test]
async fn publication_requires_valid_bytes_and_the_same_database_owner() {
    let f = Fixture::new().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    let receipt = repairs
        .store(1_000_000)
        .unwrap()
        .write(&f.patch, DATA, || false)
        .unwrap();
    let other = Db::connect("sqlite::memory:").await.unwrap();
    let different = Arc::new(
        infinidysk_vfs::Vfs::new(
            other,
            Arc::new(Client::new([])),
            infinidysk_stream::Budget::new(1),
            0,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    assert!(Publisher::new(Arc::clone(&repairs), different).is_err());
    std::fs::remove_file(f.root.join("repairs").join(format!("{}.patch", f.patch.id))).unwrap();
    assert!(
        Publisher::new(repairs, vfs)
            .unwrap()
            .publish(
                f.source.clone(),
                vec![receipt],
                None,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert!(!f.db.may_have_repairs());
    f.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unavailable_native_invalidation_rejects_before_sql_and_releases_admission() {
    use tokio::io::AsyncReadExt;
    let f = Fixture::new().await;
    let (repairs, vfs, mut reader) = delivery(&f).await;
    let receipt = repairs
        .store(1_000_000)
        .unwrap()
        .write(&f.patch, DATA, || false)
        .unwrap();
    let publisher = Publisher::new(repairs, vfs)
        .unwrap()
        .with_mount(Arc::default());
    assert!(
        publisher
            .publish(
                f.source.clone(),
                vec![receipt],
                None,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert_eq!(
        f.db.article_repairs("repair@loopback").await.unwrap(),
        Vec::<Patch>::new()
    );
    let mut bytes = [0; 1];
    assert_eq!(reader.read(&mut bytes).await.unwrap(), 1);
    assert_eq!(bytes, [0]);
    f.close().await;
}

#[tokio::test]
async fn durable_files_become_effective_only_after_commit_and_survive_restart() {
    let mut f = Fixture::new().await;
    let client = f.client();
    assert!(!f.db.may_have_repairs());
    assert!(matches!(
        client.body("repair@loopback", Workload::Stream, None).await,
        Err(Error::Unavailable)
    ));
    f.publish().await;
    assert!(f.db.may_have_repairs());
    assert_eq!(
        client
            .body("repair@loopback", Workload::Stream, None)
            .await
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    client
        .stat("repair@loopback", Workload::Health, None)
        .await
        .unwrap();
    drop(client);
    f.db.close().await;
    f.db = Db::connect(&crate::app::sqlite_url(&f.root.join("data.sqlite")))
        .await
        .unwrap();
    assert!(f.db.may_have_repairs());
    let client = f.client();
    assert_eq!(
        client
            .hedge(
                "repair@loopback",
                None,
                Some(infinidysk_nntp::Expect::at(7000))
            )
            .await
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn missing_corrupt_and_stale_repairs_cannot_count_as_effective_availability() {
    let f = Fixture::new().await;
    f.publish().await;
    let client = f.client();
    let path = f.root.join("repairs").join(format!("{}.patch", f.patch.id));
    let original = std::fs::read(&path).unwrap();
    let mut corrupt = original.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&path, corrupt).unwrap();
    assert!(matches!(
        client.body("repair@loopback", Workload::Stream, None).await,
        Err(Error::DamagedRepair(bytes)) if bytes == DATA.len()
    ));
    assert!(matches!(
        client.stat("repair@loopback", Workload::Health, None).await,
        Err(Error::Unavailable)
    ));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        client.stat("repair@loopback", Workload::Health, None).await,
        Err(Error::Unavailable)
    ));
    std::fs::write(&path, original).unwrap();
    assert!(
        client
            .stat("repair@loopback", Workload::Health, None)
            .await
            .is_ok()
    );
    f.db.update_blob(f.source.nzb(), b"changed source")
        .await
        .unwrap();
    assert!(matches!(
        client.body("repair@loopback", Workload::Stream, None).await,
        Err(Error::Unavailable)
    ));
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn conflicting_current_owners_are_rejected_before_reading_any_bytes() {
    let f = Fixture::new().await;
    f.publish().await;
    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut file = Item::child(&parent, "other.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    file.nzb_blob = Some(nzb);
    file.meta_blob = Some(meta);
    f.db.insert(&[file.clone()], &[(nzb, b"other NZB"), (meta, b"metadata")])
        .await
        .unwrap();
    let source =
        f.db.repair_source(Owner::Item(file.id))
            .await
            .unwrap()
            .unwrap();
    let mut patch = f.patch.clone();
    patch.id = PatchId::new();
    patch.sha256[0] ^= 1;
    assert!(f.db.publish_patches((), &source, &[patch]).await.unwrap());
    let client = f.client();
    assert!(matches!(
        client.body("repair@loopback", Workload::Stream, None).await,
        Err(Error::Repair("committed article identities conflict"))
    ));
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn an_empty_catalog_does_not_need_a_directory_or_a_database_lookup_per_read() {
    let f = Fixture::new().await;
    std::fs::remove_dir_all(f.root.join("repairs")).unwrap();
    let client = f.client();
    f.db.close().await;
    assert!(matches!(
        client.body("repair@loopback", Workload::Stream, None).await,
        Err(Error::Unavailable)
    ));
    assert!(!f.root.join("repairs").exists());
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn equivalent_owners_can_supply_another_verified_copy() {
    let f = Fixture::new().await;
    f.publish().await;
    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut file = Item::child(&parent, "copy.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    file.nzb_blob = Some(nzb);
    file.meta_blob = Some(meta);
    f.db.insert(&[file.clone()], &[(nzb, b"other NZB"), (meta, b"metadata")])
        .await
        .unwrap();
    let source =
        f.db.repair_source(Owner::Item(file.id))
            .await
            .unwrap()
            .unwrap();
    let mut patch = f.patch.clone();
    patch.id = PatchId::new();
    patch.source.set = [4; 16];
    patch.source.file = [5; 16];
    let store = Store::open(&f.root.join("repairs"), 1_000_000).unwrap();
    let durable = store.write(&patch, DATA, || false).unwrap();
    assert!(
        f.db.publish_patches((), &source, std::slice::from_ref(durable.patch()))
            .await
            .unwrap()
    );
    drop(durable);
    drop(store);
    std::fs::remove_file(f.root.join("repairs").join(format!("{}.patch", f.patch.id))).unwrap();
    let client = f.client();
    assert_eq!(
        client
            .body("repair@loopback", Workload::Stream, None)
            .await
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn committed_repairs_serve_webdav_ranges_and_strict_archive_member_reads() {
    check_delivery(false).await;
}

#[tokio::test]
async fn committed_omitted_ranges_serve_webdav_and_strict_archive_member_reads() {
    check_delivery(true).await;
}

#[tokio::test]
async fn omitted_reads_never_guess_unknown_or_mismatching_source_layouts() {
    use infinidysk_stream::Budget;
    use infinidysk_vfs::Vfs;
    use tokio::io::AsyncReadExt as _;
    for case in 0..8 {
        let f = Fixture::seed(true).await;
        f.publish().await;
        let file =
            f.db.item_by_path("/content/source.bin")
                .await
                .unwrap()
                .unwrap();
        let metadata = file.meta_blob.unwrap();
        let raw = f.db.blob(metadata).await.unwrap().unwrap();
        let mut meta = blob::decode_meta(&raw).unwrap();
        let FileMeta::Multipart(parts) = &mut meta else {
            unreachable!()
        };
        let part = &mut parts.parts[0];
        match case {
            0 => part.proof.as_mut().unwrap().set_id = None,
            1 => part.proof = None,
            2 => part.segments.sizes_trusted = false,
            3 => part.proof.as_mut().unwrap().set_id = Some([9; 16]),
            4 => part.proof.as_mut().unwrap().file_id = [9; 16],
            5 => part.proof.as_mut().unwrap().file_length += 1,
            6 => {
                part.offset += 1;
                part.data.start += 1;
                part.data.end += 1;
            }
            7 => {
                part.offset = u64::MAX - 4;
                part.data.start = part.offset;
                part.data.end = u64::MAX;
            }
            _ => unreachable!(),
        }
        f.db.update_blob(metadata, &blob::encode_meta(&meta).unwrap())
            .await
            .unwrap();
        let client = Arc::new(f.client());
        let vfs = Vfs::new(
            f.db.clone(),
            Arc::clone(&client),
            Budget::new(1_000_000),
            0,
            "/mnt",
        );
        if case == 7 {
            assert!(matches!(
                vfs.open_analysis(&file).await,
                Err(infinidysk_vfs::Error::Corrupt(
                    "part data lies outside its segments"
                ))
            ));
        } else {
            let mut reader = vfs.open_analysis(&file).await.unwrap();
            assert!(
                reader.read_to_end(&mut Vec::new()).await.is_err(),
                "case {case}"
            );
        }
        // Unpersisted metadata does not carry trusted NZB ownership.
        let original = blob::decode_meta(&raw).unwrap();
        let mut reader = vfs.open_meta(&original).unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
        drop(reader);
        drop(vfs);
        drop(client);
        f.close().await;
    }
}

#[tokio::test]
async fn omitted_plain_file_reads_survive_restart_and_refuse_a_changed_nzb() {
    use infinidysk_core::NzbFile;
    use infinidysk_stream::Budget;
    use infinidysk_vfs::Vfs;
    use tokio::io::AsyncReadExt as _;
    let mut f = Fixture::seed(true).await;
    let old =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    let raw = f.db.blob(old.meta_blob.unwrap()).await.unwrap().unwrap();
    let FileMeta::Multipart(mut parts) = blob::decode_meta(&raw).unwrap() else {
        unreachable!()
    };
    let mut part = parts.parts.remove(0);
    part.proof.as_mut().unwrap().file_length = DATA.len() as u64;
    let meta = FileMeta::Nzb(NzbFile {
        segments: part.segments,
        proof: part.proof,
    });
    let root = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut file = Item::child(&root, "plain.bin", ItemKind::NzbFile).unwrap();
    let metadata = BlobId::new();
    file.meta_blob = Some(metadata);
    file.nzb_blob = Some(f.source.nzb());
    file.size = Some(DATA.len() as u64);
    f.db.insert(
        &[file.clone()],
        &[(metadata, &blob::encode_meta(&meta).unwrap())],
    )
    .await
    .unwrap();
    f.source =
        f.db.repair_source(Owner::Item(file.id))
            .await
            .unwrap()
            .unwrap();
    f.patch.id = PatchId::new();
    f.patch.source.range = ByteRange {
        start: 0,
        end: DATA.len() as u64,
    };
    f.patch.source.file_length = DATA.len() as u64;
    f.patch.source.part = None;
    f.patch.source.total = None;
    let store = Store::open(&f.root.join("repairs"), 1_000_000).unwrap();
    store.write(&f.patch, DATA, || false).unwrap();
    drop(store);
    f.publish().await;
    f.db.close().await;
    f.db = Db::connect(&crate::app::sqlite_url(&f.root.join("data.sqlite")))
        .await
        .unwrap();
    let client = Arc::new(f.client());
    let vfs = Vfs::new(
        f.db.clone(),
        Arc::clone(&client),
        Budget::new(1_000_000),
        0,
        "/mnt",
    );
    let mut reader = vfs.open_analysis(&file).await.unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, DATA);
    drop(reader);
    let mut reader = vfs.open_analysis(&file).await.unwrap();
    f.db.update_blob(f.source.nzb(), b"changed NZB")
        .await
        .unwrap();
    assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
    drop(reader);
    drop(vfs);
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn cached_layouts_cannot_be_bound_to_different_persisted_metadata() {
    use infinidysk_stream::Budget;
    use infinidysk_vfs::Vfs;
    let f = Fixture::seed(true).await;
    f.publish().await;
    let client = Arc::new(f.client());
    let vfs = Vfs::new(
        f.db.clone(),
        Arc::clone(&client),
        Budget::new(1_000_000),
        0,
        "/mnt",
    );
    let file =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    drop(vfs.open_analysis(&file).await.unwrap());
    let metadata = file.meta_blob.unwrap();
    let raw = f.db.blob(metadata).await.unwrap().unwrap();
    let mut meta = blob::decode_meta(&raw).unwrap();
    let FileMeta::Multipart(parts) = &mut meta else {
        unreachable!()
    };
    parts.parts[0].proof.as_mut().unwrap().file_id = [9; 16];
    // Another DB owner does not advance this VFS owner's metadata-cache epoch.
    let other = Db::connect(&crate::app::sqlite_url(&f.root.join("data.sqlite")))
        .await
        .unwrap();
    other
        .update_blob(metadata, &blob::encode_meta(&meta).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        vfs.open_analysis(&file).await,
        Err(infinidysk_vfs::Error::Corrupt(
            "repair metadata changed while opening file"
        ))
    ));
    other.close().await;
    drop(vfs);
    drop(client);
    f.close().await;
}

async fn check_delivery(omitted: bool) {
    use axum::body::Body as HttpBody;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use infinidysk_stream::Budget;
    use infinidysk_vfs::Vfs;
    use infinidysk_webdav::{Access, Auth, WebDav, router};
    use tokio::io::AsyncReadExt as _;
    use tower::ServiceExt as _;

    let f = Fixture::seed(omitted).await;
    f.publish().await;
    let client = Arc::new(f.client());
    let vfs = Arc::new(
        Vfs::new(
            f.db.clone(),
            Arc::clone(&client),
            Budget::new(1_000_000),
            1_000_000,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let app = router(Arc::new(WebDav {
        vfs: Arc::clone(&vfs),
        queue: Arc::new(infinidysk_queue::Queue::new(
            f.db.clone(),
            Arc::clone(&client),
        )),
        access: std::sync::RwLock::new(Access {
            auth: Auth::Disabled,
            download_key: None,
            link_key: None,
            strm_key: None,
            previous_strm: vec![],
            legacy_strm: None,
            altmount_strm: None,
            trusted_proxies: vec![],
        }),
    }));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/content/source.bin")
                .header("Range", "bytes=2-8")
                .body(HttpBody::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()["content-range"],
        format!("bytes 2-8/{}", DATA.len())
    );
    assert_eq!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        &DATA[2..9]
    );
    let file =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    // The WebDAV range has closed. A manual repair bypasses startup grace,
    // so only the served bytes protect the file between these two opens.
    assert!(!vfs.sessions().has_open());
    let playback = Arc::clone(vfs.sessions());
    let (_arr_tx, arr) = tokio::sync::watch::channel(vec![]);
    let (_health_tx, settings) =
        tokio::sync::watch::channel(infinidysk_health::Settings::default());
    let health = infinidysk_health::Health::new(f.db.clone(), client.clone(), arr, settings)
        .unwrap()
        .with_repair_delay(move |id, manual| playback.repair_delay(id, manual));
    assert!(health.request_repair(file.id).await.unwrap());
    assert!(health.step().await.unwrap());
    let (_, status) = f.db.health(file.id).await.unwrap().unwrap();
    assert!(status.manual_repair);
    assert_eq!(status.state, infinidysk_db::HealthState::Repairing);
    assert_eq!(status.repair_attempts, 0);
    assert!(status.next_check.unwrap() > infinidysk_db::now_ms());

    let node = vfs.lookup("/content/source.bin").await.unwrap().unwrap();
    let origin = infinidysk_vfs::Origin {
        delivery: infinidysk_vfs::Delivery::Fuse,
        client: "test".into(),
        player: None,
    };
    let mut reader = vfs.open(&node, origin).await.unwrap().unwrap();
    tokio::io::AsyncSeekExt::seek(&mut reader, std::io::SeekFrom::Start(9))
        .await
        .unwrap();
    let mut suffix = Vec::new();
    reader.read_to_end(&mut suffix).await.unwrap();
    assert_eq!(suffix, &DATA[9..]);
    drop(reader);
    drop(health);
    let mut analysis = vfs.open_analysis(&file).await.unwrap();
    let mut data = Vec::new();
    analysis.read_to_end(&mut data).await.unwrap();
    assert_eq!(data, DATA);
    drop(analysis);
    drop(vfs);
    drop(client);
    f.close().await;
}

/// Turns an attempt's outcome into the saved state, as the worker does.
fn settle(outcome: worker::Outcome) -> (i16, String, Option<i64>, i16) {
    let finish = outcome
        .finish(1, infinidysk_db::now_ms())
        .expect("tests settle attempts that finish");
    (finish.state, finish.reason, finish.retry, finish.outcome)
}

#[test]
fn failed_attempts_retry_after_the_cooldown_then_stop() {
    use infinidysk_db::repair_jobs::{DAMAGED, EXHAUSTED};
    use worker::Outcome;
    let now = 1_000;
    let cooldown = 6 * 3_600_000;
    for attempts in [1, 2] {
        let retry = Outcome::Failed("provider timed out".into())
            .finish(attempts, now)
            .unwrap();
        assert_eq!(
            (retry.state, retry.retry, retry.outcome, retry.yielded),
            (4, Some(now + cooldown), 0, false)
        );
    }
    let last = Outcome::Failed("provider timed out".into())
        .finish(3, now)
        .unwrap();
    assert_eq!((last.state, last.retry, last.outcome), (5, None, EXHAUSTED));
    assert_eq!(last.reason, "Retry limit reached: provider timed out");
    let damaged = Outcome::Damaged(0).finish(1, now).unwrap();
    assert_eq!((damaged.state, damaged.outcome), (5, DAMAGED));
    let unavailable = Outcome::Unavailable("repair unavailable: no recovery data".into())
        .finish(1, now)
        .unwrap();
    assert_eq!((unavailable.state, unavailable.outcome), (5, 0));
    for outcome in [Outcome::Yielded, Outcome::Interrupted, Outcome::Restarted] {
        let resumed = outcome.finish(1, now).unwrap();
        assert_eq!((resumed.state, resumed.retry), (4, Some(now)));
        assert!(
            resumed.yielded,
            "playback, shutdown and other repairs do not use a retry"
        );
    }
    // Local room blocked by pending uploads waits like a storage outage.
    let blocked = Outcome::Blocked(super::Blocked::Uploads, 60_000)
        .finish(3, now)
        .unwrap();
    assert_eq!(
        (
            blocked.state,
            blocked.retry,
            blocked.outcome,
            blocked.yielded
        ),
        (4, Some(now + 60_000), 0, true)
    );
    assert!(Outcome::Escalated.finish(1, now).is_none());
}

#[tokio::test]
async fn unrelated_articles_skip_reader_admission_once_the_catalog_is_known() {
    let f = Fixture::new().await;
    f.publish().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    assert!(!repairs.stored("unrelated@loopback").await.unwrap());
    // The catalog set is rebuilt in the background, off the read path.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while repairs.cached("repair@loopback").is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the catalog set is rebuilt");
    assert_eq!(repairs.cached("repair@loopback"), Some(true));
    let busy = Arc::clone(&repairs.readers)
        .acquire_many_owned(u32::try_from(READERS).unwrap())
        .await
        .unwrap();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        repairs.read(infinidysk_nntp::RepairKey::Article("other@loopback")),
    )
    .await
    .expect("a known miss needs no reader permit");
    assert!(matches!(read, Ok(None)));
    drop(busy);
    f.close().await;
}

/// Publishes the fixture's repair and a second one written after it, then reads the
/// first, so the second is the least recently read. Staging must keep both.
/// Returns the second patch and the store's usage with both.
async fn two_read_repairs(f: &Fixture, repairs: &Repairs) -> (Patch, u64) {
    let mut stale = f.patch.clone();
    stale.id = PatchId::new();
    stale.source.message_id = Some("stale@loopback".into());
    stale.source.range = ByteRange {
        start: 9000,
        end: 9000 + DATA.len() as u64,
    };
    let store = repairs.store(1_000_000).unwrap();
    drop(store.write(&f.patch, DATA, || false).unwrap());
    drop(store.write(&stale, DATA, || false).unwrap());
    f.publish().await;
    assert!(
        f.db.publish_patches((), &f.source, std::slice::from_ref(&stale))
            .await
            .unwrap()
    );
    let dir = f.root.join("repairs");
    let file = |patch: &Patch| dir.join(format!("{}.patch", patch.id));
    let modified = |patch: &Patch| std::fs::metadata(file(patch)).unwrap().modified().unwrap();
    let now = std::time::SystemTime::now();
    for (patch, age) in [(&f.patch, 200), (&stale, 100)] {
        std::fs::File::options()
            .write(true)
            .open(file(patch))
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(age))
            .unwrap();
    }
    store.read(&f.patch).unwrap();
    assert!(
        modified(&f.patch) > modified(&stale),
        "a read makes a repair the newest"
    );
    (stale, store.used_bytes().unwrap())
}

/// The reason names the limit, never a rollback copy: one may not exist or protect nothing.
fn assert_local_limit(error: &anyhow::Error) {
    assert_eq!(
        error.downcast_ref::<worker::Unavailable>().unwrap().0,
        "this batch does not fit within the 4 GB local repair store limit. Only unused repair files can be removed."
    );
}

#[tokio::test]
async fn failed_local_staging_keeps_the_only_repair_on_reopen() {
    use tokio::io::AsyncReadExt as _;
    let cancel = tokio_util::sync::CancellationToken::new();
    for retire in [false, true] {
        let mut f = Fixture::new().await;
        f.publish().await;
        let (repairs, vfs, mut reader) = delivery(&f).await;
        if retire {
            let undo = f.root.join("data.sqlite.before-restore");
            f.db.backup_into(&undo, || false).await.unwrap();
            assert_eq!(
                repairs.rollback_patches(&cancel).await.unwrap(),
                Some(vec![f.patch.id])
            );
            std::fs::remove_file(undo).unwrap();
        }

        // The older file is live. Only the newer, unreferenced file can make room.
        let store = repairs.store(u64::MAX).unwrap();
        let mut next = f.patch.clone();
        next.id = PatchId::new();
        next.source.message_id = Some("second@loopback".into());
        let spare = Patch {
            id: PatchId::new(),
            ..next.clone()
        };
        drop(store.write(&spare, DATA, || false).unwrap());
        std::fs::File::open(f.root.join("repairs").join(format!("{}.patch", f.patch.id)))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let epochs = (f.db.repair_epoch(), f.db.blob_epoch());
        let full = store.used_bytes().unwrap();
        let error = repairs
            .stage(vec![(next.clone(), vec![0; DATA.len()])], full, &cancel)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("payload checksum"), "{error:#}");
        assert!(store.read(&spare).is_err());

        // One byte short, with no unused files left. Keep the open reader and catalog.
        let error = repairs
            .stage(vec![(next, DATA.to_vec())], full - 1, &cancel)
            .await
            .unwrap_err();
        assert_local_limit(&error);
        assert_eq!(repairs.cleanup_pause(), None);
        let mut bytes = [0; DATA.len()];
        reader.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, DATA, "open reader after a failed write");
        assert_eq!((f.db.repair_epoch(), f.db.blob_epoch()), epochs);
        assert_eq!(
            store.used_bytes().unwrap(),
            Store::charge(&f.patch).unwrap()
        );
        drop((reader, vfs, store, repairs));

        f.db.close().await;
        f.db = Db::connect(&crate::app::sqlite_url(&f.root.join("data.sqlite")))
            .await
            .unwrap();
        assert_eq!(
            f.db.repair_files(None).await.unwrap(),
            std::slice::from_ref(&f.patch)
        );
        let client = f.client();
        let body = client
            .body("repair@loopback", Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!(body.data.as_ref(), DATA);
        assert_eq!(body.offset, f.patch.source.range.start);
        drop(client);
        f.close().await;
    }
}

#[tokio::test]
async fn local_staging_requests_cleanup_after_item_deletion() {
    let f = Fixture::new().await;
    f.publish().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    // The last idle pass ran while the item still owned the repair.
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
    drop(reader);
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    f.db.delete_item(item.id).await.unwrap();
    // NZB retention keeps the reference, and the deletion asks for no cleanup.
    let live = std::slice::from_ref(&f.patch);
    assert_eq!(f.db.repair_files(None).await.unwrap(), live);
    assert!(!repairs.take_cleanup_wake());

    let mut next = f.patch.clone();
    next.id = PatchId::new();
    next.source.message_id = Some("second@loopback".into());
    let batch = vec![(next, DATA.to_vec())];
    let capacity = repairs.used_bytes().await.unwrap();
    let error = repairs
        .stage(batch.clone(), capacity, &cancel)
        .await
        .unwrap_err();
    let woke = repairs.take_cleanup_wake();
    assert!(!repairs.trim_urgent.load(Ordering::Acquire));
    assert!(error.is::<worker::Unavailable>(), "{error:#}");
    assert_eq!(f.db.repair_files(None).await.unwrap(), live);

    // Cleanup alone makes the identical request fit.
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 1);
    assert_eq!(f.db.repair_files(None).await.unwrap(), []);
    let receipts = repairs.stage(batch, capacity, &cancel).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert!(woke, "the refused batch left cleanup to the hourly pass");
    drop((receipts, repairs, vfs));
    f.close().await;
}

#[tokio::test]
async fn local_staging_checks_peak_space_before_writing_the_first_article() {
    let f = Fixture::new().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    let (stale, used) = two_read_repairs(&f, &repairs).await;
    let mut next = f.patch.clone();
    next.id = PatchId::new();
    next.source.message_id = Some("next@loopback".into());
    let mut last = next.clone();
    last.id = PatchId::new();
    last.source.set = [3; 16];
    last.source.message_id = Some("last@loopback".into());
    let full = used + Store::charge(&next).unwrap() + Store::charge(&last).unwrap();
    let batch = vec![(next, DATA.to_vec()), (last, DATA.to_vec())];
    let cancel = tokio_util::sync::CancellationToken::new();
    // Cleanup cannot help a batch larger than the whole store.
    let error = repairs
        .stage(batch.clone(), full - used - 1, &cancel)
        .await
        .unwrap_err();
    assert_local_limit(&error);
    assert!(!repairs.take_cleanup_wake());
    let error = repairs
        .stage(batch.clone(), full - 1, &cancel)
        .await
        .unwrap_err();
    assert!(error.is::<worker::Unavailable>(), "{error:#}");
    let store = repairs.store(u64::MAX).unwrap();
    assert_eq!(store.used_bytes().unwrap(), used);
    assert!(batch.iter().all(|(patch, _)| store.read(patch).is_err()));
    let receipts = repairs.stage(batch, full, &cancel).await.unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(store.used_bytes().unwrap(), full);
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
    let publisher = Publisher::new(Arc::clone(&repairs), Arc::clone(&vfs)).unwrap();
    let stopped = cancel.child_token();
    stopped.cancel();
    let error = publisher
        .publish(f.source.clone(), receipts, None, &stopped)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "repair stopped before publication");
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 2);
    assert_eq!(store.used_bytes().unwrap(), used);
    assert_eq!(f.db.article_repairs("next@loopback").await.unwrap(), []);
    assert_eq!(f.db.article_repairs("last@loopback").await.unwrap(), []);
    assert_eq!(store.read(&stale).unwrap().data.as_ref(), DATA);
    assert_eq!(store.read(&f.patch).unwrap().data.as_ref(), DATA);
    assert_eq!(
        f.db.article_repairs("stale@loopback").await.unwrap(),
        [stale]
    );
    assert_eq!(
        f.db.article_repairs("repair@loopback").await.unwrap(),
        std::slice::from_ref(&f.patch)
    );
    drop((store, repairs));
    f.close().await;
}

#[tokio::test]
async fn a_rebuilt_copy_is_unreadable_until_publication() {
    let f = Fixture::new().await;
    f.publish().await;
    let (repairs, vfs, _reader) = delivery(&f).await;
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    let mut current = f.patch.clone();
    for damage in [
        Box::new(|path: &std::path::Path| std::fs::remove_file(path).unwrap())
            as Box<dyn Fn(&std::path::Path)>,
        Box::new(|path: &std::path::Path| {
            let mut corrupt = std::fs::read(path).unwrap();
            *corrupt.last_mut().unwrap() ^= 1;
            std::fs::write(path, corrupt).unwrap();
        }),
    ] {
        damage(&f.root.join("repairs").join(format!("{}.patch", current.id)));
        let mut rebuilt = f.patch.clone();
        rebuilt.id = PatchId::new();
        let kept = repairs
            .unpublished(&f.source, vec![(rebuilt, DATA.to_vec())])
            .await
            .unwrap();
        assert_eq!(
            kept.iter().map(|(patch, _)| patch).collect::<Vec<_>>(),
            [&current],
            "the published descriptor is staged again"
        );
        let receipts = repairs
            .stage(kept, 1_000_000, &tokio_util::sync::CancellationToken::new())
            .await
            .unwrap();
        assert!(repairs.store(u64::MAX).unwrap().read(&current).is_err());
        assert_eq!(
            f.db.article_repairs("repair@loopback").await.unwrap(),
            [current]
        );
        current = receipts[0].patch().clone();
        assert!(
            publisher
                .publish(
                    f.source.clone(),
                    receipts,
                    None,
                    &tokio_util::sync::CancellationToken::new()
                )
                .await
                .unwrap()
        );
        assert_eq!(
            f.db.article_repairs("repair@loopback").await.unwrap(),
            [current.clone()]
        );
        assert_eq!(
            repairs
                .store(u64::MAX)
                .unwrap()
                .read(&current)
                .unwrap()
                .data
                .as_ref(),
            DATA
        );
    }
    drop(repairs);
    f.close().await;
}

#[tokio::test]
async fn replacing_a_damaged_repair_evicts_nothing_for_its_own_bytes() {
    let f = Fixture::new().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let (stale, used) = two_read_repairs(&f, &repairs).await;
    let path = f.root.join("repairs").join(format!("{}.patch", f.patch.id));
    let mut corrupt = std::fs::read(&path).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&path, corrupt).unwrap();
    let kept = repairs
        .unpublished(&f.source, vec![(f.patch.clone(), DATA.to_vec())])
        .await
        .unwrap();
    // The damaged payload alone must make enough room for its replacement.
    let receipts = repairs
        .stage(kept, used, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(
        f.db.article_repairs("stale@loopback").await.unwrap(),
        [stale]
    );
    let store = repairs.store(u64::MAX).unwrap();
    assert!(store.read(&f.patch).is_err());
    assert_eq!(store.read(receipts[0].patch()).unwrap().data.as_ref(), DATA);
    drop((receipts, store, repairs));
    f.close().await;
}

#[tokio::test]
async fn staging_keeps_every_repair_when_the_rollback_database_is_unreadable() {
    let f = Fixture::new().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let (stale, used) = two_read_repairs(&f, &repairs).await;
    std::fs::write(f.root.join(crate::database::PRE_POSTGRES), b"").unwrap();
    let mut next = f.patch.clone();
    next.id = PatchId::new();
    let needed = Store::charge(&next).unwrap();
    let error = repairs
        .stage(
            vec![(next, DATA.to_vec())],
            // Room only through eviction.
            needed + used - 1,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("retained"), "{error:#}");
    let store = repairs.store(u64::MAX).unwrap();
    assert_eq!(store.read(&stale).unwrap().data.as_ref(), DATA);
    assert_eq!(store.read(&f.patch).unwrap().data.as_ref(), DATA);
    assert_eq!(
        f.db.article_repairs("stale@loopback").await.unwrap(),
        [stale]
    );
    drop((store, repairs));
    f.close().await;
}

#[tokio::test]
async fn failed_staging_with_an_empty_undo_copy_keeps_live_repairs() {
    let f = Fixture::new().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    // Both live repairs arrived after the snapshot. Neither is in its catalog.
    f.db.backup_into(&f.root.join("data.sqlite.before-restore"), || false)
        .await
        .unwrap();
    let (old, used) = two_read_repairs(&f, &repairs).await;
    let store = repairs.store(u64::MAX).unwrap();
    let mut next = f.patch.clone();
    next.id = PatchId::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let stage =
        |capacity| repairs.stage(vec![(next.clone(), vec![0; DATA.len()])], capacity, &cancel);

    // A newer unreferenced file can make room. Fail the write after eviction.
    let mut spare = f.patch.clone();
    spare.id = PatchId::new();
    drop(store.write(&spare, DATA, || false).unwrap());
    let error = stage(store.used_bytes().unwrap()).await.unwrap_err();
    assert!(error.to_string().contains("payload checksum"), "{error:#}");
    assert_eq!(store.read(&old).unwrap().data.as_ref(), DATA);
    assert_eq!(f.db.article_repairs("stale@loopback").await.unwrap(), [old]);
    assert!(store.read(&spare).is_err());
    // Only live files remain. Refuse the whole batch before attempting the write.
    let error = stage(used).await.unwrap_err();
    assert_local_limit(&error);
    assert_eq!(store.used_bytes().unwrap(), used);
    assert_eq!(store.read(&f.patch).unwrap().data.as_ref(), DATA);
    drop((store, repairs));
    f.close().await;
}

#[tokio::test]
async fn a_bound_bucket_lets_staging_reclaim_only_unused_files_and_defers_the_rest() {
    use infinidysk_db::repair_bucket::Mode;
    let f = Fixture::new().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let (stale, _) = two_read_repairs(&f, &repairs).await;
    // Even a bucket turned off may hold the only other copy. Live files stay.
    f.db.bind_repair_bucket([7; 32], "v1/marker/1", [8; 32], Mode::Off, 1)
        .await
        .unwrap()
        .unwrap();
    let store = repairs.store(u64::MAX).unwrap();
    let mut spare = f.patch.clone();
    spare.id = PatchId::new();
    drop(store.write(&spare, DATA, || false).unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut next = f.patch.clone();
    next.id = PatchId::new();
    let receipts = repairs
        .stage(
            vec![(next, DATA.to_vec())],
            store.used_bytes().unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    assert!(store.read(&spare).is_err(), "the unused file makes room");
    // Live repairs and the pending receipt leave no candidate. Write nothing and wait.
    let mut extra = f.patch.clone();
    extra.id = PatchId::new();
    // Half the usage is a restored store over its quota: it must not grow either.
    let full = store.used_bytes().unwrap();
    for capacity in [full, full / 2] {
        assert!(!repairs.take_cleanup_wake());
        let error = repairs
            .stage(vec![(extra.clone(), DATA.to_vec())], capacity, &cancel)
            .await
            .unwrap_err();
        assert_eq!(worker::blocked(&error), Some(Blocked::Uploads), "{error:#}");
        assert!(
            repairs.take_cleanup_wake(),
            "cleanup may find newly unused files"
        );
        assert_eq!(store.used_bytes().unwrap(), full);
        assert!(store.read(&extra).is_err());
    }
    for patch in [&f.patch, &stale, receipts[0].patch()] {
        assert_eq!(store.read(patch).unwrap().data.as_ref(), DATA);
    }
    assert_eq!(
        f.db.article_repairs("stale@loopback").await.unwrap(),
        [stale]
    );
    drop((receipts, store, repairs));
    f.close().await;
}

#[tokio::test]
async fn a_known_shortfall_defers_without_reading_the_source_until_something_changes() {
    use infinidysk_db::repair_bucket::Mode;
    use tokio::sync::watch;
    let f = Fixture::new().await;
    f.publish().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    let client = Arc::new(Client::new([]));
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_settings_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health =
        infinidysk_health::Health::new(f.db.clone(), Arc::clone(&client), arr, settings).unwrap();
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    let paused =
        f.db.bind_repair_bucket([7; 32], "v1/marker/1", [8; 32], Mode::Paused, 1)
            .await
            .unwrap()
            .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let full = repairs.used_bytes().await.unwrap();
    let mut next = f.patch.clone();
    next.id = PatchId::new();
    let shortfall = repairs
        .stage(vec![(next, DATA.to_vec())], full, &cancel)
        .await
        .unwrap_err();
    let item =
        f.db.item_by_path("/content/source.bin")
            .await
            .unwrap()
            .unwrap();
    f.db.request_par2(Owner::Item(item.id), false, 1)
        .await
        .unwrap()
        .unwrap();
    let job =
        f.db.claim_par2_lane(1, false, false)
            .await
            .unwrap()
            .unwrap();
    repairs.remember_shortfall(&job, &shortfall);
    let mut short = worker::Progress::default();
    short.store_bytes = full;
    macro_rules! perform {
        ($progress:expr) => {
            repairs
                .perform(&client, &publisher, &health, &job, &cancel, $progress)
                .await
                .unwrap_err()
        };
    }
    // This fixture's NZB is unreadable, so any read of the source fails on it.
    let reread = |error: anyhow::Error| error.to_string().contains("original NZB");
    let error = perform!(&short);
    assert_eq!(worker::blocked(&error), Some(Blocked::Uploads), "{error:#}");
    assert!(
        reread(perform!(&worker::Progress::default())),
        "room appeared"
    );
    let error = perform!(&short);
    assert_eq!(worker::blocked(&error), Some(Blocked::Uploads), "{error:#}");
    f.db.revise_repair_bucket(&paused, Mode::Active)
        .await
        .unwrap()
        .unwrap();
    assert!(reread(perform!(&short)), "the binding changed");
    drop(repairs);
    f.close().await;
}

#[tokio::test]
async fn staging_and_cleanup_keep_the_union_of_cutover_and_undo_repairs() {
    let f = Fixture::new().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    let (old, _) = two_read_repairs(&f, &repairs).await;
    let cutover = f.root.join(crate::database::PRE_POSTGRES);
    let undo = f.root.join("data.sqlite.before-restore");
    // Each snapshot is the sole remaining owner of a different repair.
    f.db.evict_patch(f.patch.id).await.unwrap();
    f.db.backup_into(&cutover, || false).await.unwrap();
    f.db.evict_patch(old.id).await.unwrap();
    f.publish().await;
    f.db.backup_into(&undo, || false).await.unwrap();
    f.db.evict_patch(f.patch.id).await.unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let store = repairs.store(u64::MAX).unwrap();
    let mut next = f.patch.clone();
    next.id = PatchId::new();
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);

    // A newer, disposable patch is the only safe candidate at capacity.
    let mut spare = f.patch.clone();
    spare.id = PatchId::new();
    drop(store.write(&spare, DATA, || false).unwrap());
    // Evicting the spare alone cannot fit both articles. Leave it in place.
    let mut extra = next.clone();
    extra.id = PatchId::new();
    let full = repairs
        .stage(
            vec![
                (next.clone(), DATA.to_vec()),
                (extra.clone(), DATA.to_vec()),
            ],
            store.used_bytes().unwrap(),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_local_limit(&full);
    assert_eq!(store.read(&spare).unwrap().data.as_ref(), DATA);
    assert!(store.read(&next).is_err() && store.read(&extra).is_err());
    let receipts = repairs
        .stage(
            vec![(next.clone(), DATA.to_vec())],
            store.used_bytes().unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    assert!(store.read(&spare).is_err());
    for patch in [&old, &f.patch, &next] {
        assert_eq!(store.read(patch).unwrap().data.as_ref(), DATA);
    }
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
    drop(receipts);
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 1);
    assert!(store.read(&next).is_err());
    drop((store, repairs, vfs));

    // Reopen each saved database against the same store, as on rollback.
    for (path, article) in [(&cutover, "stale@loopback"), (&undo, "repair@loopback")] {
        let saved = Db::connect(&crate::app::sqlite_url(path)).await.unwrap();
        let client = Client::new([]);
        let _service = install(&client, saved.clone(), f.root.join("repairs"));
        assert_eq!(
            client
                .repaired(article, None)
                .await
                .unwrap()
                .unwrap()
                .data
                .as_ref(),
            DATA
        );
        saved.close().await;
    }
    std::fs::remove_file(cutover).unwrap();
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 1);
    let store = repairs.store(u64::MAX).unwrap();
    assert!(store.read(&old).is_err());
    assert_eq!(store.read(&f.patch).unwrap().data.as_ref(), DATA);
    std::fs::remove_file(undo).unwrap();
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 1);
    assert_eq!(store.used_bytes().unwrap(), 0);
    drop((store, repairs, vfs));
    f.close().await;
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn missing_rollback_copy_requires_a_durable_directory() {
    let f = Fixture::new().await;
    let client = Client::new([]);
    // procfs allows a lookup but rejects directory fsync. No files are written.
    let repairs = install(&client, f.db.clone(), "/proc/self/repairs".into());
    let cancel = tokio_util::sync::CancellationToken::new();
    let error = repairs.rollback_patches(&cancel).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
    let pause = repairs.cleanup_pause().expect("directory sync pause");
    assert_eq!(pause.database, super::storage::RollbackDatabase::Cutover);
    assert!(pause.directory_sync);
    assert!(pause.reason.contains("could not sync"));
    f.close().await;
}

#[tokio::test]
async fn cleanup_pause_transitions_notify_health_once() {
    use infinidysk_db::Change;

    let f = Fixture::new().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    let mut changes = f.db.subscribe();
    let pause = super::storage::CleanupPause {
        database: super::storage::RollbackDatabase::Undo,
        path: f.root.join("undo.sqlite"),
        reason: "saved database file is empty".into(),
        directory_sync: false,
    };

    repairs.set_cleanup_pause(Some(pause.clone()));
    assert!(matches!(changes.try_recv(), Ok(Change::Health)));
    // An unchanged retry stays silent.
    repairs.set_cleanup_pause(Some(pause));
    assert!(changes.try_recv().is_err());
    repairs.set_cleanup_pause(None);
    assert!(matches!(changes.try_recv(), Ok(Change::Health)));
    repairs.set_cleanup_pause(None);
    assert!(changes.try_recv().is_err());
    drop((repairs, vfs));
    f.close().await;
}

#[tokio::test]
async fn cleanup_pause_records_affected_rollback_database_and_clears_when_resolved() {
    use super::storage::RollbackDatabase;

    let f = Fixture::new().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    let cancel = tokio_util::sync::CancellationToken::new();

    // A cancelled rollback scan never records a false pause.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    assert!(repairs.rollback_patches(&cancelled).await.is_err());
    assert_eq!(repairs.cleanup_pause(), None);

    // A journaled pre-PostgreSQL copy pauses cleanup and stays untouched on disk.
    let cutover = f.root.join(crate::database::PRE_POSTGRES);
    let cutover_wal = f
        .root
        .join(format!("{}-wal", crate::database::PRE_POSTGRES));
    std::fs::write(&cutover, b"not-a-db").unwrap();
    std::fs::write(&cutover_wal, b"pending").unwrap();
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
    let pause = repairs.cleanup_pause().expect("cutover pause");
    assert_eq!(pause.database, RollbackDatabase::Cutover);
    assert_eq!(pause.path, cutover);
    assert!(!pause.directory_sync);
    assert!(pause.reason.contains("-wal"));
    assert!(cutover.exists() && cutover_wal.exists());

    // Removing the cutover copy exposes a separate problem on the restore undo copy.
    std::fs::remove_file(&cutover_wal).unwrap();
    std::fs::remove_file(&cutover).unwrap();
    let undo = crate::backup::boot::Paths {
        live: f.db.sqlite_stats().await.unwrap().unwrap().path,
    }
    .undo();
    std::fs::write(&undo, b"").unwrap();
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
    let pause = repairs.cleanup_pause().expect("undo pause");
    assert_eq!(pause.database, RollbackDatabase::Undo);
    assert_eq!(pause.path, undo);
    assert!(!pause.directory_sync);
    assert!(pause.reason.contains("empty"));
    assert!(undo.exists());

    // Once the operator removes the broken undo copy, cleanup resumes and clears the notice.
    std::fs::remove_file(&undo).unwrap();
    repairs.wake_cleanup();
    assert!(repairs.take_cleanup_wake());
    assert!(!repairs.take_cleanup_wake());
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 1);
    assert_eq!(repairs.cleanup_pause(), None);
    drop((repairs, vfs));
    f.close().await;
}

#[tokio::test]
async fn rollback_scan_never_migrates_an_old_catalog_or_ignores_a_journal() {
    use sqlx::{ConnectOptions as _, Connection as _, sqlite::SqliteConnectOptions};
    let f = Fixture::new().await;
    let (repairs, vfs, reader) = delivery(&f).await;
    drop(reader);
    let path = f.root.join(crate::database::PRE_POSTGRES);
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let mut conn = options.connect().await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE _sqlx_migrations(version INTEGER, success BOOLEAN);
                   INSERT INTO _sqlx_migrations VALUES(9, true);",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    let before = std::fs::read(&path).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    for suffix in ["-wal", "-journal"] {
        let sidecar = f
            .root
            .join(format!("{}{suffix}", crate::database::PRE_POSTGRES));
        std::fs::write(&sidecar, b"pending").unwrap();
        assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"pending");
        std::fs::remove_file(sidecar).unwrap();
    }
    assert_eq!(
        repairs.rollback_patches(&cancel).await.unwrap(),
        Some(vec![])
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // The same missing table on a newer schema, or a malformed ID among
    // valid ones, makes the entire snapshot unreliable.
    for change in [
        "INSERT INTO _sqlx_migrations VALUES(10, true);",
        "CREATE TABLE repair_patches(id BLOB); INSERT INTO repair_patches VALUES(zeroblob(16)), (zeroblob(17));",
    ] {
        let mut conn = options.connect().await.unwrap();
        sqlx::raw_sql(change).execute(&mut conn).await.unwrap();
        conn.close().await.unwrap();
        assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 0);
    }
    std::fs::write(&path, before).unwrap();
    assert_eq!(repairs.cleanup(&vfs, &cancel).await.unwrap(), 1);
    assert!(
        !f.root
            .join(format!("{}-shm", crate::database::PRE_POSTGRES))
            .exists()
    );
    drop((repairs, vfs));
    f.close().await;
}

#[tokio::test]
async fn a_damaged_local_repair_falls_back_to_a_provider_copy() {
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{LoopbackServer, post};
    use std::time::Duration;
    let f = Fixture::new().await;
    f.publish().await;
    let mut articles = post("fallback", "fallback.bin", DATA, DATA.len());
    articles[0].message_id = "repair@loopback".into();
    let server = LoopbackServer::start(articles).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(4),
    )
    .unwrap();
    let client = Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    install(&client, f.db.clone(), f.root.join("repairs"));
    let path = f.root.join("repairs").join(format!("{}.patch", f.patch.id));
    let mut corrupt = std::fs::read(&path).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&path, corrupt).unwrap();
    assert!(matches!(
        client.repaired("repair@loopback", None).await,
        Err(Error::DamagedRepair(bytes)) if bytes == DATA.len()
    ));
    // The provider's copy wins; the local error surfaces only when no provider has one.
    assert_eq!(
        client
            .body("repair@loopback", Workload::Stream, None)
            .await
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    assert_eq!(
        client
            .hedge("repair@loopback", None, None)
            .await
            .unwrap()
            .data
            .as_ref(),
        DATA
    );
    drop(client);
    drop(server);
    f.close().await;
}

#[tokio::test]
async fn an_unreadable_repair_is_left_out_of_the_backup_and_checked_after_restore() {
    use infinidysk_db::HealthState;
    let f = Fixture::new().await;
    f.publish().await;
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    std::fs::remove_file(f.root.join("repairs").join(format!("{}.patch", f.patch.id))).unwrap();
    let backup = f.root.join("missing.sqlite");
    repairs
        .backup_into(&backup, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert!(
        infinidysk_db::check_file(&backup, || false)
            .await
            .unwrap()
            .failure()
            .is_none()
    );
    // The live database keeps its reference; only the backup leaves it out.
    assert_eq!(
        f.db.article_repairs("repair@loopback").await.unwrap(),
        std::slice::from_ref(&f.patch)
    );
    let restored = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    assert_eq!(
        restored.article_repairs("repair@loopback").await.unwrap(),
        Vec::<Patch>::new()
    );
    let item = restored
        .item_by_path("/content/source.bin")
        .await
        .unwrap()
        .unwrap();
    let (_, health) = restored.health(item.id).await.unwrap().unwrap();
    assert_eq!(health.state, HealthState::Unchecked);
    assert_eq!(health.next_check, Some(0));
    drop(repairs);
    drop(client);
    restored.close().await;
    f.close().await;
}

#[tokio::test]
async fn rebuilt_articles_with_an_identical_published_repair_are_not_staged_again() {
    let f = Fixture::new().await;
    f.publish().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    // A slice spanning the repaired article rebuilds it under a new ID.
    let mut rebuilt = f.patch.clone();
    rebuilt.id = PatchId::new();
    assert!(matches!(
        f.db.publish_patches((), &f.source, std::slice::from_ref(&rebuilt))
            .await,
        Err(infinidysk_db::Error::RepairConflict)
    ));
    let mut fresh = f.patch.clone();
    fresh.id = PatchId::new();
    fresh.source.message_id = Some("fresh@loopback".into());
    fresh.source.range = ByteRange {
        start: 8000,
        end: 8000 + DATA.len() as u64,
    };
    let mut different = rebuilt.clone();
    different.id = PatchId::new();
    different.sha256 = [9; 32];
    let kept = repairs
        .unpublished(
            &f.source,
            vec![
                (rebuilt, DATA.to_vec()),
                (fresh.clone(), DATA.to_vec()),
                (different.clone(), DATA.to_vec()),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        kept.into_iter().map(|(patch, _)| patch).collect::<Vec<_>>(),
        vec![fresh, different],
        "only new or different articles are staged; a different one still conflicts"
    );
    drop(repairs);
    f.close().await;
}

#[tokio::test]
async fn a_backup_keeps_an_embedded_payload_whose_local_file_is_missing() {
    let f = Fixture::new().await;
    f.publish().await;
    // Startup could not move an embedded payload into the store, so SQLite still holds it.
    f.db.set_repair_payload(&f.patch, Some(DATA)).await.unwrap();
    std::fs::remove_file(f.root.join("repairs").join(format!("{}.patch", f.patch.id))).unwrap();
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    let backup = f.root.join("backup.sqlite");
    repairs
        .backup_into(&backup, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let snapshot = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    assert_eq!(
        snapshot
            .repair_payload(f.patch.id)
            .await
            .unwrap()
            .as_deref(),
        Some(DATA),
        "the only recoverable bytes stay in the backup"
    );
    snapshot.close().await;
    drop(repairs);
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn a_backup_keeps_an_embedded_payload_when_the_store_cannot_open() {
    let f = Fixture::new().await;
    f.publish().await;
    f.db.set_repair_payload(&f.patch, Some(DATA)).await.unwrap();
    let broken = f.root.join("not-a-directory");
    std::fs::write(&broken, b"").unwrap();
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, f.db.clone(), broken);
    assert_eq!(repairs.backup_bytes().await.unwrap(), DATA.len() as u64);
    let backup = f.root.join("backup.sqlite");
    repairs
        .backup_into(&backup, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let snapshot = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    assert_eq!(
        snapshot
            .repair_payload(f.patch.id)
            .await
            .unwrap()
            .as_deref(),
        Some(DATA)
    );
    snapshot.close().await;
    drop(repairs);
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn a_backup_fails_instead_of_dropping_repairs_when_the_store_cannot_open() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new().await;
    f.publish().await;
    let folder = f.root.join("repairs");
    let mode = |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode));
    mode(0o775).unwrap();
    let client = Arc::new(Client::new([]));
    let repairs = install(&client, f.db.clone(), folder.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    let error = repairs
        .backup_into(&f.root.join("refused.sqlite"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "the repair folder {} cannot be opened: invalid repair storage: store directory is \
             writable by another user. Check its owner and permissions, then back up again",
            folder.display()
        )
    );

    // The repair was intact all along: the next backup carries it.
    mode(0o700).unwrap();
    let backup = f.root.join("backup.sqlite");
    repairs.backup_into(&backup, &cancel).await.unwrap();
    let snapshot = Db::connect(&crate::app::sqlite_url(&backup)).await.unwrap();
    let saved = snapshot.repair_payload(f.patch.id).await.unwrap();
    assert_eq!(saved.as_deref(), Some(DATA));
    snapshot.close().await;
    drop(repairs);
    drop(client);
    f.close().await;
}

/// A sliced file over two encrypted volumes the PAR2 fixtures protect: availability finds
/// the article missing from the second slice, repair restores it, and the file reads back
/// as the expected plaintext.
#[tokio::test]
async fn repair_restores_a_sliced_file_and_its_plaintext() {
    sliced_repair(false).await;
}

#[tokio::test]
async fn a_shifted_member_and_its_sibling_publish_together() {
    sliced_repair(true).await;
}

#[allow(clippy::unwrap_used)] // Shared loopback fixture and assertions.
async fn sliced_repair(repost: bool) {
    use infinidysk_core::crypt::{BLOCK, Cipher, Crypt, Key};
    use infinidysk_core::{Slice, SlicedFile};
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{LoopbackServer, post};
    use std::fmt::Write as _;
    use std::time::Duration;
    use tokio::io::AsyncReadExt as _;
    use tokio::sync::watch;
    let f = Fixture::new().await;
    // The bytes `repair.par2` protects; posted here as ciphertext.
    let data = |length: usize| {
        let mut data = (0..length)
            .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
            .collect::<Vec<_>>();
        if length == 100_000 {
            data[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
        }
        data
    };
    let (a_bytes, b_bytes) = (data(100_000), data(8192));
    let a = post("sliced-a", "a.bin", &a_bytes, 7000);
    let b = post("sliced-b", "b.bin", &b_bytes, 3000);
    let index = post(
        "sliced-p",
        "proof.par2",
        include_bytes!("../../tests/fixtures/repair.par2"),
        7000,
    );
    let volume = post(
        "sliced-v",
        "proof.vol0+3.par2",
        include_bytes!("../../tests/fixtures/repair.vol0+3.par2"),
        7000,
    );
    let mut listed = a.clone();
    if repost {
        listed.remove(3);
        listed.insert(1, a[8].clone());
        "repost@loopback".clone_into(&mut listed[1].message_id);
    }
    let mut xml = "<nzb>".to_owned();
    for (name, articles) in [
        ("a.bin", &listed),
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

    let segments = |articles: &[infinidysk_testkit::Article], len: usize, size: usize| Segments {
        items: articles
            .iter()
            .enumerate()
            .map(|(i, article)| Segment {
                id: article.message_id.clone(),
                size: u32::try_from((len - i * size).min(size)).unwrap(),
                number: None,
                fallbacks: vec![],
            })
            .collect(),
        sizes_trusted: true,
        missing: vec![],
        corrupt: vec![],
    };
    let part = |segments: Segments, start: u64, end: u64| FilePart {
        segments,
        offset: 0,
        data: ByteRange { start, end },
        split_after: false,
        proof: None,
    };
    let (key_b, iv_b) = (Key::Aes256([4; 32]), [5; BLOCK]);
    let key_a = Key::Aes256([6; 32]);
    // b.bin: plaintext 5..8189 from the member IV. a.bin: plaintext 37..99_991, seeded
    // from the ciphertext block before block 32.
    let iv_a: [u8; BLOCK] = a_bytes[16..32].try_into().unwrap();
    let meta = FileMeta::Sliced(SlicedFile {
        slices: vec![
            Slice {
                parts: vec![part(segments(&b, 8192, 3000), 0, 8192)],
                crypt: Crypt {
                    key: key_b.clone(),
                    iv: iv_b,
                    size: 8189,
                },
                skip: 5,
            },
            Slice {
                parts: vec![part(segments(&listed, 100_000, 7000), 32, 100_000)],
                crypt: Crypt {
                    key: key_a.clone(),
                    iv: iv_a,
                    size: 99_991 - 32,
                },
                skip: 5,
            },
        ],
    });
    let mut plain_b = b_bytes.clone();
    Cipher::new(&key_b).decrypt(&mut iv_b.clone(), &mut plain_b);
    let mut plain_a = a_bytes[32..].to_vec();
    Cipher::new(&key_a).decrypt(&mut iv_a.clone(), &mut plain_a);
    let expected = [&plain_b[5..8189], &plain_a[5..99_991 - 32]].concat();
    assert_eq!(meta.size(), expected.len() as u64);

    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&parent, "sliced.bin", ItemKind::Multipart).unwrap();
    let (nzb, meta_id) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta_id);
    item.size = Some(meta.size());
    item.encrypted = true;
    let mut member = Item::child(&parent, "member.bin", ItemKind::Multipart).unwrap();
    // The worker chooses the lowest ID. This member's only listed article
    // belongs at a different offset. The whole sliced file is its sibling.
    if repost && member.id.0 > item.id.0 {
        std::mem::swap(&mut item.id, &mut member.id);
    }
    f.db.insert(
        &[item.clone()],
        &[
            (nzb, &blob::encode_nzb(xml.as_bytes()).unwrap()),
            (meta_id, &blob::encode_meta(&meta).unwrap()),
        ],
    )
    .await
    .unwrap();
    let member_id = BlobId::new();
    if repost {
        member.nzb_blob = Some(nzb);
        member.meta_blob = Some(member_id);
        member.size = Some(7000);
        let mut only = part(segments(&listed[3..4], 7000, 7000), 21_000, 28_000);
        only.offset = 21_000;
        let raw = blob::encode_meta(&FileMeta::Multipart(MultipartFile {
            parts: vec![only],
            crypt: None,
        }))
        .unwrap();
        f.db.insert(&[member.clone()], &[(member_id, &raw)])
            .await
            .unwrap();
    }
    // Article 3 of a.bin is only in the second slice.
    let missing_article = a[3].message_id.clone();
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3).then_some(article))
            .chain(repost.then(|| listed[1].clone()))
            .chain(b)
            .chain(index)
            .chain(volume),
    )
    .await
    .unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(32),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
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
    let publisher = Publisher::new(Arc::clone(&repairs), Arc::clone(&vfs)).unwrap();
    let (_arr_tx, arr) = watch::channel(vec![]);
    let (_settings_tx, settings) = watch::channel(infinidysk_health::Settings::default());
    let health = Arc::new(
        infinidysk_health::Health::new(f.db.clone(), Arc::clone(&client), arr, settings).unwrap(),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let owner = Owner::Item(item.id);
    f.db.request_par2(owner, false, 0).await.unwrap().unwrap();
    let mut job = f.db.claim_par2(1).await.unwrap().unwrap();
    if repost {
        // A Health write after the claim invalidates the sibling snapshot.
        f.db.update_blob(meta_id, &blob::encode_meta(&meta).unwrap())
            .await
            .unwrap();
        repairs
            .attempt(&client, &publisher, &health, &job, &cancel)
            .await;
        let stale = f.db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!((stale.state, stale.attempts), (4, 1), "{}", stale.reason);
        assert_eq!(f.db.repair_files(None).await.unwrap(), []);
        job = f.db.claim_par2(stale.next_at).await.unwrap().unwrap();
        assert_eq!(job.id, stale.id);
    }
    repairs
        .attempt(&client, &publisher, &health, &job, &cancel)
        .await;
    let saved = f.db.par2_result(owner, false).await.unwrap().unwrap();
    let attempts = 1 + i32::from(repost);
    assert_eq!(
        (saved.state, saved.attempts),
        (3, attempts),
        "{}",
        saved.reason
    );
    let FileMeta::Sliced(file) =
        blob::decode_meta(&f.db.blob(meta_id).await.unwrap().unwrap()).unwrap()
    else {
        panic!("still a sliced file")
    };
    let second = &file.slices[1].parts[0];
    assert!(second.proof.as_ref().unwrap().set_id.is_some());
    assert_eq!(second.segments.missing, [] as [u32; 0]);
    let patch = f.db.article_repairs(&missing_article).await.unwrap().pop();
    if repost {
        assert!(patch.is_none());
        assert_eq!(second.segments.items[3].id, "");
        let member = blob::decode_meta(&f.db.blob(member_id).await.unwrap().unwrap()).unwrap();
        assert_eq!(member.file_parts()[0].segments.items[0].id, "");
        assert_eq!(member.file_parts()[0].offset, 21_000);
    } else {
        assert!(patch.is_some(), "the missing article was restored");
    }

    let node = vfs.lookup("/content/sliced.bin").await.unwrap().unwrap();
    let mut read = Vec::new();
    vfs.open(
        &node,
        infinidysk_vfs::Origin {
            delivery: infinidysk_vfs::Delivery::WebDav,
            client: "test".into(),
            player: None,
        },
    )
    .await
    .unwrap()
    .unwrap()
    .read_to_end(&mut read)
    .await
    .unwrap();
    assert!(read == expected, "the repaired range decrypts as posted");
    drop(publisher);
    drop(vfs);
    drop(repairs);
    drop(client);
    f.close().await;
}

#[tokio::test]
async fn worker_checks_the_16_gb_limit_before_discovery_only_for_repair() {
    // The data accounts for 15,999,999,999 bytes. Parity determines admission.
    worker_size_case(2, false, false).await;
    worker_size_case(1, false, false).await;
    worker_size_case(2, true, false).await;
}

#[tokio::test]
async fn a_repair_that_stops_early_wakes_the_import_waiting_for_it() {
    worker_size_case(2, false, true).await;
}

/// With `queued`, the NZB belongs to an import parked at its 15-minute retry step.
async fn worker_size_case(parity_bytes: u32, verify_only: bool, queued: bool) {
    use std::time::Duration;

    use infinidysk_core::{FileMeta, ItemKind, NzbFile, Segment, Segments, blob};
    use infinidysk_db::Item;
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{LoopbackServer, post};
    use tokio::sync::watch;

    let f = Fixture::new().await;
    let index = post("oversized-index", "set.par2", b"PAR2\0PKT", 8);
    let index_id = index[0].message_id.clone();
    let size = |i| 8_000_000 - u32::from(i == 2_000);
    let mut segments_xml = String::new();
    for i in 1..=2_000u32 {
        use std::fmt::Write as _;
        let _ = write!(
            segments_xml,
            "<segment bytes=\"{}\" number=\"{i}\">big-{i}@test</segment>",
            size(i)
        );
    }
    let xml = format!(
        "<nzb>\
         <file subject=\"big.bin\"><segments>{segments_xml}</segments></file>\
         <file subject=\"set.par2\"><segments>\
         <segment bytes=\"{parity_bytes}\" number=\"1\">{index_id}</segment>\
         </segments></file>\
         </nzb>"
    );
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: (1..=2_000u32)
                .map(|i| Segment {
                    id: format!("big-{i}@test"),
                    size: size(i),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: false,
            missing: Vec::new(),
            corrupt: Vec::new(),
        },
        proof: None,
    });
    let (nzb, meta_id) = (BlobId::new(), BlobId::new());
    let importing = infinidysk_db::QueueEntry {
        id: infinidysk_core::JobId::new(),
        created_at: 1,
        file_name: "input.nzb".into(),
        job_name: "input".into(),
        category: String::new(),
        priority: 0,
        post_processing: 0,
        nzb_blob: nzb,
        nzb_size: xml.len() as u64,
        total_bytes: 16_000_000_000,
        paused: false,
        retry_at: None,
        attempts: 4,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    let owner = if queued {
        f.db.enqueue(&importing, &blob::encode_nzb(xml.as_bytes()).unwrap())
            .await
            .unwrap();
        Owner::Queue(importing.id)
    } else {
        let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let mut item = Item::child(&parent, "big.bin", ItemKind::NzbFile).unwrap();
        item.nzb_blob = Some(nzb);
        item.meta_blob = Some(meta_id);
        item.size = Some(15_999_999_999);
        f.db.insert(
            &[item.clone()],
            &[
                (nzb, &blob::encode_nzb(xml.as_bytes()).unwrap()),
                (meta_id, &blob::encode_meta(&meta).unwrap()),
            ],
        )
        .await
        .unwrap();
        Owner::Item(item.id)
    };

    let server = LoopbackServer::start(index).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(8),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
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
    let health = Arc::new(
        infinidysk_health::Health::new(f.db.clone(), Arc::clone(&client), arr, settings).unwrap(),
    );
    let repair =
        f.db.request_par2(owner, verify_only, 0)
            .await
            .unwrap()
            .unwrap();
    if queued {
        let parked = infinidysk_db::now_ms() + 900_000;
        f.db.retry_job_after_par2(importing.id, repair, parked, "Waiting for PAR2 repair.")
            .await
            .unwrap();
        assert_eq!(f.db.queue().await.unwrap()[0].retry_at, Some(parked));
    }
    let job = f.db.claim_par2(1).await.unwrap().unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        repairs.attempt(&client, &publisher, &health, &job, &cancel),
    )
    .await
    .unwrap();
    let saved = f.db.par2_result(owner, verify_only).await.unwrap().unwrap();
    if verify_only {
        assert!(server.stat_commands() > 0, "{saved:?}");
        assert_eq!(saved.outcome, infinidysk_db::repair_jobs::DAMAGED);
    } else if parity_bytes == 1 {
        assert!(server.body_counts().contains_key(&index_id), "{saved:?}");
        // The stub index is deliberately incomplete. Discovery really did start.
        assert!(saved.reason.contains("Discovering PAR2 files"), "{saved:?}");
    } else {
        assert_eq!((saved.state, saved.attempts, saved.outcome), (5, 1, 0));
        assert_eq!(saved.next_at, saved.updated_at);
        assert_eq!((saved.transferred_bytes, saved.stored_bytes), (0, 0));
        assert_eq!(server.peak_connections(), 0);
        assert_eq!(server.body_commands(), 0);
        assert_eq!(server.stat_commands(), 0);
        assert_eq!(f.db.repair_files(None).await.unwrap(), []);
        assert!(saved.reason.contains("16 GB release size"), "{saved:?}");
        assert!(saved.reason.contains("Checking original NZB"), "{saved:?}");
    }
    if queued {
        // The import fails at its next poll instead of waiting out its 15 minutes.
        let woken = f.db.queue().await.unwrap();
        assert_eq!(woken[0].retry_at, None, "{woken:?}");
    }
    drop(publisher);
    drop(repairs);
    drop(client);
    f.close().await;
}

/// The release `tests/fixtures/repair.par2` protects, posted as `{prefix}-a`, `-b`, `-p`
/// (index) and `-v` (volume) articles, and its NZB.
fn protected_release(prefix: &str) -> ([Vec<infinidysk_testkit::Article>; 4], String) {
    use infinidysk_testkit::post;
    use std::fmt::Write as _;

    let index = include_bytes!("../../tests/fixtures/repair.par2");
    let volume = include_bytes!("../../tests/fixtures/repair.vol0+3.par2");
    let files = [
        ("a.mkv", "a", "a.bin", posted(100_000), 7000),
        ("b.bin", "b", "b.bin", posted(8192), 3000),
        ("proof.par2", "p", "proof.par2", index.to_vec(), 7000),
        (
            "proof.vol0+3.par2",
            "v",
            "proof.vol0+3.par2",
            volume.to_vec(),
            7000,
        ),
    ];
    let mut xml = "<nzb>".to_owned();
    let articles = files.map(|(subject, id, name, data, article_size)| {
        let articles = post(&format!("{prefix}-{id}"), name, &data, article_size);
        write!(xml, "<file subject=\"{subject}\"><segments>").unwrap();
        // Declared sizes order the early stop's probes, as a real NZB's would.
        for (i, article) in articles.iter().enumerate() {
            write!(
                xml,
                "<segment bytes=\"{}\" number=\"{}\">{}</segment>",
                article.wire.len(),
                i + 1,
                article.message_id
            )
            .unwrap();
        }
        xml.push_str("</segments></file>");
        articles
    });
    xml.push_str("</nzb>");
    (articles, xml)
}

/// A client with one connection that has one request in flight.
fn serial_client(
    server: &infinidysk_testkit::LoopbackServer,
    timeout: Duration,
    downloads: Arc<infinidysk_nntp::Downloads>,
) -> Arc<Client> {
    use infinidysk_nntp::{Endpoint, Pool, PoolConfig, Provider, TlsMode};

    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        timeout,
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: timeout,
            min_connections: 0,
        },
        downloads,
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

/// What the repair worker needs over `f`'s database, with default Health settings.
fn repair_services(
    f: &Fixture,
    client: &Arc<Client>,
) -> (Arc<Repairs>, Publisher, Arc<infinidysk_health::Health>) {
    use tokio::sync::watch;

    let repairs = install(client, f.db.clone(), f.root.join("repairs"));
    let vfs = Arc::new(
        infinidysk_vfs::Vfs::new(
            f.db.clone(),
            Arc::clone(client),
            infinidysk_stream::Budget::new(1_000_000),
            0,
            "/mnt",
        )
        .with_repair_publisher(),
    );
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    let (_, arr) = watch::channel(vec![]);
    let (_, settings) = watch::channel(infinidysk_health::Settings::default());
    let health =
        infinidysk_health::Health::new(f.db.clone(), Arc::clone(client), arr, settings).unwrap();
    (repairs, publisher, Arc::new(health))
}

#[tokio::test]
async fn a_queued_repair_stops_reading_at_adjacent_unavailable_articles() {
    use infinidysk_nntp::Downloads;
    use infinidysk_testkit::LoopbackServer;

    let f = Fixture::new().await;
    let ([a, b, index, volume], xml) = protected_release("stop");
    // Two neighbouring articles are gone. Without stored ranges, the boundary between
    // them cannot be known, so no amount of parity can place a repair.
    let unread: Vec<String> = a[5..]
        .iter()
        .chain(&b[1..])
        .map(|article| article.message_id.clone())
        .collect();
    let b_first = b[0].message_id.clone();
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3 && i != 4).then_some(article))
            .chain(b)
            .chain(index)
            .chain(volume),
    )
    .await
    .unwrap();
    // One connection reads one article at a time, so the stop point is exact.
    let client = serial_client(&server, Duration::from_secs(3), Downloads::new(4));
    let (repairs, publisher, health) = repair_services(&f, &client);
    let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
    queue.enable_par2();
    queue.update_rules(|rules| rules.check_percent = 100);
    let importing = queue
        .enqueue(
            &infinidysk_queue::Submission {
                file_name: "input.nzb",
                category: "test",
                priority: 0,
                post_processing: 0,
            },
            xml.as_bytes(),
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let owner = Owner::Queue(importing);
    assert_eq!(
        f.db.par2_result(owner, false).await.unwrap().unwrap().state,
        0
    );

    let before = server.body_counts();
    let job = f.db.claim_par2(i64::MAX).await.unwrap().unwrap();
    // Discovery reads only the first article, so this holds the source check itself,
    // partway through the first NZB file.
    let posted = infinidysk_queue::nzb::parse(xml.as_bytes()).unwrap();
    let (arrived, release) = server.hold_article(&posted.files[0].segments[1].id);
    let current = f.db.par2_result(owner, false).await.unwrap().unwrap();
    let mut other = f.db.par2_result(owner, false).await.unwrap().unwrap();
    other.claim_generation += 1;
    let cancel = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            repairs.attempt(&client, &publisher, &health, &job, &cancel),
            async {
                arrived.await.unwrap();
                let shown =
                    serde_json::to_value(api::job_status(&repairs, &publisher.vfs, current))
                        .unwrap();
                assert_eq!(shown["phase"], "Checking source files");
                assert_eq!(
                    shown["progress"],
                    serde_json::json!({ "unit": "posted_files", "completed": 0, "total": 4 })
                );
                let shown =
                    serde_json::to_value(api::job_status(&repairs, &publisher.vfs, other)).unwrap();
                assert!(
                    shown["phase"].is_null() && shown["progress"].is_null(),
                    "another claim never shows this attempt's step: {shown}"
                );
                release.send(()).unwrap();
            }
        );
    })
    .await
    .unwrap();
    let saved = f.db.par2_result(owner, false).await.unwrap().unwrap();
    assert_eq!((saved.state, saved.attempts, saved.outcome), (5, 1, 0));
    assert_eq!(saved.next_at, saved.updated_at, "no retry");
    assert!(
        saved.reason.contains("adjacent unavailable articles"),
        "{saved:?}"
    );
    assert!(
        saved
            .reason
            .starts_with("repair unavailable: Checking source files: "),
        "{}",
        saved.reason
    );
    assert_eq!(saved.missing_requests, 2);
    // One probe of each PAR2 file finds a length no source has, so `b.bin` is the only
    // later posting and its own source needs it: nothing after the gap is read. The
    // PAR2 files declare sizes furthest from a source, so `b.bin` needs no probe.
    // Discovery reads the first article of every other file once to classify it.
    let after = server.body_counts();
    for id in &unread {
        assert_eq!(after.get(id), before.get(id), "{id} was read after the gap");
    }
    assert_eq!(
        after.get(&b_first).copied().unwrap_or(0),
        before.get(&b_first).copied().unwrap_or(0) + 1
    );
    assert_eq!(f.db.repair_files(None).await.unwrap(), []);
    drop(publisher);
    drop(repairs);
    drop(client);
    f.close().await;
}

/// The read an interruption catches in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldRead {
    Discovery,
    Reconstruction,
    FinalVerification,
}

#[tokio::test]
async fn an_interrupted_repair_publishes_nothing_and_lets_the_next_job_run() {
    for held in [
        HeldRead::Discovery,
        HeldRead::Reconstruction,
        HeldRead::FinalVerification,
    ] {
        for deadline in [false, true] {
            interrupt_repair(held, deadline).await;
        }
    }
}

/// Bounds every wait that only a defect can prolong.
const LIVENESS: Duration = Duration::from_secs(30);

/// Interrupts a running repair by its one-hour deadline or a manual cancel while the
/// provider holds the reply to `held`.
async fn interrupt_repair(held: HeldRead, deadline: bool) {
    use infinidysk_nntp::Downloads;
    use infinidysk_testkit::LoopbackServer;
    use tokio::sync::oneshot;

    let case = format!("{held:?}, deadline: {deadline}");
    let f = Fixture::new().await;
    let (first, first_xml) = protected_release("first");
    let (next, next_xml) = protected_release("next");
    let [a, b, index, volume] = &first;
    let [missing, intact, last, index, parity] =
        [&a[3], &a[8], &b[2], &index[0], &volume[1]].map(|article| article.message_id.clone());
    let server = LoopbackServer::start(
        first
            .into_iter()
            .chain(next)
            .flatten()
            .filter(|article| article.message_id != missing),
    )
    .await
    .unwrap();
    let downloads = Downloads::new(1);
    // A reply may take a third of this timeout, so the transport outlasts the deadline.
    let client = serial_client(&server, Duration::from_hours(6), Arc::clone(&downloads));
    let (repairs, publisher, health) = repair_services(&f, &client);
    let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
    let submit = async |file_name: &str, xml: &str| {
        let job = infinidysk_queue::Submission {
            file_name,
            category: "test",
            priority: 0,
            post_processing: 0,
        };
        let owner = Owner::Queue(queue.enqueue(&job, xml.as_bytes()).await.unwrap());
        let repair = f.db.request_par2(owner, false, 0).await.unwrap().unwrap();
        (owner, repair)
    };
    let reads = |id: &str| server.body_counts().get(id).copied().unwrap_or(0);
    let first_reads = || {
        let mut reads = server.body_counts();
        reads.retain(|id, _| id.starts_with("first-"));
        reads
    };
    let reached = async |arrival: oneshot::Receiver<()>| {
        tokio::time::timeout(LIVENESS, arrival)
            .await
            .unwrap_or_else(|_| panic!("{case}: the repair never sent the held read"))
            .unwrap();
    };
    // Only the jump itself is paused, so no liveness timeout spans it.
    let advance = async |by: Duration| {
        tokio::time::pause();
        tokio::time::advance(by).await;
        tokio::time::resume();
    };
    let mut time_left = Duration::from_hours(1);

    let (interrupted, repair) = submit("first.nzb", &first_xml).await;
    let mut changes = f.db.subscribe();
    let discovery = held == HeldRead::Discovery;
    let (arrival, mut release) = server.hold_article(if discovery { &index } else { &parity });
    let stop = tokio_util::sync::CancellationToken::new();
    let worker = tokio::spawn(repairs.run(Arc::clone(&client), publisher, health, stop.clone()));
    reached(arrival).await;
    if discovery {
        assert_eq!(server.body_commands(), 1, "{case}");
    } else {
        // Only the damage found in the sources makes the repair read past the volume's
        // first article. Each later pass reads every intact source article once, `b.bin`
        // last: one pass feeds the solver, the next verifies the rebuilt files.
        assert!(reads(&missing) > 0, "{case}");
        let (scanned, scanned_last) = (reads(&intact), reads(&last));
        if deadline && held == HeldRead::Reconstruction {
            // A single one-hour jump would also pass with a shorter deadline. The next
            // read proves that the repair still runs after 59 minutes.
            let spent = Duration::from_mins(59);
            advance(spent).await;
            time_left -= spent;
        }
        let passes = if held == HeldRead::Reconstruction {
            1
        } else {
            2
        };
        for pass in 1..=passes {
            // Armed before the reply in flight is released, so no read slips past.
            let (arrival, next_release) = server.hold_article(&intact);
            std::mem::replace(&mut release, next_release)
                .send(())
                .unwrap();
            reached(arrival).await;
            assert_eq!(
                (reads(&intact), reads(&last)),
                (scanned + pass, scanned_last + pass - 1),
                "{case}"
            );
        }
    }

    // Queued while the lane is busy, so the interrupted job always ran first.
    let (following, _) = submit("next.nzb", &next_xml).await;
    let sent = first_reads();
    let before = infinidysk_db::now_ms();
    let jump = if deadline {
        time_left
    } else {
        f.db.cancel_par2(repair, before).await.unwrap();
        // The worker polls for a cancel every two seconds.
        Duration::from_secs(2)
    };
    advance(jump).await;
    let saved = settled(&f.db, &mut changes, interrupted).await;
    let after = infinidysk_db::now_ms();
    assert_eq!(
        (saved.attempts, saved.outcome, saved.stored_bytes),
        (1, 0, 0),
        "{case}"
    );
    if deadline {
        // Health policy §7.2: the next of three attempts waits six hours.
        let cooldown = 6 * 3_600_000;
        assert_eq!(
            (saved.state, saved.reason.as_str()),
            (4, "repair time limit reached"),
            "{case}"
        );
        assert!(
            (before + cooldown..=after + cooldown).contains(&saved.next_at),
            "{case}: {saved:?}"
        );
    } else {
        assert_eq!(
            (saved.state, saved.reason.as_str()),
            (6, "cancelled"),
            "{case}"
        );
        assert_eq!(saved.next_at, saved.updated_at, "{case}: no retry");
    }

    // The result did not need the reply. Its permit returns only after the reply drains
    // or the socket is discarded.
    release.send(()).unwrap();
    let verified = settled(&f.db, &mut changes, following).await;
    assert_eq!(
        (verified.state, verified.attempts, verified.verified_bytes),
        (2, 1, 108_192),
        "{case}: {verified:?}"
    );
    let kept = f.db.par2_result(interrupted, false).await.unwrap().unwrap();
    assert_eq!(
        (kept.state, kept.attempts, kept.next_at),
        (saved.state, saved.attempts, saved.next_at),
        "{case}"
    );
    assert_eq!(first_reads(), sent, "{case}: read after the interruption");
    assert_eq!(f.db.repair_files(None).await.unwrap(), [], "{case}");
    assert_eq!(downloads.available_permits(), 1, "{case}");
    assert_eq!(
        (client.free_permits(), client.background_free_permits()),
        (Some(1), Some(1)),
        "{case}"
    );
    assert_eq!(client.stats()[0].busy, 0, "{case}");

    stop.cancel();
    tokio::time::timeout(LIVENESS, worker)
        .await
        .unwrap_or_else(|_| panic!("{case}: the worker did not stop"))
        .unwrap();
    f.close().await;
}

/// Shutdown while a rebuilt article waits for the lifecycle lock, before the first
/// staging write.
#[tokio::test]
async fn shutdown_before_staging_refunds_the_attempt_and_the_next_claim_repairs() {
    use infinidysk_nntp::Downloads;
    use infinidysk_testkit::LoopbackServer;
    use tokio_util::sync::CancellationToken;

    let f = Fixture::new().await;
    let (articles, xml) = protected_release("staging");
    let missing = articles[0][3].message_id.clone();
    let server = LoopbackServer::start(
        articles
            .into_iter()
            .flatten()
            .filter(|article| article.message_id != missing),
    )
    .await
    .unwrap();
    let downloads = Downloads::new(1);
    let client = serial_client(&server, LIVENESS, Arc::clone(&downloads));
    let (repairs, publisher, health) = repair_services(&f, &client);
    let vfs = Arc::clone(&publisher.vfs);
    let submission = infinidysk_queue::Submission {
        file_name: "input.nzb",
        category: "test",
        priority: 0,
        post_processing: 0,
    };
    let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
    let owner = Owner::Queue(queue.enqueue(&submission, xml.as_bytes()).await.unwrap());
    let repair = f.db.request_par2(owner, false, 0).await.unwrap().unwrap();
    // One earlier failure, so the refund must return only the interrupted attempt.
    let failed = f.db.claim_par2(0).await.unwrap().unwrap();
    f.db.finish_par2(failed.claim(), 4, "earlier failure", 0, 0, 0, Some(0), 0)
        .await
        .unwrap();
    let stored = repairs.used_bytes().await.unwrap();

    let stop = CancellationToken::new();
    let held = repairs.lifecycle.lock().await;
    let worker = Box::pin(Arc::clone(&repairs).run(
        Arc::clone(&client),
        publisher,
        Arc::clone(&health),
        stop.clone(),
    ));
    let interrupt = async {
        repairs.staging.notified().await;
        let running = f.db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!(
            (running.id, running.state, running.attempts),
            (repair, 1, 2)
        );
        let sent = server.body_counts();
        stop.cancel();
        (running, sent)
    };
    let ((), (running, sent)) =
        tokio::time::timeout(LIVENESS, async { tokio::join!(worker, interrupt) })
            .await
            .expect("the worker stops without the lifecycle lock");
    drop(held);

    assert_eq!(server.body_counts(), sent, "read after the shutdown");
    assert_eq!(f.db.repair_files(None).await.unwrap(), []);
    assert_eq!(repairs.used_bytes().await.unwrap(), stored);
    assert_eq!(downloads.available_permits(), 1);
    assert_eq!(
        (client.free_permits(), client.background_free_permits()),
        (Some(1), Some(1))
    );
    assert_eq!(client.stats()[0].busy, 0);
    let saved = f.db.par2_result(owner, false).await.unwrap().unwrap();
    assert_eq!(
        (
            saved.state,
            saved.attempts,
            saved.stored_bytes,
            saved.started_at
        ),
        (4, 1, 0, None)
    );
    // A restart for changed metadata is also due at once, but saves another reason.
    assert_eq!(saved.reason, "interrupted; retrying");
    // The retry time is taken just before the save, so the two can differ slightly.
    assert!(saved.next_at <= saved.updated_at, "{saved:?}");

    let retry = f.db.claim_par2(saved.next_at).await.unwrap().unwrap();
    assert_eq!(
        (retry.id, retry.nzb_blob, retry.generation, retry.attempts),
        (repair, running.nzb_blob, running.generation, 2)
    );
    assert_ne!(retry.claim(), running.claim());
    // The stopped worker also shut its publisher down.
    let publisher = Publisher::new(Arc::clone(&repairs), vfs).unwrap();
    tokio::time::timeout(
        LIVENESS,
        repairs.attempt(
            &client,
            &publisher,
            &health,
            &retry,
            &CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    let repaired = f.db.par2_result(owner, false).await.unwrap().unwrap();
    assert_eq!(
        (repaired.state, repaired.attempts),
        (3, 2),
        "{}",
        repaired.reason
    );
    let body = tokio::time::timeout(LIVENESS, client.repaired(&missing, None))
        .await
        .expect("no reader permit is left held after the repair")
        .unwrap()
        .unwrap();
    assert_eq!(body.data, posted(100_000)[21_000..28_000]);
    f.close().await;
}

/// A repaired article that is lost for good before the import reads it: the job fails, so
/// the Arr can look for another release. A retry could never bring the file back.
#[tokio::test]
async fn an_import_whose_repaired_article_is_lost_fails_instead_of_retrying() {
    use infinidysk_testkit::LoopbackServer;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stored {
        Intact,
        Deleted,
        Corrupt,
    }
    for stored in [Stored::Intact, Stored::Deleted, Stored::Corrupt] {
        let f = Fixture::new().await;
        let (articles, xml) = protected_release("lost");
        let missing = articles[0][3].message_id.clone();
        let server = LoopbackServer::start(
            articles
                .into_iter()
                .flatten()
                .filter(|article| article.message_id != missing),
        )
        .await
        .unwrap();
        let client = serial_client(&server, LIVENESS, infinidysk_nntp::Downloads::new(1));
        let (repairs, publisher, health) = repair_services(&f, &client);
        let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
        queue.enable_par2();
        queue.update_rules(|rules| rules.check_percent = 100);
        let submission = infinidysk_queue::Submission {
            file_name: "input.nzb",
            category: "test",
            priority: 0,
            post_processing: 0,
        };
        let importing = queue.enqueue(&submission, xml.as_bytes()).await.unwrap();
        assert!(queue.process_next().await);
        let job = f.db.claim_par2(i64::MAX).await.unwrap().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        repairs
            .attempt(&client, &publisher, &health, &job, &cancel)
            .await;
        let repaired = f.db.par2_result(Owner::Queue(importing), false).await;
        let repaired = repaired.unwrap().unwrap();
        assert_eq!(repaired.state, 3, "{}", repaired.reason);
        let patches = f.db.article_repairs(&missing).await.unwrap();
        assert_eq!(patches.len(), 1);
        let path = f
            .root
            .join("repairs")
            .join(format!("{}.patch", patches[0].id));
        match stored {
            Stored::Intact => {}
            Stored::Deleted => std::fs::remove_file(&path).unwrap(),
            Stored::Corrupt => {
                let mut bytes = std::fs::read(&path).unwrap();
                *bytes.last_mut().unwrap() ^= 1;
                std::fs::write(&path, bytes).unwrap();
            }
        }

        assert!(queue.process_next().await);
        assert_eq!(f.db.queue().await.unwrap(), [], "{stored:?}");
        let entry = f.db.history_entry(importing).await.unwrap().unwrap();
        assert_eq!(
            entry.status == infinidysk_db::JobStatus::Completed,
            stored == Stored::Intact,
            "{stored:?}: {entry:?}"
        );
        drop((queue, publisher, repairs, client));
        f.close().await;
    }
}

/// The repairs folder breaks after the import's repair succeeded. The import waits for it,
/// but must not read the whole file from the providers again on every retry.
#[tokio::test]
async fn an_import_waits_for_an_unreadable_repair_without_provider_reads() {
    use infinidysk_testkit::LoopbackServer;
    use std::os::unix::fs::PermissionsExt as _;

    for listed in [false, true] {
        let f = Fixture::new().await;
        let (articles, mut xml) = protected_release("unreadable");
        let missing = articles[0][3].message_id.clone();
        if !listed {
            let id = xml.find(&missing).unwrap();
            let start = xml[..id].rfind("<segment ").unwrap();
            let end = id + xml[id..].find("</segment>").unwrap() + "</segment>".len();
            xml.replace_range(start..end, "");
        }
        let posted = articles.into_iter().flatten();
        let server = LoopbackServer::start(posted.filter(|a| a.message_id != missing))
            .await
            .unwrap();
        let client = serial_client(&server, LIVENESS, infinidysk_nntp::Downloads::new(1));
        let (repairs, publisher, health) = repair_services(&f, &client);
        let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
        queue.enable_par2();
        queue.update_rules(|rules| rules.check_percent = 100);
        let submission = infinidysk_queue::Submission {
            file_name: "input.nzb",
            category: "test",
            priority: 0,
            post_processing: 0,
        };
        let importing = queue.enqueue(&submission, xml.as_bytes()).await.unwrap();
        assert!(queue.process_next().await);
        let job = f.db.claim_par2(i64::MAX).await.unwrap().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        repairs
            .attempt(&client, &publisher, &health, &job, &cancel)
            .await;
        let repaired = f.db.par2_result(Owner::Queue(importing), false).await;
        let repaired = repaired.unwrap().unwrap();
        assert_eq!(repaired.state, 3, "{}", repaired.reason);
        drop((queue, publisher, health, repairs, client));

        // Another program opened the folder to its group. infinidysk restarts.
        let folder = f.root.join("repairs");
        let mode = |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode));
        mode(0o775).unwrap();
        let client = serial_client(&server, LIVENESS, infinidysk_nntp::Downloads::new(1));
        let services = repair_services(&f, &client);
        let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
        queue.enable_par2();
        let reads = server.body_commands();
        for _ in 0..2 {
            assert!(queue.process_next().await);
            let waiting = f.db.queue().await.unwrap();
            assert_eq!(
                waiting[0].last_error.as_deref(),
                Some("local repair unavailable: repair directory cannot be opened")
            );
            f.db.requeue_stuck(importing, "due now").await.unwrap();
        }
        assert_eq!(server.body_commands(), reads);

        mode(0o700).unwrap();
        assert!(queue.process_next().await);
        let entry = f.db.history_entry(importing).await.unwrap().unwrap();
        assert_eq!(
            entry.status,
            infinidysk_db::JobStatus::Completed,
            "{entry:?}"
        );
        drop((queue, services, client));
        f.close().await;
    }
}

/// Neither a store that cannot open nor a repair that never got to its end may read from
/// the providers for ever.
#[tokio::test]
async fn a_repair_that_cannot_finish_ends_without_provider_reads() {
    use infinidysk_testkit::LoopbackServer;
    use std::os::unix::fs::PermissionsExt as _;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fault {
        SharedFolder,
        NoFolder,
        Crash,
    }
    for fault in [Fault::SharedFolder, Fault::NoFolder, Fault::Crash] {
        let f = Fixture::new().await;
        let folder = f.root.join("repairs");
        match fault {
            Fault::SharedFolder => {
                if !folder.exists() {
                    std::fs::create_dir(&folder).unwrap();
                }
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o775)).unwrap();
            }
            Fault::NoFolder => {
                if folder.exists() {
                    std::fs::remove_dir_all(&folder).unwrap();
                }
                std::os::unix::fs::symlink(f.root.join("nowhere"), &folder).unwrap();
            }
            Fault::Crash => {}
        }
        let (articles, xml) = protected_release("unfinished");
        let missing = articles[0][3].message_id.clone();
        let posted = articles.into_iter().flatten();
        let server = LoopbackServer::start(posted.filter(|a| a.message_id != missing))
            .await
            .unwrap();
        let client = serial_client(&server, LIVENESS, infinidysk_nntp::Downloads::new(1));
        let (repairs, publisher, health) = repair_services(&f, &client);
        let submission = infinidysk_queue::Submission {
            file_name: "input.nzb",
            category: "test",
            priority: 0,
            post_processing: 0,
        };
        let queue = infinidysk_queue::Queue::new(f.db.clone(), Arc::clone(&client));
        let owner = Owner::Queue(queue.enqueue(&submission, xml.as_bytes()).await.unwrap());
        f.db.request_par2(owner, false, 0).await.unwrap().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        for attempt in 1..=3 {
            let job = f.db.claim_par2(i64::MAX).await.unwrap().unwrap();
            assert_eq!(job.attempts, attempt, "{fault:?}");
            if fault == Fault::Crash {
                f.db.resume_par2(infinidysk_db::now_ms()).await.unwrap();
            } else {
                repairs
                    .attempt(&client, &publisher, &health, &job, &cancel)
                    .await;
            }
        }
        if fault == Fault::Crash {
            let job = f.db.claim_par2(i64::MAX).await.unwrap().unwrap();
            repairs
                .attempt(&client, &publisher, &health, &job, &cancel)
                .await;
        }
        let ended = f.db.par2_result(owner, false).await.unwrap().unwrap();
        assert_eq!(ended.state, 5, "{fault:?}: {}", ended.reason);
        assert!(
            ended.reason.starts_with("Retry limit reached: "),
            "{fault:?}: {}",
            ended.reason
        );
        assert!(f.db.claim_par2(i64::MAX).await.unwrap().is_none());
        assert_eq!(server.body_commands(), 0, "{fault:?}");
        assert_eq!(server.stat_commands(), 0, "{fault:?}");
        drop((queue, repairs, publisher, health, client));
        f.close().await;
    }
}

/// The saved result of `owner`'s repair once the worker has let go of the job. A cancel
/// shows its final state while the worker still runs.
async fn settled(
    db: &Db,
    changes: &mut tokio::sync::broadcast::Receiver<infinidysk_db::Change>,
    owner: Owner,
) -> infinidysk_db::repair_jobs::Job {
    tokio::time::timeout(LIVENESS, async {
        loop {
            let job = db.par2_result(owner, false).await.unwrap().unwrap();
            if !matches!(job.state, 0 | 1) && job.started_at.is_none() {
                return job;
            }
            // Subscribed before the worker started, so a result saved since the read is
            // already waiting here. A lagged receiver only means reading again.
            let _ = changes.recv().await;
        }
    })
    .await
    .expect("the worker saves a result")
}

#[tokio::test]
async fn multi_set_repair_accounts_for_retained_patches_and_rolls_back_atomically_on_memory_limit()
{
    use std::time::Duration;

    use infinidysk_core::{FileMeta, ItemKind, NzbFile, Segment, Segments, blob};
    use infinidysk_db::Item;
    use infinidysk_nntp::{
        Downloads, Endpoint, MAX_DECODED_LEN, Pool, PoolConfig, Provider, TlsMode,
    };
    use infinidysk_testkit::{LoopbackServer, post};
    use tokio::sync::watch;

    const SET1_INDEX: &[u8] = include_bytes!("../../../par2/tests/fixtures/set.par2");
    const SET1_VOL: &[u8] = include_bytes!("../../../par2/tests/fixtures/set.vol0+3.par2");
    const SET2_INDEX: &[u8] = include_bytes!("../../../par2/tests/fixtures/odd.par2");
    const SET2_VOL: &[u8] = include_bytes!("../../../par2/tests/fixtures/odd.vol5+3.par2");

    let make_bytes = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|i: usize| (i * 31 + i / 251).to_le_bytes()[0])
            .collect()
    };

    let f = Fixture::new().await;
    // Set 1 (`set.par2`, 4096 B slices): `a.bin` (100 KB, 12 288 B aligned articles, article 1
    // missing -> 3 slices, 1 retained 12 288 B patch) + `b.bin` (1 article).
    let a_bytes = make_bytes(100_000);
    let b_bytes = make_bytes(8_192);
    let a = post("ms-a", "a.bin", &a_bytes, 12_288);
    let b = post("ms-b", "b.bin", &b_bytes, 8_192);
    let idx1 = post("ms-idx1", "set1.par2", SET1_INDEX, 7_000);
    let vol1 = post("ms-vol1", "set1.vol0+3.par2", SET1_VOL, 7_000);

    // Set 2 (`odd.par2`, 128 B slices): many small articles so Set 2's layout working set
    // exceeds Set 1's temporary peak, putting Set 2 over budget specifically because Set 1's
    // retained 12 288 B patch reduced `limits.memory_bytes`.
    let odd_index = infinidysk_par2::read(SET2_INDEX);
    let mut odd_files = Vec::new();
    for (i, file) in odd_index.files.iter().enumerate() {
        let len = usize::try_from(file.length).unwrap();
        let bytes = make_bytes(len);
        odd_files.push((
            format!("odd-{i}.bin"),
            post(&format!("ms-odd-{i}"), &format!("odd-{i}.bin"), &bytes, 2),
        ));
    }
    let idx2 = post("ms-idx2", "set2.par2", SET2_INDEX, 7_000);
    let vol2 = post("ms-vol2", "set2.vol5+3.par2", SET2_VOL, 7_000);

    let missing_a = a[1].message_id.clone();
    let missing_odd = odd_files[0].1[64].message_id.clone();
    let xml = {
        let mut out = String::from("<nzb>");
        let mut all: Vec<(&str, &[infinidysk_testkit::Article])> = vec![
            ("a.bin", &a),
            ("b.bin", &b),
            ("set1.par2", &idx1),
            ("set1.vol0+3.par2", &vol1),
            ("set2.par2", &idx2),
            ("set2.vol5+3.par2", &vol2),
        ];
        for (name, arts) in &odd_files {
            all.push((name.as_str(), arts.as_slice()));
        }
        for (name, arts) in all {
            use std::fmt::Write as _;
            let _ = write!(out, "<file subject=\"{name}\"><segments>");
            for (i, art) in arts.iter().enumerate() {
                let _ = write!(
                    out,
                    "<segment bytes=\"12288\" number=\"{}\">{}</segment>",
                    i + 1,
                    art.message_id
                );
            }
            out.push_str("</segments></file>");
        }
        out.push_str("</nzb>");
        out
    };
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: a
                .iter()
                .enumerate()
                .map(|(i, art)| Segment {
                    id: art.message_id.clone(),
                    size: if i == a.len() - 1 {
                        u32::try_from(a_bytes.len() - i * 12_288).unwrap()
                    } else {
                        12_288
                    },
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: false,
            missing: vec![1],
            corrupt: Vec::new(),
        },
        proof: None,
    });
    let parent = f.db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&parent, "a.bin", ItemKind::NzbFile).unwrap();
    let (nzb_id, meta_id) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb_id);
    item.meta_blob = Some(meta_id);
    item.size = Some(a_bytes.len() as u64);
    f.db.insert(
        &[item.clone()],
        &[
            (nzb_id, &blob::encode_nzb(xml.as_bytes()).unwrap()),
            (meta_id, &blob::encode_meta(&meta).unwrap()),
        ],
    )
    .await
    .unwrap();

    let server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter_map(|(i, art)| (i != 1).then_some(art.clone()))
            .chain(b)
            .chain(odd_files.iter().enumerate().flat_map(|(fi, (_, arts))| {
                arts.iter()
                    .enumerate()
                    .filter_map(move |(ai, art)| (!(fi == 0 && ai == 64)).then_some(art.clone()))
            }))
            .chain(idx1)
            .chain(vol1.iter().cloned())
            .chain(idx2)
            .chain(vol2),
    )
    .await
    .unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .unwrap();
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(32),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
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

    // Tight budget: enough for worker reserve + discovery + Set 1, and enough for Set 2 alone,
    // but after Set 1 retains its 12 288 B patch + proof, Set 2 runs out of memory and neither
    // set publishes (atomic all-set rollback).
    let mut tight = worker::Progress::default();
    tight.memory = 8_000_000 + MAX_DECODED_LEN + 166_000;
    let err = repairs
        .perform(
            &client,
            &publisher,
            &health,
            &job,
            &tokio_util::sync::CancellationToken::new(),
            &tight,
        )
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<worker::Unavailable>().is_some(),
        "{err:?}"
    );
    assert!(err.to_string().contains("memory"), "{err}");
    assert!(
        server
            .body_counts()
            .get(&vol1[1].message_id)
            .copied()
            .unwrap_or(0)
            >= 1,
        "Set 1 must have run supplemental recovery before Set 2 failed on memory"
    );
    assert!(
        f.db.article_repairs(&missing_a).await.unwrap().is_empty(),
        "first set patches must not publish when second set hits the memory limit"
    );
    assert!(
        f.db.article_repairs(&missing_odd).await.unwrap().is_empty(),
        "second set patches must not publish on memory refusal"
    );

    // Adding back exactly Set 1's 12 288 B retained patch lets both sets repair and publish
    // atomically, proving the failure above came from multi-set patch retention.
    let mut enough = worker::Progress::default();
    enough.memory = tight.memory + 12_288;
    let (state, reason, _, _) = settle(
        repairs
            .perform(
                &client,
                &publisher,
                &health,
                &job,
                &tokio_util::sync::CancellationToken::new(),
                &enough,
            )
            .await
            .unwrap(),
    );
    assert_eq!(state, 3, "repaired both sets: {reason}");
    assert_eq!(f.db.article_repairs(&missing_a).await.unwrap().len(), 1);
    assert_eq!(f.db.article_repairs(&missing_odd).await.unwrap().len(), 1);
    drop(publisher);
    drop(repairs);
    drop(client);
    f.close().await;
}

#[test]
fn file_meta_heap_bytes_includes_multipart_and_sliced_container_capacities() {
    use infinidysk_core::{
        ByteRange, FileMeta, FilePart, MultipartFile, Segment, Segments, Slice, SlicedFile,
        crypt::{Crypt, Key},
    };

    let make_part = || FilePart {
        segments: Segments {
            items: vec![Segment {
                id: "seg@test".to_owned(),
                size: 100,
                number: None,
                fallbacks: Vec::new(),
            }],
            sizes_trusted: true,
            missing: Vec::new(),
            corrupt: Vec::new(),
        },
        offset: 0,
        data: ByteRange { start: 0, end: 100 },
        split_after: false,
        proof: None,
    };

    let mut parts = Vec::with_capacity(64);
    parts.push(make_part());
    let part_inner = worker::file_meta_heap_bytes(&FileMeta::Nzb(infinidysk_core::NzbFile {
        segments: parts[0].segments.clone(),
        proof: None,
    }));
    let multi = FileMeta::Multipart(MultipartFile { parts, crypt: None });
    assert_eq!(
        worker::file_meta_heap_bytes(&multi),
        64 * size_of::<FilePart>() + part_inner
    );

    let mut slice_parts = Vec::with_capacity(32);
    slice_parts.push(make_part());
    let mut slices = Vec::with_capacity(16);
    slices.push(Slice {
        parts: slice_parts,
        crypt: Crypt {
            key: Key::Aes256([0; 32]),
            iv: [0; 16],
            size: 100,
        },
        skip: 0,
    });
    let sliced = FileMeta::Sliced(SlicedFile { slices });
    assert_eq!(
        worker::file_meta_heap_bytes(&sliced),
        16 * size_of::<Slice>() + 32 * size_of::<FilePart>() + part_inner
    );
}

/// Publishes a repair for each of `ids` beside the fixture's, at distinct offsets from `base`.
async fn publish_ids(f: &Fixture, base: u64, ids: &[&str]) {
    let patches: Vec<Patch> = (0u64..)
        .zip(ids)
        .map(|(n, id)| {
            let mut patch = f.patch.clone();
            patch.id = PatchId::new();
            patch.source.message_id = Some((*id).into());
            let start = base + n * 1000;
            patch.source.range = ByteRange {
                start,
                end: start + DATA.len() as u64,
            };
            patch
        })
        .collect();
    assert!(
        f.db.publish_patches((), &f.source, &patches)
            .await
            .expect("publish")
    );
}

/// Waits until the background rebuild a read started has made `id` known.
async fn known_after_rebuild(repairs: &Repairs, id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while repairs.cached(id).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the negative lookup is rebuilt");
}

fn set_retry_at(repairs: &Repairs, at: Option<Instant>) {
    repairs.known.lock().unwrap().retry_at = at;
}

#[tokio::test]
async fn the_negative_lookup_pages_and_grows_without_missing_a_stored_repair() {
    let f = Fixture::new().await;
    f.publish().await;
    let ids = [
        "0@loopback",
        "1@loopback",
        "2@loopback",
        "3@loopback",
        "4@loopback",
    ];
    publish_ids(&f, 100_000, &ids).await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    assert!(!repairs.stored("unrelated@loopback").await.unwrap());
    known_after_rebuild(&repairs, "repair@loopback").await;
    // Six IDs span three pages and overfill the first filter, so the scan restarts larger.
    const { assert!(PAGE < 6 && 6 * 16 > known::MIN_BITS) };
    for id in ids.iter().chain(&["repair@loopback"]) {
        assert_eq!(repairs.cached(id), Some(true), "{id}");
    }
    assert!(repairs.known.lock().unwrap().bits > known::MIN_BITS);
    assert_eq!(repairs.scans.load(Ordering::Relaxed), 1);
    f.close().await;
}

#[tokio::test]
async fn stale_and_failed_rebuilds_ask_sql_and_never_rescan_on_every_read() {
    let f = Fixture::new().await;
    f.publish().await;
    let client = Client::new([]);
    let repairs = install(&client, f.db.clone(), f.root.join("repairs"));
    assert!(!repairs.stored("unrelated@loopback").await.unwrap());
    known_after_rebuild(&repairs, "repair@loopback").await;
    let scans = || repairs.scans.load(Ordering::Relaxed);
    assert_eq!(scans(), 1);

    // A publication retires the filter, and a scan that began before it is discarded.
    let epoch = f.db.repair_epoch();
    publish_ids(&f, 100_000, &["late@loopback"]).await;
    assert_eq!(repairs.cached("late@loopback"), None);
    assert!(
        repairs
            .scan_known(epoch, known::MIN_BITS)
            .await
            .unwrap()
            .is_none()
    );
    // Until the next rebuild is due, reads ask SQL for their own ID and start no scan.
    set_retry_at(&repairs, Some(Instant::now() + Duration::from_secs(3600)));
    for _ in 0..10 {
        assert!(repairs.stored("late@loopback").await.unwrap());
        assert!(!repairs.stored("unrelated@loopback").await.unwrap());
    }
    tokio::task::yield_now().await;
    assert_eq!(scans(), 1);
    set_retry_at(&repairs, None);
    assert!(repairs.stored("late@loopback").await.unwrap());
    known_after_rebuild(&repairs, "late@loopback").await;
    assert_eq!(repairs.cached("late@loopback"), Some(true));
    assert_eq!(scans(), 2);

    // A failed rebuild leaves no filter, so no read can see a false miss, and the
    // reads that fail with it start no further scan.
    publish_ids(&f, 200_000, &["last@loopback"]).await;
    set_retry_at(&repairs, None);
    f.db.close().await;
    assert!(repairs.stored("last@loopback").await.is_err());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while repairs.known.lock().unwrap().retry_at.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the rebuild fails");
    assert_eq!(repairs.cached("last@loopback"), None);
    assert!(repairs.stored("last@loopback").await.is_err());
    assert_eq!(scans(), 3);
    f.close().await;
}
