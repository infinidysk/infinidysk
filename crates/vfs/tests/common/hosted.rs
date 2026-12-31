//! A library with one torrent published into it, served by a simulated debrid account.
//! Also used by the tests of `webdav` and `mount`.
#![allow(dead_code)] // Each test binary uses its own part.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::torrent::Metainfo;
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::torrents::{
    NewTorrentJob, PublishedFile, Reserved, TorrentOrigin, TorrentOutput, TorrentStep,
    TorrentSubmission, TorrentWork,
};
use infinidysk_db::{Db, Item, now_ms};
use infinidysk_debrid::{
    Account, AccountConfig, Accounts, Endpoints, Lookup, ReadLimits, Service, match_files,
};
use infinidysk_nntp::Client;
use infinidysk_stream::Budget;
use infinidysk_testkit::debrid::{FakeDebrid, Options, Pack, Service as Fake, Stage, Supply};
use infinidysk_vfs::Vfs;
use tempfile::TempDir;
use uuid::Uuid;

/// The account's id in the settings.
pub const ACCOUNT: Uuid = Uuid::from_u128(7);
pub const MB: u64 = 1_000_000;

pub struct Library {
    pub fake: FakeDebrid,
    pub accounts: Arc<Accounts>,
    pub db: Db,
    /// Where `db` is stored.
    pub url: String,
    /// A folder of its own, which goes with the library.
    pub dir: TempDir,
    pub pack: Pack,
    /// The hosted items, in the order of the pack's files.
    pub files: Vec<Item>,
}

/// A pack with one file of each size, and a neighbor in a folder of its own.
pub fn pack(sizes: &[u64]) -> Pack {
    let mut pack = Pack::builder("placeholder-pack");
    for (n, size) in sizes.iter().enumerate() {
        pack = pack.file(&format!("{n}.mkv"), *size);
    }
    pack.file("other/0.mkv", 3 * MB + 1).build()
}

impl Library {
    /// Publishes `pack` as `/content/tv/pack`, as a finished job of a client does.
    pub async fn new(mut options: Options, limits: ReadLimits, pack: Pack) -> Self {
        options.timings.appear = Duration::ZERO;
        let fake = FakeDebrid::start(options).await.unwrap();
        let url = |path: &str| format!("{}/{path}", fake.url()).parse().unwrap();
        let endpoints = Endpoints::simulated(url(""), url("rest/1.0/"));
        let accounts = Arc::new(Accounts::new(limits, endpoints).unwrap());
        accounts.apply(vec![config(&fake)]);
        fake.hold(&pack, Supply::Cached);
        let id = fake.users_item(&pack, Stage::Ready);
        let account = accounts.get(ACCOUNT).unwrap();
        assert!(account.resume());
        let Lookup::Found(remote) = account.remote(&id.into()).await.unwrap() else {
            panic!("the item is gone")
        };

        let dir = TempDir::new().unwrap();
        let url = format!("sqlite:{}", dir.path().join("db.sqlite").display());
        let db = Db::connect(&url).await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
        db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
        let folder = Item::child(&tv, "pack", ItemKind::Directory).unwrap();
        let (mut items, mut files, mut hosted) = (vec![folder.clone()], Vec::new(), Vec::new());
        let layout = Metainfo::parse(pack.torrent()).unwrap().files;
        for (file, id) in layout.iter().zip(match_files(&remote, &layout).unwrap()) {
            // The first part is the torrent's name, also of one without folders.
            let (name, folders) = file.path.split_last().unwrap();
            let folders = folders.get(1..).unwrap_or_default();
            let mut parent = folder.clone();
            for name in folders {
                parent = Item::child(&parent, name, ItemKind::Directory).unwrap();
                items.push(parent.clone());
            }
            let mut item = Item::child(&parent, name, ItemKind::TorrentFile).unwrap();
            item.size = Some(file.size);
            items.push(item.clone());
            files.push(PublishedFile {
                item: item.id,
                index: Some(file.index),
                path: file.path.join("/"),
                info_hash: remote.hash,
                remote_id: remote.id.to_string(),
                remote_file_id: id.to_string(),
                proof: Some("verified".to_owned()),
            });
            hosted.push(item);
        }
        let output = TorrentOutput {
            items: &items,
            files: &files,
            handoffs: &[],
            storage: "/mnt/tv/pack",
        };
        publish(&db, &pack, &output).await;
        Self {
            fake,
            accounts,
            db,
            url,
            dir,
            pack,
            files: hosted,
        }
    }

    pub async fn torbox(sizes: &[u64]) -> Self {
        Self::new(Options::torbox(), ReadLimits::BALANCED, pack(sizes)).await
    }

    /// The same library at both services.
    pub async fn both(sizes: &[u64]) -> [Self; 2] {
        let limits = ReadLimits::BALANCED;
        [
            Self::torbox(sizes).await,
            Self::new(Options::real_debrid(), limits, pack(sizes)).await,
        ]
    }

    /// The tree with this account, and without any Usenet provider.
    pub fn vfs(&self, mount_dir: &str) -> Vfs {
        let client = Arc::new(Client::new([]));
        let budget = Budget::new(1 << 20);
        Vfs::new(self.db.clone(), client, budget, 1 << 20, mount_dir)
            .with_accounts(Arc::clone(&self.accounts))
    }

    pub fn account(&self) -> Account {
        self.accounts.get(ACCOUNT).unwrap()
    }

    /// Whether `bytes` are those of file `index` at `at`.
    pub fn is_right(&self, index: usize, at: u64, bytes: &[u8]) -> bool {
        self.pack.matches(u32::try_from(index).unwrap(), at, bytes)
    }
}

/// The account as the settings describe it.
pub fn config(fake: &FakeDebrid) -> AccountConfig {
    AccountConfig {
        id: ACCOUNT,
        service: match fake.service() {
            Fake::TorBox => Service::TorBox,
            Fake::RealDebrid => Service::RealDebrid,
        },
        token: fake.token(),
        enabled: true,
    }
}

async fn publish(db: &Db, pack: &Pack, output: &TorrentOutput<'_>) {
    // A server forgets jobs that ended long ago when it starts.
    let now = now_ms();
    let submitted = db
        .submit_torrent(&NewTorrentJob {
            id: JobId::new(),
            created_at: now,
            origin: TorrentOrigin::Client,
            client: Some(Uuid::from_u128(8)),
            arr_instance: None,
            info_hash: pack.hash().parse().unwrap(),
            account: ACCOUNT,
            downloads: false,
            category: "tv",
            name: "pack",
            selection: None,
            total_bytes: pack.size(),
            source: b"",
            change: None,
        })
        .await
        .unwrap();
    let TorrentSubmission::Created(job) = submitted else {
        panic!("{submitted:?}")
    };
    let step = TorrentStep {
        manifest: Some(b"layout"),
        ..TorrentStep::to(TorrentWork::Verifying)
    };
    let stamp = db.advance_torrent(&job.stamp(), &step, now).await.unwrap();
    let reserved = db
        .reserve_torrent_folder(&stamp.unwrap(), &output.items[0], b"", now)
        .await
        .unwrap();
    let Reserved::Done(stamp) = reserved else {
        panic!("{reserved:?}")
    };
    assert!(db.publish_torrent(&stamp, output, now).await.unwrap());
    assert!(db.finish_torrent(&stamp, now).await.unwrap());
}
