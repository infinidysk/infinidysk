//! What an import logs for an NZB that lists an article twice.
//!
//! Its own test binary: tracing caches which callsites are on per process, and the import
//! logs from tasks on other threads, so the subscriber is the process-wide default.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinidysk_db::{Db, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::{Article, LoopbackServer, post};

/// Collects formatted log output.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// The lines logged since the last call.
    fn take(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.0.lock().unwrap());
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A Matroska signature on bytes that differ from part to part.
fn clip(parts: usize) -> Vec<Article> {
    let mut data: Vec<u8> = (0..parts * 1000)
        .map(|i| u8::try_from(i * 7 / 1000 % 251).unwrap())
        .collect();
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    post("c", "Clip.mkv", &data, 1000)
}

/// One NZB file listing `articles` as 1000-byte parts numbered in listing order.
fn nzb(articles: &[Article]) -> Vec<u8> {
    let mut xml = String::from(
        "<?xml version=\"1.0\"?>\n<nzb>\n<file poster=\"p\" date=\"0\" subject=\"Clip.mkv\"><groups><group>a.b</group></groups><segments>",
    );
    for (i, a) in articles.iter().enumerate() {
        write!(
            xml,
            "<segment bytes=\"1021\" number=\"{}\">{}</segment>",
            i + 1,
            a.message_id
        )
        .unwrap();
    }
    xml.push_str("</segments></file>\n</nzb>\n");
    xml.into_bytes()
}

async fn import(server: &LoopbackServer, listed: &[Article]) -> JobStatus {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 5,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: "p0".to_owned(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    // Removed with its database when this function returns, also on panic.
    let db_dir = tempfile::Builder::new()
        .prefix("infinidysk-queue-")
        .tempdir()
        .expect("the temp folder is writable");
    let path = db_dir.path().join("queue.sqlite");
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), Arc::new(client));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, &nzb(listed)).await.unwrap();
    assert!(queue.process_next().await);
    db.history_entry(id).await.unwrap().unwrap().status
}

#[tokio::test(flavor = "multi_thread")]
async fn an_article_listed_twice_logs_one_warning_only_when_a_part_is_lacking() {
    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let c = clip(5);
    let server = LoopbackServer::start(c.clone()).await.unwrap();

    // The fifth article listed twice, the third not at all.
    let listed = [&c[..1], &c[4..5], &c[1..2], &c[3..]].concat();
    assert_eq!(import(&server, &listed).await, JobStatus::Failed);
    let lines = logs.take();
    let warnings: Vec<_> = lines.iter().filter(|l| l.contains(" WARN ")).collect();
    assert_eq!(warnings.len(), 1, "{lines:#?}");
    assert!(warnings[0].contains("reason="), "{lines:#?}");
    assert!(warnings[0].contains("lacks segments"), "{lines:#?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("the NZB lists the same article more than once")),
        "{lines:#?}"
    );

    // The third article listed twice, nothing lacking.
    let listed = [&c[..3], &c[2..]].concat();
    assert_eq!(import(&server, &listed).await, JobStatus::Completed);
    let lines = logs.take();
    assert!(!lines.iter().any(|l| l.contains(" WARN ")), "{lines:#?}");
}
