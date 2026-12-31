//! Torrent jobs in the application: what they read a published file through, and their start.

use std::sync::Arc;

use infinidysk_db::Item;
use infinidysk_debrid::Accounts;
use infinidysk_nntp::spawn_named;
use infinidysk_queue::Queue;
use infinidysk_queue::handoff::Answer;
use infinidysk_queue::torrents::{Committed, CommittedReader, ReadBackError, Torrents};
use infinidysk_vfs::{Error, Node, Vfs};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use crate::handoff::Writer;

/// Starts the worker of the torrent jobs, with the stored pause. They publish as the NZB jobs
/// of `queue` do. `vfs` serves the files of `accounts`. It runs until [`Torrents::stop`].
pub(crate) async fn start(
    queue: &Arc<Queue>,
    accounts: &Arc<Accounts>,
    vfs: &Arc<Vfs>,
    handoff: &Arc<Writer>,
) -> Result<Arc<Torrents>, infinidysk_db::Error> {
    let reader = Arc::new(ReadBack {
        vfs: Arc::clone(vfs),
        handoff: Arc::clone(handoff),
    });
    let torrents = Torrents::new(Arc::clone(queue), Arc::clone(accounts), reader);
    torrents.restore().await?;
    let torrents = Arc::new(torrents);
    let worker = Arc::clone(&torrents);
    spawn_named("torrents", async move { worker.run().await });
    Ok(torrents)
}

/// Reads a published file through the path its Arr and its players use.
struct ReadBack {
    vfs: Arc<Vfs>,
    handoff: Arc<Writer>,
}

impl ReadBack {
    /// The item the consumer's path leads to.
    async fn reach(&self, file: &Committed<'_>) -> Result<Item, ReadBackError> {
        let nowhere = || ReadBackError::Path(format!("{} is not listed", file.path));
        let node = if !file.offered {
            self.vfs.lookup(file.path).await
        } else if let Some(strm) = file.strm {
            let played = self.handoff.plays(strm.root, strm.path, file.item).await;
            played.map_err(ReadBackError::Path)?;
            self.vfs.lookup(&file.item.ids_path()).await
        } else {
            let below = file.path.trim_start_matches("/content/");
            let link = format!("/completed-symlinks/{below}");
            let Some(Node::Link { target, .. }) = self.vfs.lookup(&link).await.map_err(failed)?
            else {
                return Err(nowhere());
            };
            // The target starts with the mount folder.
            let ids = target.find("/.ids/").map(|at| &target[at..]);
            self.vfs.lookup(ids.ok_or_else(nowhere)?).await
        };
        match node.map_err(failed)? {
            Some(Node::Item(item) | Node::IdFile(item)) if item.id == file.item => Ok(item),
            _ => Err(nowhere()),
        }
    }
}

impl CommittedReader for ReadBack {
    fn read_back<'a>(&'a self, file: Committed<'a>) -> Answer<'a, (), ReadBackError> {
        Box::pin(async move {
            let item = self.reach(&file).await?;
            // Without a session or read-ahead: nobody is playing it.
            let mut reader = self.vfs.open_analysis(&item).await.map_err(failed)?;
            reader.set_end(file.range.end);
            let len = file.range.end - file.range.start;
            let mut bytes = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
            let read = async {
                reader
                    .seek(std::io::SeekFrom::Start(file.range.start))
                    .await?;
                reader.read_exact(&mut bytes).await
            };
            let read = read.await;
            drop(reader);
            read.map(drop)
                .map_err(|error| failed(Error::of_read(error)))
        })
    }
}

fn failed(error: Error) -> ReadBackError {
    match error {
        Error::Hosted(error) => ReadBackError::Hosted(error),
        error => ReadBackError::Path(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use infinidysk_core::JobId;
    use infinidysk_db::Db;
    use infinidysk_db::torrents::{TorrentJob, TorrentOrigin, TorrentState};
    use infinidysk_debrid::{AccountConfig, Endpoints, ReadLimits, Service};
    use infinidysk_nntp::Client;
    use infinidysk_queue::torrents::{Input, NewTorrent};
    use infinidysk_stream::Budget;
    use infinidysk_testkit::debrid::{self as fake, FakeDebrid, Options, Pack, Supply};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::*;
    use crate::app::{Boot, Exit};
    use crate::config::{ImportStrategy, Settings};

    /// From a submission to a job that completed because its own path was read, with the
    /// real tree and the real handoff.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_completes_once_its_consumers_path_works() {
        let account = Uuid::from_u128(7);
        for strategy in [ImportStrategy::Symlinks, ImportStrategy::Strm] {
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite:{}", dir.path().join("db.sqlite").display());
            let db = Db::connect(&url).await.unwrap();
            let fake = FakeDebrid::torbox().await.unwrap();
            let base = |path: &str| format!("{}/{path}", fake.url()).parse().unwrap();
            let endpoints = Endpoints::simulated(base(""), base("rest/1.0/"));
            let accounts = Arc::new(Accounts::new(ReadLimits::BALANCED, endpoints).unwrap());
            accounts.apply(vec![AccountConfig {
                id: account,
                service: Service::TorBox,
                token: fake.token(),
                enabled: true,
            }]);
            assert!(accounts.get(account).unwrap().resume());
            let client = Arc::new(Client::new([]));
            let vfs = Vfs::new(
                db.clone(),
                Arc::clone(&client),
                Budget::new(1 << 20),
                0,
                "/mnt",
            );
            let vfs = Arc::new(vfs.with_accounts(Arc::clone(&accounts)));
            let mut settings = Settings::default();
            settings.mount.dir = "/mnt".into();
            settings.imports.strategy = strategy;
            settings.imports.strm_dir = dir.path().join("strm").display().to_string();
            settings.imports.strm_key.0 = "placeholder-key".into();
            settings.network.public_url = "https://media.example".into();
            let handoff = Arc::new(Writer::new(Arc::clone(&vfs), (1000, 1000), &settings));
            let queue = Arc::new(Queue::new(db.clone(), client));
            queue.set_handoff(Arc::clone(&handoff) as _);
            let torrents = start(&queue, &accounts, &vfs, &handoff).await.unwrap();

            let pack = Pack::builder("Pack")
                .file("Season 1/Part One.mkv", 900_000)
                .file("Season 1/Part One.srt", 4_000)
                .build();
            fake.hold(&pack, Supply::Cached);
            let submitted = torrents.submit(NewTorrent {
                input: Input::File(pack.torrent()),
                origin: TorrentOrigin::Manual,
                client: None,
                arr_instance: None,
                account: Some(account),
                downloads: Some(false),
                category: "tv",
                selection: None,
            });
            let id = submitted.await.unwrap().job.id;
            let done = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let job = db.torrent_job(id).await.unwrap().unwrap();
                    if !job.state.is_active() {
                        break job;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            let Ok(job) = done.await else {
                panic!("stuck: {:?}", db.torrent_job(id).await.unwrap());
            };
            assert_eq!(job.state, TorrentState::Completed, "{job:?}");
            let folder = dir.path().join("strm/tv/Pack/Season 1");
            if strategy == ImportStrategy::Strm {
                assert_eq!(
                    fs::read(folder.join("Part One.srt")).unwrap(),
                    pack.bytes(1, 0..4_000)
                );
                // A pointer that was changed no longer plays the file.
                let strm = folder.join("Part One.strm");
                let item = db
                    .item_by_path("/content/tv/Pack/Season 1/Part One.mkv")
                    .await;
                let item = item.unwrap().unwrap().id;
                let path = strm.to_str().unwrap();
                let root = settings.imports.strm_dir.as_str();
                // Where new ones go changes nothing about this one.
                let mut moved = settings.clone();
                moved.imports.strm_dir = dir.path().join("other").display().to_string();
                handoff.configure(&moved);
                assert_eq!(handoff.plays(root, path, item).await, Ok(()));
                let text = fs::read_to_string(&strm).unwrap();
                fs::write(&strm, text.replace("downloadKey=", "downloadKey=0")).unwrap();
                assert!(handoff.plays(root, path, item).await.is_err());
            } else {
                assert_eq!(
                    job.storage.as_deref(),
                    Some("/mnt/completed-symlinks/tv/Pack")
                );
                assert!(!folder.exists());
            }
            assert!(!vfs.sessions().has_open(), "nobody played it");
            torrents.stop().await;
            db.close().await;
        }
    }

    /// The real application, started as `main` starts it, with one of the services.
    struct Server {
        addr: std::net::SocketAddr,
        torrents: Arc<Torrents>,
        cancel: CancellationToken,
        task: JoinHandle<anyhow::Result<Exit>>,
        http: reqwest::Client,
    }

    impl Server {
        async fn start(home: &Path, fake: &FakeDebrid) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let boot = Boot {
                listen: addr,
                database_url: format!("sqlite:{}", home.join("infinidysk.sqlite").display()),
                database_source: crate::database::Source::Env,
                uid: 0,
                gid: 0,
                trace_minutes: 0,
                metrics_path: home.join("metrics.sqlite"),
                log_dir: home.join("logs"),
                home: home.join("config"),
                config_dir: home.join("config"),
                ffprobe: "ffprobe".to_owned(),
                api_docs: false,
            };
            // Nothing listens on the discard port.
            let dead = "http://127.0.0.1:9".to_owned();
            let (torbox, real_debrid) = match fake.service() {
                fake::Service::TorBox => (fake.url(), dead),
                fake::Service::RealDebrid => (dead, fake.url()),
            };
            let services = format!("torbox={torbox},real_debrid={real_debrid}");
            let vars = [
                ("INFINIDYSK__AUTH__API_KEY", "placeholder-key"),
                ("INFINIDYSK__MOUNT__FUSE", "false"),
                ("INFINIDYSK__WEBDAV__USER", "dav"),
                ("INFINIDYSK__WEBDAV__PASSWORD", "placeholder-dav"),
                (crate::debrid::SIMULATOR, &services),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()));
            let cancel = CancellationToken::new();
            let (started, torrents) = tokio::sync::oneshot::channel();
            let task = tokio::spawn({
                let cancel = cancel.clone();
                async move {
                    let ready = |torrents: &Arc<Torrents>| {
                        let _ = started.send(Arc::clone(torrents));
                    };
                    let run = crate::app::run(listener, &boot, vars, cancel, ready, None);
                    Box::pin(run).await
                }
            });
            Self {
                addr,
                torrents: torrents.await.unwrap(),
                cancel,
                task,
                http: reqwest::Client::new(),
            }
        }

        /// Saves the service's account, switched on or off.
        async fn set_account(&self, fake: &FakeDebrid, enabled: bool) {
            let service = match fake.service() {
                fake::Service::TorBox => "torbox",
                fake::Service::RealDebrid => "real_debrid",
            };
            let url = format!("http://{}/api/v1/settings", self.addr);
            let key = ("X-Api-Key", "placeholder-key");
            let now = self
                .http
                .get(&url)
                .header(key.0, key.1)
                .send()
                .await
                .unwrap();
            let now: Value = now.json().await.unwrap();
            let account = json!({
                "id": ACCOUNT, "name": "main", "service": service, "token": fake.token(),
                "enabled": enabled,
            });
            let changes = json!({"debrid": {"accounts": [account]}});
            let body = json!({"revision": now["revision"], "changes": changes});
            let save = self.http.patch(&url).header(key.0, key.1).json(&body);
            let saved = save.send().await.unwrap();
            assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
        }

        async fn submit(&self, pack: &Pack) -> TorrentJob {
            let submitted = self.torrents.submit(NewTorrent {
                input: Input::File(pack.torrent()),
                origin: TorrentOrigin::Client,
                client: Some(Uuid::from_u128(8)),
                arr_instance: None,
                account: Some(ACCOUNT),
                downloads: Some(true),
                category: "tv",
                selection: None,
            });
            submitted.await.unwrap().job
        }

        /// The bytes of a published file over `WebDAV`.
        async fn play(&self, path: &str) -> (u16, Vec<u8>) {
            let url = format!("http://{}{path}", self.addr);
            let request = self
                .http
                .get(url)
                .basic_auth("dav", Some("placeholder-dav"));
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.bytes().await.unwrap().to_vec())
        }

        async fn stop(self) {
            self.cancel.cancel();
            let ended = tokio::time::timeout(Duration::from_secs(20), self.task);
            ended.await.expect("it stops").unwrap().unwrap();
        }
    }

    const ACCOUNT: Uuid = Uuid::from_u128(7);

    /// The job once `is` holds for it, read beside the running application.
    async fn job_when(home: &Path, id: JobId, is: impl Fn(&TorrentJob) -> bool) -> TorrentJob {
        let url = format!("sqlite:{}", home.join("infinidysk.sqlite").display());
        let db = Db::connect(&url).await.unwrap();
        let started = Instant::now();
        let job = loop {
            let job = db.torrent_job(id).await.unwrap().unwrap();
            if is(&job) {
                break job;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "stuck: {job:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        db.close().await;
        job
    }

    async fn runs_in_the_application(mut options: Options) {
        options.timings.finish = Duration::from_millis(50);
        let fake = FakeDebrid::start(options).await.unwrap();
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let server = Server::start(home, &fake).await;
        assert!(fake.log().is_empty(), "without an account nothing is asked");
        server.set_account(&fake, true).await;

        // The application stops while the service downloads, and goes on after a restart.
        let pack = Pack::builder("Pack")
            .file("Season 1/Part One.mkv", 1_500_000)
            .build();
        fake.hold(&pack, Supply::Download { rate: 300_000 });
        let id = server.submit(&pack).await.id;
        job_when(home, id, |job| job.state == TorrentState::Downloading).await;
        server.stop().await;
        let server = Server::start(home, &fake).await;
        let job = job_when(home, id, |job| !job.state.is_active()).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        assert_eq!(fake.created().len(), 1);
        let below = "tv/Pack/Season%201/Part%20One.mkv";
        let (status, bytes) = server.play(&format!("/content/{below}")).await;
        assert_eq!(status, 200);
        assert!(bytes == pack.bytes(0, 0..1_500_000), "other bytes");
        let link = format!("/completed-symlinks/{below}.rclonelink");
        let (status, target) = server.play(&link).await;
        assert_eq!(status, 200);
        assert!(String::from_utf8(target).unwrap().contains("/.ids/"));

        // The account is switched off while a job waits for the service.
        let next = Pack::builder("Next Pack")
            .file("Part Two.mkv", 1_000_000)
            .build();
        fake.hold(&next, Supply::Download { rate: 200_000 });
        let id = server.submit(&next).await.id;
        job_when(home, id, |job| job.state == TorrentState::Downloading).await;
        server.set_account(&fake, false).await;
        let asked = fake.log().len();
        // Longer than the worker waits between two looks at a new job.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(
            fake.log().len(),
            asked,
            "a switched off account is not used"
        );
        let waiting = job_when(home, id, |_| true).await;
        assert!(
            waiting.state.is_active() && waiting.client_visible,
            "{waiting:?}"
        );
        server.set_account(&fake, true).await;
        let job = job_when(home, id, |job| !job.state.is_active()).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        assert!(fake.deleted().is_empty() && fake.created().len() == 2);
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn torbox_jobs_run_in_the_application() {
        Box::pin(runs_in_the_application(Options::torbox())).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn real_debrid_jobs_run_in_the_application() {
        Box::pin(runs_in_the_application(Options::real_debrid())).await;
    }
}
