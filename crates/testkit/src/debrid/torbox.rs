//! `TorBox`, from its `OpenAPI` document. Comments say `Documented:` where the document
//! asks for something surprising, and `MODEL:` where it does not say.

use std::time::Duration;

use serde_json::{Value, json};

use super::RepeatAdd;
use super::account::{Account, Item, Phase, RemoteFile, Snapshot, Source, Supply, Waiting};
use super::api::{Api, Ask, Reply, not_modelled};
use super::content::{Pack, media_type, parse_hash, parse_magnet};
use super::faults::Call;

/// Every documented endpoint under `/v1/api/` this simulation answers.
const ROUTES: &[(&str, &[&str], Call)] = &[
    ("user/me", &["GET"], Call::User),
    ("torrents/createtorrent", &["POST"], Call::Add),
    ("torrents/mylist", &["GET"], Call::List),
    ("torrents/myitem", &["GET"], Call::Item),
    ("torrents/checkcached", &["GET", "POST"], Call::Cached),
    ("torrents/requestdl", &["GET"], Call::Link),
    ("torrents/controltorrent", &["POST"], Call::Control),
    ("torrents/getqueued", &["GET"], Call::Queued),
    ("torrents/controlqueued", &["POST"], Call::Queued),
    ("queued/getqueued", &["GET"], Call::Queued),
    ("queued/controlqueued", &["POST"], Call::Queued),
];

/// Documented endpoints next to those, which this simulation does not answer.
const NOT_MODELLED: &[&str] = &[
    "torrents/asynccreatetorrent",
    "torrents/requestdl/batch",
    "torrents/exportdata",
    "torrents/magnettofile",
    "torrents/torrentinfo",
    "torrents/edittorrent",
];

/// Documented groups of endpoints that have nothing to do with torrents.
const GROUPS_NOT_MODELLED: &[&str] = &[
    "assistant",
    "changelogs",
    "downloads",
    "integration",
    "notifications",
    "rss",
    "speedtest",
    "stats",
    "stream",
    "tags",
    "usenet",
    "vendors",
    "webdl",
];

/// Documented `mylist` filters this simulation does not apply.
const FILTERS_NOT_MODELLED: &[&str] = &[
    "airlocked",
    "download_speed",
    "eta",
    "has_magnet",
    "has_tags",
    "peers",
    "private",
    "progress",
    "ratio",
    "seed",
    "seeds",
    "size",
    "tag",
    "tag_match",
    "upload_speed",
];

/// The documented errors of these endpoints with their status and text.
#[rustfmt::skip] // One error per line reads as the table it is.
const ERRORS: &[(&str, u16, &str)] = &[
    ("BAD_REQUEST", 400, "The request could not be read. See data for the reason."),
    ("MISSING_REQUIRED_OPTION", 400, "You must provide either a file or magnet link."),
    ("INVALID_OPTION", 400, "The provided option is invalid."),
    ("TOO_MANY_OPTIONS", 400, "You must provide either a file or magnet link, not both."),
    ("TOO_MUCH_DATA", 400, "Torrent file is too large. Please provide a torrent file smaller than 100MB."),
    ("DOWNLOAD_TOO_LARGE", 400, "Your torrent could not be added because it is larger than 200GB. Please upgrade your plan to add larger torrents."),
    ("BOZO_TORRENT", 400, "Torrent file is not valid. Please provide a valid torrent file."),
    ("DIFF_ISSUE", 400, "Download already queued."),
    ("NO_AUTH", 401, "Please provide a valid API token."),
    ("BAD_TOKEN", 401, "Your token is invalid or has expired. Please log in again or reset your token."),
    ("AUTH_ERROR", 403, "An error occurred while verifying your token. Please try again."),
    ("PLAN_RESTRICTED_FEATURE", 403, "API feature not available on your plan. Please upgrade to a paid plan to access the API."),
    ("ITEM_NOT_ALLOWED", 403, "Your torrent could not be added because it is not allowed for download. Reason: ILLICIT"),
    ("ENDPOINT_NOT_FOUND", 404, "Endpoint not found. Please check the URL and try again."),
    ("ITEM_NOT_FOUND", 404, "Torrent not found. Please check the torrent_id and try again."),
    ("DOWNLOAD_NOT_CACHED", 404, "Torrent not found in cache. Disable the add only if cached parameter to add the download."),
    ("METHOD_NOT_ALLOWED", 405, "The endpoint exists but not with this HTTP method."),
    ("DUPLICATE_ITEM", 409, "This item already exists."),
    ("NOT_OWNER", 409, "You are not the owner of this torrent."),
    ("DEPRECATED", 410, "This endpoint is now deprecated. Please use /v1/api/queued/getqueued instead."),
    ("VALIDATION_ERROR", 422, "The request contains invalid values. See data for each problem."),
    ("RATE_LIMIT_EXCEEDED", 429, "300 per 1 minute"),
    ("MONTHLY_LIMIT", 429, "You have reached your monthly download limit. Please upgrade your plan to add more torrents."),
    ("COOLDOWN_LIMIT", 429, "You have a cooldown until 2026-01-01T00:00:00Z. Please upgrade your plan to get unlimited torrent."),
    ("ACTIVE_LIMIT", 429, "You have reached your active download limit. Please upgrade your plan to add more torrents."),
    ("DAILY_BANDWIDTH_LIMIT_EXCEEDED", 429, "You have exceeded your daily bandwidth limit."),
    ("DATABASE_ERROR", 500, "There was an error processing your request. Please try again later."),
    ("UNKNOWN_ERROR", 500, "There was an error processing your request. Please try again later."),
    ("DOWNLOAD_SERVER_ERROR", 500, "Unknown Error. Could not add to client. Please try again later."),
    ("STORAGE_ERROR", 500, "Failed to upload torrent file to internal storage. Please try again later."),
    ("AUTH_UNAVAILABLE", 503, "We couldn't verify your token right now. Please try again shortly."),
    ("NO_SERVERS_AVAILABLE_ERROR", 503, "No servers available for download this torrent. Please try again later."),
    ("DOWNLOAD_SERVER_OFFLINE", 503, "The download server is currently offline."),
];

/// Documented: how large a torrent the Essential and Standard plans take.
const LARGEST: u64 = 214_748_364_800;
/// Documented: bytes a day in the example of the daily limit.
const DAILY_BYTES: u64 = 1_649_267_441_664;
/// Documented: a list may be this old, or this old with `bypass_cache`.
const LIST_AGE: Duration = Duration::from_mins(10);
const FRESH_AGE: Duration = Duration::from_secs(3);
/// Documented: `checkcached` "stores a cache for an hour".
const ANSWER_AGE: Duration = Duration::from_hours(1);
/// The support pages say files stay for at least 30 days.
const KEPT: Duration = Duration::from_hours(30 * 24);

pub(super) fn named_error(name: &str) -> Reply {
    match ERRORS.iter().find(|(known, ..)| *known == name) {
        Some((_, _, detail)) => error(name, detail),
        None => not_modelled(&format!("the error {name}")),
    }
}

fn error(name: &str, detail: &str) -> Reply {
    let status = ERRORS
        .iter()
        .find(|(known, ..)| *known == name)
        .map_or(500, |(_, status, _)| *status);
    Reply::json(status, envelope(false, Some(name), detail, Value::Null))
}

fn success(detail: &str, data: Value) -> Reply {
    Reply::json(200, envelope(true, None, detail, data))
}

/// Documented: a missing item is a 404 that calls itself a success.
fn nothing(detail: &str) -> Reply {
    let body = envelope(true, Some("ITEM_NOT_FOUND"), detail, Value::Null);
    Reply::json(404, body)
}

fn envelope(success: bool, error: Option<&str>, detail: &str, data: Value) -> Value {
    let mut body = json!({ "success": success, "error": error, "detail": detail });
    body["data"] = data;
    body
}

fn invalid(place: &str, name: &str, message: &str, kind: &str) -> Reply {
    named_error("VALIDATION_ERROR")
        .with_data(json!([{ "type": kind, "loc": [place, name], "msg": message }]))
}

fn route(path: &str) -> &str {
    path.strip_prefix("/v1/api/").unwrap_or_default()
}

pub(super) fn call(ask: &Ask) -> Call {
    let path = route(&ask.path);
    ROUTES
        .iter()
        .find(|(known, ..)| *known == path)
        .map_or(Call::Other, |(.., call)| *call)
}

pub(super) fn answer(api: &Api, ask: &Ask) -> Reply {
    let now = api.clock.now();
    let path = route(&ask.path);
    let group = path.split('/').next().unwrap_or_default();
    if NOT_MODELLED.contains(&path) || GROUPS_NOT_MODELLED.contains(&group) {
        return not_modelled(path);
    }
    let Some((_, methods, _)) = ROUTES.iter().find(|(known, ..)| *known == path) else {
        return named_error("ENDPOINT_NOT_FOUND");
    };
    if !methods.contains(&ask.method.as_str()) {
        return named_error("METHOD_NOT_ALLOWED").with("allow", &methods.join(", "));
    }

    let mut account = api.account();
    // MODEL: requests with a bad token count against the same limit.
    let limited = account.requests.hit(now);
    let reply = match limited {
        Ok(()) => match authorize(&account, ask, path) {
            Ok(()) => {
                account.start_queued(now, api.options.active_limit);
                handle(api, &mut account, ask, path, now)
            }
            Err(refusal) => refusal,
        },
        Err(wait) => named_error("RATE_LIMIT_EXCEEDED").with("retry-after", &wait.as_secs().max(1)),
    };
    // Documented: these headers. MODEL: they come with every reply, and the reset is the
    // Unix time at which the whole limit is free again.
    let reset = api.clock.unix(now + account.requests.period);
    reply
        .with("x-ratelimit-limit", &account.requests.limit)
        .with("x-ratelimit-remaining", &account.requests.left())
        .with("x-ratelimit-reset", &reset)
}

fn authorize(account: &Account, ask: &Ask, path: &str) -> Result<(), Reply> {
    // Documented: `requestdl` takes the token as a parameter, everything else as a header.
    let token = if path == "torrents/requestdl" {
        match ask.param("token") {
            None => return Err(invalid("query", "token", "Field required", "missing")),
            token => token,
        }
    } else {
        ask.bearer()
    };
    let Some(token) = token else {
        return Err(named_error("NO_AUTH"));
    };
    if token != account.token || !account.token_works {
        return Err(named_error("BAD_TOKEN"));
    }
    // MODEL: without a plan the account page still answers and everything else says this.
    if !account.subscribed && path != "user/me" {
        return Err(named_error("PLAN_RESTRICTED_FEATURE"));
    }
    Ok(())
}

fn handle(api: &Api, account: &mut Account, ask: &Ask, path: &str, now: Duration) -> Reply {
    let reply = match path {
        "user/me" => Ok(user(api, account, now)),
        "torrents/createtorrent" => create(api, account, ask, now),
        "torrents/mylist" => list(api, account, ask, now),
        "torrents/myitem" => item(api, account, ask, now),
        "torrents/checkcached" => cached(account, ask, now),
        "torrents/requestdl" => link(api, account, ask, now),
        "torrents/controltorrent" => control(api, account, ask),
        "queued/getqueued" => queued(api, account, ask),
        "queued/controlqueued" => control_queued(account, ask, now),
        // Documented: both old endpoints for the queue always answer this.
        _ => Ok(named_error("DEPRECATED")),
    };
    reply.unwrap_or_else(|refusal| refusal)
}

/// A boolean parameter as the API's framework reads it.
fn flag(place: &str, name: &str, value: Option<&str>, default: bool) -> Result<bool, Reply> {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None => Ok(default),
        Some("true" | "1" | "yes" | "on") => Ok(true),
        Some("false" | "0" | "no" | "off") => Ok(false),
        Some(_) => Err(invalid(
            place,
            name,
            "Input should be a valid boolean",
            "bool_parsing",
        )),
    }
}

fn number(ask: &Ask, name: &str) -> Result<Option<u64>, Reply> {
    ask.param(name)
        .map(|value| {
            value.parse().map_err(|_| {
                // MODEL: a negative number is refused the same way.
                invalid(
                    "query",
                    name,
                    "Input should be a valid integer",
                    "int_parsing",
                )
            })
        })
        .transpose()
}

fn user(api: &Api, account: &Account, now: Duration) -> Reply {
    let month = Duration::from_hours(30 * 24);
    let expires = if account.subscribed {
        api.clock.utc(now + month)
    } else {
        api.clock.utc(Duration::ZERO)
    };
    let data = json!({
        "id": account.user_id,
        "user_referral": "placeholder-referral",
        "created_at": api.clock.utc(Duration::ZERO),
        "updated_at": api.clock.utc(now),
        "email": "user@example.com",
        // Documented: 0 is Free, 1 Essential, 2 Pro and 3 Standard.
        "plan": u8::from(account.subscribed),
        "total_downloaded": 0,
        "customer": "placeholder-customer",
        "is_subscribed": account.subscribed,
        "premium_expires_at": expires,
        "cooldown_until": null,
        "auth_id": auth_id(account),
        "base_email": "user@example.com",
        "total_bytes_downloaded": 0,
        "total_bytes_uploaded": 0,
        "torrents_downloaded": account.items.len(),
        "web_downloads_downloaded": 0,
        "usenet_downloads_downloaded": 0,
        "additional_concurrent_slots": 0,
        "long_term_seeding": false,
        "vendor_id": null,
        "is_vendor": false,
        "purchases_referred": 0,
        "long_term_storage": false,
    });
    success("Successfully retrieved your user information.", data)
}

fn auth_id(account: &Account) -> String {
    format!("placeholder-user-{}", account.user_id)
}

fn create(api: &Api, account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    if ask.broken_form || ask.form.is_empty() {
        return Err(named_error("BAD_REQUEST").with_data(json!("Missing boundary in multipart.")));
    }
    if ask.form.contains_key("name") {
        return Err(not_modelled("a name for the item"));
    }
    let set = |name| flag("body", name, ask.field(name), false);
    let only_if_cached = set("add_only_if_cached")?;
    let as_queued = set("as_queued")?;
    let details = set("details")?;
    let mut source = match (ask.field("magnet"), ask.form.get("file")) {
        (Some(_), Some(_)) => return Err(named_error("TOO_MANY_OPTIONS")),
        (None, None) => return Err(named_error("MISSING_REQUIRED_OPTION")),
        (Some(magnet), None) => {
            let (hash, name) = parse_magnet(magnet)
                .ok_or_else(|| error("BOZO_TORRENT", "Invalid Magnet Link. Please try again."))?;
            api.submitted(&hash, magnet.as_bytes());
            account.source(hash, name, Some(magnet.to_owned()), None)
        }
        (None, Some(file)) => {
            let pack = Pack::from_torrent(file).ok_or_else(|| named_error("BOZO_TORRENT"))?;
            api.submitted(pack.hash(), file);
            account.source(
                pack.hash().to_owned(),
                Some(pack.name().to_owned()),
                None,
                Some(pack),
            )
        }
    };
    source.allow_zip = flag("body", "allow_zip", ask.field("allow_zip"), true)?;
    if source
        .pack
        .as_ref()
        .is_some_and(|pack| pack.size() > LARGEST)
    {
        return Err(named_error("DOWNLOAD_TOO_LARGE"));
    }

    let cached = source.supply == Supply::Cached;
    // Documented: `as_queued` beats `add_only_if_cached`. A queued torrent is added
    // whether it is cached or not.
    if only_if_cached && !as_queued && !cached {
        return Err(named_error("DOWNLOAD_NOT_CACHED"));
    }
    // Documented: only uncached adds count here.
    if !cached && let Err(wait) = account.uncached_adds.hit(now) {
        return Err(error("RATE_LIMIT_EXCEEDED", "60 per 1 hour")
            .with("retry-after", &wait.as_secs().max(1)));
    }
    if account.queue.iter().any(|w| w.source.hash == source.hash) {
        return Err(named_error("DIFF_ISSUE"));
    }
    let known = account.items.iter().find(|item| item.hash == source.hash);
    // MODEL: what an add of a hash does that is in the account already.
    match (api.options.repeat_add, known) {
        (RepeatAdd::SameItem, Some(item)) => {
            let detail = "Found Cached Torrent. Using Cached Torrent.";
            let item = item.clone();
            return Ok(success(detail, added(api, account, &item, details, now)));
        }
        (RepeatAdd::Refuse, Some(_)) => return Err(named_error("DUPLICATE_ITEM")),
        _ => {}
    }
    if as_queued {
        return Ok(enqueue(account, source, now));
    }
    if !cached && account.active(now) >= api.options.active_limit {
        return Err(named_error("ACTIVE_LIMIT").with_data(json!({
            "active_limit": api.options.active_limit,
            "current_active_downloads": account.active(now),
        })));
    }

    let item = account.add(source, now).clone();
    account.snapshots.clear();
    account.created.push(item.id.clone());
    if !cached {
        account.downloads_started.push(item.hash.clone());
    }
    let detail = if cached {
        "Found Cached Torrent. Using Cached Torrent."
    } else {
        "Torrent Added Successfully"
    };
    Ok(success(detail, added(api, account, &item, details, now)))
}

/// What an add answers. Documented: `details` has fewer fields than a list entry, and its
/// `files` are empty rather than null while the torrent downloads.
fn added(api: &Api, account: &Account, item: &Item, details: bool, now: Duration) -> Value {
    let id: u64 = item.id.parse().unwrap_or_default();
    let mut data = json!({
        "hash": item.hash,
        "torrent_id": id,
        "auth_id": auth_id(account),
    });
    if details {
        let full = entry(api, account, item, now, true);
        let mut short = serde_json::Map::new();
        for key in [
            "id",
            "auth_id",
            "hash",
            "name",
            "size",
            "active",
            "created_at",
            "updated_at",
            "download_state",
            "progress",
            "download_present",
            "download_finished",
            "files",
            "cached",
            "cached_at",
            "tags",
        ] {
            short.insert(key.to_owned(), full[key].clone());
        }
        if short["files"].is_null() {
            short["files"] = json!([]);
        }
        data["details"] = Value::Object(short);
    }
    data
}

fn enqueue(account: &mut Account, source: Source, now: Duration) -> Reply {
    let id = account.new_id();
    let name = source
        .pack
        .as_ref()
        .map_or_else(|| source.label.clone(), |pack| pack.name().to_owned());
    let data = json!({ "hash": source.hash, "name": name, "queued_id": id });
    account.created.push(id.to_string());
    if source.supply != Supply::Cached {
        // It starts as soon as a slot is free, so it counts from here.
        account.downloads_started.push(source.hash.clone());
    }
    account.queue.push(Waiting {
        id,
        source,
        since: now,
        users: false,
    });
    // Documented: this reply has no `error` field.
    Reply::json(
        200,
        json!({ "success": true, "detail": "Torrent queued successfully.", "data": data }),
    )
}

/// An item as `mylist` and `myitem` show it, seen at `now`.
fn entry(api: &Api, account: &Account, item: &Item, now: Duration, with_files: bool) -> Value {
    let timings = &account.timings;
    let phase = item.phase(now, timings);
    let total = item.total();
    // MODEL: a magnet has no size until its files are known.
    let size = if phase == Phase::Resolving { 0 } else { total };
    let (state, done, speed, seeds) = match &phase {
        Phase::Resolving => ("metaDL", 0, 0, 0),
        // MODEL: qBittorrent's word for a torrent that waits.
        Phase::Queued | Phase::Waiting => ("queuedDL", 0, 0, 0),
        Phase::Downloading { done, speed: 0, .. } => ("stalled (no seeds)", *done, 0, 0),
        Phase::Downloading { done, speed, seeds } => ("downloading", *done, *speed, *seeds),
        // Documented: `completed` does not mean that the files can be fetched.
        Phase::Finishing => ("completed", total, 0, 0),
        Phase::Ready if item.cached() => ("cached", total, 0, 0),
        // MODEL: a finished download seeds.
        Phase::Ready => ("uploading", total, 0, 0),
        Phase::Failed { done, state } => (state.as_str(), *done, 0, 0),
        // MODEL: the word for an item whose files are gone.
        Phase::Expired => ("expired", total, 0, 0),
    };
    let ready = phase == Phase::Ready;
    let whole = matches!(phase, Phase::Ready | Phase::Finishing | Phase::Expired);
    let progress = if whole { 1.0 } else { ratio(done, total) };
    let left = total.saturating_sub(done);
    let since = item.ready_at(timings);
    let mut entry = json!({
        "id": item.id.parse::<u64>().unwrap_or_default(),
        "auth_id": auth_id(account),
        "server": 1,
        "hash": item.hash,
        "name": item.name(),
        "magnet": item.magnet,
        "size": size,
        "active": phase.is_active(),
        "created_at": api.clock.utc(item.added),
        "updated_at": api.clock.utc(now),
        "download_state": state,
        "seeds": seeds,
        "peers": seeds,
        "ratio": 0,
        "progress": progress,
        "download_speed": speed,
        "upload_speed": 0,
        "eta": left.checked_div(speed).unwrap_or(0),
        "torrent_file": item.magnet.is_none(),
        "download_present": ready,
        "download_path": ready.then(|| item.name()),
        "availability": 0,
        "download_finished": whole,
        "tracker": null,
        "total_uploaded": 0,
        "total_downloaded": done,
        "cached": item.cached(),
        "owner": auth_id(account),
        "seed_torrent": false,
        "allow_zipped": true,
        "long_term_seeding": false,
        "tracker_message": null,
        "cached_at": ready.then(|| api.clock.utc(since)),
        "private": item.pack.as_ref().is_some_and(Pack::is_private),
        "alternative_hashes": [],
        "tags": [],
        "airlocked": false,
    });
    if with_files {
        let top = item
            .pack
            .as_ref()
            .filter(|pack| pack.has_folder() && api.options.top_folder)
            .map(Pack::name);
        // Documented: `files` is null until the download has finished.
        let files: Option<Vec<Value>> =
            ready.then(|| item.files.iter().map(|f| file(item, f, top)).collect());
        entry["files"] = json!(files);
        entry["expires_at"] = json!(ready.then(|| api.clock.utc(since + KEPT)));
    }
    entry
}

/// The share of `total` that is `done`, with two decimals.
fn ratio(done: u64, total: u64) -> f64 {
    let percent = (u128::from(done) * 100)
        .checked_div(u128::from(total))
        .unwrap_or_default();
    f64::from(u32::try_from(percent).unwrap_or(100)) / 100.0
}

fn file(item: &Item, file: &RemoteFile, top: Option<&str>) -> Value {
    // MODEL: `name` starts with the torrent's top folder, and an archive has none.
    let name = match top {
        Some(top) if !file.zipped => format!("{top}/{}", file.path),
        _ => file.path.clone(),
    };
    json!({
        "id": file.id,
        "md5": null,
        // MODEL: stable for the same content. The algorithm is not documented.
        "hash": file.content.digest(),
        "name": name,
        "size": file.size,
        "zipped": file.zipped,
        "s3_path": format!("{}/{name}", item.hash),
        "infected": false,
        "mimetype": media_type(file.name()),
        "short_name": file.name(),
        "absolute_path": format!("/downloads/{name}"),
        "opensubtitles_hash": null,
    })
}

/// The items as last read, or as they are now when that is too old.
fn snapshot(
    account: &mut Account,
    key: &str,
    fresh: bool,
    now: Duration,
    read: impl Fn(&Account) -> Vec<Item>,
) -> (Duration, Vec<Item>) {
    let most = if fresh { FRESH_AGE } else { LIST_AGE };
    if let Some(known) = account.snapshots.get(key)
        && now.saturating_sub(known.taken) < most
        && !(fresh && known.outdated)
    {
        return (known.taken, known.items.clone());
    }
    // MODEL: a change through the API ends the cached answers. Progress does not.
    let items = read(account);
    let snapshot = Snapshot {
        taken: now,
        items: items.clone(),
        outdated: false,
    };
    account.snapshots.insert(key.to_owned(), snapshot);
    (now, items)
}

fn list(api: &Api, account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    // Documented: an old way to ask for one item, which ignores the filters.
    if ask.param("id").is_some() {
        return item(api, account, ask, now);
    }
    if let Some(filter) = FILTERS_NOT_MODELLED
        .iter()
        .find(|name| ask.param(name).is_some())
    {
        return Err(not_modelled(&format!("the mylist filter {filter}")));
    }
    let fresh = flag("query", "bypass_cache", ask.param("bypass_cache"), false)?;
    let files = flag("query", "files", ask.param("files"), true)?;
    let choice = |name| {
        ask.param(name)
            .map(|value| flag("query", name, Some(value), false))
            .transpose()
    };
    let (active, cached) = (choice("active")?, choice("cached")?);
    let states: Vec<String> = ask
        .query
        .iter()
        .filter(|(key, _)| key == "download_state")
        .map(|(_, value)| value.to_lowercase())
        .collect();
    let offset = number(ask, "offset")?.unwrap_or(0);
    // MODEL: 1000 is the most as well as the default.
    let limit = number(ask, "limit")?.unwrap_or(1000).min(1000);

    let (seen, items) = snapshot(account, "list", fresh, now, |account| account.listed(now));
    if items.is_empty() && api.options.empty_list_is_404 {
        return Ok(nothing("No torrents found for this user."));
    }
    let page: Vec<Value> = items
        .iter()
        .map(|item| entry(api, account, item, seen, files))
        .filter(|entry| {
            let state = entry["download_state"].as_str().unwrap_or_default();
            active.is_none_or(|wanted| entry["active"] == wanted)
                && cached.is_none_or(|wanted| entry["cached"] == wanted)
                && (states.is_empty() || states.contains(&state.to_lowercase()))
        })
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(1000))
        .collect();
    account.page_served(now);
    Ok(success("Torrent list retrieved successfully.", page.into()))
}

fn item(api: &Api, account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let id = match number(ask, "id")? {
        None => return Err(invalid("query", "id", "Field required", "missing")),
        Some(0) => {
            let message = "Input should be greater than 0";
            return Err(invalid("query", "id", message, "greater_than"));
        }
        Some(id) => id.to_string(),
    };
    let fresh = flag("query", "bypass_cache", ask.param("bypass_cache"), false)?;
    let files = flag("query", "files", ask.param("files"), true)?;
    let read = |account: &Account| account.item(&id).cloned().into_iter().collect();
    let (seen, items) = snapshot(account, &id, fresh, now, read);
    Ok(match items.first() {
        None => nothing("No torrents found for this user."),
        Some(item) => success(
            "Torrent retrieved successfully.",
            entry(api, account, item, seen, files),
        ),
    })
}

fn cached(account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let as_list = match ask.param("format") {
        None | Some("object") => false,
        Some("list") => true,
        Some(_) => {
            let detail = "Invalid format. Please use one of the following: 'object', 'list'.";
            return Err(error("INVALID_OPTION", detail));
        }
    };
    let with_files = flag("query", "list_files", ask.param("list_files"), false)?;
    let mut hashes: Vec<String> = ask
        .query
        .iter()
        .filter(|(key, _)| key == "hash")
        .flat_map(|(_, value)| value.split(','))
        .map(str::to_owned)
        .collect();
    if let Some(list) = ask.json.as_ref().and_then(|body| body["hashes"].as_array()) {
        hashes.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
    }

    let mut found = Vec::new();
    for hash in hashes.iter().filter_map(|hash| parse_hash(hash)) {
        // MODEL: the hour covers misses as well as hits.
        let answer = match account.cache_answers.get(&hash) {
            Some((taken, answer)) if now.saturating_sub(*taken) < ANSWER_AGE => *answer,
            _ => {
                let answer = account.is_cached(&hash);
                account.cache_answers.insert(hash.clone(), (now, answer));
                answer
            }
        };
        // MODEL: an uncached hash is left out of the reply.
        if let Some(pack) = account.pack(&hash).filter(|_| answer) {
            let mut entry = json!({ "name": pack.name(), "size": pack.size(), "hash": hash });
            if with_files {
                let files: Vec<Value> = pack
                    .visible()
                    .enumerate()
                    .map(|(id, file)| {
                        let name = file.path.last().map_or("", String::as_str);
                        json!({
                            "id": id,
                            "name": file.joined(),
                            "size": file.size,
                            "opensubtitles_hash": null,
                            "short_name": name,
                            "mimetype": media_type(name),
                        })
                    })
                    .collect();
                entry["files"] = files.into();
            }
            found.push((hash, entry));
        }
    }
    let data = if as_list {
        found.into_iter().map(|(_, entry)| entry).collect()
    } else {
        Value::Object(found.into_iter().collect())
    };
    Ok(success(
        "Torrent cache status retrieved successfully.",
        data,
    ))
}

fn link(api: &Api, account: &Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let Some(id) = number(ask, "torrent_id")? else {
        return Err(invalid("query", "torrent_id", "Field required", "missing"));
    };
    // Documented: without `file_id` this is file 0, and `zip_link` wins over it.
    let file_id = number(ask, "file_id")?.unwrap_or(0);
    let zip = flag("query", "zip_link", ask.param("zip_link"), false)?;
    let redirect = flag("query", "redirect", ask.param("redirect"), false)?;
    let append_name = flag("query", "append_name", ask.param("append_name"), false)?;

    let Some(item) = account.item(&id.to_string()) else {
        return Err(named_error("ITEM_NOT_FOUND"));
    };
    if item.phase(now, &account.timings) != Phase::Ready {
        let detail = "This torrent has no files to request. It has not finished downloading, \
                      or it failed, expired or was removed.";
        return Err(error("DOWNLOAD_NOT_CACHED", detail));
    }
    let archive = zip.then(|| item.archive("zip")).flatten();
    let known = item.files.iter().find(|f| u64::from(f.id) == file_id);
    let Some(file) = archive.as_ref().or(known) else {
        let detail = "File not found in this torrent. Please check the file ID and try again.";
        return Err(error("ITEM_NOT_FOUND", detail));
    };
    if account.quota_spent {
        return Err(
            named_error("DAILY_BANDWIDTH_LIMIT_EXCEEDED").with_data(json!({
                "daily_bandwidth_limit": DAILY_BYTES,
                "daily_bandwidth_usage": DAILY_BYTES,
            })),
        );
    }
    // MODEL: every call makes a new link.
    let mut url = api.host.link(file.served(&item.hash));
    if append_name {
        let name = url::form_urlencoded::byte_serialize(file.name().as_bytes());
        url = format!("{url}?filename={}", name.collect::<String>());
    }
    if redirect {
        return Ok(Reply::new(307, None).with("location", &url));
    }
    Ok(success(
        "Torrent download requested successfully.",
        url.into(),
    ))
}

fn control(api: &Api, account: &mut Account, ask: &Ask) -> Result<Reply, Reply> {
    let Some(body) = &ask.json else {
        return Err(invalid("body", "operation", "Field required", "missing"));
    };
    let Some(operation) = body["operation"].as_str() else {
        return Err(invalid("body", "operation", "Field required", "missing"));
    };
    if !["reannounce", "delete", "resume", "stop_seeding"].contains(&operation) {
        let detail = "Invalid operation. Please use one of the following: reannounce, \
                      delete, resume, stop_seeding.";
        return Err(error("INVALID_OPTION", detail));
    }
    let all = body["all"] == json!(true);
    let ids: Vec<String> = if all {
        account.items.iter().map(|item| item.id.clone()).collect()
    } else {
        let Some(id) = body["torrent_id"].as_u64() else {
            let detail = "You must provide a torrent ID.";
            return Err(error("MISSING_REQUIRED_OPTION", detail));
        };
        vec![id.to_string()]
    };
    for id in ids {
        let Some(item) = account.change(&id, Call::Control) else {
            return Err(named_error("NOT_OWNER"));
        };
        let hash = item.hash.clone();
        if operation == "delete" {
            account.remove(&id);
            account.deleted.push(id);
            if !api.options.links_outlive_item {
                api.host.end_links(&hash);
            }
        }
    }
    Ok(success(
        match (operation, all) {
            ("delete", false) => "Torrent deleted successfully.",
            ("delete", true) => "All torrents are queued to be deleted.",
            // MODEL: the text for the other operations.
            _ => "Torrent controlled successfully.",
        },
        Value::Null,
    ))
}

fn queued(api: &Api, account: &Account, ask: &Ask) -> Result<Reply, Reply> {
    let wanted = number(ask, "id")?;
    let offset = number(ask, "offset")?.unwrap_or(0);
    let limit = number(ask, "limit")?.unwrap_or(1000);
    let torrents = ask.param("type").is_none_or(|kind| kind == "torrent");
    let mut entries: Vec<Value> = account
        .queue
        .iter()
        .filter(|w| torrents && wanted.is_none_or(|id| id == w.id))
        .map(|w| {
            let name = w.source.pack.as_ref().map(Pack::name);
            json!({
                "id": w.id,
                "created_at": api.clock.utc(w.since),
                "magnet": w.source.magnet,
                "torrent_file": w.source.magnet.is_none().then_some("placeholder.torrent"),
                "hash": w.source.hash,
                "name": name.unwrap_or(&w.source.label),
                "type": "torrent",
                "name_override": null,
                "seed_torrent_override": null,
            })
        })
        .collect();
    if entries.is_empty() {
        // Documented: the text speaks of a type, so this is the empty list.
        let detail = "No queued downloads found for this user of this type.";
        return Ok(nothing(detail));
    }
    let data = if wanted.is_some() {
        entries.swap_remove(0)
    } else {
        entries
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect()
    };
    Ok(success(
        "Queued downloads list retrieved successfully.",
        data,
    ))
}

fn control_queued(account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let body = ask.json.clone().unwrap_or_default();
    let operation = body["operation"].as_str().unwrap_or_default();
    if !["delete", "start"].contains(&operation) {
        let detail = "Invalid operation. Please use one of the following: 'delete', 'start'.";
        return Err(error("INVALID_OPTION", detail));
    }
    let all = body["all"] == json!(true);
    let id = body["queued_id"].as_u64();
    let (chosen, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut account.queue)
        .into_iter()
        .partition(|w| all || id == Some(w.id));
    account.queue = rest;
    if chosen.is_empty() {
        let detail = "Requested Queued Download does not exist for this user.";
        return Err(error("ITEM_NOT_FOUND", detail));
    }
    for waiting in chosen {
        if waiting.users {
            account.touched.push(super::Touch {
                id: waiting.id.to_string(),
                call: Call::Queued,
            });
        }
        if operation == "start" {
            account.add(waiting.source, now);
            account.snapshots.clear();
        } else {
            account.deleted.push(waiting.id.to_string());
        }
    }
    Ok(success(
        "Queued download deleted successfully.",
        Value::Null,
    ))
}
