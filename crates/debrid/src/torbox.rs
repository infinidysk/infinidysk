//! `TorBox`, from <https://api.torbox.app/openapi.json>.

use std::time::Duration;

use infinidysk_core::InfoHash;
use infinidysk_core::torrent::Source;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::multipart::{Form, Part};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Number, Value};

use crate::api::{Answer, Api, Rates, count, unix};
use crate::error::{Error, explanation};
use crate::gate::Limits;
use crate::listing::{Entries, Listed, whole};
use crate::net::Fault;
use crate::remote::{
    FileRef, FileState, Lookup, Profile, Remote, RemoteFile, RemoteId, RemoteState, Says,
    split_path,
};

pub(crate) const ORIGIN: &str = "https://api.torbox.app/";
/// The documented limit is 300 calls a minute for one token. This starts at most 280.
pub(crate) const RATES: Rates = Rates {
    total: Limits {
        concurrent: 4,
        every: Duration::from_millis(250),
        burst: 40,
    },
    path: Limits::rate(Duration::from_millis(250), 40),
    links: ("requestdl", Limits::rate(Duration::from_millis(250), 40)),
    // In August 2026 about 100 new links in 5 minutes led to 5 minutes of nothing.
    careful: Limits::rate(Duration::from_secs(5), 40),
};
/// The most items a list returns by default.
const LIST: u64 = 1000;
/// Prefix of our id for a torrent that waits in the service's own queue. It has no item
/// yet, so the id carries the info hash that will find it.
pub(crate) const QUEUED: &str = "queued:";

/// The shape of every answer.
#[derive(Deserialize)]
struct Envelope {
    success: bool,
    #[serde(default, deserialize_with = "text")]
    error: Option<String>,
    #[serde(default, deserialize_with = "text")]
    detail: Option<String>,
    #[serde(default)]
    data: Value,
}

/// Anything else than text, such as `false`, says nothing.
fn text<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(value)? {
        Value::String(text) => Some(text),
        _ => None,
    })
}

/// The data about one thing: itself, or a list with just it.
#[derive(Deserialize)]
#[serde(untagged)]
enum One<T> {
    Itself(T),
    List([T; 1]),
}

/// Sends `request`, which counts for `path`. `None` is the documented answer for "worked,
/// but there is nothing".
async fn call<T: DeserializeOwned>(
    api: Api<'_>,
    path: &'static str,
    request: RequestBuilder,
) -> Result<Option<T>, Error> {
    settled(api, &api.send(path, request).await?)
}

fn settled<T: DeserializeOwned>(api: Api<'_>, answer: &Answer) -> Result<Option<T>, Error> {
    match answer.json::<Envelope>() {
        Some(e) if e.success && answer.status.is_success() && e.error.is_none() => {
            api.line.verified();
            serde_json::from_value(e.data)
                .map(Some)
                .map_err(|_| Error::Malformed("data that does not match its documentation"))
        }
        Some(e)
            if e.success
                && answer.status == StatusCode::NOT_FOUND
                && e.error.as_deref() == Some("ITEM_NOT_FOUND")
                && is_empty(&e.data) =>
        {
            api.line.verified();
            Ok(None)
        }
        Some(e) => Err(refusal(api, answer, &e)),
        None if answer.status == StatusCode::TOO_MANY_REQUESTS => Err(api.throttled(answer)),
        None => Err(answer.unexplained()),
    }
}

/// Whether an answer holds no data. A real one was seen with an empty object.
fn is_empty(data: &Value) -> bool {
    match data {
        Value::Null => true,
        Value::Object(fields) => fields.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// The error behind a documented error name. The status says less: errors of the user can
/// come with 500.
fn refusal(api: Api<'_>, answer: &Answer, envelope: &Envelope) -> Error {
    let detail = envelope.detail.as_deref().unwrap_or_default();
    let say = |otherwise: &str| {
        explanation(detail, api.line.token()).unwrap_or_else(|| otherwise.to_owned())
    };
    match envelope.error.as_deref().unwrap_or_default() {
        "NO_AUTH" | "BAD_TOKEN" => Error::Unauthorized,
        "AUTH_ERROR" => api.line.unverified(),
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
        "RATE_LIMIT_EXCEEDED" => api.throttled(answer),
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
        _ if answer.status == StatusCode::TOO_MANY_REQUESTS => api.throttled(answer),
        _ => answer.unexplained(),
    }
}

/// A GET with the token in its header. The last part of `path` names what it counts for.
async fn ask<T: DeserializeOwned>(
    api: Api<'_>,
    path: &'static str,
    query: &[(&str, &str)],
) -> Result<Option<T>, Error> {
    let request = api.request(Method::GET, path)?.query(query);
    call(api, path, request).await
}

#[derive(Deserialize)]
struct User {
    id: u64,
    plan: Option<u64>,
    premium_expires_at: Option<String>,
    cooldown_until: Option<String>,
}

pub(crate) async fn profile(api: Api<'_>) -> Result<Profile, Error> {
    let user: User = ask(api, "v1/api/user/me", &[])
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
    alternative_hashes: Option<Vec<String>>,
    name: Option<String>,
    size: Option<Number>,
    progress: Option<Number>,
    download_speed: Option<Number>,
    seeds: Option<Number>,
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
fn remote(api: Api<'_>, item: Item) -> Option<Remote> {
    let hash = item.hash.as_deref()?.parse().ok()?;
    let mut state = state(&item, api.line.token());
    let files = item.files.unwrap_or_default();
    if state == RemoteState::Complete && !files.is_empty() && files.iter().all(|f| f.zipped) {
        state = RemoteState::Failed(
            "TorBox packed this torrent into an archive, which cannot be played.".to_owned(),
        );
    }
    let others = item.alternative_hashes.unwrap_or_default();
    Some(Remote {
        id: item.id.to_string().into(),
        hash,
        other_hashes: others.iter().filter_map(|h| h.parse().ok()).collect(),
        name: item.name.unwrap_or_default(),
        state,
        files: files
            .into_iter()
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

/// The two flags decide whether an item is ready. Its word is no help there: finished items
/// are called "stalled" too. An item can be finished for a while before its files are
/// present, and its progress can go back in that time.
fn state(item: &Item, token: &str) -> RemoteState {
    let finished = item.download_finished == Some(true);
    let text = item.download_state.as_deref().unwrap_or_default();
    match (text.to_ascii_lowercase().as_str(), finished) {
        (_, true) if item.download_present == Some(true) => return RemoteState::Complete,
        ("expired" | "reported missing", true) => return RemoteState::Expired,
        ("metadl" | "checking" | "checkingresumedata", false) => return RemoteState::Resolving,
        // An upload to the service's own storage can fail after the download. The two other
        // words also show for a moment at a good one.
        (word, finished)
            if word.starts_with("failed")
                || !finished && matches!(word, "error" | "missingfiles") =>
        {
            return RemoteState::Failed(explanation(text, token).map_or_else(
                || "TorBox could not fetch the torrent.".to_owned(),
                |state| format!("TorBox reports \"{state}\"."),
            ));
        }
        _ => {}
    }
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

/// The number a service id stands for.
fn number(id: &str) -> Result<u64, Error> {
    id.parse()
        .map_err(|_| Error::Malformed("an id that is no TorBox id"))
}

pub(crate) async fn lookup(api: Api<'_>, id: &RemoteId) -> Result<Lookup, Error> {
    if let Some(hash) = id.as_str().strip_prefix(QUEUED) {
        let hash = hash
            .parse()
            .map_err(|_| Error::Malformed("an id that is no TorBox id"))?;
        return started(api, hash).await;
    }
    let number = number(id.as_str())?.to_string();
    let query = [("id", number.as_str()), ("bypass_cache", "true")];
    let item = ask::<One<Item>>(api, "v1/api/torrents/myitem", &query).await?;
    let Some(One::Itself(item) | One::List([item])) = item else {
        return api.line.unknown(id);
    };
    if item.id.to_string() != number {
        return Err(Error::Malformed("another item than the requested one"));
    }
    remote(api, item)
        .ok_or(Error::Malformed("an item without an info hash"))?
        .with_distinct_files()
        .map(Lookup::Found)
}

/// What became of a torrent that waited in the service's queue. Leaving the queue without
/// an item proves nothing, so this is never [`Lookup::Gone`].
async fn started(api: Api<'_>, hash: InfoHash) -> Result<Lookup, Error> {
    let mut found = Box::pin(find(api, hash)).await?;
    // Beside anything else, an item that ended is from an earlier try.
    let ended = |r: &Remote| matches!(r.state, RemoteState::Expired | RemoteState::Failed(_));
    if !found.iter().all(ended) {
        found.retain(|r| !ended(r));
    }
    // An item goes before a queue entry of the same torrent.
    let (waiting, mut items): (Vec<_>, Vec<_>) = found.into_iter().partition(|r| r.id.is_queued());
    if items.len() > 1 {
        return Err(Error::unavailable(
            "TorBox lists several items for the torrent that waited in its queue",
        ));
    }
    let found = items.pop().or_else(|| waiting.into_iter().next());
    found.map(Lookup::Found).ok_or_else(|| {
        Error::unavailable("TorBox has not listed the torrent since it left its queue")
    })
}

/// Items `offset..` of the list, at most `limit`.
pub(crate) async fn list(
    api: Api<'_>,
    offset: u64,
    limit: u64,
    files: bool,
) -> Result<Entries, Error> {
    let (offset, limit) = (offset.to_string(), limit.to_string());
    let query = [
        ("offset", offset.as_str()),
        ("limit", &limit),
        ("files", if files { "true" } else { "false" }),
        // Without this the list can be 10 minutes old.
        ("bypass_cache", "true"),
    ];
    let items: Option<Vec<Item>> = ask(api, "v1/api/torrents/mylist", &query).await?;
    let items = items.unwrap_or_default().into_iter();
    let listed = items.map(|item| Listed {
        id: item.id.to_string(),
        remote: remote(api, item),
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
async fn queue(api: Api<'_>, offset: u64, limit: u64) -> Result<Entries, Error> {
    let (offset, limit) = (offset.to_string(), limit.to_string());
    let query = [
        ("type", "torrent"),
        ("offset", &offset),
        ("limit", &limit),
        ("bypass_cache", "true"),
    ];
    let waiting: Option<Vec<Waiting>> = ask(api, "v1/api/queued/getqueued", &query).await?;
    let entries = waiting.unwrap_or_default().into_iter();
    let listed = entries.map(|entry| Listed {
        id: entry.id.to_string(),
        remote: entry.hash.and_then(|h| h.parse().ok()).map(|hash| Remote {
            id: queued(hash),
            hash,
            other_hashes: Vec::new(),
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

/// Whether `hash` waits in the service's own queue.
async fn is_queued(api: Api<'_>, hash: InfoHash) -> Result<bool, Error> {
    let waiting = whole(LIST, |at, limit| Box::pin(queue(api, at, limit))).await?;
    Ok(waiting
        .iter()
        .any(|e| e.remote.as_ref().is_some_and(|r| r.hash == hash)))
}

/// Everything the account holds of `hash`, with details.
pub(crate) async fn find(api: Api<'_>, hash: InfoHash) -> Result<Vec<Remote>, Error> {
    // The queue goes first: a torrent that starts in between is then in the list.
    let waiting = whole(LIST, |at, limit| Box::pin(queue(api, at, limit))).await?;
    let listed = whole(LIST, |at, limit| Box::pin(list(api, at, limit, false))).await?;
    let mut found = Vec::new();
    for entry in listed.into_iter().filter_map(|l| l.remote) {
        if entry.is(hash)
            && let Lookup::Found(remote) = Box::pin(lookup(api, &entry.id)).await?
            && remote.is(hash)
        {
            found.push(remote);
        }
    }
    let mut waiting = waiting.into_iter().filter_map(|l| l.remote);
    found.extend(waiting.find(|r| r.hash == hash));
    Ok(found)
}

/// Whether the service holds `hash` ready. A miss here saves a strict add, which would
/// spend one of the 60 uncached adds an hour. The answer can name another hash than ours.
async fn is_cached(api: Api<'_>, hash: InfoHash) -> Result<bool, Error> {
    let hash = hash.to_string();
    let query = [("hash", hash.as_str()), ("format", "list")];
    let held: Option<Value> = ask(api, "v1/api/torrents/checkcached", &query).await?;
    match held.unwrap_or_default() {
        Value::Null => Ok(false),
        Value::Array(held) => Ok(!held.is_empty()),
        Value::Object(held) => Ok(!held.is_empty()),
        _ => Err(Error::Malformed("a cache answer that is no list")),
    }
}

#[derive(Deserialize)]
struct Created {
    hash: Option<String>,
    #[serde(alias = "id")]
    torrent_id: Option<u64>,
    queued_id: Option<u64>,
}

pub(crate) async fn add(api: Api<'_>, source: &Source, downloads: bool) -> Result<RemoteId, Error> {
    let hash = source.magnet().hash;
    if !downloads && !is_cached(api, hash).await? {
        return Err(Error::NotCached);
    }
    // 3 asks for no seeding. `as_queued` is never sent: it would skip the cache condition.
    let mut form = Form::new().text("seed", "3").text("allow_zip", "false");
    if !downloads {
        form = form.text("add_only_if_cached", "true");
    }
    form = match source.torrent() {
        Some(torrent) => {
            // A file without a type is an invalid one to `TorBox`.
            let kind = HeaderValue::from_static("application/x-bittorrent");
            let file = Part::bytes(torrent.to_vec())
                .file_name("upload.torrent")
                .headers(HeaderMap::from_iter([(CONTENT_TYPE, kind)]));
            form.part("file", file)
        }
        None => form.text("magnet", source.magnet().to_uri()),
    };
    let path = "v1/api/torrents/createtorrent";
    let request = api.request(Method::POST, path)?.multipart(form);
    // Only an add that may download counts toward the 60 an hour, so a pause for those does
    // not hold the others.
    let gate = if downloads {
        path
    } else {
        "createtorrent, cached only"
    };
    let created = match call(api, gate, request).await {
        Ok(Some(One::Itself(created) | One::List([created]))) => created,
        Ok(None) => return Err(Error::Malformed("an add without a result")),
        Err(Error::Plan(why)) => {
            // The same name covers one torrent and the whole account. A listing tells which:
            // it fails with the same error when the plan has no API access.
            list(api, 0, 1, false).await?;
            return Err(Error::Refused(why));
        }
        Err(Error::NotCached) if downloads => {
            return Err(Error::unavailable("TorBox did not take the torrent"));
        }
        // The same name says that its queue is full and that the torrent is in it already.
        Err(Error::Busy) if downloads && is_queued(api, hash).await? => return Ok(queued(hash)),
        Err(error) => return Err(error),
    };
    made(created, hash, downloads)
}

/// The id of what an add of `hash` made.
fn made(created: Created, hash: InfoHash, downloads: bool) -> Result<RemoteId, Error> {
    // The answer names the torrent we sent, even where the item then shows another hash.
    match created.hash.and_then(|h| h.parse::<InfoHash>().ok()) {
        Some(named) if named == hash => {}
        Some(_) => {
            return Err(Error::Refused(
                "TorBox holds these files under another torrent, which infinidysk cannot use yet."
                    .to_owned(),
            ));
        }
        None => return Err(Error::Malformed("an add of another torrent")),
    }
    match (created.torrent_id, created.queued_id) {
        (Some(id), _) => Ok(id.to_string().into()),
        (None, Some(_)) if downloads => Ok(queued(hash)),
        (None, Some(_)) => Err(Error::Malformed("a cached-only add that was queued")),
        (None, None) => Err(Error::Malformed("an add without an id")),
    }
}

/// What the item says about each of `files`, all of the item `id`. Its detail is all that
/// `TorBox` offers for them.
pub(crate) async fn check(
    api: Api<'_>,
    id: &RemoteId,
    files: &[FileRef],
) -> Result<Vec<Option<Says>>, Error> {
    let answer = lookup(api, id).await?;
    let says = files.iter().map(|file| match &answer {
        Lookup::Gone => Some(Ok(FileState::Missing)),
        Lookup::Found(remote) => Some(file.listed(remote)),
    });
    Ok(says.collect())
}

/// A new delivery link for `file`, once a lookup proves it to be the bound one.
pub(crate) async fn link(api: Api<'_>, file: &FileRef) -> Result<Url, Fault> {
    let (item, id) = (number(file.remote.as_str())?, number(file.file.as_str())?);
    // Only this endpoint takes the token in the query. The client follows no redirect and
    // no error repeats a URL, so it stays between us and the service.
    let request = api.plain(Method::GET, "v1/api/torrents/requestdl").query(&[
        ("token", api.line.token()),
        ("torrent_id", &item.to_string()),
        ("file_id", &id.to_string()),
        ("redirect", "false"),
    ]);
    // Together, as a player may wait. The lookup decides first: it alone knows the item, and
    // if it fails, nobody waits for a link any more.
    let binding = async {
        match lookup(api, &file.remote).await? {
            Lookup::Found(remote) => file.confirm_for_link(&remote),
            Lookup::Gone => Err(Error::Gone.into()),
        }
    };
    let link = async { Ok(call::<String>(api, RATES.links.0, request).await) };
    let ((), link) = tokio::try_join!(binding, link)?;
    let link = match link {
        // The lookup just saw the finished files, so this is not about the torrent.
        Err(Error::NotCached) => {
            return Err(Error::unavailable("TorBox has no link for the file").into());
        }
        link => link?,
    };
    link.and_then(|link| link.parse().ok())
        .ok_or(Fault::Other(Error::Malformed("no file link")))
}

#[cfg(test)]
mod tests {
    use reqwest::header::RETRY_AFTER;
    use serde_json::json;

    use super::*;
    use crate::api::tests::line;
    use crate::gate::{Class, Urgency};

    /// An item as the service sends it, with some fields changed.
    fn item(changes: &Value) -> Item {
        let mut item = json!({
            "id": 7,
            "hash": "0123456789abcdef0123456789abcdef01234567",
            "name": "pack",
            "size": 1000,
            "progress": 1,
            "download_state": "cached",
            "download_present": true,
            "download_finished": true,
            "files": [{ "id": 1, "name": "pack/a.mkv", "size": 1000 }],
        });
        for (key, value) in changes.as_object().unwrap() {
            item[key] = value.clone();
        }
        serde_json::from_value(item).unwrap()
    }

    #[test]
    fn two_flags_decide_what_an_item_is_and_not_its_word() {
        let state = |changes: Value| state(&item(&changes), "placeholder-token");
        let unfinished = |word: &str| {
            state(json!({
                "download_state": word, "download_present": false, "download_finished": false,
                "progress": 0.5, "size": -1,
            }))
        };
        let absent = |word: &str| {
            state(json!({
                "download_state": word, "download_present": false, "active": false,
            }))
        };
        for word in ["cached", "completed", "stalled (no seeds)", "expired"] {
            assert_eq!(
                state(json!({ "download_state": word })),
                RemoteState::Complete
            );
        }
        for word in ["expired", "reported missing", "Expired"] {
            assert_eq!(absent(word), RemoteState::Expired, "{word}");
        }
        // For some seconds a good download is finished and not there.
        for word in ["completed", "uploading", "cached", "error"] {
            assert!(
                matches!(absent(word), RemoteState::Downloading { .. }),
                "{word}"
            );
        }
        for word in ["metaDL", "checking", "checkingResumeData"] {
            assert_eq!(unfinished(word), RemoteState::Resolving, "{word}");
        }
        for word in ["stalledDL", "processing", "a new word"] {
            let state = unfinished(word);
            assert!(
                matches!(state, RemoteState::Downloading { total: 0, .. }),
                "{word}"
            );
        }
        assert!(matches!(
            absent("failed (uploading)"),
            RemoteState::Failed(_)
        ));
        let RemoteState::Failed(why) = unfinished("failed (placeholder-token)") else {
            panic!("not failed");
        };
        assert!(!why.contains("placeholder"), "{why}");
    }

    /// Shapes others recorded, with invented values.
    #[test]
    fn recorded_answers_are_understood() {
        let (line, urgency) = (line(), Urgency::call(Class::Health));
        let api = Api {
            line: &line,
            urgency: &urgency,
            always: false,
        };
        let read = |status, body: Value| {
            settled::<Value>(api, &Answer::recorded(status, "", &body.to_string()))
        };
        let good = json!({ "success": true, "error": false, "detail": 7, "data": [1] });
        assert_eq!(read(200, good), Ok(Some(json!([1]))));
        let none = |data| {
            let detail = "No torrents found for this user.";
            json!({ "success": true, "error": "ITEM_NOT_FOUND", "detail": detail, "data": data })
        };
        assert_eq!(read(404, none(json!({}))), Ok(None));
        let odd = read(404, none(json!({ "id": 7 })));
        assert!(matches!(odd, Err(Error::Unavailable(_))), "{odd:?}");

        // A lookup by id, as a list of one.
        let one =
            |count| serde_json::from_value::<One<Item>>(vec![json!({ "id": 7 }); count].into());
        assert!(matches!(one(1), Ok(One::List([Item { id: 7, .. }]))));
        assert!(one(2).is_err());

        // An add that names an equivalent torrent.
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let add = |named: &str| {
            let data = json!({ "torrent_id": 7, "hash": named });
            made(
                serde_json::from_value(data).unwrap(),
                hash.parse().unwrap(),
                true,
            )
        };
        assert_eq!(add(hash), Ok("7".to_owned().into()));
        let other = add(&hash.replace('0', "f"));
        assert!(matches!(other, Err(Error::Refused(_))), "{other:?}");
    }

    #[test]
    fn new_links_get_a_careful_limit_after_a_long_pause() {
        let (line, urgency) = (line(), Urgency::call(Class::Health));
        let api = Api {
            line: &line,
            urgency: &urgency,
            always: false,
        };
        let path = RATES.links.0;
        let throttled = |seconds: u64| {
            let mut answer = Answer::recorded(429, path, "");
            answer.headers.insert(RETRY_AFTER, seconds.into());
            api.throttled(&answer);
            line.gate(path).limits.every
        };
        assert_eq!(throttled(29), RATES.links.1.every);
        assert!(line.gate(path).is_paused());
        for seconds in [300, 29] {
            assert_eq!(throttled(seconds), RATES.careful.every, "for good");
        }
    }

    #[test]
    fn nothing_comes_in_three_shapes() {
        assert!([json!(null), json!({}), json!([])].iter().all(is_empty));
        assert!(
            ![json!({ "id": 7 }), json!([7]), json!(0)]
                .iter()
                .any(is_empty)
        );
    }

    #[test]
    fn adds_answer_in_several_shapes() {
        let read = |data: Value| {
            serde_json::from_value(data).map(|outcome| match outcome {
                One::<Created>::Itself(created) | One::List([created]) => {
                    (created.torrent_id, created.queued_id)
                }
            })
        };
        for (data, ids) in [
            (
                json!({ "torrent_id": 1, "hash": "a", "details": null }),
                (Some(1), None),
            ),
            (json!([{ "id": 2, "hash": "a" }]), (Some(2), None)),
            (
                json!({ "queued_id": 3, "hash": "a", "name": "b" }),
                (None, Some(3)),
            ),
        ] {
            assert_eq!(read(data).unwrap(), ids);
        }
        assert!(read(json!([])).is_err());
    }
}
