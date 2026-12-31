//! A library folder whose filesystem never answers, as a hung rclone or network mount
//! does, held open by a test seam instead of a real mount.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt as _;
use infinidysk_core::ItemId;
use infinidysk_db::{Conversion, Db};
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use infinidysk_stream::Budget;
use infinidysk_vfs::Vfs;
use infinidysk_webdav::WebDav;
use tokio::sync::{Notify, RwLock};
use tower::ServiceExt as _;

use super::gate::Gates;
use super::{
    ConversionState, Fault, INTENT, KEYS_KEY, Library, Next, Parts, Pass, PreviewRequest,
    PreviousKey, Run, SWEEP_KEY, Sweep,
};
use crate::arr::Discovery;
use crate::config::{ConfigStore, LibraryDir};
use crate::sab::Sab;

/// Paths whose filesystem calls hang until released.
static STALLS: Mutex<Vec<(PathBuf, Arc<Stall>)>> = Mutex::new(Vec::new());

#[derive(Default)]
pub(super) struct Stall {
    entered: Notify,
    released: Mutex<bool>,
    wake: Condvar,
}

/// Held by the test; dropping it lets the hung calls return.
pub(super) struct Hung {
    path: PathBuf,
    stall: Arc<Stall>,
}

impl Hung {
    pub(super) fn new(path: &Path) -> Self {
        let stall = Arc::new(Stall::default());
        STALLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((path.to_owned(), Arc::clone(&stall)));
        Self {
            path: path.to_owned(),
            stall,
        }
    }

    /// Returns once a filesystem call is hung on the path.
    pub(super) async fn entered(&self) {
        self.stall.entered.notified().await;
    }
}

impl Drop for Hung {
    fn drop(&mut self) {
        STALLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(p, _)| *p != self.path);
        *self
            .stall
            .released
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.stall.wake.notify_all();
    }
}

/// The seam: a filesystem call on a hung `path` blocks here until the test lets go.
pub(super) fn stall_point(path: &Path) {
    let stall = STALLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(p, _)| path.starts_with(p))
        .map(|(_, s)| Arc::clone(s));
    let Some(stall) = stall else {
        return;
    };
    stall.entered.notify_one();
    let mut released = stall
        .released
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while !*released {
        released = stall
            .wake
            .wait(released)
            .unwrap_or_else(PoisonError::into_inner);
    }
    drop(released);
}

/// How a write in [`FAILS`] fails.
#[derive(Clone)]
enum Fail {
    /// After it landed, as when the folder's sync fails.
    Landed,
    /// Before anything was put in place, while another writer leaves an unreadable file
    /// there.
    Before,
    /// The write goes through; the sync of a target a later run finds in place fails.
    Sync,
    /// A competing symlink appears after lookup and before publication.
    Competing(PathBuf),
}

static FAILS: Mutex<Vec<(PathBuf, Fail)>> = Mutex::new(Vec::new());

/// How a write to `path` is listed to fail in [`FAILS`].
fn fail(path: &Path) -> Option<Fail> {
    FAILS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, fail)| fail.clone())
}

/// The seam: runs `sync` unless the sync of the folder of `path` is in [`FAILS`].
pub(super) fn sync_point(
    path: &Path,
    sync: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    stall_point(path);
    match fail(path) {
        Some(Fail::Sync) => Err(crate::confined::unsynced(std::io::Error::other(
            "the folder could not be synced",
        ))),
        _ => sync(),
    }
}

/// The seam: runs `put` unless a write to `path` is in [`FAILS`], and fails it as listed.
pub(super) fn fail_point(
    path: &Path,
    put: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    match fail(path) {
        None | Some(Fail::Sync) => put(),
        Some(Fail::Competing(link)) => {
            std::os::unix::fs::symlink(link, path)?;
            put()
        }
        Some(Fail::Landed) => {
            put()?;
            Err(crate::confined::unsynced(std::io::Error::other(
                "the folder could not be synced",
            )))
        }
        Some(Fail::Before) => {
            std::fs::write(path, "")?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000))?;
            Err(std::io::Error::other("the write failed"))
        }
    }
}

const NZB: &str = r#"<?xml version="1.0"?><nzb><file poster="p" date="0" subject="a.mkv"><groups><group>a.b</group></groups><segments><segment bytes="100" number="1">a@b</segment></segments></file></nzb>"#;

struct Fixture {
    root: PathBuf,
    mount: PathBuf,
    db: Db,
    library: Arc<Library>,
    sab: Router,
    /// Library folders `tv` and `movies`.
    tv: PathBuf,
    movies: PathBuf,
}

impl Fixture {
    /// A fixture whose library waits [`LIMIT`] on a folder: only a test that hangs a
    /// folder on purpose asks for a shorter window, so a slow runner never looks hung.
    async fn new() -> Self {
        Self::with_stall(LIMIT).await
    }

    /// A fixture whose library waits `stall` on a folder that does not move on.
    async fn with_stall(stall: Duration) -> Self {
        let root = std::env::temp_dir().join(format!("infinidysk-stall-{}", ItemId::new()));
        let mount = root.join("mnt");
        let (tv, movies) = (root.join("tv"), root.join("movies"));
        for dir in [mount.join(".ids"), tv.clone(), movies.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let db = Db::connect(&format!("sqlite:{}", root.join("db.sqlite").display()))
            .await
            .unwrap();
        let mount_dir = mount.display().to_string();
        let env = [
            ("INFINIDYSK__SAB__API_KEY".to_owned(), "key".to_owned()),
            ("INFINIDYSK__MOUNT__DIR".to_owned(), mount_dir.clone()),
        ];
        let mut config = ConfigStore::load(db.clone(), env).await.unwrap();
        let mut settings = config.settings().clone();
        settings.imports.library_dirs = [&tv, &movies]
            .into_iter()
            .map(|p| LibraryDir {
                path: p.display().to_string(),
                arr_path: String::new(),
            })
            .collect();
        settings.imports.strm_dir = root.join("strm").display().to_string();
        settings.network.public_url = "http://x".to_owned();
        // Generated at startup; `/view` refuses every STRM without one.
        settings.imports.strm_key.0 = "key".to_owned();
        config.save(settings.clone()).await.unwrap();
        let config = Arc::new(RwLock::new(config));
        let client = Arc::new(Client::new([]));
        let queue = Arc::new(Queue::new(db.clone(), Arc::clone(&client)));
        let vfs = Arc::new(Vfs::new(
            db.clone(),
            client,
            Budget::new(1 << 20),
            1 << 20,
            &mount_dir,
        ));
        let handoff = Arc::new(crate::handoff::Writer::new(
            Arc::clone(&vfs),
            (0, 0),
            &settings,
        ));
        let dav = Arc::new(WebDav {
            vfs: Arc::clone(&vfs),
            queue: Arc::clone(&queue),
            access: std::sync::RwLock::new(crate::app::access(&settings)),
        });
        let sab = Sab::new(Arc::clone(&queue), Arc::clone(&config)).unwrap();
        let discovery =
            Arc::new(Discovery::new(Arc::clone(&config), Arc::clone(&sab.probes), queue).unwrap());
        let mut library = Library::load(Parts {
            path_source: crate::upgrade::PathSource::Altmount,
            db: db.clone(),
            vfs,
            handoff,
            dav,
            config,
            discovery,
            mount_dir,
            busy: Box::new(|| false),
        })
        .await;
        library.gates = Gates::new(stall);
        let library = Arc::new(library);
        Self {
            root,
            mount,
            db,
            library,
            sab: crate::sab::router(Arc::new(sab)),
            tv,
            movies,
        }
    }

    async fn pass(&self) -> Pass {
        let (settings, mapping) = self.library.conversion_settings().await;
        Pass::new(&settings, mapping, self.library.known(&settings).await)
    }

    /// Reserve the TV folder through a real discovery pass.
    async fn holyarrs(&self) -> (uuid::Uuid, tokio::sync::watch::Sender<&'static str>) {
        use crate::config::{ArrInstance, ArrProfile, Secret};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sonarr", listener.local_addr().unwrap());
        let root = self.tv.clone();
        let (current, file) = tokio::sync::watch::channel("b.mkv");
        let api = Router::new().fallback(move |uri: axum::http::Uri| {
            let root = root.clone();
            let file = *file.borrow();
            async move {
                axum::Json(match uri.path() {
                    "/sonarr/api/v3/system/status" => serde_json::json!({
                        "appName":"Sonarr","version":"4.0","instanceName":"HolyArrs","packageAuthor":"HolyArrs"
                    }),
                    "/sonarr/api/v3/series" => serde_json::json!([{"id":3}]),
                    "/sonarr/api/v3/episodefile" => serde_json::json!([{"id":5,"path":root.join("a.mkv")}]),
                    "/sonarr/api/v3/episodefile/5" => serde_json::json!({"id":5,"path":root.join(file)}),
                    "/sonarr/api/v3/rootfolder" => serde_json::json!([{"path":root,"accessible":true}]),
                    _ => serde_json::json!([]),
                })
            }
        });
        tokio::spawn(async move { axum::serve(listener, api).await });
        let id = uuid::Uuid::now_v7();
        let mut settings = self.library.settings().await;
        settings.arr_instances.push(ArrInstance {
            id,
            name: "shows".into(),
            profile: ArrProfile::HolyArrs,
            url,
            api_key: Secret("placeholder-shows".into()),
            enabled: true,
        });
        let arrs = crate::app::arr_instances(&settings.arr_instances);
        self.library
            .parts
            .config
            .write()
            .await
            .save(settings)
            .await
            .unwrap();
        let discovery = &self.library.parts.discovery;
        let mut ready = discovery.subscribe_passes();
        let (_tx, rx) = tokio::sync::watch::channel(arrs);
        tokio::select! {
            () = discovery.run(rx) => panic!("discovery stopped"),
            result = tokio::time::timeout(LIMIT, ready.changed()) => result.unwrap().unwrap(),
        }
        (id, current)
    }

    /// What an Arr does to grab a release: `mode=addfile`.
    async fn add(&self) -> StatusCode {
        let multipart = format!(
            "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"job.nzb\"\r\n\r\n{NZB}\r\n--b--\r\n"
        );
        let req = Request::post("/api?mode=addfile&cat=tv&apikey=key&output=json")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
            .body(Body::from(multipart))
            .unwrap();
        let res = self.sab.clone().oneshot(req).await.unwrap();
        let code = res.status();
        let _ = res.into_body().collect().await;
        code
    }
}

impl Fixture {
    /// A link at `path` to an item, in the mount's `.ids` form.
    fn link(&self, path: &Path) -> ItemId {
        let id = ItemId::new();
        let target = format!("{}/{}", self.mount.display(), id.ids_path());
        std::os::unix::fs::symlink(target, path).unwrap();
        id
    }

    /// The STRM a conversion writes for `item`, signed with the current key.
    async fn strm(&self, item: ItemId) -> String {
        super::Target::of(&self.library.settings().await)
            .strm(item, "a.mkv")
            .text()
            .to_owned()
    }

    /// A STRM in C#'s earlier key form, signed with `key`.
    fn legacy_strm(key: &str) -> String {
        let ids = ItemId::new().ids_path();
        let legacy = infinidysk_webdav::legacy_strm_key(key, &ids);
        format!("http://x/view/{ids}?downloadKey={legacy}")
    }

    /// Writes a STRM at `path` that cannot be read; `false` when it can be anyway, as
    /// it can for root, and there is nothing to check.
    fn unreadable(path: &Path, text: &str) -> bool {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::read(path).is_err()
    }

    fn readable(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn job(&self) -> (ConversionState, Option<String>, u64) {
        let job = self.library.lock();
        (job.state, job.reason.clone(), job.progress.dangling)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Long enough for anything that is not stuck.
const LIMIT: Duration = Duration::from_secs(10);
/// How long the library of a test that hangs a folder waits on it before it gives up.
const STALL: Duration = Duration::from_millis(300);

/// A conversion walking a hung library folder, a repair publication pausing writes, and
/// an Arr adding a download: the pause and the download both go through. The library
/// waits on the folder longer than the test does, so neither gets through only because
/// the conversion gave up on the folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_library_folder_does_not_stop_downloads_being_added() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let hung = Hung::new(&f.tv);
    f.library
        .start(Run {
            cancelled: false,
            excluded: Vec::new(),
        })
        .await;
    let task = tokio::spawn(Arc::clone(&f.library).run());
    tokio::time::timeout(LIMIT, hung.entered())
        .await
        .expect("the conversion never walked the library folder");

    // Queue the pause as a repair publication does, then add a download behind it.
    let mut pause = Box::pin(f.db.pause_writes());
    let queued = tokio::time::timeout(Duration::ZERO, &mut pause).await;
    let publication = async move {
        drop(match queued {
            Ok(paused) => paused,
            Err(_) => pause.await,
        });
    };
    let (published, added) = tokio::join!(
        tokio::time::timeout(LIMIT, publication),
        tokio::time::timeout(LIMIT, f.add()),
    );
    task.abort();
    drop(hung);
    assert_eq!(
        (published.is_ok(), added.ok()),
        (true, Some(StatusCode::OK)),
        "the write pause and adding a download waited for a hung library folder"
    );
}

/// A run started while a pass waits to clear the run it finished, past its last look at
/// its cancellation, stays saved: the next pass converts for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_started_while_a_pass_finishes_stays_saved() {
    let f = Fixture::new().await;
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library.lock().cancel = cancel.clone();
    // The pass reaches its last step, then waits for a write permit.
    let paused = f.db.pause_writes().await;
    let pass = tokio::spawn({
        let library = Arc::clone(&f.library);
        async move { library.convert(&cancel).await }
    });
    tokio::time::timeout(LIMIT, async {
        while f.library.lock().remapped_ms == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the pass did not reach its rescan step");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!pass.is_finished(), "the pass waits for the write permit");

    f.library.start(Run::default()).await;
    drop(paused);
    tokio::time::timeout(LIMIT, pass)
        .await
        .expect("the pass did not finish")
        .unwrap();
    assert!(
        f.library.stored::<Run>(super::RUN_KEY).await.is_some(),
        "the new run stays saved"
    );
    assert_eq!(f.job().0, ConversionState::Running);

    f.library
        .convert(&tokio_util::sync::CancellationToken::new())
        .await;
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_none());
}

#[tokio::test]
async fn a_library_write_only_excludes_saves_that_change_the_mapping() {
    let f = Fixture::new().await;
    let (mut settings, mapping) = f.library.conversion_settings().await;
    let write = mapping.pin().expect("current library folders");
    assert!(f.library.parts.discovery.identity.try_write().is_err());
    let mut store = f.library.parts.config.write().await;
    settings.health.auto_repair = !settings.health.auto_repair;
    store.save(settings.clone()).await.unwrap();
    settings.imports.library_dirs.pop();
    let result = store.save(settings.clone()).await;
    assert!(
        matches!(result, Err(crate::config::Error::Invalid { path, .. }) if path == "imports.library_dirs")
    );
    drop(write);
    store.save(settings).await.unwrap();
    let current = store.library_mapping.clone();
    drop(store);
    assert!(mapping.pin().is_none());
    assert!(current.pin().is_some());
}

#[tokio::test]
async fn adding_a_holyarrs_root_during_a_walk_or_target_sync_keeps_the_source() {
    check_changed_mapping(false).await;
}

#[tokio::test]
async fn rediscovering_holyarrs_during_a_walk_or_target_sync_keeps_the_source() {
    check_changed_mapping(true).await;
}

async fn legacy_sonarr(f: &Fixture, id: uuid::Uuid, api: Router) -> infinidysk_arr::Arr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let arr = infinidysk_arr::Arr {
        id,
        name: "series".into(),
        profile: infinidysk_arr::Profile::Sonarr,
        url: format!("http://{}/sonarr", listener.local_addr().unwrap()),
        api_key: "placeholder-series".into(),
    };
    tokio::spawn(async move { axum::serve(listener, api).await });
    crate::arr::tests::enable_sonarr(&f.library.parts.discovery, &arr).await;
    arr
}

async fn check_changed_mapping(rediscover: bool) {
    for during_sync in [false, true] {
        let f = Fixture::with_stall(LIMIT * 3).await;
        let discovery = &f.library.parts.discovery;
        let legacy = if rediscover {
            let api = Router::new().fallback(|| async {
                axum::Json(serde_json::json!({
                    "appName": "Sonarr", "version": "4.0",
                    "instanceName": "HolyArrs", "packageAuthor": "HolyArrs"
                }))
            });
            Some(legacy_sonarr(&f, uuid::Uuid::now_v7(), api).await)
        } else {
            None
        };
        let (source, original) = seed_old_strm(&f).await;
        let target = source.with_extension("");
        let hung = Hung::new(if during_sync { &target } else { &f.tv });
        f.library.start(Run::default()).await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let reserve = async {
            hung.entered().await;
            if let Some(arr) = legacy {
                let mut ready = discovery.subscribe_passes();
                let (_tx, rx) = tokio::sync::watch::channel(vec![arr]);
                tokio::select! {
                    () = discovery.run(rx) => panic!("discovery stopped"),
                    result = ready.changed() => result.unwrap(),
                }
                assert_eq!(
                    discovery.status().instances[0].error,
                    Some(infinidysk_arr::Error::Emulated.to_string())
                );
            } else {
                f.holyarrs().await;
                let settings = f.library.settings().await;
                assert_eq!(
                    discovery.holy_roots(&settings).await.unwrap(),
                    std::slice::from_ref(&f.tv)
                );
            }
            drop(hung);
        };
        let (next, ()) = Box::pin(tokio::time::timeout(LIMIT, async {
            tokio::join!(f.library.convert(&cancel), reserve)
        }))
        .await
        .expect("a stalled folder must not block settings");
        assert_eq!(next, Next::Later);
        assert_eq!(f.job().1.as_deref(), Some(super::MAPPING_CHANGED));
        assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
        assert_eq!(target.is_symlink(), during_sync);
        assert_eq!(
            f.db.conversions().await.unwrap().len(),
            usize::from(during_sync)
        );
        // A retry sees the new root and leaves the original in place.
        let _ = f.library.convert(&cancel).await;
        assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
        assert_eq!(target.is_symlink(), during_sync);
    }
}

#[tokio::test]
async fn holyarrs_alias_check_waits_for_a_stalled_folder_before_conversion() {
    let f = Fixture::with_stall(STALL).await;
    f.holyarrs().await;
    let hung = Hung::new(&f.movies);
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let next = tokio::time::timeout(LIMIT, f.library.convert(&cancel))
        .await
        .unwrap();
    assert_eq!(next, Next::Later);
    let reason = f.job().1.expect("the alias check must wait");
    assert!(
        reason.contains("cannot resolve library folder") && reason.contains("movies"),
        "{reason}"
    );
    drop(hung);
    f.library.gates.settled(&f.movies).await;
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
}

/// One library folder hangs during a conversion run: the other is converted, the run
/// waits instead of finishing, and finishes once the folder answers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_library_folder_does_not_hold_up_the_others() {
    let f = Fixture::with_stall(STALL).await;
    f.link(&f.movies.join("gone.mkv"));
    let hung = Hung::new(&f.tv);
    f.library
        .start(Run {
            cancelled: false,
            excluded: Vec::new(),
        })
        .await;
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    let (state, reason, dangling) = f.job();
    assert_eq!(state, ConversionState::Waiting);
    assert!(
        reason.as_deref().is_some_and(|r| r.contains("tv")),
        "{reason:?}"
    );
    assert_eq!(dangling, 1, "the folder that answers was converted");
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_some());

    drop(hung);
    f.library.gates.settled(&f.tv).await;
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.job().0, ConversionState::Idle);
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_none());
}

/// Arrs imported into two library folders and one hangs: the imports of the folder that
/// answers are converted and leave the retry list, so a later pass does not look at them
/// again. Only the imports of the hung folder wait, and convert once it answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_imports_of_a_hung_library_folder_are_retried() {
    let f = Fixture::with_stall(STALL).await;
    let (answers, hangs) = (f.movies.join("a.mkv"), f.tv.join("b.mkv"));
    f.link(&answers);
    f.link(&hangs);
    let imported = || {
        f.library
            .parts
            .discovery
            .imported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    };
    *f.library.parts.discovery.imported.lock().unwrap() =
        vec![answers.display().to_string(), hangs.display().to_string()];
    let hung = Hung::new(&f.tv);
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(f.job().2, 1, "the folder that answers was converted");
    assert_eq!(
        imported(),
        [hangs.display().to_string()],
        "only the import of the hung folder waits"
    );

    drop(hung);
    f.library.gates.settled(&f.tv).await;
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.job().2, 2, "the folder that hung was converted");
    assert_eq!(imported(), Vec::<String>::new());
}

/// The STRM a move from a link at `movies/a.mkv` writes lands after the converter gave up
/// on the folder: the journal keeps the move at its intent. Once the write has landed the
/// library waits as long as a folder that answers needs, so a slow runner cannot make the
/// replay give up too. Returns the source, the target and the STRM text.
async fn land_late(f: &mut Fixture) -> (PathBuf, PathBuf, String) {
    let source = f.movies.join("a.mkv");
    let target = f.movies.join("a.strm");
    let item = f.link(&source);
    let written = f.strm(item).await;
    let original = std::fs::read_link(&source)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: INTENT,
        from_link: true,
        to_link: false,
        original,
        written: written.clone(),
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    let mut pass = f.pass().await;
    let hung = Hung::new(&f.movies);
    let stepped = f.library.steps(c, Vec::new(), false, &mut pass).await;
    assert!(matches!(stepped, Err(Fault::Stalled(_))), "{stepped:?}");
    let journal = f.db.conversions().await.unwrap();
    assert_eq!(
        journal.iter().map(|c| c.state).collect::<Vec<_>>(),
        [INTENT],
        "the journal keeps a move whose write may still land"
    );

    drop(hung);
    f.library.gates.settled(&f.movies).await;
    assert!(
        target.exists(),
        "the write landed after the converter gave up"
    );
    Arc::get_mut(&mut f.library)
        .expect("the fixture holds the only library: these tests start no task with it")
        .gates = Gates::new(LIMIT);
    (source, target, written)
}

/// Replays the journal once and requires that it left nothing to do and waits on no
/// folder. On failure it says whether a folder stalled, a file failed or the replay
/// stopped.
async fn replay_once(f: &Fixture) {
    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    let problems: Vec<String> = f
        .library
        .lock()
        .progress
        .problems
        .iter()
        .map(|p| p.reason.clone())
        .collect();
    assert!(
        matches!(left, Ok(false)) && waiting.is_none(),
        "the replay left work: {left:?}, waiting on {waiting:?}, problems {problems:?}"
    );
}

/// A pointer's new form is written after the converter gave up on its folder: the journal
/// keeps the move, and the next run finds the written target and finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_lands_late_is_finished_from_the_journal() {
    let mut f = Fixture::with_stall(STALL).await;
    let (source, target, written) = land_late(&mut f).await;
    replay_once(&f).await;
    assert!(
        std::fs::symlink_metadata(&source).is_err(),
        "the old form is gone"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), written);
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

/// Remove dead links reads the library through `pointers`: a hung folder is an error,
/// never an empty folder, and a second look is turned away without another worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_library_folder_never_reads_as_empty() {
    let f = Fixture::with_stall(STALL).await;
    f.link(&f.movies.join("gone.mkv"));
    let settings = f.library.settings().await;
    let hung = Hung::new(&f.movies);
    for _ in 0..2 {
        let read = f.library.pointers(&settings, false).await;
        assert!(
            read.as_ref().is_err_and(|e| e.contains("movies")),
            "{:?}",
            read.map(|p| p.len())
        );
    }
    drop(hung);
    f.library.gates.settled(&f.movies).await;
    assert_eq!(f.library.pointers(&settings, false).await.unwrap().len(), 1);
}

/// A run cancelled while its only library folder hangs stays cancelled once the walk
/// gives up on the folder: the pass does not publish a wait over the cancellation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cancelled_during_a_hung_walk_stays_cancelled() {
    let f = Fixture::with_stall(STALL).await;
    let hung = Hung::new(&f.tv);
    f.library
        .start(Run {
            cancelled: false,
            excluded: Vec::new(),
        })
        .await;
    let cancel = {
        let mut job = f.library.lock();
        job.cancel = tokio_util::sync::CancellationToken::new();
        job.cancel.clone()
    };
    let pass = tokio::spawn({
        let library = Arc::clone(&f.library);
        async move { library.convert(&cancel).await }
    });
    tokio::time::timeout(LIMIT, hung.entered())
        .await
        .expect("the conversion never walked the library folder");
    assert!(f.library.cancel().await);
    tokio::time::timeout(LIMIT, pass)
        .await
        .expect("the pass did not give up on the hung folder")
        .unwrap();
    assert_eq!(f.job().0, ConversionState::Cancelled);
    drop(hung);
    f.library.gates.settled(&f.tv).await;
}

/// A run cancelled after the pass read it, but before the pass published its state, stays
/// cancelled: the pass does not publish `Running` over the cancellation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cancelled_as_its_pass_starts_stays_cancelled() {
    let f = Fixture::new().await;
    f.library.start(Run::default()).await;
    let cancel = {
        let mut job = f.library.lock();
        job.cancel = tokio_util::sync::CancellationToken::new();
        job.cancel.clone()
    };
    // What `cancel` does under the job lock, while the pass still holds the run it read.
    {
        let mut job = f.library.lock();
        job.state = ConversionState::Cancelled;
        job.cancel.cancel();
    }
    tokio::time::timeout(LIMIT, f.library.convert(&cancel))
        .await
        .expect("the pass did not finish");
    assert_eq!(f.job().0, ConversionState::Cancelled);
}

/// A legacy STRM sweep that cannot look at a hung library folder drops the clean result
/// of an earlier pass, so the earlier key form is not retired on its old deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_that_cannot_look_at_a_folder_is_not_clean() {
    let f = Fixture::with_stall(STALL).await;
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let earlier = Sweep {
        clean_ms: Some(1),
        ..Sweep::default()
    };
    f.library.store(SWEEP_KEY, &earlier).await;
    let hung = Hung::new(&f.tv);
    f.library
        .sweep(&tokio_util::sync::CancellationToken::new())
        .await;
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert_eq!(swept.clean_ms, None);
    assert!(swept.next_ms > 0, "the sweep waits for a later pass");
    drop(hung);
    f.library.gates.settled(&f.tv).await;
}

/// A cancel that lands after the pass last looked at its token leaves the run cancelled:
/// the pass that finishes does not show it as idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cancelled_late_in_its_pass_stays_cancelled() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let hung = Hung::new(&f.tv);
    f.library
        .start(Run {
            cancelled: false,
            excluded: Vec::new(),
        })
        .await;
    let cancel = {
        let mut job = f.library.lock();
        job.cancel = tokio_util::sync::CancellationToken::new();
        job.cancel.clone()
    };
    let pass = tokio::spawn({
        let library = Arc::clone(&f.library);
        async move { library.convert(&cancel).await }
    });
    tokio::time::timeout(LIMIT, hung.entered())
        .await
        .expect("the conversion never walked the library folder");
    assert!(f.library.cancel().await);
    // The walk answers again, so the pass finishes instead of waiting on the folder.
    drop(hung);
    tokio::time::timeout(LIMIT, pass)
        .await
        .expect("the pass did not finish")
        .unwrap();
    assert_eq!(f.job().0, ConversionState::Cancelled);
}

/// Even without a restart, the published target may now be the only pointer left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_write_for_a_changed_source_is_kept_and_reported() {
    let mut f = Fixture::with_stall(STALL).await;
    let (source, target, written) = land_late(&mut f).await;

    // An Arr replaces the source and installs a byte-identical target.
    let replacement = f.movies.join("replacement");
    std::fs::copy(&target, &replacement).unwrap();
    std::fs::rename(replacement, &target).unwrap();
    std::fs::remove_file(&source).unwrap();
    let replaced = f.link(&source);
    replay_once(&f).await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), written);
    let progress = f.library.lock().progress.clone();
    assert_eq!(progress.problems_total, 1);
    assert_eq!(progress.problems[0].path, source.display().to_string());
    assert!(
        progress.problems[0]
            .reason
            .contains(&target.display().to_string())
    );
    assert!(!progress.problems[0].reason.contains("downloadKey"));
    assert!(
        std::fs::read_link(&source)
            .unwrap()
            .to_string_lossy()
            .contains(&replaced.ids_path()),
        "the new source stays"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

#[tokio::test]
async fn replay_keeps_the_source_when_the_target_disappeared_or_changed() {
    let f = Fixture::new().await;
    let settings = f.library.settings().await;
    let cancel = tokio_util::sync::CancellationToken::new();
    for state in [super::WRITTEN, super::MOVED] {
        for replaced in [false, true] {
            let source = f.movies.join(format!("{state}-{replaced}.mkv"));
            let target = source.with_extension("strm");
            let item = f.link(&source);
            let original = std::fs::read_link(&source).unwrap();
            let written = super::Target::of(&settings).strm(item, "a.mkv");
            // It even names the same item, but the key is foreign.
            let foreign = format!("http://x/view/{}?downloadKey=other", item.ids_path());
            if replaced {
                std::fs::write(&target, &foreign).unwrap();
            }
            f.db.put_conversion(&Conversion {
                source: source.display().to_string(),
                target: target.display().to_string(),
                item,
                state,
                from_link: true,
                to_link: false,
                original: original.display().to_string(),
                written: written.text().to_owned(),
                owners: "[]".to_owned(),
                reason: None,
            })
            .await
            .unwrap();
            for _ in 0..2 {
                let result = f
                    .library
                    .finish_unfinished(&mut f.pass().await, &mut None, &cancel)
                    .await;
                assert!(matches!(result, Ok(false)));
                assert_eq!(std::fs::read_link(&source).unwrap(), original);
                if replaced {
                    // Replay must not overwrite the foreign STRM.
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), foreign);
                } else {
                    assert!(!target.exists());
                }
                assert_eq!(f.db.conversions().await.unwrap().len(), 0);
            }
        }
    }
    assert_eq!(f.library.lock().progress.problems_total, 4);
}

#[tokio::test]
async fn a_competing_link_is_reused_only_for_the_same_item() {
    let f = Fixture::new().await;
    let (source, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let target = source.with_extension("");
    let cancel = tokio_util::sync::CancellationToken::new();
    let valid = PathBuf::from("../mnt").join(item.ids_path());
    // The wrong item resolves too, so only the item check can refuse it.
    let other = ItemId::new().ids_path();
    let mounted = f.mount.join(&other);
    std::fs::create_dir_all(mounted.parent().unwrap()).unwrap();
    std::fs::write(mounted, "").unwrap();
    for winner in [
        PathBuf::from("../mnt").join(&other),
        PathBuf::from("missing/..").join(&valid),
        valid.clone(),
    ] {
        FAILS
            .lock()
            .unwrap()
            .push((target.clone(), Fail::Competing(winner.clone())));
        f.library.start(Run::default()).await;
        f.library.convert(&cancel).await;
        FAILS.lock().unwrap().retain(|(p, _)| *p != target);
        assert_eq!(std::fs::read_link(&target).unwrap(), winner);
        assert_eq!(f.db.conversions().await.unwrap().len(), 0);
        if winner == valid {
            assert!(!source.exists());
            assert_eq!(f.library.lock().progress.converted, 1);
        } else {
            assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
            assert_eq!(f.library.lock().progress.problems_total, 1);
            std::fs::remove_file(&target).unwrap();
        }
    }
}

#[tokio::test]
async fn replay_waits_for_the_keys_that_recognize_an_equivalent_target() {
    let f = Fixture::new().await;
    let (target, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let source = target.with_extension("");
    let original = format!("{}/{}", f.mount.display(), item.ids_path());
    std::os::unix::fs::symlink(&original, &source).unwrap();
    let row = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::WRITTEN,
        from_link: true,
        to_link: false,
        original,
        written: super::Target::of(&f.library.settings().await)
            .strm(item, "a.mkv")
            .text()
            .to_owned(),
        owners: "[]".into(),
        reason: None,
    };
    f.db.put_conversion(&row).await.unwrap();
    let mut keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    keys[0].rewritten_ms = Some(1);
    f.db.write_config(&[(KEYS_KEY, "invalid")], &[])
        .await
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(f.db.conversions().await.unwrap(), [row]);
    assert!(source.is_symlink());

    f.library.store(KEYS_KEY, &keys).await;
    f.library.publish_keys(&keys);
    let mut pass = f.pass().await;
    let replay = f
        .library
        .finish_unfinished(&mut pass, &mut None, &cancel)
        .await;
    assert!(matches!(replay, Ok(false)));
    assert_eq!(
        pass.kept.files, 1,
        "the reused STRM still needs the old key"
    );
    assert!(std::fs::symlink_metadata(&source).is_err());
    assert_eq!(std::fs::read_to_string(target).unwrap(), text);
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    f.library.tick().await;
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(saved[0].rewritten_ms, None);
}

#[tokio::test]
async fn the_first_tick_checks_a_restored_strm_before_retiring_its_key() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let (target, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let row = Conversion {
        source: target.with_extension("").display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::CONVERTED,
        from_link: true,
        to_link: false,
        original: format!("{}/{}", f.mount.display(), item.ids_path()),
        written: f.strm(item).await,
        owners: "[]".into(),
        reason: Some("the Arr path changed".into()),
    };
    f.db.put_conversion(&row).await.unwrap();
    let mut keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    keys[0].rewritten_ms = Some(1);
    f.library.store(KEYS_KEY, &keys).await;
    f.library.publish_keys(&keys);

    // No check is queued, and recovery skips rows with a saved conflict.
    let _mount = Hung::new(&f.mount);
    let _completed = Hung::new(&f.root.join("strm"));
    // A readable journaled STRM that still uses the old key keeps it.
    tokio::time::timeout(LIMIT, f.library.tick())
        .await
        .expect("checking a journaled STRM waited on an unrelated folder");
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].rewritten_ms, None);

    // An unreadable one keeps every replaced key, not only the first.
    keys.push(PreviousKey {
        key: "older".to_owned(),
        ..keys[0].clone()
    });
    f.library.publish_keys(&keys);
    let parked = f.root.join("restored");
    std::fs::rename(&target, &parked).unwrap();
    std::os::unix::fs::symlink(&parked, &target).unwrap();
    f.library.store(KEYS_KEY, &keys).await;
    tokio::time::timeout(LIMIT, f.library.tick())
        .await
        .expect("checking a journaled STRM waited on an unrelated folder");
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().all(|k| k.rewritten_ms.is_none()));

    // The same unresolved Arr conflict must not pin a key after a rewrite.
    // Only journaled targets count: an old-key STRM elsewhere in the
    // library folder is left to the walk.
    std::fs::remove_file(&target).unwrap();
    std::fs::write(&target, &row.written).unwrap();
    std::fs::write(target.with_file_name("unjournaled.strm"), &text).unwrap();
    f.library.store(KEYS_KEY, &keys).await;
    tokio::time::timeout(LIMIT, f.library.tick())
        .await
        .expect("checking a journaled STRM waited on an unrelated folder");
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert!(saved.is_empty());
}

/// `/view` no longer accepts a key the database still lists (revoked during the
/// folder wait): the source is the only playable pointer, so replay keeps it.
#[tokio::test]
async fn replay_keeps_the_source_when_the_target_key_was_revoked() {
    let f = Fixture::new().await;
    let (target, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let source = target.with_extension("");
    let original = format!("{}/{}", f.mount.display(), item.ids_path());
    std::os::unix::fs::symlink(&original, &source).unwrap();
    let row = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::WRITTEN,
        from_link: true,
        to_link: false,
        original,
        written: super::Target::of(&f.library.settings().await)
            .strm(item, "a.mkv")
            .text()
            .to_owned(),
        owners: "[]".into(),
        reason: None,
    };
    f.db.put_conversion(&row).await.unwrap();
    f.library.publish_keys(&[]);
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut pass = f.pass().await;
    let replay = f
        .library
        .finish_unfinished(&mut pass, &mut None, &cancel)
        .await;
    assert!(matches!(replay, Ok(false)));
    assert!(source.is_symlink());
    assert_eq!(std::fs::read_to_string(target).unwrap(), text);
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    assert_eq!(f.library.lock().progress.problems_total, 1);
}

/// The pass reads its keys when it starts. A target `/view` stopped accepting since,
/// because the current key changed or C#'s form was turned off, keeps the source.
#[tokio::test]
async fn replay_keeps_the_source_when_view_stopped_accepting_the_target() {
    for legacy in [false, true] {
        let f = Fixture::new().await;
        let source = f.tv.join("a.mkv");
        let target = f.tv.join("a.strm");
        let item = f.link(&source);
        let original = std::fs::read_link(&source)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let written = f.strm(item).await;
        let text = if legacy {
            let ids = item.ids_path();
            let key = infinidysk_webdav::legacy_strm_key("key", &ids);
            format!("http://x/view/{ids}?downloadKey={key}")
        } else {
            written.clone()
        };
        std::fs::write(&target, &text).unwrap();
        let row = Conversion {
            source: source.display().to_string(),
            target: target.display().to_string(),
            item,
            state: super::MOVED,
            from_link: true,
            to_link: false,
            original,
            written,
            owners: "[]".into(),
            reason: None,
        };
        f.db.put_conversion(&row).await.unwrap();
        if legacy {
            f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
        }
        let mut pass = f.pass().await;
        {
            let mut access = f.library.parts.dav.access.write().unwrap();
            if legacy {
                access.legacy_strm = None;
            } else {
                access.strm_key = Some("other".to_owned());
            }
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let replay = f
            .library
            .finish_unfinished(&mut pass, &mut None, &cancel)
            .await;
        assert!(matches!(replay, Ok(false)), "legacy: {legacy}");
        assert!(source.is_symlink(), "legacy: {legacy}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
        let progress = f.library.lock().progress.clone();
        assert_eq!(progress.problems_total, 1);
        // Not a target the pass never recognized: `/view` revoked its key.
        assert!(
            progress.problems[0]
                .reason
                .contains("the target's STRM URL or signing key is no longer accepted"),
            "legacy: {legacy}: {}",
            progress.problems[0].reason
        );
    }
}

/// With the source already unlinked, closing the row would drop its only retry
/// record. A target `/view` stopped accepting since the pass started keeps the row.
#[tokio::test]
async fn replay_holds_a_gone_source_when_view_stopped_accepting_the_target() {
    for legacy in [false, true] {
        let f = Fixture::new().await;
        let source = f.tv.join("a.mkv");
        let target = f.tv.join("a.strm");
        let item = f.link(&source);
        let original = std::fs::read_link(&source)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let written = f.strm(item).await;
        let text = if legacy {
            let ids = item.ids_path();
            let key = infinidysk_webdav::legacy_strm_key("key", &ids);
            format!("http://x/view/{ids}?downloadKey={key}")
        } else {
            written.clone()
        };
        std::fs::write(&target, &text).unwrap();
        std::fs::remove_file(&source).unwrap();
        let row = Conversion {
            source: source.display().to_string(),
            target: target.display().to_string(),
            item,
            state: super::MOVED,
            from_link: true,
            to_link: false,
            original,
            written,
            owners: "[]".into(),
            reason: None,
        };
        f.db.put_conversion(&row).await.unwrap();
        if legacy {
            f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
        }
        let mut pass = f.pass().await;
        {
            let mut access = f.library.parts.dav.access.write().unwrap();
            if legacy {
                access.legacy_strm = None;
            } else {
                access.strm_key = Some("other".to_owned());
            }
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let replay = f
            .library
            .finish_unfinished(&mut pass, &mut None, &cancel)
            .await;
        assert!(matches!(replay, Ok(true)), "legacy: {legacy}");
        assert_eq!(
            f.db.conversions().await.unwrap().len(),
            1,
            "legacy: {legacy}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
        let progress = f.library.lock().progress.clone();
        assert_eq!(progress.problems_total, 1);
        // Not a target the pass never recognized: `/view` revoked its key.
        assert!(
            progress.problems[0]
                .reason
                .contains("the target's STRM URL or signing key is no longer accepted"),
            "legacy: {legacy}: {}",
            progress.problems[0].reason
        );
    }
}

#[tokio::test]
async fn a_conflict_skips_the_walk_and_late_import_and_keeps_the_old_key() {
    let f = Fixture::new().await;
    let (source, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let target = source.with_extension("");
    // Same item, but a STRM body at the path that should hold a symlink.
    std::fs::write(&target, &text).unwrap();
    let to = super::Target::of(&f.library.settings().await).link(item);
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::MOVED,
        from_link: false,
        to_link: true,
        original: text.clone(),
        written: to.text().to_owned(),
        owners: "[]".into(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    f.library.imports().push(c.source.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library.start(Run::default()).await;
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.library.lock().progress.problems_total, 1);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    let mut keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(keys[0].rewritten_ms, None);
    // An import after a clean run encounters the same conflict, with no walk.
    keys[0].rewritten_ms = Some(1);
    f.library.store(KEYS_KEY, &keys).await;
    f.library.imports().push(c.source.clone());
    // Neither a failed metadata lookup nor a failed read consumes the import.
    let parked = f.root.join("parked");
    std::fs::rename(&f.tv, &parked).unwrap();
    std::fs::write(&f.tv, "").unwrap();
    f.library.tick().await;
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(*f.library.imports(), std::slice::from_ref(&c.source));
    std::fs::remove_file(&f.tv).unwrap();
    std::fs::rename(parked, &f.tv).unwrap();
    if Fixture::unreadable(&source, &text) {
        f.library.tick().await;
        assert_eq!(f.library.convert(&cancel).await, Next::Later);
        assert_eq!(*f.library.imports(), std::slice::from_ref(&c.source));
    }
    Fixture::readable(&source);
    f.library.tick().await;
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    f.library.tick().await;
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(keys[0].rewritten_ms, None);
    assert_eq!(f.library.convert(&cancel).await, Next::Idle);

    // Switching back to STRM with the mount offline can undo the link move
    // and rewrite the intact STRM with the current key in the same pass.
    std::fs::remove_file(&target).unwrap();
    std::fs::rename(f.mount.join(".ids"), f.root.join("offline")).unwrap();
    f.db.put_conversion(&c).await.unwrap();
    let mut settings = f.library.settings().await;
    settings.imports.strategy = super::ImportStrategy::Strm;
    f.library
        .parts
        .config
        .write()
        .await
        .save(settings)
        .await
        .unwrap();
    f.library.start(Run::default()).await;
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    assert_eq!(std::fs::read_to_string(source).unwrap(), f.strm(item).await);
}

#[tokio::test]
async fn an_unreadable_target_keeps_the_move_for_retry() {
    let f = Fixture::new().await;
    let source = f.movies.join("a.mkv");
    let target = source.with_extension("strm");
    let item = f.link(&source);
    let original = std::fs::read_link(&source).unwrap();
    let written = super::Target::of(&f.library.settings().await).strm(item, "a.mkv");
    if !Fixture::unreadable(&target, written.text()) {
        return;
    }
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::MOVED,
        from_link: true,
        to_link: false,
        original: original.display().to_string(),
        written: written.text().to_owned(),
        owners: "[]".into(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library.start(Run::default()).await;
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(std::fs::read_link(&source).unwrap(), original);
    assert_eq!(f.db.conversions().await.unwrap(), [c]);
    let problem = f.library.lock().progress.problems[0].reason.clone();
    assert!(problem.contains(&format!("checking target {}", target.display())));
    Fixture::readable(&target);
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert!(std::fs::symlink_metadata(&source).is_err());
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

/// A row left at its intent whose target was already there when the source is replaced:
/// this process did not write the target, so it stays beside the new source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_row_keeps_a_target_it_did_not_write_beside_a_replaced_source() {
    let f = Fixture::new().await;
    let (target, written) = seed_old_strm(&f).await;
    let item = super::parse_strm(&written).unwrap().item;
    let source = target.with_extension("");
    let original = format!("{}/{}", f.mount.display(), item.ids_path());
    let mut keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    keys[0].rewritten_ms = Some(super::now_ms());
    f.library.store(KEYS_KEY, &keys).await;
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: INTENT,
        from_link: true,
        to_link: false,
        original,
        written: f.strm(item).await,
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    // An Arr replaces the source while we are down.
    let replaced = f.link(&source);

    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    assert!(matches!(left, Ok(false)), "the row is done");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        written,
        "the target stays"
    );
    assert!(
        std::fs::read_link(&source)
            .unwrap()
            .to_string_lossy()
            .contains(&replaced.ids_path()),
        "the new source stays"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(
        saved[0].rewritten_ms, None,
        "the surviving target still needs its key"
    );
}

#[tokio::test]
async fn a_failed_publication_leaves_the_source_and_competing_target_intact() {
    let f = Fixture::new().await;
    let source = f.movies.join("a.mkv");
    let target = f.movies.join("a.strm");
    let item = f.link(&source);
    let original = std::fs::read_link(&source)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let written = f.strm(item).await;
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: INTENT,
        from_link: true,
        to_link: false,
        original,
        written: written.clone(),
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    FAILS.lock().unwrap().push((target.clone(), Fail::Before));
    let stepped = f
        .library
        .steps(c, Vec::new(), false, &mut f.pass().await)
        .await;
    FAILS.lock().unwrap().retain(|(p, _)| *p != target);
    assert!(matches!(stepped, Err(Fault::File(_))), "the write failed");
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    assert_eq!(std::fs::metadata(&target).unwrap().len(), 0);
    assert_eq!(
        std::fs::read_link(source).unwrap(),
        f.mount.join(item.ids_path())
    );
}

/// A write that fails after its target landed (the folder's sync failed) keeps its row
/// at the intent, so the next run finds the target and finishes the move.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_fails_after_it_landed_keeps_its_intent() {
    let f = Fixture::new().await;
    let source = f.movies.join("a.mkv");
    let target = f.movies.join("a.strm");
    let item = f.link(&source);
    let written = f.strm(item).await;
    let original = std::fs::read_link(&source)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: INTENT,
        from_link: true,
        to_link: false,
        original,
        written: written.clone(),
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    FAILS.lock().unwrap().push((target.clone(), Fail::Landed));
    let stepped = f
        .library
        .steps(c, Vec::new(), false, &mut f.pass().await)
        .await;
    FAILS.lock().unwrap().retain(|(p, _)| *p != target);
    assert!(matches!(stepped, Err(Fault::File(_))));
    assert!(target.exists(), "the write landed");
    let rows = f.db.conversions().await.unwrap();
    assert_eq!(rows.len(), 1, "the row stays");
    assert_eq!(rows[0].state, INTENT);

    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    assert!(matches!(left, Ok(false)), "the next run finishes the move");
    assert!(target.exists());
    assert!(
        std::fs::symlink_metadata(&source).is_err(),
        "the source is removed"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

/// A run that finds a landed target syncs its folder before it goes on. While that sync
/// fails, the target may not survive a crash: the row stays at its intent and the source
/// stays. Once the sync goes through, the move finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_landed_target_whose_folder_cannot_be_synced_keeps_its_source() {
    let f = Fixture::new().await;
    let source = f.movies.join("a.mkv");
    let target = f.movies.join("a.strm");
    let item = f.link(&source);
    let written = f.strm(item).await;
    let original = std::fs::read_link(&source)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: INTENT,
        from_link: true,
        to_link: false,
        original,
        written: written.clone(),
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    FAILS.lock().unwrap().push((target.clone(), Fail::Landed));
    let stepped = f
        .library
        .steps(c, Vec::new(), false, &mut f.pass().await)
        .await;
    FAILS.lock().unwrap().retain(|(p, _)| *p != target);
    assert!(matches!(stepped, Err(Fault::File(_))));
    assert!(target.exists(), "the write landed");

    FAILS.lock().unwrap().push((target.clone(), Fail::Sync));
    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    FAILS.lock().unwrap().retain(|(p, _)| *p != target);
    assert!(matches!(left, Ok(true)), "the row is left for a later run");
    assert!(
        std::fs::symlink_metadata(&source).is_ok(),
        "the source stays while the target is not durable"
    );
    assert!(target.exists());
    let rows = f.db.conversions().await.unwrap();
    assert_eq!(rows.len(), 1, "the row stays");
    assert_eq!(rows[0].state, INTENT);

    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    assert!(matches!(left, Ok(false)), "the next run finishes the move");
    assert!(target.exists());
    assert!(
        std::fs::symlink_metadata(&source).is_err(),
        "the source is removed"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

async fn seed_moved_strm(f: &Fixture) -> (PathBuf, PathBuf) {
    let source = f.movies.join("a.mkv");
    let target = f.movies.join("a.strm");
    let item = f.link(&source);
    let written = f.strm(item).await;
    std::fs::write(&target, &written).unwrap();
    let original = std::fs::read_link(&source)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    f.db.put_conversion(&Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::MOVED,
        from_link: true,
        to_link: false,
        original,
        written,
        owners: "[]".to_owned(),
        reason: None,
    })
    .await
    .unwrap();
    (source, target)
}

/// A moved row reuses whatever STRM now plays at the target, which another writer may
/// have put there unsynced. While its sync fails, the source and the row stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_row_syncs_the_target_before_it_removes_the_source() {
    let f = Fixture::new().await;
    let (source, target) = seed_moved_strm(&f).await;
    FAILS.lock().unwrap().push((target.clone(), Fail::Sync));
    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    FAILS.lock().unwrap().retain(|(p, _)| *p != target);
    assert!(matches!(left, Ok(true)), "the row is left for a later run");
    assert!(
        std::fs::symlink_metadata(&source).is_ok(),
        "the source stays while the target is not durable"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 1, "the row stays");

    // After an unsynced unlink the source is gone, but a replacement STRM
    // still needs a successful sync before the retry record can go.
    for path in [&source, &target] {
        FAILS.lock().unwrap().push((path.clone(), Fail::Sync));
        let left = f
            .library
            .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
            .await;
        FAILS.lock().unwrap().retain(|(p, _)| p != path);
        assert!(!source.is_symlink());
        assert!(matches!(left, Ok(true)));
        assert_eq!(f.db.conversions().await.unwrap().len(), 1);
    }

    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    assert!(matches!(left, Ok(false)), "the next run finishes the move");
    assert!(
        std::fs::symlink_metadata(&source).is_err(),
        "the source is removed"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

#[tokio::test]
async fn losing_the_mounted_item_during_link_sync_keeps_the_strm() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let (source, text) = seed_old_strm(&f).await;
    let target = source.with_extension("");
    let hung = Hung::new(&target);
    let unmount = async {
        hung.entered().await;
        std::fs::rename(f.mount.join(".ids"), f.root.join("offline")).unwrap();
        drop(hung);
    };
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(LIMIT, async {
        tokio::join!(f.library.convert(&cancel), unmount)
    })
    .await
    .unwrap();
    assert!(target.is_symlink());
    assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
}

#[tokio::test]
async fn a_strm_replaced_after_file_sync_needs_another_sync() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let (source, target) = seed_moved_strm(&f).await;
    let hung = Hung::new(&target);
    let replace = async {
        hung.entered().await;
        let other = f.movies.join("other");
        std::fs::copy(&target, &other).unwrap();
        std::fs::rename(other, &target).unwrap();
        drop(hung);
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(LIMIT, async {
        tokio::join!(f.library.convert(&cancel), replace)
    })
    .await
    .unwrap();
    assert!(source.is_symlink());
    assert_eq!(f.db.conversions().await.unwrap().len(), 1);
    f.library.convert(&cancel).await;
    assert!(!source.is_symlink());
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_url_change_during_target_sync_keeps_the_source() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let (source, target) = seed_moved_strm(&f).await;
    let written = std::fs::read_to_string(&target).unwrap();
    let mut pass = f.pass().await;
    let mut settings = f.library.settings().await;
    let hung = Hung::new(&target);
    let change_url = async {
        hung.entered().await;
        settings.network.public_url = "http://new".into();
        f.library.parts.handoff.configure(&settings);
        drop(hung);
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut waiting = None;
    let replay = f
        .library
        .finish_unfinished(&mut pass, &mut waiting, &cancel);
    let (result, ()) = tokio::time::timeout(LIMIT, async { tokio::join!(replay, change_url) })
        .await
        .expect("replay did not reach and finish the target sync");
    assert!(matches!(result, Ok(false)));
    assert!(source.is_symlink());
    assert_eq!(std::fs::read_to_string(target).unwrap(), written);
    let progress = f.library.lock().progress.clone();
    assert_eq!(progress.problems_total, 1);
    assert!(progress.problems[0].reason.contains("STRM URL"));
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

/// A row left at its intent whose source is gone while the target holds the new pointer:
/// an Arr or a user may have finished the move while we were down. Who wrote the target
/// is unknown and it may be the only pointer left, so it stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_row_keeps_a_target_whose_source_is_gone() {
    let f = Fixture::new().await;
    let source = f.movies.join("a.mkv");
    let target = f.movies.join("a.strm");
    let item = f.link(&source);
    let original = std::fs::read_link(&source)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let written = f.strm(item).await;
    let c = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: INTENT,
        from_link: true,
        to_link: false,
        original,
        written: written.clone(),
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    std::fs::remove_file(&source).unwrap();
    std::fs::write(&target, &written).unwrap();

    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    assert!(matches!(left, Ok(false)), "the row is done");
    assert_eq!(waiting, None);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        written,
        "the target stays"
    );
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
}

/// Remove dead links reads the library through `pointers`: a file it could not read fails
/// the read, so a dead link in it does not pass for one that is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pointers_fail_on_a_file_they_could_not_read() {
    let f = Fixture::new().await;
    f.link(&f.movies.join("live.mkv"));
    let unread = f.movies.join("dead.mkv.strm");
    if !Fixture::unreadable(&unread, &Fixture::legacy_strm("old")) {
        return;
    }
    let settings = f.library.settings().await;
    let read = f.library.pointers(&settings, false).await;
    Fixture::readable(&unread);
    assert!(
        read.as_ref()
            .is_err_and(|e| e.contains("could not be read") && e.contains("dead.mkv.strm")),
        "{:?}",
        read.map(|p| p.len())
    );
}

/// A run that could not read a library file leaves the grace period of a replaced key
/// unstarted; a run that reads every file starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_an_unread_file_does_not_start_a_key_retirement() {
    let f = Fixture::new().await;
    let unread = f.tv.join("a.mkv.strm");
    if !Fixture::unreadable(&unread, &Fixture::legacy_strm("old")) {
        return;
    }
    let replaced = vec![PreviousKey {
        key: "old".to_owned(),
        added_ms: 1,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    }];
    f.library.store(KEYS_KEY, &replaced).await;
    let run = Run {
        cancelled: false,
        excluded: Vec::new(),
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library.start(run.clone()).await;
    f.library.convert(&cancel).await;
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_none());
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(keys[0].rewritten_ms, None);

    Fixture::readable(&unread);
    std::fs::remove_file(&unread).unwrap();
    f.library.start(run).await;
    f.library.convert(&cancel).await;
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert!(keys[0].rewritten_ms.is_some());
}

/// A STRM in the TV folder for an item, signed with the replaced key `old`, and the
/// STRM's text.
async fn seed_old_strm(f: &Fixture) -> (PathBuf, String) {
    let id = ItemId::new();
    let item = infinidysk_db::Item {
        id,
        parent: Some(ItemId::CONTENT),
        name: "a.mkv".into(),
        path: "/content/c/j/a.mkv".into(),
        kind: infinidysk_core::ItemKind::NzbFile,
        size: Some(1),
        meta_blob: None,
        nzb_blob: None,
        created_at: 0,
        release_date: None,
        health_state: infinidysk_db::HealthState::Healthy,
        encrypted: false,
    };
    f.db.insert(&[item], &[]).await.unwrap();
    let ids = id.ids_path();
    let mounted = f.mount.join(&ids);
    std::fs::create_dir_all(mounted.parent().unwrap()).unwrap();
    std::fs::write(mounted, "").unwrap();
    let strm = f.tv.join("a.mkv.strm");
    let old = format!(
        "http://x/view/{ids}?downloadKey={}",
        infinidysk_webdav::strm_key("old", &ids)
    );
    std::fs::write(&strm, &old).unwrap();
    let replaced = vec![PreviousKey {
        key: "old".to_owned(),
        added_ms: 1,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    }];
    f.library.store(KEYS_KEY, &replaced).await;
    (strm, old)
}

/// A run that left a folder out (the preview found it unusable) leaves a replaced key's
/// retirement unstarted: STRMs in that folder may still use it. A later run that
/// includes the folder converts them and starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_retirement_waits_for_an_excluded_folder() {
    let f = Fixture::new().await;
    let (strm, old) = seed_old_strm(&f).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library
        .start(Run {
            excluded: vec![f.tv.display().to_string()],
            ..Run::default()
        })
        .await;
    f.library.convert(&cancel).await;
    assert_eq!(std::fs::read_to_string(&strm).unwrap(), old);
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(keys[0].rewritten_ms, None);

    f.library.start(Run::default()).await;
    f.library.convert(&cancel).await;
    assert!(f.tv.join("a.mkv").is_symlink());
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert!(keys[0].rewritten_ms.is_some());
}

/// A key replaced while a run walks the library signs what that run writes, so the run
/// starts the retirement of only the keys it read STRMs with when it started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_replaced_during_a_run_is_not_retired_by_it() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    seed_old_strm(&f).await;
    let hung = Hung::new(&f.tv);
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let pass = tokio::spawn({
        let library = Arc::clone(&f.library);
        async move { library.convert(&cancel).await }
    });
    tokio::time::timeout(LIMIT, hung.entered())
        .await
        .expect("the conversion never walked the library folder");
    // A confirmation replaces the key the run writes with.
    let mut keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    keys.push(PreviousKey {
        key: "written".to_owned(),
        added_ms: 2,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    });
    f.library.store(KEYS_KEY, &keys).await;
    drop(hung);
    tokio::time::timeout(LIMIT, pass)
        .await
        .expect("the pass did not finish")
        .unwrap();

    assert!(
        f.tv.join("a.mkv").is_symlink(),
        "the run converted the STRM"
    );
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    let rewritten = |key: &str| {
        keys.iter()
            .find(|k| k.key == key)
            .and_then(|k| k.rewritten_ms)
    };
    assert!(
        rewritten("old").is_some(),
        "the run rewrote the library away from it"
    );
    assert_eq!(
        rewritten("written"),
        None,
        "it was replaced after the run read its keys"
    );
}

/// Replaced keys revoked while a finished run waits behind a write pause to start their
/// grace period stay revoked: the run does not save the list it read before the wait.
/// Revoking does not wait for the pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_revoked_while_a_run_waits_to_retire_them_stay_revoked() {
    let f = Fixture::new().await;
    let replaced = vec![PreviousKey {
        key: "old".to_owned(),
        added_ms: 1,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    }];
    f.library.store(KEYS_KEY, &replaced).await;
    f.library.publish_keys(&replaced);
    let paused = f.db.pause_writes().await;
    let finishing = tokio::spawn({
        let library = Arc::clone(&f.library);
        async move { library.rewritten(&replaced).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !finishing.is_finished(),
        "the run waits for the write permit"
    );

    tokio::time::timeout(LIMIT, f.library.revoke_keys())
        .await
        .expect("revoking waited behind the write pause");
    drop(paused);
    tokio::time::timeout(LIMIT, finishing)
        .await
        .expect("the run did not finish")
        .unwrap();
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert!(keys.is_empty(), "the revoked key is not saved again");
    let accepted = f
        .library
        .parts
        .dav
        .access
        .read()
        .unwrap()
        .previous_strm
        .len();
    assert_eq!(accepted, 0, "the revoked key is not accepted");
}

/// A run that read a STRM signed with a replaced key but could not convert it (a folder
/// it cannot write to) leaves the key's retirement unstarted: the STRM still uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_a_strm_it_could_not_convert_does_not_start_a_key_retirement() {
    use std::os::unix::fs::PermissionsExt as _;

    let f = Fixture::new().await;
    let (strm, old) = seed_old_strm(&f).await;
    std::fs::set_permissions(&f.tv, std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = f.tv.join(".probe");
    if std::fs::write(&probe, "").is_ok() {
        // Root writes anyway; there is nothing to check.
        let _ = std::fs::remove_file(probe);
        std::fs::set_permissions(&f.tv, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let run = Run {
        cancelled: false,
        excluded: Vec::new(),
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library.start(run.clone()).await;
    f.library.convert(&cancel).await;
    std::fs::set_permissions(&f.tv, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_none());
    assert_eq!(std::fs::read_to_string(&strm).unwrap(), old);
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(keys[0].rewritten_ms, None);

    f.library.start(run).await;
    f.library.convert(&cancel).await;
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert!(
        keys[0].rewritten_ms.is_some(),
        "the STRM converts once it can"
    );
}

/// A preview that could not read a library file does not confirm the saved form, and
/// says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_with_an_unread_file_is_not_complete() {
    let f = Fixture::new().await;
    let unread = f.tv.join("a.mkv.strm");
    if !Fixture::unreadable(&unread, &Fixture::legacy_strm("old")) {
        return;
    }
    let settings = f.library.settings().await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let (preview, complete) = f
        .library
        .preview_of(&settings, &settings, &PreviewRequest::default(), &cancel)
        .await;
    Fixture::readable(&unread);
    assert!(!complete);
    assert!(
        preview.warnings.iter().any(|w| w.contains("a.mkv.strm")),
        "{:?}",
        preview.warnings
    );
    assert!(
        preview.folders.iter().all(|c| c.ok),
        "the folder is still counted"
    );
}

/// A sweep stopped after a folder with a file it could not read keeps no position for
/// that folder, so a later pass does not pass over the file once it reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_with_an_unread_file_keeps_no_sweep_position() {
    let f = Fixture::new().await;
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let unread = f.tv.join("a.mkv.strm");
    if !Fixture::unreadable(&unread, &Fixture::legacy_strm("old")) {
        return;
    }
    let accepted = vec![PreviousKey {
        key: "old".to_owned(),
        added_ms: 1,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    }];
    f.library.store(KEYS_KEY, &accepted).await;
    std::fs::write(f.movies.join("b.mkv.strm"), Fixture::legacy_strm("old")).unwrap();
    // Stops at the legacy STRM in `movies`, after `tv` was walked to its end.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    f.library.sweep(&cancel).await;
    Fixture::readable(&unread);
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert_eq!(swept.next_ms, 0, "the sweep stopped at the legacy STRM");
    assert!(
        !swept.positions.contains_key(&f.tv.display().to_string()),
        "{:?}",
        swept.positions
    );
}

/// A legacy STRM sweep that finds a library folder gone, as on a volume that went
/// offline, is not clean: that folder may still hold STRMs in the earlier form.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_with_a_missing_library_folder_is_not_clean() {
    let f = Fixture::new().await;
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    std::fs::remove_dir(&f.movies).unwrap();
    f.library
        .sweep(&tokio_util::sync::CancellationToken::new())
        .await;
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert_eq!(swept.clean_ms, None);
    assert!(swept.next_ms > 0, "the sweep waits for a later pass");

    std::fs::create_dir(&f.movies).unwrap();
    let due = Sweep {
        next_ms: 0,
        ..swept
    };
    f.library.store(SWEEP_KEY, &due).await;
    f.library
        .sweep(&tokio_util::sync::CancellationToken::new())
        .await;
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert!(swept.clean_ms.is_some(), "every folder was looked at");
}

/// A resumed row whose source cannot be read stays for a later run: an earlier attempt's
/// write may have landed, so the row waits until the source can be checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_row_with_an_unreadable_source_stays() {
    let f = Fixture::new().await;
    let source = f.movies.join("a.mkv.strm");
    let text = format!("http://x/view/{}?downloadKey=k", ItemId::new().ids_path());
    if !Fixture::unreadable(&source, &text) {
        return;
    }
    let c = Conversion {
        source: source.display().to_string(),
        target: f.movies.join("a.mkv").display().to_string(),
        item: ItemId::new(),
        state: INTENT,
        from_link: false,
        to_link: true,
        original: text,
        written: "/mnt/.ids/x".to_owned(),
        owners: "[]".to_owned(),
        reason: None,
    };
    f.db.put_conversion(&c).await.unwrap();
    let mut waiting = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    let left = f
        .library
        .finish_unfinished(&mut f.pass().await, &mut waiting, &cancel)
        .await;
    Fixture::readable(&source);
    assert!(matches!(left, Ok(true)), "the row is left for a later run");
    assert_eq!(f.db.conversions().await.unwrap().len(), 1);
}

/// A run that cannot read the completed STRM directory waits and keeps its run, but
/// still rescans what the library folders converted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_strm_directory_still_reaches_the_rescan() {
    use std::os::unix::fs::PermissionsExt as _;

    let f = Fixture::new().await;
    let strm_dir = f.root.join("strm");
    std::fs::create_dir(&strm_dir).unwrap();
    std::fs::set_permissions(&strm_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&strm_dir).is_ok() {
        return;
    }
    f.library
        .start(Run {
            cancelled: false,
            excluded: Vec::new(),
        })
        .await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let next = f.library.convert(&cancel).await;
    std::fs::set_permissions(&strm_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(next, Next::Later);
    let (state, reason, _) = f.job();
    assert_eq!(state, ConversionState::Waiting);
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("STRM directory")),
        "{reason:?}"
    );
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_some());
    assert!(f.library.lock().remapped_ms > 0, "the rescan step ran");
}

/// A run that cannot read a library folder waits and keeps its run, but still walks the
/// folders after it and rescans what they converted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_library_folder_still_reaches_the_rescan() {
    use std::os::unix::fs::PermissionsExt as _;

    let f = Fixture::new().await;
    f.link(&f.movies.join("gone.mkv"));
    std::fs::set_permissions(&f.tv, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&f.tv).is_ok() {
        return;
    }
    f.library
        .start(Run {
            cancelled: false,
            excluded: Vec::new(),
        })
        .await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let next = f.library.convert(&cancel).await;
    std::fs::set_permissions(&f.tv, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(next, Next::Later);
    let (state, reason, dangling) = f.job();
    assert_eq!(state, ConversionState::Waiting);
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("library folder")),
        "{reason:?}"
    );
    assert_eq!(dangling, 1, "the folder after it was converted");
    assert!(f.library.stored::<Run>(super::RUN_KEY).await.is_some());
    assert!(f.library.lock().remapped_ms > 0, "the rescan step ran");
}

/// A legacy STRM sweep stopped for streaming before it rewrote an earlier-form STRM is
/// not clean, so the earlier form does not retire on an older clean pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_stopped_at_a_legacy_strm_is_not_clean() {
    let f = Fixture::new().await;
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let accepted = vec![PreviousKey {
        key: "old".to_owned(),
        added_ms: 1,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    }];
    f.library.store(KEYS_KEY, &accepted).await;
    let clean = Sweep {
        clean_ms: Some(1),
        ..Sweep::default()
    };
    f.library.store(SWEEP_KEY, &clean).await;
    std::fs::write(f.movies.join("b.mkv.strm"), Fixture::legacy_strm("old")).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    f.library.sweep(&cancel).await;
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert_eq!(swept.clean_ms, None);
}

/// A legacy STRM sweep that finds an earlier-form STRM is not clean, even when an older
/// pass was: a STRM it could not rewrite still needs the earlier form.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_that_finds_a_legacy_strm_is_not_clean() {
    use std::os::unix::fs::PermissionsExt as _;

    let f = Fixture::new().await;
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let accepted = vec![PreviousKey {
        key: "old".to_owned(),
        added_ms: 1,
        uses: 0,
        last_used_ms: None,
        rewritten_ms: None,
    }];
    f.library.store(KEYS_KEY, &accepted).await;
    let clean = Sweep {
        clean_ms: Some(1),
        ..Sweep::default()
    };
    f.library.store(SWEEP_KEY, &clean).await;
    std::fs::write(f.movies.join("b.mkv.strm"), Fixture::legacy_strm("old")).unwrap();
    // A folder the sweep can read but not write to, so the rewrite fails.
    std::fs::set_permissions(&f.movies, std::fs::Permissions::from_mode(0o555)).unwrap();
    f.library
        .sweep(&tokio_util::sync::CancellationToken::new())
        .await;
    std::fs::set_permissions(&f.movies, std::fs::Permissions::from_mode(0o755)).unwrap();
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert!(swept.next_ms > 0, "the pass ran to its end");
    assert_eq!(swept.clean_ms, None);
}

/// A legacy STRM sweep that goes on from saved positions is not clean: a STRM in the
/// earlier form may have been added where an earlier pass already looked. The next pass
/// from the start is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_sweep_is_not_clean() {
    let f = Fixture::new().await;
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let resumed = Sweep {
        positions: [(f.tv.display().to_string(), char::MAX.to_string())].into(),
        ..Sweep::default()
    };
    f.library.store(SWEEP_KEY, &resumed).await;
    f.library
        .sweep(&tokio_util::sync::CancellationToken::new())
        .await;
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert!(swept.next_ms > 0, "the pass ran to its end");
    assert_eq!(swept.clean_ms, None);

    let due = Sweep {
        next_ms: 0,
        ..swept
    };
    f.library.store(SWEEP_KEY, &due).await;
    f.library
        .sweep(&tokio_util::sync::CancellationToken::new())
        .await;
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert!(swept.clean_ms.is_some(), "a pass from the start found none");
}

/// The last check before an unlink names the key that signs the target it read, in
/// the keys the pass started with, so a replaced key is kept before the source goes.
#[tokio::test]
async fn the_live_check_names_the_key_that_signs_the_target() {
    use super::{Check, Known, Pointer, Retiring, Root, plays_now};
    let f = Fixture::new().await;
    let (path, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let current = f.library.settings().await.imports.strm_key.0;
    let previous: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    f.library.publish_keys(&previous);
    let old = &previous[0].key;
    let root = Root::below(std::slice::from_ref(&f.tv), &path).unwrap();
    let pointer = Pointer::Strm(text);
    let check = |keys: &[&str]| {
        let pass = Known {
            public_url: "http://x".to_owned(),
            keys: keys.iter().map(|&k| k.to_owned()).collect(),
            ..Known::default()
        };
        let url = "http://x".to_owned();
        plays_now(
            &root,
            &path,
            &pointer,
            item,
            &f.library.parts.dav,
            || url,
            &pass,
        )
        .unwrap()
    };
    assert_eq!(
        check(&[&current, old]),
        Check::Retiring(Retiring {
            key: Some(1),
            legacy: false,
        })
    );
    // The pass started while the replaced key was still the current one.
    assert_eq!(
        check(&[old]),
        Check::Retiring(Retiring {
            key: Some(0),
            legacy: false,
        })
    );
    assert_eq!(check(&[&current]), Check::Different);
    std::fs::write(&path, f.strm(item).await).unwrap();
    assert_eq!(check(&[&current]), Check::Same);
    // A legacy signature is flagged as retiring even when signed with the current key.
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let ids = item.ids_path();
    let legacy_sig = infinidysk_webdav::legacy_strm_key(&current, &ids);
    std::fs::write(
        &path,
        format!("http://x/view/{ids}?downloadKey={legacy_sig}"),
    )
    .unwrap();
    assert_eq!(
        check(&[&current]),
        Check::Retiring(Retiring {
            key: None,
            legacy: true,
        })
    );
}

/// A source replaced while `sync_target` stalls must not be unlinked or rolled back onto.
#[tokio::test]
async fn a_replacement_source_during_target_sync_is_kept() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let (source, target) = seed_moved_strm(&f).await;
    let mut pass = f.pass().await;
    let hung = Hung::new(&target);
    let other = f.movies.join("other.mkv");
    f.link(&other);
    let replacement = std::fs::read_link(&other).unwrap();
    let replace_source = async {
        hung.entered().await;
        std::fs::rename(&other, &source).unwrap();
        assert_eq!(std::fs::read_link(&source).unwrap(), replacement);
        drop(hung);
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut waiting = None;
    let replay = f
        .library
        .finish_unfinished(&mut pass, &mut waiting, &cancel);
    let (result, ()) = tokio::time::timeout(LIMIT, async { tokio::join!(replay, replace_source) })
        .await
        .expect("replay did not finish after releasing target sync");
    assert!(
        matches!(result, Ok(true)),
        "expected the row to stay held after the source changed"
    );
    assert!(source.is_symlink());
    assert_eq!(std::fs::read_link(&source).unwrap(), replacement);
    assert_eq!(f.db.conversions().await.unwrap().len(), 1);
    let progress = f.library.lock().progress.clone();
    assert_eq!(progress.problems_total, 1);
    assert!(
        progress.problems[0]
            .reason
            .contains("the original source disappeared or changed"),
        "{}",
        progress.problems[0].reason
    );
}

/// Sonarr was identified before the outage. Conversion can start, but
/// rescans fail immediately so the remap stays pending.
async fn refusing_sonarr(f: &Fixture, id: uuid::Uuid) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app =
        axum::Router::new().fallback(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE });
    tokio::spawn(async move { axum::serve(listener, app).await });
    let arr = infinidysk_arr::Arr {
        id,
        name: "sonarr".to_owned(),
        profile: infinidysk_arr::Profile::Sonarr,
        url,
        api_key: "placeholder-sonarr".to_owned(),
    };
    crate::arr::tests::enable_sonarr(&f.library.parts.discovery, &arr).await;
}

/// The link was published, but the original Arr still owed a rescan.
async fn seed_pending_remap(f: &Fixture, instance: uuid::Uuid, file_id: i64) -> Conversion {
    let (source, original) = seed_old_strm(f).await;
    let item = super::parse_strm(&original).unwrap().item;
    std::fs::remove_file(&source).unwrap();
    let source = f.tv.join("a.strm");
    let target = f.tv.join("a.mkv");
    let written = super::Target::of(&f.library.settings().await)
        .link(item)
        .text()
        .to_owned();
    std::os::unix::fs::symlink(&written, &target).unwrap();
    let from = source.display().to_string();
    let to = target.display().to_string();
    let owner = super::Owned {
        instance,
        file_id: Some(file_id),
        from: from.clone(),
        to: to.clone(),
        media: Some(super::Media::Series(3)),
        details: serde_json::json!({"quality": {"id": 4}}),
        monitor: vec![7],
        settled: false,
        was_pending: false,
    };
    let row = Conversion {
        source: from.clone(),
        target: to.clone(),
        item,
        state: super::CONVERTED,
        from_link: false,
        to_link: true,
        original,
        written,
        owners: serde_json::to_string(&[owner]).unwrap(),
        reason: Some("rescan missed the file".into()),
    };
    f.db.record_owner(instance, item, Some(file_id), &from, None)
        .await
        .unwrap();
    f.db.move_owner(instance, item, Some(file_id), &from, &to, true)
        .await
        .unwrap();
    f.db.put_conversion(&row).await.unwrap();
    row
}

#[tokio::test]
async fn a_migrated_library_waits_only_on_its_own_moves_and_verifies_completed_links() {
    let f = Fixture::new().await;
    let (instance, current) = f.holyarrs().await;
    let row = seed_pending_remap(&f, instance, 5).await;
    let unfinished = Conversion {
        source: f.tv.join("pending.strm").display().to_string(),
        target: f.tv.join("pending.mkv").display().to_string(),
        state: INTENT,
        owners: "[]".into(),
        reason: None,
        ..row.clone()
    };
    f.db.put_conversion(&unfinished).await.unwrap();
    f.link(&f.movies.join("gone.mkv"));
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(f.job().2, 1, "the unrelated library was walked");
    assert!(f.db.conversions().await.unwrap().contains(&unfinished));
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);

    // Even the same path and file ID need a verified permanent link after migration.
    f.db.forget_conversion(&unfinished.source).await.unwrap();
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(f.job().2, 1);
    let arrs = crate::app::arr_instances(&f.library.settings().await.arr_instances);
    let scan = || f.library.parts.discovery.reconcile(arrs.clone());
    std::fs::remove_file(&row.target).unwrap();
    let _ = scan().await;
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    std::os::unix::fs::symlink(&row.written, &row.target).unwrap();
    assert_eq!(scan().await, [instance], "the listing is stale");
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    current.send("a.mkv").unwrap();
    assert_eq!(scan().await, [] as [uuid::Uuid; 0]);
    assert_eq!(f.db.remap_pending().await.unwrap(), 0);
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.db.conversions().await.unwrap(), []);
    assert!(Path::new(&row.target).is_symlink());
}

#[tokio::test]
async fn a_new_holyarrs_instance_does_not_inherit_a_removed_instances_rescan() {
    let f = Fixture::new().await;
    f.link(&f.movies.join("other.mkv"));
    let removed = uuid::Uuid::now_v7();
    let row = seed_pending_remap(&f, removed, 5).await;
    let (instance, current) = f.holyarrs().await;
    current.send("a.mkv").unwrap();
    let arrs = crate::app::arr_instances(&f.library.settings().await.arr_instances);
    assert_eq!(
        f.library.parts.discovery.reconcile(arrs).await,
        [] as [uuid::Uuid; 0]
    );
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.db.remap_pending().await.unwrap(), 0);
    assert_eq!(f.db.conversions().await.unwrap(), []);
    assert_eq!(f.db.owner_file(instance, row.item).await.unwrap(), Some(5));
    assert!(Path::new(&row.target).is_symlink());
}

#[tokio::test]
async fn confirming_a_migrated_link_preserves_the_other_owners_job() {
    check_shared_move(5).await;
}

#[tokio::test]
async fn confirming_a_migrated_link_with_a_new_file_id_settles_the_shared_move() {
    check_shared_move(4).await;
}

async fn check_shared_move(previous: i64) {
    let f = Fixture::new().await;
    f.link(&f.movies.join("other.mkv"));
    let (instance, current) = f.holyarrs().await;
    let row = seed_pending_remap(&f, instance, previous).await;
    let arrs = crate::app::arr_instances(&f.library.settings().await.arr_instances);
    let other = uuid::Uuid::now_v7();
    let job = infinidysk_core::JobId::new();
    refusing_sonarr(&f, other).await;
    f.db.record_owner(other, row.item, Some(9), "/other/a.mkv", Some(job))
        .await
        .unwrap();
    current.send("a.mkv").unwrap();
    assert_eq!(
        f.library.parts.discovery.reconcile(arrs).await,
        [] as [uuid::Uuid; 0]
    );
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert_eq!(f.db.remap_pending().await.unwrap(), 0);
    assert_eq!(f.db.conversions().await.unwrap(), []);
    assert_eq!(f.db.owner_file(instance, row.item).await.unwrap(), Some(5));
    assert_eq!(f.db.owner_jobs(row.item).await.unwrap(), [(other, job)]);
    assert_eq!(f.db.owner_file(other, row.item).await.unwrap(), Some(9));
}

/// A migration can arrive with the file list, the restored details, or
/// the monitoring response. No later write may use the Sonarr result.
#[tokio::test]
async fn a_rescan_cannot_settle_an_owner_that_migrated_to_holyarrs() {
    for endpoint in ["episodefile", "episodefile/bulk", "episode/monitor"] {
        check_rescan_migration(endpoint, false).await;
    }
}

/// GET /api precedes the rescan, quality restore and monitoring writes.
#[tokio::test]
async fn a_profile_change_during_api_negotiation_stops_the_next_write() {
    for after in ["start", "episodefile", "episodefile/bulk"] {
        check_rescan_migration(after, true).await;
    }
}

async fn check_rescan_migration(endpoint: &'static str, during_negotiation: bool) {
    use crate::config::{ArrProfile, Secret};
    use axum::http::{Method, Uri};
    let f = Fixture::new().await;
    let instance = uuid::Uuid::now_v7();
    let row = seed_pending_remap(&f, instance, 5).await;
    let path = row.target.clone();
    let lib = Arc::clone(&f.library);
    let (late, writes) = tokio::sync::watch::channel(None);
    let armed = tokio::sync::watch::channel(endpoint == "start").0;
    let api = Router::new().fallback(move |method: Method, uri: Uri| {
        let (lib, path, late) = (Arc::clone(&lib), path.clone(), late.clone());
        let here = uri.path().trim_start_matches("/sonarr/api/v3/");
        let change = if during_negotiation {
            armed.send_replace(here == endpoint) && here == "/sonarr/api"
        } else {
            here == endpoint
        };
        async move {
            if change {
                let mut settings = lib.settings().await;
                settings.arr_instances[0].profile = ArrProfile::HolyArrs;
                settings.arr_instances[0].api_key = Secret("placeholder-shows".into());
                lib.parts.config.write().await.save(settings).await.unwrap();
            } else if method != Method::GET
                && lib.settings().await.arr_instances[0].profile == ArrProfile::HolyArrs
            {
                late.send_replace(Some(format!("{method} {uri}")));
            }
            axum::Json(match uri.path().trim_start_matches("/sonarr/api/v3/") {
                "/sonarr/api" => serde_json::json!({"current":"v3","deprecated":[]}),
                "command" => serde_json::json!({"id":7}),
                "command/7" => serde_json::json!({"status":"completed"}),
                "episodefile" => serde_json::json!([{"id":6,"path":path}]),
                "episodefile/bulk" | "episode/monitor" => serde_json::json!({}),
                _ => panic!("unexpected request to {uri}"),
            })
        }
    });
    legacy_sonarr(&f, instance, api).await;
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let next = tokio::time::timeout(LIMIT, f.library.convert(&cancel))
        .await
        .unwrap();
    assert_eq!(next, Next::Later);
    assert_eq!(f.job().1.as_deref(), Some(super::MAPPING_CHANGED));
    assert_eq!(
        f.library.settings().await.arr_instances[0].profile,
        ArrProfile::HolyArrs
    );
    assert_eq!(*writes.borrow(), None, "write after {endpoint}");
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    assert_eq!(f.db.owner_file(instance, row.item).await.unwrap(), Some(5));
    assert_eq!(f.db.conversions().await.unwrap(), [row]);
}

#[tokio::test]
async fn a_nonconverting_peer_keeps_its_remap_while_sonarr_settles() {
    use crate::config::{ArrInstance, ArrProfile, Secret};
    let f = Fixture::new().await;
    let first = uuid::Uuid::from_u128(1);
    let second = uuid::Uuid::from_u128(2);
    let mut row = seed_pending_remap(&f, first, 5).await;
    let mut owners: Vec<super::Owned> = serde_json::from_str(&row.owners).unwrap();
    owners.push(super::Owned {
        instance: second,
        details: serde_json::Value::Null,
        monitor: Vec::new(),
        ..owners[0].clone()
    });
    row.owners = serde_json::to_string(&owners).unwrap();
    f.db.record_owner(second, row.item, Some(5), &row.source, None)
        .await
        .unwrap();
    f.db.move_owner(second, row.item, Some(5), &row.source, &row.target, true)
        .await
        .unwrap();
    f.db.put_conversion(&row).await.unwrap();
    let mut settings = f.library.settings().await;
    settings.arr_instances.push(ArrInstance {
        id: first,
        name: "music".into(),
        profile: ArrProfile::Lidarr,
        url: "http://127.0.0.1:9".into(),
        api_key: Secret("placeholder-music".into()),
        enabled: true,
    });
    f.library
        .parts
        .config
        .write()
        .await
        .save(settings)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let arr = infinidysk_arr::Arr {
        id: second,
        name: "series".into(),
        profile: infinidysk_arr::Profile::Sonarr,
        url: format!("http://{}", listener.local_addr().unwrap()),
        api_key: "placeholder-series".into(),
    };
    let path = row.target;
    let api = Router::new().fallback(move |uri: axum::http::Uri| {
        let path = path.clone();
        async move {
            axum::Json(match uri.path() {
                "/api" => serde_json::json!({"current":"v3","deprecated":[]}),
                "/api/v3/command" => serde_json::json!({"id":7}),
                "/api/v3/command/7" => serde_json::json!({"status":"completed"}),
                "/api/v3/episodefile" => serde_json::json!([{"id":6,"path":path}]),
                _ => panic!("unexpected request to {uri}"),
            })
        }
    });
    tokio::spawn(async move { axum::serve(listener, api).await });
    crate::arr::tests::enable_sonarr(&f.library.parts.discovery, &arr).await;
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(f.library.convert(&cancel).await, Next::Later);
    assert_eq!(
        f.job().1.as_deref(),
        Some("music cannot rescan this library")
    );
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    assert_eq!(f.db.owner_file(second, row.item).await.unwrap(), Some(6));
    let saved = f.db.conversions().await.unwrap();
    let owners: Vec<super::Owned> = serde_json::from_str(&saved[0].owners).unwrap();
    assert!(!owners[0].settled);
    assert!(owners[1].settled);
}

/// A failed reverse conversion keeps the earlier pending remap until the reverse move
/// finishes, so rolling back the reverse move does not orphan the pending owner.
#[tokio::test]
async fn a_failed_reverse_move_preserves_the_earlier_pending_remap() {
    let f = Fixture::new().await;
    let instance = uuid::Uuid::now_v7();
    let row = seed_pending_remap(&f, instance, 5).await;
    let item = row.item;
    let (from, to) = (row.source.clone(), row.target.clone());
    let (source, target) = (PathBuf::from(&from), PathBuf::from(&to));
    let mut settings = f.library.settings().await;
    settings.imports.strategy = super::ImportStrategy::Strm;
    f.library
        .parts
        .config
        .write()
        .await
        .save(settings)
        .await
        .unwrap();
    refusing_sonarr(&f, instance).await;
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    FAILS.lock().unwrap().push((source.clone(), Fail::Sync));
    let _ = f.library.convert(&cancel).await;
    FAILS.lock().unwrap().retain(|(p, _)| *p != source);
    assert!(target.is_symlink());
    assert!(source.is_file());
    let rows = f.db.conversions().await.unwrap();
    let reverse = rows
        .iter()
        .find(|r| r.state == super::MOVED && r.source == to)
        .expect("the reverse move is journaled");
    // The reverse row carries what the rescan resets, or a rollback could not restore it.
    let owners: Vec<super::Owned> = serde_json::from_str(&reverse.owners).unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].details, serde_json::json!({"quality": {"id": 4}}));
    assert_eq!(owners[0].monitor, [7]);
    assert_eq!(owners[0].media, Some(super::Media::Series(3)));
    assert!(
        rows.contains(&row),
        "the original pending remap must stay while the reverse move is in flight"
    );
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    assert_eq!(f.db.item_owners(item).await.unwrap()[0].1.path, from);

    // Lose the unsynced target. Replaying rolls back the reverse move and must keep `row`.
    std::fs::remove_file(&source).unwrap();
    let _ = f.library.convert(&cancel).await;
    assert_eq!(f.db.item_owners(item).await.unwrap()[0].1.path, to);
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    assert_eq!(
        f.db.conversions().await.unwrap(),
        std::slice::from_ref(&row)
    );

    // Once the reverse move succeeds instead, the superseded row is cleaned up.
    f.library.start(Run::default()).await;
    let _ = f.library.convert(&cancel).await;
    let after = f.db.conversions().await.unwrap();
    assert!(!after.contains(&row));
    assert!(
        after
            .iter()
            .any(|r| r.state == super::CONVERTED && r.source == to)
    );
}

/// Startup checks and rollbacks both keep the signing key of an unfinished STRM source.
#[tokio::test]
async fn startup_tick_and_rollback_keep_the_key_of_a_journaled_strm_source() {
    let f = Fixture::with_stall(LIMIT * 3).await;
    let (source, text) = seed_old_strm(&f).await;
    let item = super::parse_strm(&text).unwrap().item;
    let target = source.with_extension("");
    let to = super::Target::of(&f.library.settings().await).link(item);
    let row = Conversion {
        source: source.display().to_string(),
        target: target.display().to_string(),
        item,
        state: super::MOVED,
        from_link: false,
        to_link: true,
        original: text.clone(),
        written: to.text().to_owned(),
        owners: "[]".into(),
        reason: None,
    };
    f.db.put_conversion(&row).await.unwrap();
    let mut keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    keys[0].rewritten_ms = Some(1);
    f.library.store(KEYS_KEY, &keys).await;
    f.library.publish_keys(&keys);

    // Startup tick before recovery must keep the key without opening unrelated folders.
    let mount = Hung::new(&f.mount);
    let completed = Hung::new(&f.root.join("strm"));
    tokio::time::timeout(LIMIT, f.library.tick())
        .await
        .expect("checking a journaled STRM source waited on an unrelated folder");
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].rewritten_ms, None);
    drop(mount);
    drop(completed);

    let cancel = tokio_util::sync::CancellationToken::new();
    let _ = f.library.convert(&cancel).await;
    assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
    assert!(!target.is_symlink());
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);

    // The mount is up, but the link dangles. Rollback must still clear
    // the key's deadline before deleting the row.
    std::os::unix::fs::symlink(&row.written, &target).unwrap();
    std::fs::remove_file(&row.written).unwrap();
    f.db.put_conversion(&row).await.unwrap();
    f.library.store(KEYS_KEY, &keys).await;
    f.library.publish_keys(&keys);
    let _ = f.library.convert(&cancel).await;
    assert_eq!(f.db.conversions().await.unwrap().len(), 0);
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].rewritten_ms, None);
    f.library.tick().await;
    let saved: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(saved.len(), 1);
}

/// A file reappearing at the source path of a pending Arr remap must not overwrite it.
#[tokio::test]
async fn reusing_a_source_path_does_not_overwrite_a_pending_remap() {
    let f = Fixture::new().await;
    let (source, original) = seed_old_strm(&f).await;
    let item = super::parse_strm(&original).unwrap().item;
    let target = source.with_extension("");
    let written = super::Target::of(&f.library.settings().await)
        .link(item)
        .text()
        .to_owned();
    std::os::unix::fs::symlink(&written, &target).unwrap();
    let from = source.display().to_string();
    let to = target.display().to_string();
    let instance = uuid::Uuid::now_v7();
    let owner = super::Owned {
        instance,
        file_id: Some(5),
        from: from.clone(),
        to: to.clone(),
        media: Some(super::Media::Series(3)),
        details: serde_json::json!({"quality": {}}),
        monitor: vec![7],
        settled: false,
        was_pending: false,
    };
    let row = Conversion {
        source: from.clone(),
        target: to.clone(),
        item,
        state: super::CONVERTED,
        from_link: false,
        to_link: true,
        original,
        written,
        owners: serde_json::to_string(&[owner]).unwrap(),
        reason: Some("rescan missed the file".into()),
    };
    f.db.record_owner(instance, item, Some(5), &from, None)
        .await
        .unwrap();
    f.db.move_owner(instance, item, Some(5), &from, &to, true)
        .await
        .unwrap();
    f.db.put_conversion(&row).await.unwrap();
    refusing_sonarr(&f, instance).await;
    f.library.start(Run::default()).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let _ = f.library.convert(&cancel).await;
    assert!(source.is_file());
    assert!(target.is_symlink());
    assert_eq!(f.db.remap_pending().await.unwrap(), 1);
    assert_eq!(f.db.conversions().await.unwrap(), [row]);
    let progress = f.library.lock().progress.clone();
    assert_eq!(progress.problems_total, 1);
    assert!(
        progress.problems[0].reason.contains("is still open"),
        "{}",
        progress.problems[0].reason
    );
    let keys: Vec<PreviousKey> = f.library.stored(KEYS_KEY).await.unwrap();
    assert_eq!(keys[0].rewritten_ms, None);
}

/// Reusing a legacy STRM cancels C#'s legacy form retirement, and startup ticks keep it
/// while an unfinished journal row still holds a legacy STRM source.
#[tokio::test]
async fn a_reused_legacy_strm_cancels_legacy_retirement() {
    let f = Fixture::new().await;
    let (original, prev) = seed_old_strm(&f).await;
    let item = super::parse_strm(&prev).unwrap().item;
    std::fs::remove_file(&original).unwrap();
    let source = f.tv.join("a.mkv");
    let target = f.tv.join("a.strm");
    let ids = item.ids_path();
    let path = f.mount.join(&ids);
    std::os::unix::fs::symlink(&path, &source).unwrap();
    f.library.parts.dav.access.write().unwrap().legacy_strm = Some(Arc::default());
    let mut cfg = f.library.settings().await;
    cfg.imports.strategy = super::ImportStrategy::Strm;
    f.library
        .parts
        .config
        .write()
        .await
        .save(cfg.clone())
        .await
        .unwrap();
    let signature = infinidysk_webdav::legacy_strm_key(&cfg.imports.strm_key.0, &ids);
    let text = format!(
        "{}/view/{ids}?downloadKey={signature}",
        cfg.network.public_url
    );
    std::fs::write(&target, &text).unwrap();
    f.library
        .store(
            SWEEP_KEY,
            &Sweep {
                clean_ms: Some(1),
                next_ms: i64::MAX,
                ..Sweep::default()
            },
        )
        .await;
    f.library.imports().push(source.display().to_string());
    let cancel = tokio_util::sync::CancellationToken::new();
    f.library.tick().await;
    assert!(f.library.legacy_accepted());
    assert!(source.exists());
    assert_eq!(f.library.convert(&cancel).await, Next::Again);
    assert!(!source.exists());
    f.library.tick().await;
    assert!(
        f.library.legacy_accepted(),
        "C#'s legacy STRM form must stay accepted after reusing a legacy STRM"
    );
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert_eq!(swept.clean_ms, None);
    assert_eq!(swept.next_ms, 0);
    let pass = f.pass().await;
    let root = super::Root::below(&pass.folders, &target).unwrap();
    let check = super::plays_now(
        &root,
        &target,
        &super::Pointer::Strm(text.clone()),
        item,
        &f.library.parts.dav,
        || f.library.parts.handoff.public_url(),
        &pass.known,
    )
    .unwrap();
    assert_eq!(
        check,
        super::Check::Retiring(super::Retiring {
            key: None,
            legacy: true,
        })
    );

    // An unfinished STRM->symlink move whose source is a legacy STRM also blocks retirement.
    let link_target = f.tv.join("a.mkv");
    let row = Conversion {
        source: target.display().to_string(),
        target: link_target.display().to_string(),
        item,
        state: super::MOVED,
        from_link: false,
        to_link: true,
        original: text,
        written: path.display().to_string(),
        owners: "[]".into(),
        reason: None,
    };
    f.db.put_conversion(&row).await.unwrap();
    f.library
        .store(
            SWEEP_KEY,
            &Sweep {
                clean_ms: Some(1),
                ..Sweep::default()
            },
        )
        .await;
    f.library.tick().await;
    assert!(f.library.legacy_accepted());
    let swept: Sweep = f.library.stored(SWEEP_KEY).await.unwrap();
    assert_eq!(swept.clean_ms, None);
}
