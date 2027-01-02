//! An account at a simulated service, and generated files in it.
#![allow(dead_code)] // Each test binary uses its own part.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::time::Duration;

use infinidysk_core::torrent::{Metainfo, Source};
use infinidysk_core::{InfoHash, torrent::ManifestFile};
use infinidysk_debrid::{
    Account, AccountConfig, Accounts, Endpoints, Error, FileRef, Lookup, ReadLimits, Remote,
    RemoteId, Service, match_files,
};
use infinidysk_testkit::debrid::{self as fake, FakeDebrid, Options, Pack, Stage};
use uuid::Uuid;

pub const ID: Uuid = Uuid::from_u128(7);

pub struct Rig {
    pub fake: FakeDebrid,
    pub accounts: Accounts,
    pub account: Account,
}

impl Rig {
    pub async fn new(options: Options, limits: ReadLimits) -> Self {
        let fake = FakeDebrid::start(options).await.unwrap();
        let url = |path: &str| format!("{}/{path}", fake.url()).parse().unwrap();
        let endpoints = Endpoints::simulated(url(""), url("rest/1.0/"));
        let accounts = Accounts::new(limits, endpoints).unwrap();
        accounts.apply(vec![config(&fake)]);
        let account = accounts.get(ID).unwrap();
        // The application does this once it knows whose token it is.
        assert!(account.resume());
        Self {
            fake,
            accounts,
            account,
        }
    }

    pub async fn torbox() -> Self {
        Self::new(Options::torbox(), ReadLimits::BALANCED).await
    }

    pub async fn real_debrid() -> Self {
        Self::new(Options::real_debrid(), ReadLimits::BALANCED).await
    }

    pub async fn both() -> [Self; 2] {
        [Self::torbox().await, Self::real_debrid().await]
    }

    pub fn is_torbox(&self) -> bool {
        self.fake.service() == fake::Service::TorBox
    }

    /// The item with this id, which must exist.
    pub async fn item(&self, id: &str) -> Remote {
        match self.account.remote(&id.to_owned().into()).await.unwrap() {
            Lookup::Found(remote) => remote,
            Lookup::Gone => panic!("the item is gone"),
        }
    }

    /// Puts a finished pack into the account, with every video in it selected.
    pub fn ready(&self, pack: &Pack) -> String {
        let videos: Vec<u32> = pack
            .visible()
            .filter(|f| self.account.service().streams(&f.joined()))
            .map(|f| f.index)
            .collect();
        self.fake.users_item_with(pack, Stage::Ready, &videos)
    }

    /// Puts a finished pack into the account and binds one of its files.
    pub async fn file(&self, pack: &Pack, index: u32) -> FileRef {
        let id = self.ready(pack);
        bind(&self.item(&id).await, pack, index).unwrap()
    }
}

pub fn config(fake: &FakeDebrid) -> AccountConfig {
    AccountConfig {
        id: ID,
        service: match fake.service() {
            fake::Service::TorBox => Service::TorBox,
            fake::Service::RealDebrid => Service::RealDebrid,
        },
        token: fake.token(),
        enabled: true,
    }
}

pub fn hash(pack: &Pack) -> InfoHash {
    pack.hash().parse().unwrap()
}

pub fn magnet(pack: &Pack) -> Source {
    let magnet = infinidysk_core::torrent::Magnet::parse(&pack.magnet()).unwrap();
    magnet.into()
}

pub fn torrent(pack: &Pack) -> Source {
    (&Metainfo::parse(pack.torrent()).unwrap()).into()
}

pub fn layout(pack: &Pack) -> Vec<ManifestFile> {
    Metainfo::parse(pack.torrent()).unwrap().files
}

/// The binding of the file at `index` of the torrent, found as a job finds it.
pub fn bind(remote: &Remote, pack: &Pack, index: u32) -> Result<FileRef, Error> {
    let layout = layout(pack);
    let ids = match_files(remote, &layout)?;
    let place = layout.iter().position(|f| f.index == index).unwrap();
    let file = remote.files.iter().find(|f| f.id == ids[place]).unwrap();
    Ok(FileRef::new(remote, file))
}

pub fn id(id: &str) -> RemoteId {
    id.to_owned().into()
}

/// Lets `by` pass on the client's clock at once. The sockets work in real time.
pub async fn skip(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}
