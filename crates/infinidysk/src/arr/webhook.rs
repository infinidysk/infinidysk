//! Arr webhooks (import policy §10.4): registering ours on each Arr that downloads
//! through us, accepting deliveries, and applying them to the items the Arrs own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use infinidysk_arr::inventory::LibraryFile;
use infinidysk_arr::library as arr_library;
use infinidysk_arr::webhook::{self, DeleteReason, Event, File, Hook, Media};
use infinidysk_arr::{self as arr, Arr};
use infinidysk_core::{ItemId, JobId};
use infinidysk_db::replacements::Download;
use infinidysk_db::{Db, OwnedFile, now_ms};
use tokio::sync::watch;
use uuid::Uuid;

use super::protect::{self, Pointer};
use super::{ArrBinding, Discovery, Found, RETRY_MAX, RETRY_MIN, downloads, item_at};

/// Basic auth user name. The password is our SAB API key, which an Arr with a SAB client
/// already holds and which already grants more than a webhook can do. An Arr with a torrent
/// client has a secret of its own, see [`super::secrets`].
const USER: &str = "infinidysk";
/// Config key of the id that tells our webhooks apart from another install's.
const INSTALL_KEY: &str = "install_id";
/// Largest delivery accepted; a season-pack import lists every file.
const MAX_BODY: usize = 4_000_000;
/// How long after a reassignment its new file ids are looked up. The Arr sends the
/// delete before it adds the new file records, and one reassignment often moves several
/// files of the same series.
const REASSIGN_SETTLE: Duration = Duration::from_secs(30);

pub fn router(discovery: Arc<Discovery>) -> Router {
    Router::new()
        .route(
            "/api/v1/arr/{id}/webhook",
            post(receive).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
        .with_state(discovery)
}

/// Stores a delivery for the worker; answers once it is durable.
async fn receive(
    State(discovery): State<Arc<Discovery>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let key = discovery
        .config
        .read()
        .await
        .settings()
        .sab
        .api_key
        .0
        .clone();
    let db = discovery.queue.db();
    let signed = |password: String| {
        let auth = infinidysk_webdav::Auth::Basic {
            user: USER.to_owned(),
            password,
        };
        infinidysk_webdav::authorized(&auth, &headers)
    };
    match discovery.hook_secrets.get(db, id).await {
        Ok(None) if signed(key.clone()) => {}
        Ok(Some(own)) if signed(own.secret.clone()) => {
            if let Err(error) = discovery.hook_secrets.end_previous(db, id).await {
                tracing::warn!(reason = %error, "could not end the earlier credential of an Arr webhook");
            }
        }
        // Its webhook still has the credential from before it got a secret.
        Ok(Some(own)) if own.previous && signed(key) => {}
        Ok(_) => return StatusCode::UNAUTHORIZED,
        Err(error) => {
            tracing::warn!(reason = %error, "reading the secret of an Arr webhook failed");
            return StatusCode::SERVICE_UNAVAILABLE;
        }
    }
    if !discovery.lock().contains_key(&id) {
        return StatusCode::NOT_FOUND;
    }
    match webhook::parse(&body) {
        Err(_) => StatusCode::BAD_REQUEST,
        Ok(Event::Test | Event::Ignored) => StatusCode::OK,
        Ok(_) => {
            let _writing = db.write_permit().await;
            match db.push_arr_event(id, &body).await {
                Ok(()) => {
                    discovery.wake.notify_one();
                    StatusCode::OK
                }
                Err(error) => {
                    tracing::warn!(reason = %error, "storing an Arr webhook delivery failed");
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }
    }
}

/// Why a delivery did not apply.
#[derive(Debug)]
pub(super) enum Failure {
    /// Try again later.
    Retry(String),
    /// Never applies.
    Drop(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Retry(reason) | Self::Drop(reason)) = self;
        f.write_str(reason)
    }
}

impl From<infinidysk_db::Error> for Failure {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Retry(error.to_string())
    }
}

impl From<arr::Error> for Failure {
    fn from(error: arr::Error) -> Self {
        if error.is_transient() {
            Self::Retry(error.to_string())
        } else {
            Self::Drop(error.to_string())
        }
    }
}

impl Discovery {
    /// Registers our webhook on `arr` when one of its verified clients is us, one webhook for
    /// both kinds of client. Returns the URL it sends to, or why it could not be registered.
    pub(super) async fn register(
        &self,
        arr: &Arr,
        found: &Found,
        sab_key: &str,
    ) -> Result<Option<String>, String> {
        let bases = roots(found);
        if bases.is_empty() {
            return Ok(None);
        }
        let public = self
            .config
            .read()
            .await
            .settings()
            .network
            .public_url
            .clone();
        let base = match (public.is_empty(), bases.len()) {
            (false, _) => public,
            (true, 1) => bases.into_iter().next().unwrap_or_default(),
            (true, _) => {
                return Err(
                    "its download clients reach this app at different addresses; set a public URL"
                        .to_owned(),
                );
            }
        };
        let url = format!("{base}/api/v1/arr/{}/webhook", arr.id);
        let install = self.install_id().await.map_err(|e| e.to_string())?;
        let db = self.queue.db();
        let own = if found.torrents.iter().any(|(_, login)| login.is_some()) {
            let secret = self.hook_secrets.ensure(db, arr.id).await;
            Some(secret.map_err(|e| e.to_string())?)
        } else {
            let known = self.hook_secrets.get(db, arr.id).await;
            known.map_err(|e| e.to_string())?.map(|known| known.secret)
        };
        let hook = Hook {
            name: &format!("infinidysk-{install}"),
            url: &url,
            username: USER,
            password: own.as_deref().unwrap_or(sab_key),
        };
        match webhook::register(&self.http, arr, &hook).await {
            Ok(registered) => {
                // A new webhook never had another credential.
                if own.is_some() && registered == webhook::Registered::New {
                    let ended = self.hook_secrets.end_previous(db, arr.id).await;
                    ended.map_err(|e| e.to_string())?;
                }
                Ok(Some(url))
            }
            Err(error) => {
                tracing::warn!(arr = %arr.name, reason = %error, "registering the Arr webhook failed");
                Err(error.to_string())
            }
        }
    }

    async fn install_id(&self) -> Result<&str, infinidysk_db::Error> {
        self.install
            .get_or_try_init(|| async {
                let db = self.queue.db();
                let stored = db
                    .config()
                    .await?
                    .into_iter()
                    .find(|(k, _)| k == INSTALL_KEY)
                    .and_then(|(_, v)| serde_json::from_str::<String>(&v).ok());
                if let Some(id) = stored {
                    return Ok(id);
                }
                let mut id = Uuid::new_v4().simple().to_string();
                id.truncate(8);
                db.write_config(&[(INSTALL_KEY, &format!("\"{id}\""))], &[])
                    .await?;
                Ok(id)
            })
            .await
            .map(String::as_str)
    }

    /// Applies stored deliveries oldest first. Deliveries from instances no longer
    /// enabled are dropped; transient failures retry with backoff, in order.
    pub async fn apply_events(&self, instances: watch::Receiver<Vec<Arr>>) {
        let db = self.queue.db().clone();
        let mut retry = Duration::ZERO;
        loop {
            self.rebind_due(&db, &instances).await;
            let next = match db.next_arr_event().await {
                Ok(Some(next)) => next,
                Ok(None) => {
                    match self.next_rebind() {
                        Some(at) => {
                            tokio::select! {
                                () = self.wake.notified() => {}
                                () = tokio::time::sleep_until(at) => {}
                            }
                        }
                        None => self.wake.notified().await,
                    }
                    continue;
                }
                Err(error) => {
                    tracing::warn!(reason = %error, "reading Arr webhook deliveries failed");
                    retry = (retry * 2).clamp(RETRY_MIN, RETRY_MAX);
                    tokio::time::sleep(retry).await;
                    continue;
                }
            };
            let (id, instance, body) = next;
            let writing = db.write_permit().await;
            let arr = instances
                .borrow()
                .iter()
                .find(|a| a.id == instance)
                .cloned();
            let result = match &arr {
                Some(arr) => self.apply(&db, arr, &body).await,
                None => Err(Failure::Drop("the instance is not enabled".to_owned())),
            };
            let error = match result {
                Ok(()) => None,
                Err(Failure::Retry(reason)) => {
                    tracing::warn!(reason, "applying an Arr webhook delivery failed; retrying");
                    self.delivered(instance, Some(reason));
                    drop(writing);
                    retry = (retry * 2).clamp(RETRY_MIN, RETRY_MAX);
                    tokio::time::sleep(retry).await;
                    continue;
                }
                Err(Failure::Drop(reason)) => {
                    tracing::warn!(reason, "dropping an Arr webhook delivery");
                    Some(reason)
                }
            };
            retry = Duration::ZERO;
            self.delivered(instance, error);
            if let Err(error) = db.drop_arr_event(id).await {
                tracing::warn!(reason = %error, "removing an applied Arr webhook delivery failed");
            }
        }
    }

    /// When the next reassignment lookup is due.
    fn next_rebind(&self) -> Option<tokio::time::Instant> {
        self.rebinds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .min()
            .copied()
    }

    /// Gives the owners whose file id a reassignment cleared the id of the Arr's file now
    /// at their path, for each lookup that is due. A lookup that fails is left to daily
    /// reconciliation. The lookups of one instance share one read of its import history.
    async fn rebind_due(&self, db: &Db, instances: &watch::Receiver<Vec<Arr>>) {
        let now = tokio::time::Instant::now();
        let mut due: BTreeMap<Uuid, Vec<arr_library::Media>> = BTreeMap::new();
        for (instance, media) in self
            .rebinds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extract_if(|_, at| *at <= now)
            .map(|(key, _)| key)
        {
            due.entry(instance).or_default().push(media);
        }
        for (instance, media) in due {
            let arr = instances
                .borrow()
                .iter()
                .find(|a| a.id == instance)
                .cloned();
            let Some(arr) = arr else { continue };
            match self.rebind(db, &arr, &media).await {
                Ok(0) => {}
                Ok(files) => {
                    tracing::info!(arr = %arr.name, files, "followed reassigned files to their new ids");
                }
                Err(reason) => tracing::warn!(
                    arr = %arr.name,
                    reason,
                    "could not look up the new ids of reassigned files; daily reconciliation follows them"
                ),
            }
        }
    }

    /// Lists the files of every series or movie in `media`, then reads the import history
    /// once: read after every listing, it is never older than the ids it checks.
    async fn rebind(
        &self,
        db: &Db,
        arr: &Arr,
        media: &[arr_library::Media],
    ) -> Result<usize, String> {
        let owners = db.owners(arr.id).await.map_err(|e| e.to_string())?;
        if owners.iter().all(|o| o.file_id.is_some()) {
            return Ok(0);
        }
        let mut files: Vec<LibraryFile> = Vec::new();
        for &media in media {
            files.extend(
                arr_library::files_of(&self.http, arr, media)
                    .await
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|f| LibraryFile {
                        id: f.id,
                        path: f.path,
                    }),
            );
        }
        let moves = super::reconcile::reassigned(&owners, &files);
        if moves.is_empty() {
            return Ok(0);
        }
        // As daily reconciliation does: a file another download imported is not ours.
        let imports = infinidysk_arr::all_imports(&self.http, arr)
            .await
            .map_err(|e| e.to_string())?;
        let imports = downloads::name_jobs(db, arr.id, imports)
            .await
            .map_err(|e| e.to_string())?;
        let importers = super::reconcile::importers(&imports);
        let jobs = super::reconcile::move_jobs(db, arr.id, &owners, &moves)
            .await
            .map_err(|e| e.to_string())?;
        let (moves, kept) = super::reconcile::follow(moves, &owners, &jobs, &importers);
        if kept > 0 {
            tracing::info!(
                arr = %arr.name,
                files = kept,
                "left reassigned files without an id; the Arr imported the file now at their path from another download"
            );
        }
        let _writing = db.write_permit().await;
        let mut followed = 0;
        for &(i, id) in &moves {
            if db
                .refile_owner(arr.id, &owners[i], id)
                .await
                .map_err(|e| e.to_string())?
            {
                followed += 1;
            }
        }
        Ok(followed)
    }

    fn delivered(&self, instance: Uuid, error: Option<String>) {
        if let Some(k) = self.lock().get_mut(&instance) {
            k.delivery_at_ms = Some(now_ms());
            k.delivery_error = error;
        }
    }

    pub(super) async fn apply(&self, db: &Db, arr: &Arr, body: &[u8]) -> Result<(), Failure> {
        let event = webhook::parse(body).map_err(|e| Failure::Drop(e.to_string()))?;
        if arr.profile.link_only() {
            // A path-only delete may refer to the previous occupant of a reused path.
            // Only the pointer on disk can establish the new owner.
            match event {
                Event::Imported {
                    download_id: Some(id),
                    files,
                    replaced,
                    ..
                } => {
                    if let Ok(job) = Uuid::parse_str(&id) {
                        let adoption = self
                            .adopt_pointers(arr, &files, Some(JobId(job)), &replaced)
                            .await
                            .map_err(Failure::Retry)?;
                        // ponytail: a scan finds only events its leagues list; persist the
                        // unreadable pointers if league-less events must recover too.
                        if !adoption.complete(arr) {
                            self.request_reconcile(arr.id);
                        }
                    }
                }
                Event::Renamed(_) | Event::Reconcile => self.request_reconcile(arr.id),
                _ => {}
            }
            return Ok(());
        }
        let protects = self.protects(db, arr).await?;
        match event {
            Event::Test | Event::Ignored => {}
            Event::Imported {
                download_id,
                files,
                replaced,
                media,
            } => {
                let job = match &download_id {
                    Some(download) => {
                        let dropped = files.iter().find_map(|file| file.source.as_deref());
                        downloads::job_of(db, arr.id, download, dropped).await?
                    }
                    None => None,
                };
                if protects {
                    self.supersede(db, arr, &replaced, job, media.as_ref(), false)
                        .await?;
                } else {
                    for file in &replaced {
                        release(db, arr, which(file.id, &file.path)).await?;
                    }
                }
                if let (Some(job), Some(download)) = (job, &download_id) {
                    self.adopt(db, arr, job, download, files, media.as_ref())
                        .await?;
                }
                if protects && let Some(media) = &media {
                    // The import counts whatever this finds. What is not proved now is looked
                    // at again after every discovery.
                    let settled = self.settle_holds(db, arr, Some(media), None).await;
                    if let Err(Failure::Retry(reason) | Failure::Drop(reason)) = settled {
                        tracing::debug!(arr = %arr.name, reason, "could not check what an import replaced");
                    }
                }
            }
            // The import that replaces it is still to come.
            Event::Deleted {
                files,
                reason: DeleteReason::Upgrade,
                media,
            } if protects => {
                self.supersede(db, arr, &files, None, media.as_ref(), media.is_some())
                    .await?;
            }
            // A delete by hand, or our own repair's: that one held its item before it asked.
            Event::Deleted { files, .. } => {
                for file in &files {
                    release(db, arr, which(file.id, &file.path)).await?;
                }
            }
            Event::Reassigned { files, within } => {
                let mut cleared = false;
                for file in &files {
                    if let Some(id) = file.id {
                        cleared |= db.clear_owner_file(arr.id, id).await?;
                    }
                }
                // Without a series or movie, daily reconciliation follows the new ids.
                if let Some(media) = within.filter(|_| cleared) {
                    self.rebinds
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            (arr.id, media),
                            tokio::time::Instant::now() + REASSIGN_SETTLE,
                        );
                }
            }
            Event::FolderDeleted(folder) => {
                if protects {
                    self.drop_holds_under(db, arr, &folder).await?;
                }
                release(db, arr, OwnedFile::Under(folder)).await?;
            }
            Event::Reconcile => self.request_reconcile(arr.id),
            Event::Renamed(moves) => {
                // An owner whose id a reassignment cleared moves without taking the id;
                // the rebind lookup or daily reconciliation checks the import history first.
                for (file, previous) in moves {
                    db.rename_owner(arr.id, file.id, &previous, &file.path)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Records `arr` as the owner of the items of job `job` it imported as `files` for
    /// `media`. A single file is linked to the files recent automatic replacements of that
    /// media removed (health policy §7.4). `download` is the id the Arr knows the job by.
    ///
    /// An event of a torrent can be about an earlier job of the same torrent or arrive long
    /// after the file went, so what it says is checked against the Arr and the library link.
    async fn adopt(
        &self,
        db: &Db,
        arr: &Arr,
        job: JobId,
        download: &str,
        files: Vec<File>,
        media: Option<&Media>,
    ) -> Result<(), Failure> {
        let Some(dir) = db.job_dir(job).await? else {
            return Ok(());
        };
        // The media ids belong to the whole delivery; with several files none can be
        // said to replace them all.
        let media = media.filter(|_| files.len() == 1);
        let torrent = db.torrent_job(job).await?;
        let storage = match &torrent {
            Some(torrent) => torrent.storage.clone(),
            None => db.history_entry(job).await?.and_then(|h| h.storage),
        };
        let job_id = job.to_string();
        let download = match &torrent {
            Some(_) => Download {
                id: download,
                job: Some(job),
            },
            None => Download::from(&job_id),
        };
        let mut history = None;
        for mut file in files {
            if file.source.is_none() && history.is_none() {
                history = Some(arr::imports(&self.http, arr, download.id).await?);
            }
            let dropped = file.source.as_deref().or_else(|| {
                history
                    .iter()
                    .flatten()
                    .find(|(_, imported)| *imported == file.path)
                    .map(|(dropped, _)| dropped.as_str())
            });
            let Some(rel) = dropped.and_then(|d| relative(&dir, d)) else {
                continue;
            };
            let handed_off = match &storage {
                Some(storage) => db.handoff_item(&format!("{storage}/{rel}")).await?,
                None => None,
            };
            let item = match handed_off {
                Some(id) => db.item(id).await?,
                None => item_at(db, &format!("{dir}/{rel}")).await?,
            };
            if let Some(item) = item {
                if torrent.is_some() {
                    match self.proved(db, arr, job, item.id, &file).await? {
                        Proof::Current(id, path) => (file.id, file.path) = (Some(id), path),
                        Proof::Stale => continue,
                        Proof::Later => {
                            self.request_reconcile(arr.id);
                            continue;
                        }
                    }
                }
                db.record_owner(arr.id, item.id, file.id, &file.path, Some(job))
                    .await?;
                if let Some(media) = media {
                    infinidysk_health::replacement_imported(
                        db, arr.id, media.kind, &media.ids, item.id, download,
                    )
                    .await
                    .map_err(|e| Failure::Retry(e.to_string()))?;
                }
                self.imported
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(file.path);
            }
        }
        Ok(())
    }

    /// Whether `arr` holds hosted `item` of `job` as `file` now, and the library entry, where
    /// it can be seen from here, leads to it.
    pub(super) async fn proved(
        &self,
        db: &Db,
        arr: &Arr,
        job: JobId,
        item: ItemId,
        file: &File,
    ) -> Result<Proof, Failure> {
        if db.torrent_file(item).await?.is_none_or(|f| f.job != job) {
            return Ok(Proof::Stale);
        }
        let Some(id) = file.id else {
            return Ok(Proof::Later);
        };
        // An Arr whose files cannot be asked for one by one is taken at its word.
        let path = match protect::kind(arr) {
            Some(kind) => arr_library::file_path(&self.http, arr, kind, id).await?,
            None => Some(file.path.clone()),
        };
        let Some(path) = path else {
            return Ok(Proof::Stale);
        };
        let settings = self.config.read().await.settings().clone();
        Ok(match self.pointer(db, &settings, &path).await? {
            Pointer::Unmapped => Proof::Current(id, path),
            Pointer::Leads(there) if there == item => Proof::Current(id, path),
            Pointer::Leads(_) | Pointer::Foreign | Pointer::Unreadable => {
                tracing::warn!(
                    arr = %arr.name, item = %item,
                    reason = "the library file does not lead to it",
                    "could not confirm the import of a torrent file; looking again later"
                );
                Proof::Later
            }
        })
    }
}

/// Whether an Arr really holds a hosted file it says it imported.
pub(super) enum Proof {
    /// It does, as this library file at this path.
    Current(i64, String),
    /// It no longer does, or the file is not of that job.
    Stale,
    /// It cannot be told now. Daily reconciliation looks again, hourly while it fails.
    Later,
}

/// Forgets `arr`'s files matching `which` and deletes the items nobody owns anymore.
async fn release(db: &Db, arr: &Arr, which: OwnedFile) -> Result<(), Failure> {
    for item in db.forget_owners(arr.id, &which).await? {
        if db.delete_unowned(item).await? {
            tracing::info!(arr = %arr.name, item = %item, "deleted a file its Arr deleted");
        }
    }
    Ok(())
}

pub(super) fn which(id: Option<i64>, path: &str) -> OwnedFile {
    match id {
        Some(id) => OwnedFile::File {
            id,
            path: path.to_owned(),
        },
        None => OwnedFile::Path(path.to_owned()),
    }
}

/// Where the verified clients of an Arr reach us, without the path of an API.
fn roots(found: &Found) -> BTreeSet<String> {
    let mut roots: BTreeSet<String> = found
        .torrents
        .iter()
        .filter(|(_, login)| login.is_some())
        .map(|(c, _)| base(c.use_ssl, &c.host, c.port, &c.url_base))
        // Only a client at this path was tested.
        .filter_map(|base| Some(base.strip_suffix(crate::qbit::BASE)?.to_owned()))
        .collect();
    let torrents = roots.clone();
    for (c, _) in found.sab.iter().filter(|(_, b)| *b == ArrBinding::Verified) {
        let base = base(c.use_ssl, &c.host, c.port, &c.url_base);
        // The SAB API also answers below `/sabnzbd`, SABnzbd's own default.
        let root = match base.strip_suffix("/sabnzbd") {
            Some(root) if torrents.contains(root) => root.to_owned(),
            _ => base,
        };
        roots.insert(root);
    }
    roots
}

/// Where a client reaches us.
fn base(use_ssl: bool, host: &str, port: u16, url_base: &str) -> String {
    let scheme = if use_ssl { "https" } else { "http" };
    let url_base = url_base.trim_matches('/');
    let url_base = if url_base.is_empty() {
        String::new()
    } else {
        format!("/{url_base}")
    };
    format!("{scheme}://{host}:{port}{url_base}")
}

/// The path below job directory `dir` (`/content/<category>/<job>`) of a file the Arr
/// imported from `dropped`, wherever it mounted us.
fn relative(dir: &str, dropped: &str) -> Option<String> {
    let key = format!("/{}/", dir.strip_prefix("/content/")?);
    let dropped = dropped.replace('\\', "/");
    let (_, rel) = dropped.split_once(&key)?;
    (!rel.is_empty()).then(|| rel.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_file_below_the_job_wherever_the_arr_mounted_us() {
        let rel = |dropped| relative("/content/tv/Job", dropped);
        assert_eq!(
            rel("/mnt/dysk/content/tv/Job/a/b.mkv").as_deref(),
            Some("a/b.mkv")
        );
        assert_eq!(rel("Z:\\tv\\Job\\b.mkv").as_deref(), Some("b.mkv"));
        assert_eq!(rel("/mnt/tv/Job2/b.mkv"), None);
        assert_eq!(rel("/mnt/tv/Job/"), None);
    }
}

#[cfg(test)]
mod replacement;
#[cfg(test)]
mod sportarr;
