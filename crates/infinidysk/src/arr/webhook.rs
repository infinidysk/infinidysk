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
use infinidysk_arr::webhook::{self, Event, File, Hook, Media};
use infinidysk_arr::{self as arr, Arr, SabClient};
use infinidysk_core::JobId;
use infinidysk_db::{Db, OwnedFile, now_ms};
use tokio::sync::watch;
use uuid::Uuid;

use super::{ArrBinding, Discovery, RETRY_MAX, RETRY_MIN, item_at};

/// Basic auth user name; the password is our SAB API key, which every Arr calling us
/// already holds and which already grants more than a webhook can do.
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
    let auth = infinidysk_webdav::Auth::Basic {
        user: USER.to_owned(),
        password: key,
    };
    if !infinidysk_webdav::authorized(&auth, &headers) {
        return StatusCode::UNAUTHORIZED;
    }
    if !discovery.lock().contains_key(&id) {
        return StatusCode::NOT_FOUND;
    }
    match webhook::parse(&body) {
        Err(_) => StatusCode::BAD_REQUEST,
        Ok(Event::Test | Event::Ignored) => StatusCode::OK,
        Ok(_) => {
            let db = discovery.queue.db();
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
enum Failure {
    /// Try again later.
    Retry(String),
    /// Never applies.
    Drop(String),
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
    /// Registers our webhook on `arr` when one of its verified clients is us. Returns the
    /// URL it sends to, or why it could not be registered.
    pub(super) async fn register(
        &self,
        arr: &Arr,
        clients: &[(SabClient, ArrBinding)],
        sab_key: &str,
    ) -> Result<Option<String>, String> {
        let bases: BTreeSet<String> = clients
            .iter()
            .filter(|(_, b)| *b == ArrBinding::Verified)
            .map(|(c, _)| base(c))
            .collect();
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
        let hook = Hook {
            name: &format!("infinidysk-{install}"),
            url: &url,
            username: USER,
            password: sab_key,
        };
        match webhook::register(&self.http, arr, &hook).await {
            Ok(()) => Ok(Some(url)),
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
            let paused: Vec<_> = instances
                .borrow()
                .iter()
                .filter(|a| !self.eligible(a))
                .map(|a| a.id)
                .collect();
            let next = match db.next_ready_event(&paused).await {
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
                Some(arr) if !self.eligible(arr) => continue,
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
            if !self.eligible(&arr) || arr.profile.link_only() {
                continue;
            }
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
        let revision = self.config.read().await.revision();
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
        let _claims = self.claim_write(arr, Some(revision)).await?;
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

    async fn apply(&self, db: &Db, arr: &Arr, body: &[u8]) -> Result<(), Failure> {
        let event = webhook::parse(body).map_err(|e| Failure::Drop(e.to_string()))?;
        if arr.profile == arr::Profile::HolyArrs {
            if matches!(
                event,
                Event::Imported { .. } | Event::Renamed(_) | Event::Reconcile
            ) {
                self.request_reconcile(arr.id);
            }
            return Ok(());
        }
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
                            .adopt_pointers(arr, &files, Some(JobId(job)), &replaced, None)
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
        match event {
            Event::Test | Event::Ignored => {}
            Event::Imported {
                download_id,
                files,
                replaced,
                media,
            } => {
                for file in &replaced {
                    release(self, db, arr, which(file.id, &file.path)).await?;
                }
                let job = download_id.and_then(|d| Uuid::parse_str(&d).ok());
                if let Some(job) = job {
                    self.adopt(db, arr, JobId(job), files, media.as_ref())
                        .await?;
                }
            }
            Event::Deleted(files) => {
                for file in &files {
                    release(self, db, arr, which(file.id, &file.path)).await?;
                }
            }
            Event::Reassigned { files, within } => {
                let _claims = self.claim_write(arr, None).await.map_err(Failure::Retry)?;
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
                release(self, db, arr, OwnedFile::Under(folder)).await?;
            }
            Event::Reconcile => self.request_reconcile(arr.id),
            Event::Renamed(moves) => {
                // An owner whose id a reassignment cleared moves without taking the id;
                // the rebind lookup or daily reconciliation checks the import history first.
                let _claims = self.claim_write(arr, None).await.map_err(Failure::Retry)?;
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
    /// media removed (health policy §7.4).
    async fn adopt(
        &self,
        db: &Db,
        arr: &Arr,
        job: JobId,
        files: Vec<File>,
        media: Option<&Media>,
    ) -> Result<(), Failure> {
        let Some(dir) = db.job_dir(job).await? else {
            return Ok(());
        };
        // The media ids belong to the whole delivery; with several files none can be
        // said to replace them all.
        let media = media.filter(|_| files.len() == 1);
        let storage = db.history_entry(job).await?.and_then(|h| h.storage);
        let mut history = None;
        for file in files {
            if file.source.is_none() && history.is_none() {
                history = Some(arr::imports(&self.http, arr, &job.to_string()).await?);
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
                let _claims = self.claim_write(arr, None).await.map_err(Failure::Retry)?;
                db.record_owner(arr.id, item.id, file.id, &file.path, Some(job))
                    .await?;
                if let Some(media) = media {
                    infinidysk_health::replacement_imported(
                        db,
                        arr.id,
                        media.kind,
                        &media.ids,
                        item.id,
                        &job.to_string(),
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
}

/// Forgets `arr`'s files matching `which` and deletes the items nobody owns anymore.
async fn release(
    discovery: &Discovery,
    db: &Db,
    arr: &Arr,
    which: OwnedFile,
) -> Result<(), Failure> {
    let writing = discovery
        .claim_write(arr, None)
        .await
        .map_err(Failure::Retry)?;
    if discovery.release_pending(&writing.arrs) {
        // Other instances must still get their deliveries.
        discovery.request_reconcile(arr.id);
        return Ok(());
    }
    for item in db.forget_owners(arr.id, &which).await? {
        if discovery.remove_released(item, &writing).await? {
            tracing::info!(arr = %arr.name, item = %item, "deleted a file its Arr deleted");
        }
    }
    drop(writing);
    Ok(())
}

fn which(id: Option<i64>, path: &str) -> OwnedFile {
    match id {
        Some(id) => OwnedFile::File {
            id,
            path: path.to_owned(),
        },
        None => OwnedFile::Path(path.to_owned()),
    }
}

/// Where a SAB client reaches us.
fn base(client: &SabClient) -> String {
    let scheme = if client.use_ssl { "https" } else { "http" };
    let url_base = client.url_base.trim_matches('/');
    let url_base = if url_base.is_empty() {
        String::new()
    } else {
        format!("/{url_base}")
    };
    format!("{scheme}://{}:{}{url_base}", client.host, client.port)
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
mod holyarrs;
#[cfg(test)]
mod replacement;
#[cfg(test)]
mod sportarr;
