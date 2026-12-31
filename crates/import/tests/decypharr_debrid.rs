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
    AccessCheck, AccountBinding, Attention, CheckResult, HandoffState, Presence, TorrentFile,
    TorrentJob, TorrentList, TorrentOrigin, TorrentQuery, TorrentState,
};
use infinidysk_db::{Db, HealthState};
use infinidysk_debrid::{
    AccountConfig, Accounts, Endpoints, FileRef, FileState, ReadLimits, Service,
};
use infinidysk_import::decypharr::{
    Counts, Home, Install, Skip, prepare, survey, survey_with_library_dirs,
};
use infinidysk_import::{DebridService, Stage};
use infinidysk_nntp::Client;
use infinidysk_stream::Budget;
use infinidysk_testkit::debrid::FakeDebrid;
use infinidysk_vfs::{Delivery, Origin as Reader, Vfs};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use uuid::Uuid;

use decypharr_store::{MOUNT, Origin, Services, Store, Torrent, Version, snapshot};

const DAY: i64 = 86_400_000;
const START: i64 = 1_790_000_000_000;

fn fixture(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/decypharr")
        .join(format!("debrid-{version}"))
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

/// The imported jobs of torrent `hash`, as the history lists them.
async fn jobs_of(db: &Db, hash: InfoHash) -> Vec<TorrentJob> {
    let query = TorrentQuery {
        list: TorrentList::Finished,
        state: None,
        refused: None,
        client: None,
        account: None,
        category: None,
        search: None,
        limit: 100,
        offset: 0,
    };
    let (mut jobs, _) = db.torrent_page(&query).await.unwrap();
    jobs.retain(|job| job.info_hash == hash);
    jobs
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
            jobs: 4 + 2 * signed,
            files: 6 + 3 * signed,
            // One is behind a newer torrent, one was deleted in the mount only, and one was
            // downloaded to the local disk.
            bytes: 1_024_209 + signed * (213_001 + 202_003 + 215_000),
        };
        let real_debrid = Counts {
            jobs: 3,
            files: 3,
            bytes: 629_000,
        };
        assert_eq!(debrid.imported[&Home::TorBox], torbox, "{version}");
        assert_eq!(debrid.imported[&Home::RealDebrid], real_debrid, "{version}");
        assert_eq!(debrid.stream_only, 2 * signed, "{version}");
        let mut skipped = BTreeMap::from([
            (Skip::LocalDownload, 1),
            (Skip::OtherService, 1),
            (Skip::NoAccount, 1),
            (Skip::NoRemoteItem, 1),
            (Skip::NotFinished, 1),
            (Skip::InsideArchive, 2),
            (Skip::Version2, 1),
        ]);
        if signed > 0 {
            // The export streams it.
            skipped.remove(&Skip::LocalDownload);
        }
        assert_eq!(debrid.skipped, skipped, "{version}");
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
        assert_eq!(report.importable_files(), 10 + 3 * signed, "{version}");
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

#[tokio::test]
async fn the_survey_finds_library_links_through_every_folder_of_the_old_mount() {
    let library = TempDir::new();
    for (name, target) in [
        ("1.mkv", "__all__/202/1.mkv"),
        ("2.mkv", "torrents/202/1.mkv"),
        ("3.mkv", "tb-main/203/3.mkv"),
        // AllDebrid, and a folder that does not exist.
        ("4.mkv", "__all__/205/205.mkv"),
        ("5.mkv", "torrents/299/1.mkv"),
        // A category of the download folder, which no mount shows.
        ("6.mkv", "tv-1/202/1.mkv"),
    ] {
        let target = Path::new(MOUNT).join(target);
        std::os::unix::fs::symlink(target, library.path().join(name)).unwrap();
    }
    let dirs = [library.path().to_owned()];
    let report = survey_with_library_dirs(&fixture("v272"), &dirs, |_| {})
        .await
        .unwrap();
    let links = report.library_links.unwrap();
    assert_eq!((links.matched_all_links, links.matched_group_links), (1, 2));
    assert_eq!((links.matched_files, links.other_mount_links), (2, 3));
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
    assert_eq!(result.files, 10 + 3 * signed);
    assert_eq!(result.skipped_count, 8 - signed);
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
    assert_eq!(job.total_bytes, 404_003 + signed * 202_003);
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
    let hidden = jobs_of(db, hash(13)).await;
    assert_eq!(hidden.len() as u64, signed);

    let streams = install.install_streams(db).await.unwrap();
    let identities = db.decypharr_streams().await.unwrap();
    if signed == 0 {
        assert_eq!((streams, identities.len()), (0, 0));
    } else {
        // Every file but the second name of one.
        assert_eq!((streams, identities.len()), (13, 13));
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
    assert_eq!((result.files, result.directories), (10 + 3 * signed, 0));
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

/// Torrent `n` at `TorBox` with the one file `file`, in a folder named `name`.
fn add(store: &mut Store, n: u16, name: &str, file: &str) -> String {
    let mut bytes = [0; 20];
    bytes[18..].copy_from_slice(&n.to_be_bytes());
    let hash = InfoHash(bytes).to_string();
    store.add(&Torrent {
        hash: &hash,
        name,
        category: "tv",
        origin: Origin::Grabbed,
        service: "torbox",
        remote_id: &n.to_string(),
        files: &[("0".to_owned(), file.to_owned(), 5)],
    });
    hash
}

/// The install that `store` makes, with an account at each service.
async fn installed(store: &Store, change: impl FnOnce(&mut serde_json::Value)) -> Install {
    let source = TempDir::new();
    let mut config = decypharr_store::config("placeholder-one", "placeholder-two", MOUNT);
    change(&mut config);
    fs::create_dir_all(source.path().join("usenet/meta")).unwrap();
    store.write(source.path(), &config);
    prepare(source.path(), |_| {}).await.unwrap()
}

#[tokio::test]
async fn whatever_hides_a_file_keeps_its_signed_link_and_its_earlier_path() {
    let mut store = Store::new(Version::V272);
    // A newer torrent hides it today. An earlier folder setting still shows it.
    let earlier = add(&mut store, 1, "a", "1.mkv");
    store.show("a-old", &earlier);
    let newer = add(&mut store, 2, "a", "1.mkv");
    // The newer one was deleted in the mount.
    let behind_deleted = add(&mut store, 3, "b", "1.mkv");
    let deleted = add(&mut store, 4, "b", "1.mkv");
    store.row("b", "1.mkv").deleted = true;
    // A Usenet file has the name.
    let behind_usenet = add(&mut store, 5, "c", "1.mkv");
    let usenet = add(&mut store, 6, "c", "1.mkv");
    store.entry(&usenet).protocol = "nzb".to_owned();
    // Only the row of the mount says that it is inside an archive.
    let ranged = add(&mut store, 7, "d", "1.mkv");
    store.row("d", "1.mkv").has_byte_range = true;

    let install = installed(&store, |_| {}).await;
    let db = Db::connect("sqlite::memory:").await.unwrap();
    apply(&install, &db).await;
    install.install_streams(&db).await.unwrap();
    let signed: HashMap<_, _> = db
        .decypharr_streams()
        .await
        .unwrap()
        .into_iter()
        .map(|(identity, _, item)| (identity.split_once('/').unwrap().0.to_owned(), item))
        .collect();
    let file = |hash: &String| signed.get(hash).copied();
    let path = |path: &str| {
        let (db, path) = (db.clone(), path.to_owned());
        async move { db.legacy_path(&path).await.unwrap() }
    };
    assert_eq!(path("__all__/a-old/1.mkv").await, file(&earlier));
    assert_eq!(path("__all__/a/1.mkv").await, file(&newer));
    assert_ne!(file(&earlier), file(&newer));
    for hash in [&behind_deleted, &deleted, &behind_usenet] {
        assert!(file(hash).is_some());
        let id = &store.entry(hash).files["1.mkv"].id;
        assert_eq!(path(&format!("stream/{hash}/{id}/1.mkv")).await, file(hash));
    }
    assert_eq!(path("__all__/b/1.mkv").await, None);
    assert_eq!(file(&ranged), None);
    assert_eq!(install.survey.debrid.skipped[&Skip::InsideArchive], 1);
}

async fn check_names(db: &Db) {
    let mut store = Store::new(Version::V272);
    // The mount shows none of the first two, only signed links lead there.
    let empty = add(&mut store, 1, "", "1.mkv");
    let nested = add(&mut store, 2, "x/y", "1.mkv");
    let renamed = add(&mut store, 3, "n", "1.mkv");
    store.show("good", &renamed);
    store.entry(&renamed).name = String::new();
    // Text that does not compress, so that nothing hides how long it is.
    let long = |len: usize| -> String {
        let blocks = (0..len.div_ceil(64)).map(|n| sha256_hex(&n.to_string()));
        blocks.collect::<String>()[..len].to_owned()
    };
    let too_long = add(
        &mut store,
        4,
        "long",
        &format!("{}.mkv", long(LONGEST_NAME + 1)),
    );
    let longest = add(
        &mut store,
        5,
        "long",
        &format!("{}.mkv", long(LONGEST_NAME)),
    );
    let same = add(&mut store, 6, "good", "2.mkv");

    let install = installed(&store, |_| {}).await;
    let result = apply(&install, db).await;
    assert_eq!(result.files, 5);
    assert_eq!(install.survey.debrid.skipped[&Skip::InvalidNames], 1);
    let mut folders = HashMap::new();
    for hash in [&empty, &nested, &renamed, &too_long, &longest, &same] {
        if let [job] = &jobs_of(db, hash.parse().unwrap()).await[..] {
            let folder = db.item(job.download_dir.unwrap()).await.unwrap();
            folders.insert(hash, folder.unwrap().name);
        }
    }
    let expected = [
        (&empty, empty.as_str()),
        (&nested, "x_y"),
        (&renamed, "good"),
        (&longest, "long"),
        (&same, "good (2)"),
    ];
    let expected = expected.map(|(hash, name)| (hash, name.to_owned()));
    assert_eq!(folders, HashMap::from(expected));
}

/// The longest file name that fits in the folder `/content/tv/long (1000)/`.
const LONGEST_NAME: usize = 2600 - 24 - 4;

#[tokio::test]
async fn no_name_stops_the_import() {
    check_names(&Db::connect("sqlite::memory:").await.unwrap()).await;
    if let Some(postgres) = Postgres::create().await {
        let db = Db::connect(&postgres.url).await.unwrap();
        check_names(&db).await;
        db.close().await;
        postgres.drop().await;
    }
}

#[tokio::test]
async fn only_what_decypharr_still_serves_keeps_its_mount() {
    let mut store = Store::new(Version::V25);
    let local = add(&mut store, 1, "a", "1.mkv");
    store.entry(&local).action = "download".to_owned();
    let unfinished = add(&mut store, 2, "b", "1.mkv");
    let unknown = add(&mut store, 3, "c", "1.mkv");
    // Two downloads that still run, so their service gave no links yet.
    for hash in [&unfinished, &unknown] {
        let held = store.entry(hash).providers.get_mut("torbox").unwrap();
        held.status = "downloading".to_owned();
        held.files.get_mut("1.mkv").unwrap().link = String::new();
    }
    let held = store.entry(&unknown).providers.get_mut("torbox");
    held.unwrap().id = String::new();
    let install = installed(&store, |_| {}).await;
    assert_eq!(install.survey.debrid.skipped.len(), 3);
    assert!(!install.survey.needs_source());

    // An account that we do not support serves nothing by itself.
    let account = |config: &mut serde_json::Value| {
        let account = serde_json::json!({"name": "alldebrid", "api_key": "placeholder-three"});
        config["debrids"].as_array_mut().unwrap().push(account);
    };
    let survey = installed(&store, account).await.survey;
    assert_eq!(survey.debrid.accounts[&Home::AllDebrid], 1);
    assert!(!survey.needs_source());

    // Symlinks through a folder that is named like one of ours are not carried over.
    let note = "Rename it there, or point those symlinks through __all__, and import again";
    assert!(!install.survey.to_string().contains(note));
    let own_name = |config: &mut serde_json::Value| {
        config["virtual_folders"] = serde_json::json!([{"name": "README"}]);
    };
    let survey = installed(&store, own_name).await.survey;
    assert!(survey.needs_source_mount());
    assert!(survey.to_string().contains(note));
    let export = |config: &mut serde_json::Value| {
        own_name(config);
        config["mount"]["type"] = "none".into();
    };
    let survey = installed(&store, export).await.survey;
    assert!(!survey.needs_source());
    assert!(!survey.to_string().contains(note));

    // A stored link serves a file whatever the record says about its download.
    for hash in [&unfinished, &unknown] {
        let mut linked = store.clone();
        let held = linked.entry(hash).providers.get_mut("torbox").unwrap();
        let link = "https://files.example/placeholder-link";
        link.clone_into(&mut held.files.get_mut("1.mkv").unwrap().link);
        let survey = installed(&linked, |_| {}).await.survey;
        assert_eq!(survey.debrid.linked, 1);
        assert!(survey.needs_source_mount());
    }

    // An account from its environment, and a file with a stored link but no id.
    for (n, change) in [(8, "account"), (9, "file")] {
        let mut store = Store::new(Version::V25);
        let hash = add(&mut store, n, "a", "1.mkv");
        let entry = store.entry(&hash);
        let mut held = entry.providers.remove("torbox").unwrap();
        if change == "account" {
            entry.active_provider = "other".to_owned();
        } else {
            held.files.get_mut("1.mkv").unwrap().id = String::new();
        }
        entry.providers.insert(entry.active_provider.clone(), held);
        let install = installed(&store, |_| {}).await;
        assert!(install.survey.needs_source_mount(), "{change}");
    }

    add(&mut store, 4, "d", "1.rar");
    let install = installed(&store, |_| {}).await;
    assert!(install.survey.needs_source_mount());
    // Without a mount there is nothing that could stay in its place.
    for (field, value) in [("type", "none"), ("mount_path", ""), ("mount_path", ".")] {
        let install = installed(&store, |config| config["mount"][field] = value.into()).await;
        assert!(install.survey.needs_source(), "{field}");
        assert!(!install.survey.needs_source_mount(), "{field}");
        let advice = "set an absolute Decypharr mount path";
        assert!(!install.survey.to_string().contains(advice), "{field}");
    }
    // Its type alone proves nothing: another program can mount the path.
    let survey = installed(&store, |config| {
        config["mount"]["type"] = "none".into();
        config["strm"]["enabled"] = false.into();
    });
    assert!(survey.await.survey.needs_source_mount());
}

#[tokio::test]
async fn a_local_download_comes_along_where_the_export_streams_it() {
    let mut store = Store::new(Version::V272);
    for (n, file) in [(1, "1.rmvb"), (2, "2.rar")] {
        let hash = add(&mut store, n, "a", file);
        store.entry(&hash).action = "download".to_owned();
    }
    let no_export = |config: &mut serde_json::Value| config["strm"]["enabled"] = false.into();
    let install = installed(&store, |_| {}).await;
    let db = Db::connect("sqlite::memory:").await.unwrap();
    assert_eq!(apply(&install, &db).await.files, 1);
    assert_eq!(install.install_streams(&db).await.unwrap(), 1);
    let debrid = &install.survey.debrid;
    assert_eq!(debrid.skipped, BTreeMap::from([(Skip::LocalDownload, 1)]));
    assert!(!install.survey.needs_source());
    let survey = installed(&store, no_export).await.survey;
    assert_eq!(survey.debrid.skipped[&Skip::LocalDownload], 2);

    // The export of a file that stays behind needs Decypharr. A copy does not.
    let other = add(&mut store, 3, "b", "3.mkv");
    let entry = store.entry(&other);
    entry.action = "download".to_owned();
    entry.active_provider = "other".to_owned();
    let held = entry.providers.remove("torbox").unwrap();
    entry.providers.insert("other".to_owned(), held);
    assert!(installed(&store, |_| {}).await.survey.needs_source());
    assert!(!installed(&store, no_export).await.survey.needs_source());
}

#[tokio::test]
async fn an_action_without_links_keeps_the_mount_or_stops_the_import() {
    let mut store = Store::new(Version::V25);
    let debrid = add(&mut store, 1, "a", "1.mkv");
    store.entry(&debrid).action = "none".to_owned();
    let unmounted = |config: &mut serde_json::Value| config["mount"]["type"] = "none".into();

    // One debrid download without links comes along, and its library keeps the old mount.
    let survey = installed(&store, |_| {}).await.survey;
    assert_eq!(survey.direct_mount_problem(), None);
    assert_eq!(survey.debrid.importable().files, 1);
    assert!(survey.needs_source_mount());
    // Signed links explain why there is no mount, so nobody read it from one.
    let survey = installed(&store, unmounted).await.survey;
    assert!(!survey.needs_source());

    let usenet = add(&mut store, 2, "b", "1.mkv");
    let entry = store.entry(&usenet);
    entry.action = "none".to_owned();
    entry.protocol = "nzb".to_owned();
    let survey = installed(&store, |_| {}).await.survey;
    let problem = survey.direct_mount_problem().unwrap();
    assert!(problem.contains("\"none\" (1)"), "{problem}");
    assert!(survey.to_string().contains(&problem));
    let survey = installed(&store, unmounted).await.survey;
    assert_eq!(survey.direct_mount_problem(), None);

    // With this default there is no single download to change. An export of signed links
    // needs it when there is no mount.
    let direct = |config: &mut serde_json::Value| {
        config["default_download_action"] = "none".into();
    };
    let survey = installed(&store, direct).await.survey;
    let problem = survey.direct_mount_problem().unwrap();
    assert!(problem.contains("Switch to symlinks"));
    let export = |config: &mut serde_json::Value| {
        direct(config);
        unmounted(config);
    };
    let survey = installed(&store, export).await.survey;
    assert_eq!(survey.direct_mount_problem(), None);
    let other_program = |config: &mut serde_json::Value| {
        export(config);
        config["strm"]["enabled"] = false.into();
    };
    let survey = installed(&store, other_program).await.survey;
    assert!(survey.direct_mount_problem().is_some());
}

#[tokio::test]
async fn a_damaged_key_is_not_repeated_for_every_file() {
    let mut store = Store::new(Version::V272);
    let damaged = add(&mut store, 1, "a", "1.mkv");
    let long = "f".repeat(10_000);
    store.entry(&damaged).info_hash.clone_from(&long);
    store.row("a", "1.mkv").deleted = true;
    // The same for a folder name.
    let folder = add(&mut store, 2, "b", "1.mkv");
    store.show(&long, &folder);
    let install = installed(&store, |_| {}).await;
    let db = Db::connect("sqlite::memory:").await.unwrap();
    assert_eq!(apply(&install, &db).await.files, 1);
    assert_eq!(sorted(&db).await.len(), 1);
    assert_eq!(install.survey.debrid.skipped[&Skip::InvalidNames], 1);
}

#[tokio::test]
async fn a_run_that_was_cut_short_is_finished_by_the_next_one() {
    const JOBS: u16 = 1100;
    let mut store = Store::new(Version::V272);
    for n in 0..JOBS {
        // Every second job needs a number behind its folder.
        add(
            &mut store,
            n,
            &format!("{}", n / 2),
            &format!("{}.mkv", n % 2),
        );
    }
    let install = installed(&store, |_| {}).await;
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let written = tokio::sync::Notify::new();
    let client = Client::new([]);
    let run = install.apply(&db, &client, |progress| {
        if progress.stage == Stage::Files && progress.done > 0 {
            written.notify_one();
        }
    });
    // Ends the run at the first wait after a batch is saved, as a stop of the process does.
    tokio::select! {
        biased;
        () = written.notified() => {}
        _ = run => panic!("the run had one batch only"),
    }
    let first = sorted(&db).await;
    assert_eq!(first.len(), 500);

    let result = apply(&install, &db).await;
    assert_eq!(result.files, u64::from(JOBS));
    let all = sorted(&db).await;
    assert_eq!(all.len(), usize::from(JOBS));
    assert!(first.iter().all(|entry| all.contains(entry)));
    let mut folders = std::collections::BTreeSet::new();
    for (_, item) in &all {
        let file = db.item(*item).await.unwrap().unwrap();
        folders.insert(file.path.rsplit_once('/').unwrap().0.to_owned());
    }
    assert_eq!(
        folders.len(),
        usize::from(JOBS),
        "each job has its own folder"
    );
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

/// The accounts the import found, at the simulated services.
fn accounts(services: &Services, install: &Install) -> Accounts {
    let url = |fake: &FakeDebrid, path| format!("{}/{path}", fake.url()).parse().unwrap();
    let endpoints = Endpoints::simulated(
        url(&services.torbox, ""),
        url(&services.real_debrid, "rest/1.0/"),
    );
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
    // The settings do this once the service named the same user.
    for account in install.debrid_accounts() {
        assert!(accounts.get(account.id).unwrap().resume());
    }
    accounts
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
        let remotes: Vec<&str> = page.items.iter().map(|r| r.id.as_str()).collect();
        let files = db.remote_torrent_files(id, &remotes).await.unwrap();
        for remote in &remotes {
            let named = files.iter().any(|f| f.remote_id == *remote);
            assert!(named, "every item is one of the library's");
        }
        // The list of Real-Debrid names no files.
        let listed = if account.service() == Service::RealDebrid {
            db.note_remotes_listed(id, now, &remotes, now + 1).await
        } else {
            let shown = files.iter().filter(|f| {
                let mut remotes = page.items.iter().filter(|r| r.id.as_str() == f.remote_id);
                remotes.any(|r| file_ref(f).listed(r) == Ok(FileState::Present))
            });
            let shown: Vec<_> = shown.map(|f| (f.item, f.generation)).collect();
            db.note_torrents_listed(id, now, &shown, now + 1).await
        };
        assert_eq!(listed.unwrap(), files.len() as u64);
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
    let source = TempDir::new();
    let (torbox, real_debrid) = (services.torbox.token(), services.real_debrid.token());
    let config = decypharr_store::config(&torbox, &real_debrid, MOUNT);
    services.store.write(source.path(), &config);
    let before = snapshot(source.path());
    let asked = services.requests();
    let install = prepare(source.path(), |_| {}).await.unwrap();
    assert!(!install.survey.needs_source_mount(), "{}", install.survey);
    let result = apply(&install, db).await;
    let hidden = services.hidden.iter().count();
    assert_eq!(result.files, (services.played.len() + hidden) as u64);
    assert_eq!(result.skipped_count, 0);
    assert_eq!(services.requests(), asked, "the import asked a service");
    assert_eq!(before, snapshot(source.path()));

    // Every path of the old mount serves its file.
    let accounts = Arc::new(accounts(&services, &install));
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
            .verify_debrid_account(account.id, "test", &identity, &identity, now)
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
    let query = Attention {
        limit: 10,
        ..Attention::default()
    };
    let (troubled, count) = db.hosted_attention(&query).await.unwrap();
    assert_eq!((troubled[0].1.item, count), (gone.item, 1));
    services.untouched();
}

// Playback of the format of 2.5 is proved with the whole application.
#[tokio::test]
async fn every_file_plays_after_the_import_and_a_lost_one_is_found() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    check_playback(Version::V272, false, &db).await;
}

/// The old files name only the hash that was added.
#[tokio::test]
async fn a_file_plays_although_the_service_shows_another_hash() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    check_playback(Version::V272, true, &db).await;
}

#[tokio::test]
async fn every_file_plays_after_the_import_on_postgres() {
    let Some(postgres) = Postgres::create().await else {
        return;
    };
    let db = Db::connect(&postgres.url).await.unwrap();
    check_playback(Version::V272, false, &db).await;
    db.close().await;
    postgres.drop().await;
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
