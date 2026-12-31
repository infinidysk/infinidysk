//! `TorBox`, from <https://api.torbox.app/openapi.json>.

use std::time::Duration;

use infinidysk_core::InfoHash;
use infinidysk_core::torrent::Source;
use reqwest::multipart::{Form, Part};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Number, Value};

use crate::api::{Answer, Api, count, unix};
use crate::error::{Error, explanation};
use crate::gate::{Limits, Urgency};
use crate::listing::{Entries, Listed, whole};
use crate::net::retry_after;
use crate::remote::{
    FileRef, FileState, Lookup, Profile, Remote, RemoteFile, RemoteId, RemoteState, split_path,
};

pub(crate) const ORIGIN: &str = "https://api.torbox.app/";
/// The documented limit is 300 calls a minute. This starts at most 280.
pub(crate) const LIMITS: Limits = Limits {
    concurrent: 4,
    every: Duration::from_millis(250),
    burst: 40,
};
/// The most items a list returns by default.
const LIST: u64 = 1000;
/// Prefix of our id for a torrent that waits in the service's own queue. It has no item
/// yet, so the id carries the info hash that will find it.
const QUEUED: &str = "queued:";
/// Pause after a "too many requests" that does not say how long.
const PAUSE: Duration = Duration::from_mins(1);

/// The shape of every answer.
#[derive(Deserialize)]
struct Envelope {
    success: bool,
    error: Option<String>,
    detail: Option<String>,
    #[serde(default)]
    data: Value,
}

/// Sends `request`. `None` is the documented answer for "worked, but there is nothing".
async fn call<T: DeserializeOwned>(
    api: &Api,
    urgency: &Urgency,
    request: RequestBuilder,
) -> Result<Option<T>, Error> {
    let answer = api.send(urgency, request).await?;
    let error = match answer.json::<Envelope>() {
        Some(e) if e.success && answer.status.is_success() && e.error.is_none() => {
            return serde_json::from_value(e.data)
                .map(Some)
                .map_err(|_| Error::Malformed("data that does not match its documentation"));
        }
        Some(e)
            if e.success
                && answer.status == StatusCode::NOT_FOUND
                && e.error.as_deref() == Some("ITEM_NOT_FOUND")
                && e.data.is_null() =>
        {
            return Ok(None);
        }
        Some(e) => refusal(api, &answer, &e),
        None if answer.status == StatusCode::TOO_MANY_REQUESTS => throttled(&answer),
        None => answer.unexplained(),
    };
    Err(error)
}

fn throttled(answer: &Answer) -> Error {
    Error::Throttled {
        after: retry_after(&answer.headers).unwrap_or(PAUSE),
    }
}

/// The error behind a documented error name.
fn refusal(api: &Api, answer: &Answer, envelope: &Envelope) -> Error {
    let detail = envelope.detail.as_deref().unwrap_or_default();
    let say =
        |otherwise: &str| explanation(detail, api.token()).unwrap_or_else(|| otherwise.to_owned());
    match envelope.error.as_deref().unwrap_or_default() {
        "NO_AUTH" | "BAD_TOKEN" | "AUTH_ERROR" => Error::Unauthorized,
        "PLAN_RESTRICTED_FEATURE" | "UPGRADE_REQUIRED" | "VENDOR_DISABLED" => {
            Error::Plan(say("The TorBox plan does not allow this."))
        }
        "ITEM_NOT_ALLOWED"
        | "DOWNLOAD_TOO_LARGE"
        | "BOZO_TORRENT"
        | "BOZO_FILE"
        | "TOO_MUCH_DATA"
        | "BAD_REQUEST"
        | "MISSING_REQUIRED_OPTION"
        | "MISSING_DATA"
        | "INVALID_OPTION"
        | "INVALID_HASH"
        | "TOO_MANY_OPTIONS"
        | "URL_NOT_ALLOWED"
        | "VALIDATION_ERROR" => Error::Refused(say("TorBox refused the request.")),
        // Both documented uses mean "later": the queue is full, or it holds this torrent.
        "ACTIVE_LIMIT" | "DIFF_ISSUE" => Error::Busy,
        "MONTHLY_LIMIT"
        | "DOWNLOAD_LIMIT_REACHED"
        | "DAILY_BANDWIDTH_LIMIT_EXCEEDED"
        | "AIRLOCK_LIMIT_REACHED" => Error::Quota { until: None },
        "COOLDOWN_LIMIT" => Error::Quota {
            until: unix(envelope.data["cooldown_until"].as_str()),
        },
        "RATE_LIMIT_EXCEEDED" => throttled(answer),
        // A miss for a strict add. Its callers turn it into something else elsewhere.
        "DOWNLOAD_NOT_CACHED" => Error::NotCached,
        // Never proof of absence here: only an item lookup can prove that.
        "ITEM_NOT_FOUND"
        | "NOT_OWNER"
        | "DUPLICATE_ITEM"
        | "DATABASE_ERROR"
        | "UNKNOWN_ERROR"
        | "DOWNLOAD_SERVER_ERROR"
        | "DOWNLOAD_METADATA_ERROR"
        | "STORAGE_ERROR"
        | "REDIRECT_ERROR"
        | "AUTH_UNAVAILABLE"
        | "NO_SERVERS_AVAILABLE_ERROR"
        | "DOWNLOAD_SERVER_OFFLINE"
        | "LINK_OFFLINE"
        | "TEMPORARILY_DISABLED" => Error::Unavailable(say("TorBox is failing.")),
        _ if answer.status == StatusCode::TOO_MANY_REQUESTS => throttled(answer),
        _ => answer.unexplained(),
    }
}

/// [`call`] for everything but adds, whose own hourly limit must not hold back a player.
async fn ask<T: DeserializeOwned>(
    api: &Api,
    urgency: &Urgency,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Option<T>, Error> {
    let request = api.request(Method::GET, path)?.query(query);
    let result = call(api, urgency, request).await;
    if let Err(Error::Throttled { after }) = result {
        api.pause(after);
    }
    result
}

#[derive(Deserialize)]
struct User {
    id: u64,
    plan: Option<u64>,
    premium_expires_at: Option<String>,
    cooldown_until: Option<String>,
}

pub(crate) async fn profile(api: &Api, urgency: &Urgency) -> Result<Profile, Error> {
    let user: User = ask(api, urgency, "v1/api/user/me", &[])
        .await?
        .ok_or(Error::Malformed("no user for the token"))?;
    // Names and size limits from the API's introduction.
    let (plan, max) = match user.plan {
        Some(0) => ("Free", Some(10_737_418_240)),
        Some(1) => ("Essential", Some(214_748_364_800)),
        Some(2) => ("Pro", Some(1_099_511_627_776)),
        Some(3) => ("Standard", Some(214_748_364_800)),
        _ => ("Unknown", None),
    };
    let expires_at = unix(user.premium_expires_at.as_deref());
    let now = jiff::Timestamp::now().as_second();
    Ok(Profile {
        user_id: user.id.to_string(),
        plan: plan.to_owned(),
        paid: user.plan != Some(0) && expires_at.is_none_or(|at| at > now),
        expires_at,
        cooldown_until: unix(user.cooldown_until.as_deref()),
        max_torrent_bytes: max,
    })
}

#[derive(Deserialize)]
struct Item {
    id: u64,
    hash: Option<String>,
    name: Option<String>,
    size: Option<Number>,
    progress: Option<Number>,
    download_speed: Option<Number>,
    seeds: Option<Number>,
    active: Option<bool>,
    download_state: Option<String>,
    download_present: Option<bool>,
    download_finished: Option<bool>,
    created_at: Option<String>,
    files: Option<Vec<ItemFile>>,
}

#[derive(Deserialize)]
struct ItemFile {
    id: u64,
    name: String,
    size: u64,
    #[serde(default)]
    zipped: bool,
}

/// `item`, or `None` when it names no v1 torrent and so cannot be one of ours.
fn remote(item: Item) -> Option<Remote> {
    let hash = item.hash.as_deref()?.parse().ok()?;
    let state = state(&item);
    let files = item.files.unwrap_or_default().into_iter();
    Some(Remote {
        id: item.id.to_string().into(),
        hash,
        name: item.name.unwrap_or_default(),
        state,
        files: files
            // A zipped file is another file than the one in the torrent.
            .filter(|f| !f.zipped)
            .map(|f| RemoteFile {
                id: f.id.to_string().into(),
                path: split_path(&f.name),
                size: f.size,
                selected: true,
            })
            .collect(),
        added_at: unix(item.created_at.as_deref()),
    })
}

fn state(item: &Item) -> RemoteState {
    const FAILED: &str = "TorBox could not fetch the torrent.";
    let finished = item.download_finished == Some(true);
    let text = item.download_state.as_deref().unwrap_or_default();
    let lower = text.to_ascii_lowercase();
    if finished && item.download_present == Some(true) {
        RemoteState::Complete
    } else if lower.starts_with("failed") || matches!(lower.as_str(), "error" | "missingfiles") {
        // The state is one of a few documented words, but only the service knows which.
        RemoteState::Failed(explanation(text, "").map_or_else(
            || FAILED.to_owned(),
            |state| format!("TorBox reports \"{state}\"."),
        ))
    } else if finished && item.active != Some(true) {
        RemoteState::Failed("TorBox no longer holds the finished files.".to_owned())
    } else if matches!(lower.as_str(), "metadl" | "checkingresumedata") {
        RemoteState::Resolving
    } else {
        let total = count(item.size.as_ref());
        // From 0 to 1.
        let progress = item.progress.as_ref().and_then(Number::as_f64);
        let permille = Number::from_f64(progress.unwrap_or(0.0).clamp(0.0, 1.0) * 1000.0);
        RemoteState::Downloading {
            done: total / 1000 * count(permille.as_ref()),
            total,
            speed: count(item.download_speed.as_ref()),
            seeds: u32::try_from(count(item.seeds.as_ref())).unwrap_or(u32::MAX),
        }
    }
}

/// The number a service id stands for.
fn number(id: &str) -> Result<u64, Error> {
    id.parse()
        .map_err(|_| Error::Malformed("an id that is no TorBox id"))
}

pub(crate) async fn lookup(api: &Api, urgency: &Urgency, id: &RemoteId) -> Result<Lookup, Error> {
    if let Some(hash) = id.as_str().strip_prefix(QUEUED) {
        let hash = hash
            .parse()
            .map_err(|_| Error::Malformed("an id that is no TorBox id"))?;
        return started(api, urgency, hash).await;
    }
    let id = number(id.as_str())?.to_string();
    let query = [("id", id.as_str()), ("bypass_cache", "true")];
    let Some(item) = ask::<Item>(api, urgency, "v1/api/torrents/myitem", &query).await? else {
        return Ok(Lookup::Gone);
    };
    if item.id.to_string() != id {
        return Err(Error::Malformed("another item than the requested one"));
    }
    remote(item)
        .map(Lookup::Found)
        .ok_or(Error::Malformed("an item without an info hash"))
}

/// What became of a torrent that waited in the service's queue. Leaving the queue without
/// an item proves nothing, so this is never [`Lookup::Gone`].
async fn started(api: &Api, urgency: &Urgency, hash: InfoHash) -> Result<Lookup, Error> {
    let mut found = Box::pin(find(api, urgency, hash)).await?;
    // An item goes before a queue entry of the same torrent.
    found.sort_by_key(|r| r.id.as_str().starts_with(QUEUED));
    found.into_iter().next().map(Lookup::Found).ok_or_else(|| {
        Error::unavailable("TorBox has not listed the torrent since it left its queue")
    })
}

/// Items `offset..` of the list, at most `limit`.
pub(crate) async fn list(
    api: &Api,
    urgency: &Urgency,
    offset: u64,
    limit: u64,
    files: bool,
) -> Result<Entries, Error> {
    let (offset, limit) = (offset.to_string(), limit.to_string());
    let query = [
        ("offset", offset.as_str()),
        ("limit", &limit),
        ("files", if files { "true" } else { "false" }),
        // A routine page may come from the service's cache, as the documentation asks.
        ("bypass_cache", if files { "false" } else { "true" }),
    ];
    let items: Option<Vec<Item>> = ask(api, urgency, "v1/api/torrents/mylist", &query).await?;
    let items = items.unwrap_or_default().into_iter();
    let listed = items.map(|item| Listed {
        id: item.id.to_string(),
        remote: remote(item),
    });
    Ok((listed.collect(), None))
}

#[derive(Deserialize)]
struct Waiting {
    id: u64,
    hash: Option<String>,
    name: Option<String>,
    created_at: Option<String>,
}

/// Entries `offset..` of the service's own queue.
async fn queue(api: &Api, urgency: &Urgency, offset: u64) -> Result<Entries, Error> {
    let (offset, limit) = (offset.to_string(), LIST.to_string());
    let query = [
        ("type", "torrent"),
        ("offset", &offset),
        ("limit", &limit),
        ("bypass_cache", "true"),
    ];
    let waiting: Option<Vec<Waiting>> =
        ask(api, urgency, "v1/api/queued/getqueued", &query).await?;
    let entries = waiting.unwrap_or_default().into_iter();
    let listed = entries.map(|entry| Listed {
        id: entry.id.to_string(),
        remote: entry.hash.and_then(|h| h.parse().ok()).map(|hash| Remote {
            id: queued(hash),
            hash,
            name: entry.name.unwrap_or_default(),
            state: RemoteState::Resolving,
            files: Vec::new(),
            added_at: unix(entry.created_at.as_deref()),
        }),
    });
    Ok((listed.collect(), None))
}

fn queued(hash: InfoHash) -> RemoteId {
    format!("{QUEUED}{hash}").into()
}

/// Everything the account holds of `hash`, with details.
pub(crate) async fn find(
    api: &Api,
    urgency: &Urgency,
    hash: InfoHash,
) -> Result<Vec<Remote>, Error> {
    // The queue goes first: a torrent that starts in between is then in the list.
    let waiting = whole(LIST, |at| Box::pin(queue(api, urgency, at))).await?;
    let listed = whole(LIST, |at| Box::pin(list(api, urgency, at, LIST, false))).await?;
    let mut found = Vec::new();
    for entry in listed.into_iter().filter_map(|l| l.remote) {
        if entry.hash == hash
            && let Lookup::Found(remote) = Box::pin(lookup(api, urgency, &entry.id)).await?
        {
            found.push(remote);
        }
    }
    let mut waiting = waiting.into_iter().filter_map(|l| l.remote);
    found.extend(waiting.find(|r| r.hash == hash));
    Ok(found)
}

#[derive(Deserialize)]
struct Created {
    hash: Option<String>,
    torrent_id: Option<u64>,
    queued_id: Option<u64>,
}

pub(crate) async fn add(
    api: &Api,
    urgency: &Urgency,
    source: &Source,
    downloads: bool,
) -> Result<RemoteId, Error> {
    // 3 asks for no seeding. `as_queued` is never sent: it would skip the cache condition.
    let mut form = Form::new().text("seed", "3").text("allow_zip", "false");
    if !downloads {
        form = form.text("add_only_if_cached", "true");
    }
    form = match source.torrent() {
        Some(torrent) => form.part(
            "file",
            Part::bytes(torrent.to_vec()).file_name("upload.torrent"),
        ),
        None => form.text("magnet", source.magnet().to_uri()),
    };
    let request = api
        .request(Method::POST, "v1/api/torrents/createtorrent")?
        .multipart(form);
    let hash = source.magnet().hash;
    let created: Created = match call(api, urgency, request).await {
        Ok(created) => created.ok_or(Error::Malformed("an add without a result"))?,
        Err(Error::Plan(why)) => {
            // The same name covers one torrent and the whole account. A listing tells which:
            // it fails with the same error when the plan has no API access.
            list(api, urgency, 0, 1, false).await?;
            return Err(Error::Refused(why));
        }
        Err(Error::NotCached) if downloads => {
            return Err(Error::unavailable("TorBox did not take the torrent"));
        }
        Err(error) => return Err(error),
    };
    if created.hash.and_then(|h| h.parse().ok()) != Some(hash) {
        return Err(Error::Malformed("an add of another torrent"));
    }
    match (created.torrent_id, created.queued_id) {
        (Some(id), _) => Ok(id.to_string().into()),
        (None, Some(_)) if downloads => Ok(queued(hash)),
        (None, Some(_)) => Err(Error::Malformed("a cached-only add that was queued")),
        (None, None) => Err(Error::Malformed("an add without an id")),
    }
}

/// Whether the item still has `file`. The item detail is all that `TorBox` offers for it.
pub(crate) async fn check(
    api: &Api,
    urgency: &Urgency,
    file: &FileRef,
) -> Result<FileState, Error> {
    match lookup(api, urgency, &file.remote).await? {
        Lookup::Gone => Ok(FileState::Missing),
        Lookup::Found(remote) => file.listed(&remote),
    }
}

/// A new delivery link for `file`, which `binding` proves to be the bound one.
pub(crate) async fn link(api: &Api, urgency: &Urgency, file: &FileRef) -> Result<Url, Error> {
    let (item, id) = (number(file.remote.as_str())?, number(file.file.as_str())?);
    // Only this endpoint takes the token in the query. The client follows no redirect and
    // no error repeats a URL, so it stays between us and the service.
    let request = api.plain(Method::GET, "v1/api/torrents/requestdl").query(&[
        ("token", api.token()),
        ("torrent_id", &item.to_string()),
        ("file_id", &id.to_string()),
        ("redirect", "false"),
    ]);
    let link = async {
        let link: Result<Option<String>, _> = call(api, urgency, request).await;
        if let Err(Error::Throttled { after }) = link {
            api.pause(after);
        }
        link
    };
    // Together, as a player may wait. The lookup decides first: it alone knows the item.
    let (binding, link) = tokio::join!(lookup(api, urgency, &file.remote), link);
    match binding? {
        Lookup::Found(remote) => file.confirm(&remote)?,
        Lookup::Gone => return Err(Error::Gone),
    }
    let link = match link {
        // The lookup just saw the finished files, so this is not about the torrent.
        Err(Error::NotCached) => return Err(Error::unavailable("TorBox has no link for the file")),
        link => link?,
    };
    link.and_then(|link| link.parse().ok())
        .ok_or(Error::Malformed("no file link"))
}
