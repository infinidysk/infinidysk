//! Import of the files that a debrid account serves, from databases that Decypharr wrote.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

mod decypharr_store;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use infinidysk_core::torrent::{Manifest, Source};
use infinidysk_core::{InfoHash, ItemKind};
use infinidysk_db::torrents::{
    AccessCheck, AccountBinding, CheckResult, HandoffState, ListedMember, Presence, TorrentFile,
    TorrentOrigin, TorrentState,
};
use infinidysk_db::{Db, HealthState};
use infinidysk_debrid::{
    AccountConfig, Accounts, Endpoints, FileRef, FileState, ReadLimits, Service,
};
use infinidysk_import::DebridService;
use infinidysk_import::decypharr::{Counts, Home, Install, Skip, prepare, survey};
use infinidysk_nntp::Client;
use infinidysk_stream::Budget;
use infinidysk_testkit::debrid::{Call, FakeDebrid, Pack, PackFile, Shape, Stage, Supply};
use infinidysk_vfs::{Delivery, Origin as Reader, Vfs};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use uuid::Uuid;

use decypharr_store::{MOUNT, Origin, Store, Torrent, Version};

const DAY: i64 = 86_400_000;
const START: i64 = 1_790_000_000_000;

fn fixture(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/decypharr")
        .join(format!("debrid-{version}"))
}

/// The hash of every file below `dir`.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, [u8; 32]> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let hash = Sha256::digest(fs::read(&path).unwrap()).into();
                files.insert(path, hash);
            }
        }
    }
    files
}

fn hash(n: u8) -> InfoHash {
    let mut hash = [0; 20];
    hash[19] = n;
    InfoHash(hash)
}

async fn hosted(db: &Db, path: &str) -> TorrentFile {
    let id = db.legacy_path(path).await.unwrap().expect(path);
    db.torrent_file(id).await.unwrap().expect(path)
}

#[tokio::test]
async fn the_survey_counts_debrid_files_by_service_and_reason() {
    for (version, signed) in [("v25", 0), ("v272", 1)] {
        let dir = fixture(version);
        let before = snapshot(&dir);
        let report = survey(&dir, |_| {}).await.unwrap();
        assert_eq!(before, snapshot(&dir), "{version}");

        let debrid = &report.debrid;
        let accounts = [
            (Home::TorBox, 1),
            (Home::RealDebrid, 1),
            (Home::AllDebrid, 1),
        ];
        assert_eq!(debrid.accounts, BTreeMap::from(accounts), "{version}");
        let torbox = Counts {
            jobs: 4 + signed,
            files: 6 + signed,
            bytes: 1_024_209 + signed * 213_001,
        };
        let real_debrid = Counts {
            jobs: 3,
            files: 3,
            bytes: 629_000,
        };
        assert_eq!(debrid.imported[&Home::TorBox], torbox, "{version}");
        assert_eq!(debrid.imported[&Home::RealDebrid], real_debrid, "{version}");
        assert_eq!(debrid.stream_only, signed, "{version}");
        let skipped = [
            (Skip::LocalDownload, 1),
            (Skip::OtherService, 1),
            (Skip::NoAccount, 1),
            (Skip::NoRemoteItem, 1),
            (Skip::NotFinished, 1),
            (Skip::InsideArchive, 2),
            (Skip::Version2, 1),
        ];
        assert_eq!(debrid.skipped, BTreeMap::from(skipped), "{version}");
        assert_eq!(
            (
                debrid.several_accounts,
                debrid.deleted,
                debrid.private,
                debrid.bad,
                debrid.inconsistent,
                debrid.clients
            ),
            (1, 1, 1, 1, 0, 2),
            "{version}"
        );
        // One Usenet file comes along.
        assert_eq!(report.importable_files(), 10 + signed, "{version}");
        assert!(report.needs_source_mount(), "{version}");

        let text = report.to_string();
        for line in [
            "AllDebrid: 1 jobs, 1 files (205.0 KB); importable 0 jobs, 0 files (0 B)",
            "1: debrid service is not supported",
            "2: archive, or a file inside one, at the debrid service",
            "some debrid files stay with Decypharr",
        ] {
            assert!(text.contains(line), "{version} {line}: {text}");
        }
        for secret in [
            "placeholder",
            "tb-main",
            "tv-1",
            "201.mkv",
            "AAAAAAAAAAAA",
            "old-account",
            "passkey/",
        ] {
            assert!(!text.contains(secret), "{version} shows {secret}: {text}");
        }
    }
}

async fn apply(install: &Install, db: &Db) -> infinidysk_import::Imported {
    install.apply(db, &Client::new([]), |_| {}).await.unwrap()
}

async fn check_import(version: &str, db: &Db) {
    let signed = u64::from(version == "v272");
    let dir = fixture(version);
    let before = snapshot(&dir);
    let install = prepare(&dir, |_| {}).await.unwrap();
    let accounts: HashMap<_, _> = install
        .debrid_accounts()
        .iter()
        .map(|a| (a.name.as_str(), a.id))
        .collect();
    assert_eq!(accounts.len(), 2);
    let service = |name| {
        let mut found = install.debrid_accounts().iter().filter(|a| a.name == name);
        found.next().unwrap().service
    };
    assert_eq!(service("tb-main"), DebridService::TorBox);
    assert_eq!(service("realdebrid"), DebridService::RealDebrid);
    let clients: Vec<_> = install
        .torrent_clients()
        .iter()
        .map(|c| (c.name.as_str(), c.account))
        .collect();
    // The second Radarr never used debrid. Which account Sonarr used is not certain.
    assert_eq!(
        clients,
        [("tv-1", None), ("movies-1", Some(accounts["realdebrid"]))]
    );

    let result = apply(&install, db).await;
    assert_eq!(result.files, 10 + signed);
    assert_eq!(result.skipped_count, 8);
    assert_eq!(result.fetched, 0);

    // A grabbed file has only its name, one found in the account its full path.
    let grabbed = hosted(db, "__all__/202/1.mkv").await;
    assert_eq!(
        (
            grabbed.path.as_str(),
            grabbed.remote_id.as_str(),
            grabbed.remote_file_id.as_str(),
            grabbed.size,
            grabbed.account,
            grabbed.info_hash
        ),
        (
            "202/1.mkv",
            "1002",
            "0",
            202_001,
            accounts["tb-main"],
            hash(2)
        )
    );
    let synced = hosted(db, "__all__/203/3.srt").await;
    assert_eq!(synced.path, "203/Season 1/3.srt");
    assert_eq!(synced.remote_file_id, "5");
    assert!(
        db.legacy_path("__all__/202/gone.mkv")
            .await
            .unwrap()
            .is_none()
    );

    // Nothing is claimed about access, and nothing is due before the account is listed.
    assert_eq!(grabbed.access.presence, Presence::Unknown);
    assert_eq!(grabbed.handoff, HandoffState::Pending);
    let access = &grabbed.access;
    assert_eq!(
        (
            access.presence_at,
            access.read_ok_at,
            access.next_check_at,
            access.proof.as_deref()
        ),
        (None, None, None, None)
    );
    let item = db.item(grabbed.item).await.unwrap().unwrap();
    assert_eq!(item.path, "/content/tv-1/202/1.mkv");
    assert_eq!(item.kind, ItemKind::TorrentFile);
    assert_eq!(item.health_state, HealthState::Unchecked);
    assert_eq!(item.created_at, START + DAY);
    assert!(item.meta_blob.is_none() && item.nzb_blob.is_none());

    let job = db.torrent_job(grabbed.job).await.unwrap().unwrap();
    assert_eq!(job.origin, TorrentOrigin::Library);
    assert_eq!(job.state, TorrentState::Completed);
    assert_eq!(job.category, "tv-1");
    assert_eq!(job.created_at, START + DAY);
    assert_eq!(job.finished_at, Some(START + DAY + 60_000));
    assert_eq!(job.remote_id.as_deref(), Some("1002"));
    assert_eq!(job.total_bytes, 404_003);
    assert_eq!(job.download_dir, item.parent);
    assert!(!job.downloads && !job.client_visible && job.history_visible);
    assert!(job.client.is_none() && job.intent.is_none());
    let (torrent, manifest) = db
        .torrent_manifest(job.manifest.unwrap())
        .await
        .unwrap()
        .unwrap();
    let manifest = Manifest::decode(&manifest).unwrap();
    assert_eq!((torrent, manifest.hash), (hash(2), hash(2)));
    assert!(!manifest.indexed);
    // The deleted file stays in the layout: the account still holds it.
    assert_eq!(manifest.files.len(), 3);

    // An entry on two accounts names only the one in use.
    let both = hosted(db, "__all__/204/204.mkv").await;
    assert_eq!(both.account, accounts["tb-main"]);
    assert_eq!(both.remote_id, "1004");

    // No tracker with a passkey is kept.
    let private = hosted(db, "__all__/212/212.mkv").await;
    let source = db.torrent_source(private.job).await.unwrap().unwrap();
    let source = Source::decode(&source).unwrap();
    assert_eq!(source.magnet().hash, hash(12));
    assert!(source.magnet().trackers.is_empty() && source.magnet().lost_trackers);

    // Both names an entry has had lead to one file.
    let now = hosted(db, "__all__/216/216.mkv").await;
    let before_rename = hosted(db, "__all__/216.mkv/216.mkv").await;
    assert_eq!(now.item, before_rename.item);

    // The mount showed the newer of two torrents with one name.
    let shown = hosted(db, "__all__/213/213.mkv").await;
    assert_eq!((shown.info_hash, shown.size), (hash(14), 213_002));
    let hidden = db.torrent_generations(None, hash(13)).await.unwrap();
    assert_eq!(hidden.len() as u64, signed);

    let streams = install.install_streams(db).await.unwrap();
    let identities = db.decypharr_streams().await.unwrap();
    if signed == 0 {
        assert_eq!((streams, identities.len()), (0, 0));
    } else {
        // Every file but the second name of one.
        assert_eq!((streams, identities.len()), (11, 11));
        let behind = db.torrent_job_files(hidden[0].id).await.unwrap();
        let identity = identities.iter().find(|(_, _, id)| *id == behind[0].item);
        let (identity, verifier, _) = identity.unwrap();
        assert!(identity.starts_with(&hash(13).to_string()));
        let signature = install.config().stream_signature(identity).unwrap();
        assert_eq!(
            *verifier,
            sha256_hex(&signature),
            "a signature is stored only as its hash"
        );
        let folder = db.item(hidden[0].download_dir.unwrap()).await.unwrap();
        assert_eq!(folder.unwrap().path, "/content/tv-1/213 (2)");
    }

    // A second run finds everything, also with a corrected token.
    let entries = sorted(db).await;
    let again = prepare(&dir, |_| {}).await.unwrap();
    assert_eq!(again.source_id, install.source_id);
    let result = apply(&again, db).await;
    assert_eq!((result.files, result.directories), (10 + signed, 0));
    assert_eq!(sorted(db).await, entries);
    assert_eq!(before, snapshot(&dir));
}

fn sha256_hex(signature: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(signature)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
}

async fn sorted(db: &Db) -> Vec<(String, infinidysk_core::ItemId)> {
    let mut entries = db.legacy_path_entries().await.unwrap();
    entries.sort();
    entries
}

#[tokio::test]
async fn debrid_files_become_finished_jobs_and_a_second_run_changes_nothing() {
    for version in ["v25", "v272"] {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        check_import(version, &db).await;
    }
}

#[tokio::test]
async fn debrid_files_become_finished_jobs_on_postgres() {
    for version in ["v25", "v272"] {
        let Some(postgres) = Postgres::create().await else {
            return;
        };
        let db = Db::connect(&postgres.url).await.unwrap();
        check_import(version, &db).await;
        db.close().await;
        postgres.drop().await;
    }
}

/// A new database on the test server.
struct Postgres {
    admin: String,
    name: String,
    url: String,
}

impl Postgres {
    async fn create() -> Option<Self> {
        let Ok(admin) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
            eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
            return None;
        };
        let name = format!("infinidysk_test_{}", Uuid::now_v7().simple());
        let (base, _) = admin.rsplit_once('/').unwrap();
        let url = format!("{base}/{name}");
        let new = Self { admin, name, url };
        new.run("CREATE DATABASE", "").await;
        Some(new)
    }

    async fn drop(self) {
        self.run("DROP DATABASE", "WITH (FORCE)").await;
    }

    async fn run(&self, before: &str, after: &str) {
        let pool = sqlx::PgPool::connect(&self.admin).await.unwrap();
        let sql = format!("{before} {} {after}", self.name);
        let sql = sqlx::AssertSqlSafe(sql);
        sqlx::query(sql).execute(&pool).await.unwrap();
        pool.close().await;
    }
}

/// Both services, each with a few torrents, and the old library that names them.
struct Services {
    torbox: FakeDebrid,
    real_debrid: FakeDebrid,
    source: TempDir,
    /// Old path, content, and the file's index in it.
    played: Vec<(String, Pack, u32)>,
    /// The path and account name of the item to lose, and its id.
    lost: (String, String),
}

impl Services {
    /// `other_hash`: `TorBox` shows one torrent under another hash than the one that was added.
    async fn start(version: Version, other_hash: bool) -> Self {
        let torbox = FakeDebrid::torbox().await.unwrap();
        let real_debrid = FakeDebrid::real_debrid().await.unwrap();
        let mut store = Store::new(version);
        let mut played = Vec::new();
        let mut lost = None;
        let video = |f: &&PackFile| f.path.last().unwrap().ends_with(".mkv");
        let cases = [
            (
                &torbox,
                "torbox",
                Pack::season("301", 2, 3_000_000),
                Origin::Grabbed,
                "tv",
            ),
            (
                &torbox,
                "torbox",
                Pack::season("302", 2, 2_000_000),
                Origin::Synced,
                "",
            ),
            (
                &torbox,
                "torbox",
                Pack::single("303.mkv", 1_500_000),
                Origin::Grabbed,
                "movies",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::single("305.mkv", 1_500_000),
                Origin::Synced,
                "movies",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::season("306", 2, 2_000_000),
                Origin::Grabbed,
                "tv",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::single("307.mkv", 700_000),
                Origin::Grabbed,
                "movies",
            ),
        ];
        for (fake, service, pack, origin, category) in cases {
            if other_hash && pack.name() == "303.mkv" {
                fake.hold(&pack, Supply::Cached);
                fake.shape(&pack, Shape::OtherHash);
            }
            let torbox = service == "torbox";
            let kept: Vec<&PackFile> = pack.visible().filter(|f| torbox || video(f)).collect();
            let indexes: Vec<u32> = kept.iter().map(|f| f.index).collect();
            let id = fake.users_item_with(&pack, Stage::Ready, &indexes);
            // Numbered from 0 at `TorBox`, where a folder is always on top, and from 1 at
            // Real-Debrid, which leaves it out.
            let files: Vec<(String, String, u64)> = pack
                .visible()
                .zip(u32::from(!torbox)..)
                .filter(|(f, _)| indexes.contains(&f.index))
                .map(|(f, number)| {
                    let top = if torbox {
                        format!("{}/", pack.name())
                    } else {
                        String::new()
                    };
                    (number.to_string(), format!("{top}{}", f.joined()), f.size)
                })
                .collect();
            let names = store.add(&Torrent {
                hash: pack.hash(),
                name: pack.name(),
                category,
                origin,
                service,
                remote_id: &id,
                files: &files,
            });
            for name in names {
                // Decypharr kept the last file of a name.
                let same = |f: &&&PackFile| f.path.last() == Some(&name);
                let file = kept.iter().rfind(same).unwrap();
                let path = format!("__all__/{}/{name}", pack.name());
                if pack.name() == "307.mkv" {
                    lost = Some((path.clone(), id.clone()));
                }
                played.push((path, pack.clone(), file.index));
            }
        }
        let source = TempDir::new();
        let config = decypharr_store::config(&torbox.token(), &real_debrid.token(), MOUNT);
        store.write(source.path(), &config);
        Self {
            torbox,
            real_debrid,
            source,
            played,
            lost: lost.unwrap(),
        }
    }

    fn requests(&self) -> usize {
        self.torbox.log().len() + self.real_debrid.log().len()
    }

    /// The accounts the import found, at the simulated services.
    fn accounts(&self, install: &Install) -> Accounts {
        let url = |fake: &FakeDebrid, path| format!("{}/{path}", fake.url()).parse().unwrap();
        let endpoints =
            Endpoints::simulated(url(&self.torbox, ""), url(&self.real_debrid, "rest/1.0/"));
        let accounts = Accounts::new(ReadLimits::BALANCED, endpoints).unwrap();
        let configs = install.debrid_accounts().iter().map(|a| AccountConfig {
            id: a.id,
            service: match a.service {
                DebridService::TorBox => Service::TorBox,
                DebridService::RealDebrid => Service::RealDebrid,
            },
            token: a.token.clone(),
            enabled: true,
        });
        accounts.apply(configs.collect());
        accounts
    }

    /// Nothing was added, selected, deleted or changed at either service.
    fn untouched(&self) {
        for fake in [&self.torbox, &self.real_debrid] {
            for call in [Call::Add, Call::Select, Call::Control] {
                assert_eq!(fake.calls(call), 0, "{call:?}");
            }
            assert!(fake.submissions().is_empty() && fake.downloads_started().is_empty());
            assert!(fake.created().is_empty() && fake.deleted().is_empty());
            assert!(fake.touched().is_empty());
        }
    }
}

/// The remote file that a record names, for a check of the account.
fn file_ref(file: &TorrentFile) -> FileRef {
    FileRef {
        hash: file.info_hash,
        remote: file.remote_id.clone().into(),
        file: file.remote_file_id.clone().into(),
        path: file.path.split('/').skip(1).map(str::to_owned).collect(),
        size: file.size,
    }
}

/// What the daily look at an account does with its list.
async fn list(db: &Db, accounts: &Accounts, id: Uuid, now: i64) -> u64 {
    let account = accounts.get(id).unwrap();
    assert!(db.begin_account_listing(id, now).await.unwrap());
    let mut cursor = None;
    loop {
        let page = account.page(cursor).await.unwrap();
        for item in &page.items {
            let member = ListedMember {
                remote_id: item.id.as_str(),
                remote_file_id: None,
            };
            let named = db.note_torrents_listed(id, now, &[member], now + 1).await;
            assert!(named.unwrap() > 0, "every item is one of the library's");
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    db.finish_account_listing(id, now, now + 2)
        .await
        .unwrap()
        .unwrap()
}

async fn check_playback(version: Version, other_hash: bool, db: &Db) {
    let services = Services::start(version, other_hash).await;
    let before = snapshot(services.source.path());
    let asked = services.requests();
    let install = prepare(services.source.path(), |_| {}).await.unwrap();
    assert!(!install.survey.needs_source_mount(), "{}", install.survey);
    let result = apply(&install, db).await;
    assert_eq!(result.files, services.played.len() as u64);
    assert_eq!(result.skipped_count, 0);
    assert_eq!(services.requests(), asked, "the import asked a service");
    assert_eq!(before, snapshot(services.source.path()));

    // Every path of the old mount serves its file.
    let accounts = Arc::new(services.accounts(&install));
    let client = Arc::new(Client::new([]));
    let vfs = Vfs::new(db.clone(), client, Budget::new(64 << 20), 8 << 20, MOUNT)
        .with_accounts(Arc::clone(&accounts));
    vfs.set_legacy_paths(Some(Arc::new(AtomicU64::new(0))));
    for (path, pack, index) in &services.played {
        let size = pack.files()[*index as usize].size;
        let node = vfs.lookup(path).await.unwrap().expect(path);
        assert_eq!(node.size(), size, "{path}");
        let origin = Reader {
            delivery: Delivery::Fuse,
            client: "test".into(),
            player: None,
        };
        let mut file = vfs.open(&node, origin).await.unwrap().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await.expect(path);
        assert_eq!(bytes.len() as u64, size, "{version:?} {path}");
        assert!(pack.matches(*index, 0, &bytes), "{version:?} {path}");
        file.seek(SeekFrom::Start(size / 2)).await.unwrap();
        let mut part = [0; 500];
        file.read_exact(&mut part).await.unwrap();
        assert!(pack.matches(*index, size / 2, &part), "{version:?} {path}");
    }
    services.untouched();

    // The first look at the accounts confirms what they have and singles out what is gone.
    let (path, id) = &services.lost;
    services.real_debrid.remove_item(id);
    let mut unlisted = 0;
    for account in install.debrid_accounts() {
        let now = 1_800_000_000_000;
        let identity = sha256_hex(&account.name);
        let bound = db
            .verify_debrid_account(account.id, "test", &identity, now)
            .await;
        assert_eq!(bound.unwrap(), AccountBinding::Bound);
        unlisted += list(db, &accounts, account.id, now).await;
    }
    assert_eq!(unlisted, 1);
    let gone = hosted(db, path).await;
    let kept = hosted(db, "__all__/301/episode-01.mkv").await;
    assert_eq!(kept.access.presence, Presence::Present);
    assert_eq!(gone.access.presence, Presence::Unknown);
    let account = accounts.get(gone.account).unwrap().for_health();
    let mut at = gone.access.next_check_at.unwrap();
    for expected in [Presence::Suspected, Presence::Missing] {
        assert_eq!(
            account.check(&file_ref(&gone)).await.unwrap(),
            FileState::Missing
        );
        let check = AccessCheck {
            generation: gone.generation,
            started_at: at,
            ended_at: at,
            result: CheckResult::Absent,
        };
        let access = db
            .record_torrent_check(gone.item, &check)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(access.presence, expected);
        at = access.next_check_at.unwrap_or(at);
    }
    let (troubled, count) = db.troubled_torrent_files(10, 0).await.unwrap();
    assert_eq!((troubled[0].1.item, count), (gone.item, 1));
    services.untouched();
}

#[tokio::test]
async fn every_file_plays_after_the_import_and_a_lost_one_is_found() {
    for version in [Version::V25, Version::V272] {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        check_playback(version, false, &db).await;
    }
}

/// The old files name only the hash that was added.
#[tokio::test]
#[ignore = "waits until a binding accepts the other hashes that the service names for an item"]
async fn a_file_plays_although_the_service_shows_another_hash() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    check_playback(Version::V272, true, &db).await;
}

#[tokio::test]
async fn every_file_plays_after_the_import_on_postgres() {
    for version in [Version::V25, Version::V272] {
        let Some(postgres) = Postgres::create().await else {
            return;
        };
        let db = Db::connect(&postgres.url).await.unwrap();
        check_playback(version, false, &db).await;
        db.close().await;
        postgres.drop().await;
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("infinidysk-debrid-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
