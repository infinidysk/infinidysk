//! What a repair may claim and publish: encrypted archive headers that do not decode, from
//! the first import to the retry, and sources that several checks or PAR2 sets describe.
//! Each test runs the queue and the repair worker by hand, without a background polling loop.
use std::fmt::Write as _;
use std::io::SeekFrom;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::JobId;
use infinidysk_db::{HistoryEntry, JobStatus, repair::Owner, repair_jobs::Job};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::{Article, LoopbackServer, post};
use infinidysk_vfs::{Delivery, Origin, Vfs};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Fixture, posted};
use crate::repair::{Publisher, Repairs, api, install};

struct Case {
    server: LoopbackServer,
    queue: Queue,
    id: JobId,
    client: Arc<Client>,
    repairs: Arc<Repairs>,
    publisher: Publisher,
}

impl Case {
    /// Queues `files` as one NZB; `par2` is the repair opt-in.
    async fn new(
        f: &Fixture,
        files: &[(&str, Vec<Article>)],
        password: Option<&str>,
        par2: bool,
    ) -> Self {
        let mut xml = String::from("<nzb>");
        if let Some(password) = password {
            write!(
                xml,
                r#"<head><meta type="password">{password}</meta></head>"#
            )
            .unwrap();
        }
        for (name, articles) in files {
            write!(xml, r#"<file subject="{name}"><segments>"#).unwrap();
            for (i, article) in articles.iter().enumerate() {
                write!(
                    xml,
                    r#"<segment bytes="{}" number="{}">{}</segment>"#,
                    article.wire.len(),
                    i + 1,
                    article.message_id
                )
                .unwrap();
            }
            xml.push_str("</segments></file>");
        }
        xml.push_str("</nzb>");
        let server = LoopbackServer::start(files.iter().flat_map(|(_, a)| a.iter().cloned()))
            .await
            .unwrap();
        let timeout = Duration::from_secs(5);
        let pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                timeout,
            )
            .unwrap(),
            PoolConfig {
                max_connections: 4,
                pipeline_depth: 4,
                idle_timeout: timeout,
                min_connections: 0,
            },
            Downloads::new(16),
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
        let vfs = Vfs::new(
            f.db.clone(),
            Arc::clone(&client),
            infinidysk_stream::Budget::new(4 << 20),
            0,
            "/mnt",
        )
        .with_repair_publisher();
        let publisher = Publisher::new(Arc::clone(&repairs), Arc::new(vfs)).unwrap();
        let queue = Queue::new(f.db.clone(), Arc::clone(&client));
        if par2 {
            queue.enable_par2();
        }
        let id = queue
            .enqueue(
                &Submission {
                    file_name: "input.nzb",
                    category: "test",
                    priority: 0,
                    post_processing: 0,
                },
                xml.as_bytes(),
            )
            .await
            .unwrap();
        Self {
            server,
            queue,
            id,
            client,
            repairs,
            publisher,
        }
    }

    /// Runs the first import, which must wait for one repair instead of ending the job,
    /// then has the worker attempt that repair.
    async fn prove(&self) -> Job {
        let db = self.queue.db();
        let owner = Owner::Queue(self.id);
        assert!(self.queue.process_next().await);
        assert!(db.history_entry(self.id).await.unwrap().is_none());
        assert!(self.server.body_commands() <= 3);
        assert_eq!(db.par2_pending().await.unwrap(), 1);
        assert!(!self.queue.process_next().await, "the import waits");

        let saved = self.attempt(owner, false).await;
        assert_eq!(self.server.stat_commands(), 0);
        saved
    }

    /// Has the worker attempt the one repair job that is due, which must be `owner`'s.
    async fn attempt(&self, owner: Owner, verify: bool) -> Job {
        let db = self.queue.db();
        let job = db.claim_par2(i64::MAX).await.unwrap().unwrap();
        let health = Arc::new(
            infinidysk_health::Health::new(
                db.clone(),
                Arc::clone(&self.client),
                watch::channel(vec![]).1,
                watch::channel(infinidysk_health::Settings::default()).1,
            )
            .unwrap(),
        );
        tokio::time::timeout(
            Duration::from_secs(30),
            self.repairs.attempt(
                &self.client,
                &self.publisher,
                &health,
                &job,
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        let saved = db.par2_result(owner, verify).await.unwrap().unwrap();
        assert_eq!(
            (saved.claim(), saved.generation, saved.attempts),
            (job.claim(), job.generation, 1)
        );
        assert_eq!(db.par2_pending().await.unwrap(), 0);
        saved
    }

    /// Runs the import that must end the job, leaving `repairs` as the only repair jobs.
    async fn finish(&self, repairs: &[&Job]) -> HistoryEntry {
        let db = self.queue.db();
        assert!(self.queue.process_next().await);
        let history = db.history_entry(self.id).await.unwrap().unwrap();
        assert!(!self.queue.process_next().await);
        let jobs = db.par2_jobs().await.unwrap();
        assert_eq!(
            jobs.iter().map(Job::claim).collect::<Vec<_>>(),
            repairs.iter().map(|job| job.claim()).collect::<Vec<_>>()
        );
        assert_eq!(db.par2_pending().await.unwrap(), 0);
        history
    }

    /// Like [`Self::finish`], for an import that must fail without output or repairs.
    async fn fail(&self, repairs: &[&Job]) -> String {
        let history = self.finish(repairs).await;
        assert_eq!(history.status, JobStatus::Failed);
        assert!(history.download_dir.is_none());
        let db = self.queue.db();
        assert_eq!(db.repair_files(None).await.unwrap(), []);
        history.fail_message.unwrap()
    }

    async fn check_patch(&self, id: &str, bytes: &[u8], offset: usize, length: usize) {
        let body = self
            .client
            .repaired(id, None)
            .await
            .unwrap()
            .expect("published repair");
        assert_eq!(
            (body.offset, body.file_size),
            (offset as u64, bytes.len() as u64)
        );
        assert_eq!(
            body.data.as_ref(),
            &bytes[offset..bytes.len().min(offset + length)]
        );
    }
}

const RAR4: &[u8] = include_bytes!("../../../../archive/tests/fixtures/aes-4hp.rar");
const RAR5: &[u8] = include_bytes!("../../../../archive/tests/fixtures/aes-5hp.rar");
const SEVEN: &[u8] = include_bytes!("../../../../archive/tests/fixtures/aes-7he.7z");

/// Archives with encrypted headers, their parity and a header byte to damage. That byte
/// leaves the RAR4 header's length intact; in the 7z it starts the packed header. Parity
/// is `par2 create -s512 -c1 -n1 <stem>.par2 <archive>`; the volume holds the index too.
const ARCHIVES: [(&str, &[u8], &[u8], usize); 2] = [
    (
        "aes-4hp.rar",
        RAR4,
        include_bytes!("../../../tests/fixtures/aes-4hp.vol0+1.par2"),
        44,
    ),
    (
        "aes-7he.7z",
        SEVEN,
        include_bytes!("../../../tests/fixtures/aes-7he.vol0+1.par2"),
        9040,
    ),
];

/// Posts `source` with valid yEnc checksums, whatever bytes it holds.
fn source<'a>(name: &'a str, source: &[u8]) -> (&'a str, Vec<Article>) {
    (name, post("source", name, source, 512))
}

fn proof(parity: &[u8]) -> (&'static str, Vec<Article>) {
    ("proof.par2", post("proof", "proof.par2", parity, 4096))
}

fn damaged(original: &[u8], at: usize) -> Vec<u8> {
    let mut data = original.to_vec();
    data[at] ^= 1;
    data
}

/// The failure when nothing shows whether the password or the header is at fault.
fn ambiguous(name: &str) -> String {
    format!("{name}: wrong archive password, or the encrypted header is damaged.")
}

#[tokio::test]
async fn a_damaged_encrypted_header_is_repaired_before_the_import_retries() {
    for (name, original, parity, at) in ARCHIVES {
        let f = Fixture::new().await;
        let files = [source(name, &damaged(original, at)), proof(parity)];
        let case = Case::new(&f, &files, Some("test"), true).await;
        let saved = case.prove().await;
        assert_eq!(saved.state, 3, "{name}: {}", saved.reason);
        // The first import, discovery and at most three reads of the source plus the
        // damaged slice.
        assert!(case.server.body_commands() <= 3 + 3 * files[0].1.len() + 4);
        assert_eq!(saved.verified_bytes, i64::try_from(original.len()).unwrap());
        assert_eq!(f.db.repair_files(None).await.unwrap().len(), 1);
        case.check_patch(
            &files[0].1[at / 512].message_id,
            original,
            at / 512 * 512,
            512,
        )
        .await;

        let history = case.finish(&[&saved]).await;
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let children = f.db.children(history.download_dir.unwrap()).await.unwrap();
        assert_eq!(children.len(), 1);
        let vfs = &case.publisher.vfs;
        let node = vfs.lookup(&children[0].path).await.unwrap().unwrap();
        assert_eq!(node.size(), 9001);
        let mut handle = vfs
            .open(
                &node,
                Origin {
                    delivery: Delivery::WebDav,
                    client: "test".into(),
                    player: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        let expected: Vec<_> = (0..9001u32)
            .map(|i| (i * 7 + i / 251).to_le_bytes()[0])
            .collect();
        let mut whole = Vec::new();
        handle.read_to_end(&mut whole).await.unwrap();
        assert!(whole == expected);
        handle.seek(SeekFrom::Start(503)).await.unwrap();
        handle.read_exact(&mut whole[..32]).await.unwrap();
        assert_eq!(&whole[..32], &expected[503..535]);
        drop(handle);
        f.close().await;
    }
}

#[tokio::test]
async fn a_wrong_password_on_an_intact_header_fails_after_one_proof() {
    for (name, original, parity, _) in ARCHIVES {
        let f = Fixture::new().await;
        let files = [source(name, original), proof(parity)];
        let case = Case::new(&f, &files, Some("placeholder-wrong"), true).await;
        let saved = case.prove().await;
        assert_eq!(saved.state, 2, "{name}: {}", saved.reason);
        // The first import and discovery, then a single full source read.
        assert!(case.server.body_commands() <= 3 + files[0].1.len() + 3);
        assert_eq!(saved.verified_bytes, i64::try_from(original.len()).unwrap());
        assert_eq!(case.fail(&[&saved]).await, ambiguous(name));
        assert!(case.server.body_commands() <= 3 + files[0].1.len() + 6);
        assert_eq!(case.server.stat_commands(), 0);
        f.close().await;
    }
}

#[tokio::test]
async fn a_damaged_encrypted_header_without_parity_publishes_nothing() {
    for (name, original, _, at) in ARCHIVES {
        let f = Fixture::new().await;
        let files = [source(name, &damaged(original, at))];
        let case = Case::new(&f, &files, Some("test"), true).await;
        let saved = case.prove().await;
        assert_eq!(saved.state, 5, "{name}: {}", saved.reason);
        assert_eq!((saved.verified_bytes, saved.stored_bytes), (0, 0));
        assert_eq!(case.fail(&[&saved]).await, ambiguous(name));
        f.close().await;
    }
}

#[tokio::test]
async fn a_damaged_encrypted_header_fails_at_once_without_the_opt_in() {
    for (name, original, parity, at) in ARCHIVES {
        let f = Fixture::new().await;
        let files = [source(name, &damaged(original, at)), proof(parity)];
        let case = Case::new(&f, &files, Some("test"), false).await;
        assert_eq!(case.fail(&[]).await, ambiguous(name));
        f.close().await;
    }
}

#[tokio::test]
async fn definitive_password_failures_request_no_repair() {
    let missing = "the NZB has no password";
    for (name, original, password, reason) in [
        (
            "aes-5hp.rar",
            RAR5,
            Some("placeholder-wrong"),
            "aes-5hp.rar: wrong archive password.",
        ),
        ("aes-4hp.rar", RAR4, None, missing),
        ("aes-7he.7z", SEVEN, None, missing),
    ] {
        let f = Fixture::new().await;
        let case = Case::new(&f, &[source(name, original)], password, true).await;
        let message = case.fail(&[]).await;
        assert!(message.contains(reason), "{name}: {message}");
        f.close().await;
    }
}

/// Its recovery volume, with the complete index, protects `posted(100_000)` and
/// `posted(8192)`.
const MEDIA: &[u8] = include_bytes!("../../../tests/fixtures/repair.vol0+3.par2");
/// The same for the bytes of `binary`, which differ from `posted` only at the start.
const BINARY: &[u8] = include_bytes!("../../../../par2/tests/fixtures/set.vol0+3.par2");

fn binary(length: usize) -> Vec<u8> {
    (0..length)
        .map(|i| (i * 31 + i / 251).to_le_bytes()[0])
        .collect()
}

#[tokio::test]
async fn an_availability_check_does_not_claim_the_bytes_that_a_repair_then_fixes() {
    let f = Fixture::new().await;
    let original = posted(100_000);
    // Outside the first, middle and last articles, whose bodies the check reads.
    let damaged = damaged(&original, 5 * 4096);
    let media = post("a", "source.mkv", &damaged, 4096);
    let changed = media[5].message_id.clone();
    let files = [
        ("source.mkv", media),
        ("other.bin", post("b", "other.bin", &posted(8192), 4096)),
        (
            "proof.par2",
            post("proof", "proof.par2", MEDIA, MEDIA.len()),
        ),
    ];
    let case = Case::new(&f, &files, None, true).await;
    let history = case.finish(&[]).await;
    let failure = history.fail_message;
    assert_eq!(history.status, JobStatus::Completed, "{failure:?}");
    let children = f.db.children(history.download_dir.unwrap()).await.unwrap();
    let item = children
        .iter()
        .find(|c| c.size == Some(100_000))
        .unwrap()
        .id;
    let request = async |verify| {
        let vfs = &case.publisher.vfs;
        let accepted = api::enqueue(&case.repairs, vfs, item.0, verify).await;
        assert!(matches!(accepted, Ok(axum::http::StatusCode::ACCEPTED)));
        case.attempt(Owner::Item(item), verify).await
    };

    let check = request(true).await;
    assert_eq!(check.state, 2, "{}", check.reason);
    assert_eq!((check.checked_articles, check.total_articles), (25, 25));
    assert_eq!(check.verified_bytes, 0);
    let reason = &check.reason;
    assert!(
        reason.contains("full byte integrity was not checked"),
        "{reason}"
    );
    assert!(!case.server.body_counts().contains_key(&changed));
    assert_eq!(f.db.repair_files(None).await.unwrap(), []);

    let repair = request(false).await;
    assert_eq!(repair.state, 3, "{}", repair.reason);
    assert_eq!(repair.verified_bytes, 108_192);
    assert_eq!(f.db.repair_files(None).await.unwrap().len(), 1);
    case.check_patch(&changed, &original, 5 * 4096, 4096).await;
    f.close().await;
}

#[tokio::test]
async fn sets_that_rebuild_one_article_differently_publish_nothing() {
    let f = Fixture::new().await;
    // The first article matches neither set, and each would restore its own bytes there.
    let source = post("a", "a.bin", &damaged(&binary(100_000), 4), 4096);
    let changed = source[0].message_id.clone();
    let files = [
        ("a.bin", source),
        ("b.bin", post("b", "b.bin", &binary(8192), 4096)),
        ("one.par2", post("one", "one.par2", BINARY, BINARY.len())),
        ("two.par2", post("two", "two.par2", MEDIA, MEDIA.len())),
    ];
    let case = Case::new(&f, &files, None, true).await;
    let owner = Owner::Queue(case.id);
    f.db.request_par2(owner, false, 0).await.unwrap().unwrap();
    let saved = case.attempt(owner, false).await;
    assert_eq!(saved.state, 5, "{}", saved.reason);
    let reason = &saved.reason;
    assert!(
        reason.contains("sets disagree on reconstructed article bytes"),
        "{reason}"
    );
    assert_eq!((saved.verified_bytes, saved.stored_bytes), (0, 0));
    assert_eq!(f.db.repair_files(None).await.unwrap(), []);
    assert!(
        case.client
            .repaired(&changed, None)
            .await
            .unwrap()
            .is_none()
    );
    f.close().await;
}
