//! Arr webhooks (import policy §10.4): registering ours on each Arr that downloads
//! through us, accepting deliveries, and applying them to the items the Arrs own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use infinidysk_arr::inventory::LibraryFile;
use infinidysk_arr::library as arr_library;
use infinidysk_arr::webhook::{self, DeleteReason, Event, File, Hook, Media};
use infinidysk_arr::{self as arr, Arr};
use infinidysk_core::{ItemId, JobId};
use infinidysk_db::replacements::Download;
use infinidysk_db::{ArrOwner, Db, OwnedFile, now_ms};
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use super::protect::{self, Links, Pointer};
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
/// How long after an import that could not be confirmed the file is looked at again, at first
/// and in the end. A library folder can show the new link late, or not be mounted.
const PROVE_MIN: Duration = Duration::from_mins(1);
const PROVE_MAX: Duration = Duration::from_hours(6);
/// Deliveries of one instance applied before the others are looked at again.
const TURN: usize = 100;

/// An Arr whose client has the URL base `/sabnzbd` sends below it, as its SAB calls do:
/// [`base`] keeps the URL base, which can also be the path of a reverse proxy.
pub fn router(discovery: Arc<Discovery>) -> Router {
    let hook = post(receive).layer(DefaultBodyLimit::max(MAX_BODY));
    Router::new()
        .route("/api/v1/arr/{id}/webhook", hook.clone())
        .route("/sabnzbd/api/v1/arr/{id}/webhook", hook)
        .with_state(discovery)
}

/// Stores a delivery for the worker; answers once it is durable.
async fn receive(
    State(discovery): State<Arc<Discovery>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    // By the settings: the Arr never sends an event again that comes before the first look
    // at the Arrs has begun.
    let store = discovery.config.read().await;
    let key = store.settings().sab.api_key.0.clone();
    let arrs = &store.settings().arr_instances;
    let enabled = arrs.iter().any(|arr| arr.id == id && arr.enabled);
    drop(store);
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
    if !enabled {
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
            let store = self.config.read().await;
            let arrs = &store.settings().arr_instances;
            let known = arrs.iter().map(|a| a.id).collect();
            drop(store);
            let secret = self.hook_secrets.ensure(db, arr.id, &known).await;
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

    /// Applies stored deliveries, those of one instance oldest first. An instance whose
    /// delivery could not be applied is tried again with backoff, by itself: one that is
    /// offline holds up no other. Deliveries from instances no longer enabled are dropped.
    pub async fn apply_events(&self, instances: watch::Receiver<Vec<Arr>>) {
        let db = self.queue.db();
        let mut looked = self.discovered.subscribe();
        let mut busy = BTreeSet::new();
        // Until when an instance waits after a failure, and how long that was.
        let mut pauses: BTreeMap<Uuid, (Instant, Duration)> = BTreeMap::new();
        let mut steps = FuturesUnordered::new();
        loop {
            let now = Instant::now();
            let waits = self.awaits_look();
            let mut due = BTreeMap::new();
            // It can be a save of the settings that it waits for.
            let mut next = waits.then(|| now + Duration::from_secs(1));
            if !waits {
                due = self.lookups();
                match db.arr_event_instances().await {
                    Ok(instances) => due.extend(instances.into_iter().map(|id| (id, now))),
                    Err(error) => {
                        tracing::warn!(reason = %error, "reading Arr webhook deliveries failed");
                        next = Some(now + RETRY_MIN);
                    }
                }
            }
            for (instance, at) in due {
                if busy.contains(&instance) {
                    continue;
                }
                let at = pauses
                    .get(&instance)
                    .map_or(at, |(until, _)| at.max(*until));
                if at > now {
                    next = Some(next.map_or(at, |next: Instant| next.min(at)));
                    continue;
                }
                busy.insert(instance);
                let instances = &instances;
                steps.push(async move { (instance, self.turn(db, instances, instance).await) });
            }
            tokio::select! {
                Some((instance, (applied, last))) = steps.next() => {
                    busy.remove(&instance);
                    let paused = pauses.remove(&instance);
                    if last == Step::Failed {
                        let pause = pause_after(paused.map(|(_, pause)| pause), applied);
                        pauses.insert(instance, (Instant::now() + pause, pause));
                    }
                }
                // Cannot fail: `self` holds the sender.
                _ = looked.wait_for(|looked| *looked), if waits => {}
                () = self.wake.notified() => {}
                () = tokio::time::sleep_until(next.unwrap_or(now)), if next.is_some() => {}
            }
        }
    }

    /// Whether no event may be applied yet: what one means depends on the torrent clients of
    /// its Arr, and nobody has looked for those since this app started. Also while the settings
    /// are saved: [`Discovery::apply_events`] must not wait for them, as nobody polls a lane then
    /// that is next to read them.
    fn awaits_look(&self) -> bool {
        !self.has_looked()
            && !self
                .config
                .try_read()
                .is_ok_and(|store| store.settings().torrents.clients.is_empty())
    }

    /// Applies up to [`TURN`] deliveries of `instance`: finding out which instances have some
    /// reads all that are stored. Whether it applied any, and what the last step did.
    async fn turn(
        &self,
        db: &Db,
        instances: &watch::Receiver<Vec<Arr>>,
        instance: Uuid,
    ) -> (bool, Step) {
        let (mut applied, mut last) = (false, Step::Idle);
        for _ in 0..TURN {
            if self.awaits_look() {
                break;
            }
            // As the settings are now.
            let arrs = instances.borrow().clone();
            let arr = arrs.iter().find(|a| a.id == instance);
            last = self.step(db, instance, arr).await;
            if last != Step::Applied {
                break;
            }
            applied = true;
        }
        (applied, last)
    }

    /// Does the lookups that are due for `instance`, then applies its oldest delivery.
    pub(super) async fn step(&self, db: &Db, instance: Uuid, arr: Option<&Arr>) -> Step {
        self.rebind_due(db, instance, arr).await;
        self.prove_due(db, instance, arr).await;
        let (id, body) = match db.next_arr_event(instance).await {
            Ok(Some(next)) => next,
            Ok(None) => return Step::Idle,
            Err(error) => {
                tracing::warn!(reason = %error, "reading Arr webhook deliveries failed");
                return Step::Failed;
            }
        };
        let result = match arr {
            Some(arr) => self.apply(db, arr, &body).await,
            None => Err(Failure::Drop("the instance is not enabled".to_owned())),
        };
        let error = match result {
            Ok(()) => None,
            Err(Failure::Retry(reason)) => {
                tracing::warn!(reason, "applying an Arr webhook delivery failed; retrying");
                self.delivered(instance, Some(reason));
                return Step::Failed;
            }
            Err(Failure::Drop(reason)) => {
                tracing::warn!(reason, "dropping an Arr webhook delivery");
                Some(reason)
            }
        };
        self.delivered(instance, error);
        let _writing = db.write_permit().await;
        if let Err(error) = db.drop_arr_event(id).await {
            tracing::warn!(reason = %error, "removing an applied Arr webhook delivery failed");
            return Step::Failed;
        }
        Step::Applied
    }

    /// When the next lookup of each instance is due: the new ids of reassigned files, and
    /// imports that could not be confirmed yet.
    fn lookups(&self) -> BTreeMap<Uuid, Instant> {
        let mut due = BTreeMap::new();
        let mut add = |instance: Uuid, at: Instant| {
            let first = due.entry(instance).or_insert(at);
            *first = at.min(*first);
        };
        for ((instance, _), at) in locked(&self.rebinds).iter() {
            add(*instance, *at);
        }
        for ((instance, _), look) in locked(&self.unproved).iter() {
            add(*instance, look.at);
        }
        due
    }

    /// Gives the owners whose file id a reassignment cleared the id of the Arr's file now
    /// at their path, for each lookup of `instance` that is due. A lookup that fails is left
    /// to daily reconciliation. The lookups share one read of the import history.
    async fn rebind_due(&self, db: &Db, instance: Uuid, arr: Option<&Arr>) {
        let now = Instant::now();
        let media: Vec<arr_library::Media> = locked(&self.rebinds)
            .extract_if(|(of, _), at| *of == instance && *at <= now)
            .map(|((_, media), _)| media)
            .collect();
        let Some(arr) = arr.filter(|_| !media.is_empty()) else {
            return;
        };
        match self.rebind(db, arr, &media).await {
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

    /// Looks again at hosted `item`, whose import by `arr` as `look.file` could not be
    /// confirmed, for the reason `why`. A newer event about it takes the place of an earlier
    /// one.
    pub(super) fn prove_later(&self, arr: &Arr, item: ItemId, look: Unproved, why: &str) {
        let known = locked(&self.unproved).insert((arr.id, item), look);
        if known.is_none() {
            tracing::warn!(
                arr = %arr.name, item = %item,
                reason = why,
                "could not confirm the import of a torrent file; looking again later"
            );
        }
        self.wake.notify_one();
    }

    /// Whether [`Self::prove_later`] looks at `item` for Arr `arr` already.
    pub(super) fn is_unproved(&self, arr: Uuid, item: ItemId) -> bool {
        locked(&self.unproved).contains_key(&(arr, item))
    }

    /// Whether an import of library file `file` of Arr `arr` waits to be confirmed.
    pub(super) fn is_disputed(&self, arr: Uuid, file: i64) -> bool {
        locked(&self.unproved)
            .iter()
            .any(|((of, _), look)| *of == arr && look.file.id == Some(file))
    }

    /// Records the imports of `instance` that can be confirmed now, of those due for another
    /// look. The others wait longer each time. An Arr that does not answer is asked once, and
    /// that was no look.
    async fn prove_due(&self, db: &Db, instance: Uuid, arr: Option<&Arr>) {
        let Some(arr) = arr else {
            locked(&self.unproved).retain(|(of, _), _| *of != instance);
            return;
        };
        let now = Instant::now();
        // Each stays in the list until it is settled: meanwhile its link proves nothing.
        let due: Vec<(ItemId, Unproved)> = locked(&self.unproved)
            .iter()
            .filter(|((of, _), look)| *of == instance && look.at <= now)
            .map(|((_, item), look)| (*item, look.clone()))
            .collect();
        if due.is_empty() {
            return;
        }
        let links = self.links(db).await;
        let mut answers = true;
        for (item, mut look) in due {
            if answers {
                match self.prove(arr, item, &mut look, &links).await {
                    Ok(true) => {
                        locked(&self.unproved).remove(&(instance, item));
                        continue;
                    }
                    Ok(false) => look.pause = (look.pause * 2).min(PROVE_MAX),
                    Err(reason) => {
                        tracing::debug!(arr = %arr.name, item = %item, %reason, "could not look at a torrent file again");
                        answers = false;
                    }
                }
            }
            look.at = Instant::now() + look.pause;
            locked(&self.unproved).insert((instance, item), look);
        }
    }

    /// Whether nothing is left to find out about the import `look` of `item`.
    async fn prove(
        &self,
        arr: &Arr,
        item: ItemId,
        look: &mut Unproved,
        links: &Links<'_>,
    ) -> Result<bool, Failure> {
        match self.proved(arr, look.job, item, &look.file, links).await? {
            Proof::Current(id, path) => (look.file.id, look.file.path) = (Some(id), path),
            Proof::Stale => return Ok(true),
            Proof::Later(_) => return Ok(false),
        }
        self.own(links.db, arr, item, look).await?;
        if let Some(media) = &look.media {
            self.settle_now(arr, media, links).await;
        }
        Ok(true)
    }

    /// Records `arr` as the owner of `item`, which it holds as `import.file`.
    async fn own(
        &self,
        db: &Db,
        arr: &Arr,
        item: ItemId,
        import: &Unproved,
    ) -> Result<(), Failure> {
        let file = &import.file;
        let _writing = db.write_permit().await;
        db.record_owner(arr.id, item, file.id, &file.path, Some(import.job))
            .await?;
        if let Some(media) = &import.media {
            let download = Download {
                id: &import.download,
                job: import.torrent.then_some(import.job),
            };
            infinidysk_health::replacement_imported(
                db, arr.id, media.kind, &media.ids, item, download,
            )
            .await
            .map_err(|e| Failure::Retry(e.to_string()))?;
        }
        locked(&self.imported).push(file.path.clone());
        Ok(())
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

    /// The records of `arr` that an event says are gone, because it deleted or replaced `file`.
    /// See [`Discovery::apply`] for the rule. A record that only the id fits loses that id: it
    /// is another file's now, or nobody can tell. Every Arr with torrents names the id.
    pub(super) async fn let_go(
        &self,
        arr: &Arr,
        file: &File,
        links: &Links<'_>,
    ) -> Result<Vec<(ArrOwner, Option<JobId>)>, Failure> {
        let Some(id) = file.id else {
            return Ok(Vec::new());
        };
        let db = links.db;
        let mut gone = Vec::new();
        let records = db
            .owners_named(arr.id, &which(Some(id), &file.path))
            .await?;
        for (owner, job) in records {
            let by_id = owner.file_id == Some(id);
            if by_id && owner.path == file.path {
                gone.push((owner, job));
                continue;
            }
            // Only the library conversion can restore a record that waits for a rescan.
            if owner.remap_pending {
                continue;
            }
            if by_id {
                let _writing = db.write_permit().await;
                db.rewrite_owner(arr.id, &owner, None, &owner.path).await?;
                tracing::info!(arr = %arr.name, item = %owner.item, file = id, "kept a file whose id its Arr uses for another one now");
                continue;
            }
            let now = links.at(&owner.path).await?;
            if matches!(now, Pointer::Leads(item) if item != owner.item) {
                gone.push((owner, job));
            }
        }
        Ok(gone)
    }

    /// Lets go of `file`, which `arr` deleted, and deletes its item if nobody owns it anymore.
    async fn release(&self, arr: &Arr, file: &File, links: &Links<'_>) -> Result<(), Failure> {
        let db = links.db;
        for (owner, _) in self.let_go(arr, file, links).await? {
            let _writing = db.write_permit().await;
            if let Some(item) = db.forget_owner(arr.id, &owner).await?
                && db.delete_unowned(item).await?
            {
                tracing::info!(arr = %arr.name, item = %item, "deleted a file its Arr deleted");
            }
        }
        Ok(())
    }

    /// Follows a file that `arr` moved from `previous` to where `file` says. Without a record
    /// that both fit, the link at the new path decides for those that one of them fits. While
    /// it cannot be read they stay as they are, and the daily look decides. Where no library
    /// folder shows it, a record at `previous` moves without its id, which is most likely from
    /// an earlier numbering, and one that only the id fits stays as it is.
    async fn renamed(
        &self,
        arr: &Arr,
        file: &File,
        previous: &str,
        links: &Links<'_>,
    ) -> Result<(), Failure> {
        let db = links.db;
        let there = OwnedFile::Path(previous.to_owned());
        let mut records = db.owners_named(arr.id, &there).await?;
        let mut fitted = false;
        for (owner, _) in &records {
            if file.id.is_none() || owner.file_id == file.id {
                let _writing = db.write_permit().await;
                db.rewrite_owner(arr.id, owner, owner.file_id, &file.path)
                    .await?;
                fitted = true;
            }
        }
        let Some(id) = file.id.filter(|_| !fitted) else {
            return Ok(());
        };
        let by_id = db.owners_named(arr.id, &which(Some(id), previous)).await?;
        // It was applied before the app stopped, so what is at `previous` is another file.
        if by_id.iter().any(|(owner, _)| owner.path == file.path) {
            return Ok(());
        }
        records.extend(
            by_id
                .into_iter()
                .filter(|(owner, _)| owner.path != previous),
        );
        // As in `let_go`.
        records.retain(|(owner, _)| !owner.remap_pending);
        if records.is_empty() {
            return Ok(());
        }
        let now = links.at(&file.path).await?;
        for (owner, _) in records {
            let here = Pointer::Leads(owner.item);
            if now == here {
                let _writing = db.write_permit().await;
                db.link_owner(arr.id, owner.item, id, &file.path, None)
                    .await?;
            } else if owner.path == previous {
                if now == Pointer::Unmapped {
                    let _writing = db.write_permit().await;
                    db.rewrite_owner(arr.id, &owner, None, &file.path).await?;
                }
            } else if links.at(&owner.path).await? == here {
                let _writing = db.write_permit().await;
                db.rewrite_owner(arr.id, &owner, None, &owner.path).await?;
            }
        }
        Ok(())
    }

    fn delivered(&self, instance: Uuid, error: Option<String>) {
        if let Some(k) = self.lock().get_mut(&instance) {
            k.delivery_at_ms = Some(now_ms());
            k.delivery_error = error;
        }
    }

    /// Applies one delivery of `arr`.
    ///
    /// An event takes a file at once only when its id and its path both fit our record. An Arr
    /// with a new or restored database numbers its files anew, events get lost, and paths are
    /// used again, so either alone can be another file. For an Arr with torrents the library
    /// link decides about a record at that path which has no id. In every other case, and while
    /// no link can be seen or read, nothing is let go: the daily look decides, see
    /// [`Discovery::reconcile`]. A folder the Arr deleted with its files is the exception, as it
    /// names no file.
    pub(super) async fn apply(&self, db: &Db, arr: &Arr, body: &[u8]) -> Result<(), Failure> {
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
                    if let Some(job) = downloads::job_of(db, arr.id, &id, None).await? {
                        let adoption = self
                            .adopt_pointers(arr, &files, Some(job), &replaced)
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
        // An Arr without torrents keeps the rules of the releases before them.
        let protects = self.protects(db, arr).await?;
        let links = self.links(db).await;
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
                    self.supersede(arr, &replaced, media.as_ref(), false, &links)
                        .await?;
                } else {
                    let _writing = db.write_permit().await;
                    release_files(db, arr, replaced).await?;
                }
                if let (Some(job), Some(download)) = (job, &download_id) {
                    self.adopt(arr, job, download, files, media.as_ref(), &links)
                        .await?;
                }
                if protects && let Some(media) = &media {
                    // The import counts whatever this finds.
                    self.settle_now(arr, media, &links).await;
                }
            }
            // The import that replaces it is still to come.
            Event::Deleted {
                files,
                reason: DeleteReason::Upgrade,
                media,
            } if protects => {
                self.supersede(arr, &files, media.as_ref(), media.is_some(), &links)
                    .await?;
            }
            // A delete by hand, or our own repair's: that one held its item before it asked.
            Event::Deleted { files, .. } if protects => {
                for file in &files {
                    self.release(arr, file, &links).await?;
                }
            }
            Event::Deleted { files, .. } => {
                let _writing = db.write_permit().await;
                release_files(db, arr, files).await?;
            }
            Event::Reassigned { files, within } => {
                let mut cleared = false;
                for file in &files {
                    if let Some(id) = file.id {
                        let _writing = db.write_permit().await;
                        cleared |= db.clear_owner_file(arr.id, id).await?;
                    }
                }
                // Without a series or movie, daily reconciliation follows the new ids.
                if let Some(media) = within.filter(|_| cleared) {
                    locked(&self.rebinds).insert((arr.id, media), Instant::now() + REASSIGN_SETTLE);
                }
            }
            Event::FolderDeleted(folder) => {
                if protects {
                    self.drop_holds_under(db, arr, &folder).await?;
                }
                let _writing = db.write_permit().await;
                release(db, arr, OwnedFile::Under(folder)).await?;
            }
            Event::Reconcile => self.request_reconcile(arr.id),
            Event::Renamed(moves) => {
                // An owner whose id a reassignment cleared moves without taking the id;
                // the rebind lookup or daily reconciliation checks the import history first.
                for (file, previous) in moves {
                    if protects {
                        self.renamed(arr, &file, &previous, &links).await?;
                        continue;
                    }
                    let _writing = db.write_permit().await;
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
        arr: &Arr,
        job: JobId,
        download: &str,
        files: Vec<File>,
        media: Option<&Media>,
        links: &Links<'_>,
    ) -> Result<(), Failure> {
        let db = links.db;
        let Some(dir) = db.job_dir(job).await? else {
            return Ok(());
        };
        // The media ids belong to the whole delivery; with several files none can be
        // said to replace them all.
        let media = media.filter(|_| files.len() == 1).cloned();
        let torrent = db.torrent_job(job).await?;
        let storage = match &torrent {
            Some(torrent) => torrent.storage.clone(),
            None => db.history_entry(job).await?.and_then(|h| h.storage),
        };
        let download = match &torrent {
            Some(_) => download.to_owned(),
            None => job.to_string(),
        };
        let mut history = None;
        for file in files {
            if file.source.is_none() && history.is_none() {
                history = Some(arr::imports(&self.http, arr, &download).await?);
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
            let Some(item) = item else { continue };
            let mut import = Unproved {
                torrent: torrent.is_some(),
                media: media.clone(),
                ..Unproved::new(job, download.clone(), file)
            };
            if torrent.is_some() {
                let proof = self.proved(arr, job, item.id, &import.file, links).await?;
                // Whatever an earlier event left open, this one is about the file now.
                locked(&self.unproved).remove(&(arr.id, item.id));
                match proof {
                    Proof::Current(id, path) => {
                        (import.file.id, import.file.path) = (Some(id), path);
                    }
                    Proof::Stale => continue,
                    Proof::Later(why) => {
                        self.prove_later(arr, item.id, import, why);
                        continue;
                    }
                }
            }
            self.own(db, arr, item.id, &import).await?;
        }
        Ok(())
    }

    /// Whether `arr` holds hosted `item` of its `job` as `file` now, and the library entry,
    /// where it can be seen from here, leads to it.
    pub(super) async fn proved(
        &self,
        arr: &Arr,
        job: JobId,
        item: ItemId,
        file: &File,
        links: &Links<'_>,
    ) -> Result<Proof, Failure> {
        let db = links.db;
        let of_job = db.torrent_file(item).await?.is_some_and(|f| f.job == job);
        let job = db.torrent_job(job).await?;
        if !of_job || job.is_none_or(|job| job.arr_instance != Some(arr.id)) {
            return Ok(Proof::Stale);
        }
        // Nothing to ask the Arr for. The daily look finds the file by its path.
        let Some(id) = file.id else {
            return Ok(Proof::Stale);
        };
        // An Arr whose files cannot be asked for one by one is taken at its word.
        let path = match protect::kind(arr) {
            Some(kind) => arr_library::file_path(&self.http, arr, kind, id).await?,
            None => Some(file.path.clone()),
        };
        let Some(path) = path else {
            return Ok(Proof::Stale);
        };
        Ok(match links.at(&path).await? {
            Pointer::Unmapped => Proof::Current(id, path),
            Pointer::Leads(there) if there == item => Proof::Current(id, path),
            Pointer::Leads(_) | Pointer::Foreign => {
                Proof::Later("the library file does not lead to it")
            }
            Pointer::Unreadable => Proof::Later("the library file cannot be read"),
        })
    }
}

/// What one step for an instance did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Applied,
    /// No delivery is left.
    Idle,
    /// Its oldest delivery has to be tried again.
    Failed,
}

/// Whether an Arr really holds a hosted file it says it imported.
pub(super) enum Proof {
    /// It does, as this library file at this path.
    Current(i64, String),
    /// It no longer does, or the file is not of that job.
    Stale,
    /// It cannot be told now, for this reason, see [`Discovery::prove_later`].
    Later(&'static str),
}

/// An import that has to be confirmed before it counts.
#[derive(Clone)]
pub(super) struct Unproved {
    job: JobId,
    /// Whether that is a torrent job.
    torrent: bool,
    /// The id the Arr knows the job by.
    download: String,
    /// The library file as the Arr named it.
    file: File,
    /// What it is for, where the event was about this file alone.
    media: Option<Media>,
    /// When to look again, and how long the wait before that is.
    at: Instant,
    pause: Duration,
}

impl Unproved {
    pub(super) fn new(job: JobId, download: String, file: File) -> Self {
        Self {
            job,
            torrent: true,
            download,
            file,
            media: None,
            at: Instant::now() + PROVE_MIN,
            pause: PROVE_MIN,
        }
    }

    #[cfg(test)]
    pub(super) fn due_now(&mut self) {
        self.at = Instant::now();
    }

    #[cfg(test)]
    pub(super) const fn pause(&self) -> Duration {
        self.pause
    }
}

/// How long an instance waits after a failure: longer each time, from the start once one of
/// its deliveries was `applied` since.
fn pause_after(previous: Option<Duration>, applied: bool) -> Duration {
    let doubled = previous
        .filter(|_| !applied)
        .map_or(Duration::ZERO, |p| p * 2);
    doubled.clamp(RETRY_MIN, RETRY_MAX)
}

fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Forgets `arr`'s files matching `which` and deletes the items nobody owns anymore.
async fn release(db: &Db, arr: &Arr, which: OwnedFile) -> Result<(), Failure> {
    for item in db.forget_owners(arr.id, &which).await? {
        if db.delete_unowned(item).await? {
            tracing::info!(arr = %arr.name, item = %item, "deleted a file its Arr deleted");
        }
    }
    Ok(())
}

/// Releases `files`, which `arr` deleted or replaced. A file goes only when its id and path
/// both fit what we recorded, so one without an id never does. Daily reconciliation decides
/// about the others.
async fn release_files(db: &Db, arr: &Arr, files: Vec<File>) -> Result<(), Failure> {
    for File { id, path, .. } in files {
        if let Some(id) = id {
            release(db, arr, OwnedFile::File { id, path }).await?;
        }
    }
    Ok(())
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
        // The SAB API also answers below `/sabnzbd`.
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
    fn a_pause_grows_until_something_was_applied() {
        let mut pause = None;
        let mut fail = |applied| {
            pause = Some(pause_after(pause, applied));
            pause.unwrap().as_secs() / 60
        };
        assert_eq!([(); 6].map(|()| fail(false)), [1, 2, 4, 8, 15, 15]);
        assert_eq!((fail(true), fail(false)), (1, 2));
    }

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
mod reused_ids;
#[cfg(test)]
mod sportarr;
