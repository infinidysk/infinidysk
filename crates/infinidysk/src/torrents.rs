//! Torrent jobs in the application: what they read a published file through, and their start.

use std::sync::Arc;

use infinidysk_db::Item;
use infinidysk_debrid::Accounts;
use infinidysk_queue::Queue;
use infinidysk_queue::handoff::Answer;
use infinidysk_queue::torrents::{Committed, CommittedReader, ReadBackError, Torrents};
use infinidysk_vfs::{Error, Node, Vfs};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use crate::handoff::Writer;

/// The torrent jobs of this installation, with the stored pause. They publish as the NZB jobs
/// of `queue` do. `vfs` serves the files of `accounts`. Nothing runs before
/// [`Torrents::run`].
pub async fn load(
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
    Ok(Arc::new(torrents))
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
        } else if let Some(strm) = file.handoff {
            let played = self.handoff.plays(strm, file.item).await;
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
    use std::time::Duration;

    use infinidysk_db::Db;
    use infinidysk_db::torrents::{TorrentOrigin, TorrentState};
    use infinidysk_debrid::{AccountConfig, Endpoints, ReadLimits, Service};
    use infinidysk_nntp::Client;
    use infinidysk_queue::torrents::{Input, NewTorrent};
    use infinidysk_stream::Budget;
    use infinidysk_testkit::debrid::{FakeDebrid, Pack, Supply};
    use uuid::Uuid;

    use super::*;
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
            let torrents = load(&queue, &accounts, &vfs, &handoff).await.unwrap();
            let worker = tokio::spawn({
                let torrents = Arc::clone(&torrents);
                async move { torrents.run().await }
            });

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
                assert_eq!(handoff.plays(path, item).await, Ok(()));
                let text = fs::read_to_string(&strm).unwrap();
                fs::write(&strm, text.replace("downloadKey=", "downloadKey=0")).unwrap();
                assert!(handoff.plays(path, item).await.is_err());
            } else {
                assert_eq!(
                    job.storage.as_deref(),
                    Some("/mnt/completed-symlinks/tv/Pack")
                );
                assert!(!folder.exists());
            }
            assert!(!vfs.sessions().has_open(), "nobody played it");
            worker.abort();
            db.close().await;
        }
    }
}
