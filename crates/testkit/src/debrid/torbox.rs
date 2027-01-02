//! `TorBox`, from its `OpenAPI` document and what others measured.

use std::time::Duration;

use serde_json::{Value, json};

use super::account::{Account, Item, Phase, RemoteFile, Shape, Supply};
use super::api::{Api, Ask, Reply, not_modelled};
use super::bencode::sha1_hex;
use super::content::{Pack, media_type, parse_hash, parse_magnet};
use super::faults::Call;
use super::{RepeatAdd, WhenFull, sign_in};

/// Every documented endpoint under `/v1/api/` this simulation answers.
const ROUTES: &[(&str, &[&str], Call)] = &[
    ("user/me", &["GET"], Call::User),
    ("user/auth/device/start", &["GET"], Call::SignIn),
    ("user/auth/device/token", &["POST"], Call::SignIn),
    ("torrents/createtorrent", &["POST"], Call::Add),
    ("torrents/mylist", &["GET"], Call::List),
    ("torrents/myitem", &["GET"], Call::Item),
    ("torrents/checkcached", &["GET", "POST"], Call::Cached),
    ("torrents/requestdl", &["GET"], Call::Link),
    ("torrents/controltorrent", &["POST"], Call::Control),
    ("torrents/getqueued", &["GET"], Call::Queued),
    ("queued/getqueued", &["GET"], Call::Queued),
];

/// Documented endpoints next to those, which this simulation does not answer.
const NOT_MODELLED: &[&str] = &[
    "queued/controlqueued",
    "torrents/controlqueued",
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
    "active",
    "airlocked",
    "cached",
    "download_state",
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

/// The documented errors of these endpoints with their status and text. Measured: a wrong
/// token is a 403, not the documented 401.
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
    ("BAD_TOKEN", 403, "Your token is invalid or has expired. Please log in again or reset your token."),
    ("AUTH_ERROR", 403, "An error occurred while verifying your token. Please try again."),
    ("PLAN_RESTRICTED_FEATURE", 403, "API feature not available on your plan. Please upgrade to a paid plan to access the API."),
    ("ITEM_NOT_ALLOWED", 403, "Your torrent could not be added because it is not allowed for download. Reason: ILLICIT"),
    ("DEVICE_CODE_NOT_USED", 400, "This device code has not been used yet. Please wait for the user to scan the code."),
    ("DEVICE_CODE_USED", 400, "This device code has already been redeemed. Please start a new link from your device."),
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
    ("COOLDOWN_LIMIT", 429, "You have a cooldown. Please upgrade your plan to get unlimited torrent."),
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
/// Documented: a list may be this old without `bypass_cache`.
const LIST_AGE: Duration = Duration::from_mins(10);
/// Documented: `checkcached` "stores a cache for an hour".
const ANSWER_AGE: Duration = Duration::from_hours(1);
/// Measured: the time left of a download that shows no end.
const UNKNOWN_ETA: u64 = 8_640_000;

/// An error a test asked for, with the `data` the document gives it.
pub(super) fn fault(api: &Api, name: &str) -> Reply {
    limit_error(api, &api.account(), name)
}

/// A named error, with the numbers of the account when it is about a limit.
fn limit_error(api: &Api, account: &Account, name: &str) -> Reply {
    let now = api.clock.now();
    let data = match name {
        "ACTIVE_LIMIT" => json!({
            "active_limit": api.options.active_limit,
            "current_active_downloads": account.active(now),
        }),
        "MONTHLY_LIMIT" => json!({ "monthly_limit": 10, "current_downloads": 10 }),
        "COOLDOWN_LIMIT" => json!({
            "cooldown_until": api.clock.utc(now + Duration::from_hours(24)),
            "current_time": api.clock.utc(now),
        }),
        "DAILY_BANDWIDTH_LIMIT_EXCEEDED" => json!({
            "daily_bandwidth_limit": DAILY_BYTES,
            "daily_bandwidth_usage": DAILY_BYTES,
        }),
        _ => Value::Null,
    };
    named_error(name).with_data(data)
}

fn named_error(name: &str) -> Reply {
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

/// Documented: a missing item is a 404 that calls itself a success. Measured: its data is an
/// empty object.
fn nothing(detail: &str) -> Reply {
    let body = envelope(true, Some("ITEM_NOT_FOUND"), detail, json!({}));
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
    let (free, left, wait) = account.user.request(path, now);
    let limit = account.user.request_limit;
    if !free {
        return too_many(api, now, limit, "1 minute", wait);
    }
    let reply = if path.starts_with("user/auth/") {
        let token = account.token.clone();
        sign_in::torbox(api, &mut account.sign_ins, &token, ask, now)
            .map_or_else(named_error, |data| success("Success.", data))
    } else {
        authorize(&account, ask, path)
            .and_then(|()| handle(api, &mut account, ask, path, now))
            .unwrap_or_else(|refusal| refusal)
    };
    drop(account);
    // Another limit may have refused the call. Then the headers speak of that one.
    if reply.headers.iter().any(|(name, _)| *name == "retry-after") {
        return reply;
    }
    with_limit(reply, api, limit, left, now + wait)
}

/// Adds the headers about a limit. Documented: the names. Measured: all of them come with
/// every reply, good ones too, and the reset has a fraction. So `Retry-After` is no request
/// to wait unless the call was refused.
fn with_limit(reply: Reply, api: &Api, limit: usize, left: usize, end: Duration) -> Reply {
    let wait = end.saturating_sub(api.clock.now()).as_secs() + 1;
    let reset = format!("{}.{:03}", api.clock.unix(end), end.subsec_millis());
    reply
        .with("x-ratelimit-limit", &limit)
        .with("x-ratelimit-remaining", &left)
        .with("x-ratelimit-reset", &reset)
        .with("retry-after", &wait)
}

/// The refusal by a limit that has a place again after `wait`.
fn too_many(api: &Api, now: Duration, limit: usize, period: &str, wait: Duration) -> Reply {
    let seconds = wait.as_millis().div_ceil(1000).max(1);
    let reply = error("RATE_LIMIT_EXCEEDED", &format!("{limit} per {period}"));
    with_limit(reply, api, limit, 0, now + wait).with("retry-after", &seconds)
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
    // Measured: these two still answer without a plan.
    let free = ["user/me", "torrents/checkcached"].contains(&path);
    if !account.user.subscribed && !free {
        return Err(named_error("PLAN_RESTRICTED_FEATURE"));
    }
    Ok(())
}

fn handle(
    api: &Api,
    account: &mut Account,
    ask: &Ask,
    path: &str,
    now: Duration,
) -> Result<Reply, Reply> {
    match path {
        "user/me" => Ok(user(api, account, now)),
        "torrents/createtorrent" => create(api, account, ask, now),
        "torrents/mylist" => list(api, account, ask, now),
        "torrents/myitem" => item(api, account, ask, now),
        "torrents/checkcached" => cached(account, ask, now),
        "torrents/requestdl" => link(api, account, ask, now),
        "torrents/controltorrent" => control(account, ask),
        "queued/getqueued" => queued(api, account, ask),
        // Documented: the old endpoint for the queue always answers this.
        _ => Err(named_error("DEPRECATED")),
    }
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
    let expires = if account.user.subscribed {
        api.clock.utc(now + month)
    } else {
        api.clock.utc(Duration::ZERO)
    };
    let data = json!({
        "id": account.user.id,
        "user_referral": "placeholder-referral",
        "created_at": api.clock.utc(Duration::ZERO),
        "updated_at": api.clock.utc(now),
        "email": "user@example.com",
        // Documented: 0 is Free, 1 Essential, 2 Pro and 3 Standard.
        "plan": u8::from(account.user.subscribed),
        "total_downloaded": 0,
        "customer": "placeholder-customer",
        "is_subscribed": account.user.subscribed,
        "premium_expires_at": expires,
        "cooldown_until": null,
        "auth_id": auth_id(account),
        "base_email": "user@example.com",
        "total_bytes_downloaded": 0,
        "total_bytes_uploaded": 0,
        "torrents_downloaded": account.user.items.len(),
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
    format!("placeholder-user-{}", account.user.id)
}

fn create(api: &Api, account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    if ask.broken_form || ask.form.is_empty() {
        return Err(named_error("BAD_REQUEST").with_data(json!("Missing boundary in multipart.")));
    }
    // `as_queued` beats `add_only_if_cached` at the real service. No client of ours may
    // send it.
    if let Some(name) = ["name", "as_queued"]
        .iter()
        .find(|name| ask.form.contains_key(**name))
    {
        return Err(not_modelled(&format!("the createtorrent field {name}")));
    }
    let set = |name| flag("body", name, ask.field(name), false);
    let only_if_cached = set("add_only_if_cached")?;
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
    // Documented: 3 is "don't seed". MODEL: 1, the default, lets a torrent seed.
    source.seeds = match ask.field("seed") {
        None | Some("1" | "2") => true,
        Some("3") => false,
        Some(_) => return Err(invalid("body", "seed", "Input should be 1, 2 or 3", "enum")),
    };
    if source
        .pack
        .as_ref()
        .is_some_and(|pack| pack.size() > LARGEST)
    {
        return Err(named_error("DOWNLOAD_TOO_LARGE"));
    }

    let cached = source.supply == Supply::Cached;
    // Documented: only uncached adds count here. Measured: refused strict adds count too,
    // which the document denies.
    if !cached && !account.user.adds.hit(now) {
        let adds = &account.user.adds;
        return Err(too_many(api, now, adds.limit, "1 hour", adds.wait(now)));
    }
    if only_if_cached && !cached {
        return Err(named_error("DOWNLOAD_NOT_CACHED"));
    }
    let mut waiting = account.user.queue.iter();
    if waiting.any(|w| w.source.hash == source.hash) {
        return Err(named_error("DIFF_ISSUE"));
    }
    let mut items = account.user.items.iter();
    let known = items.find(|item| item.hash == source.hash);
    if let Some(item) = known.filter(|_| api.options.repeat_add == RepeatAdd::SameItem) {
        let detail = "Found Cached Torrent. Using Cached Torrent.";
        return Ok(success(detail, added(api, account, item, details, now)));
    }
    let hash = source.hash.clone();
    if !cached {
        let full = account.active(now) >= api.options.active_limit;
        if full && api.options.when_full == WhenFull::Refuse {
            return Err(limit_error(api, account, "ACTIVE_LIMIT"));
        }
        account.downloads_started.push(hash.clone());
        if full {
            let name = source.pack.as_ref().map(|pack| pack.name().to_owned());
            let name = name.unwrap_or_else(|| source.label.clone());
            let id = account.enqueue(source, now, false);
            let data = json!({ "hash": hash, "name": name, "queued_id": id.parse::<u64>().ok() });
            account.created.push(id);
            // Documented: this reply has no `error` field.
            let detail = "Torrent queued successfully.";
            let body = json!({ "success": true, "detail": detail, "data": data });
            return Ok(Reply::json(200, body));
        }
    }

    let item = account.add(source, now).clone();
    account.created.push(item.id.clone());
    let detail = if cached {
        "Found Cached Torrent. Using Cached Torrent."
    } else {
        "Torrent Added Successfully"
    };
    Ok(success(detail, added(api, account, &item, details, now)))
}

/// What an add answers. Documented: `details` has fewer fields than a list entry, its
/// `files` are empty rather than null while the torrent downloads, and it can be null.
fn added(api: &Api, account: &Account, item: &Item, details: bool, now: Duration) -> Value {
    const FIELDS: &str = "id auth_id hash name size active created_at updated_at download_state \
                          progress download_present download_finished files cached cached_at tags";
    let id: u64 = item.id.parse().unwrap_or_default();
    let mut data = json!({
        "hash": item.hash,
        "torrent_id": id,
        "auth_id": auth_id(account),
    });
    if details {
        let full = entry(api, account, item, now, true);
        let field = |key: &str| (key.to_owned(), full[key].clone());
        data["details"] = FIELDS.split_whitespace().map(field).collect();
        if full["files"].is_null() {
            data["details"]["files"] = json!([]);
        }
        // MODEL: it is null while the service only has a magnet.
        if item.phase(now, &account.timings) == Phase::Resolving {
            data["details"] = Value::Null;
        }
    }
    data
}

/// An item as `mylist` and `myitem` show it, seen at `now`.
fn entry(api: &Api, account: &Account, item: &Item, now: Duration, with_files: bool) -> Value {
    let timings = &account.timings;
    let phase = item.phase(now, timings);
    let total = item.total();
    let known = phase != Phase::Resolving;
    // Measured: first `metaDL` without a size, and after about 10 seconds `checking` with a
    // size of -1. The name is the hash.
    let searching = now.saturating_sub(item.added) >= Duration::from_secs(10);
    let (state, done, speed, seeds) = match &phase {
        Phase::Resolving if searching => ("checking", 0, 0, 0),
        Phase::Resolving => ("metaDL", 0, 0, 0),
        // MODEL: qBittorrent's word for a torrent that waits.
        Phase::Queued | Phase::Waiting => ("queuedDL", 0, 0, 0),
        Phase::Downloading { done, speed: 0, .. } => ("stalled (no seeds)", *done, 0, 0),
        Phase::Downloading { done, speed, seeds } => ("downloading", *done, *speed, *seeds),
        // Measured: `download_finished` is true in all three, and there are no files yet.
        // The word and the progress go back once.
        Phase::Finishing { done: 0..400 } => ("processing", total, 0, 0),
        Phase::Finishing { done: 400..700 } => ("downloading", total - total / 100, 0, 0),
        Phase::Finishing { .. } => ("uploading (no peers)", total, 0, 0),
        Phase::Ready if item.cached() => ("cached", total, 0, 0),
        Phase::Ready if item.seeds => ("uploading", total, 0, 0),
        // Measured: a complete item that does not seed can say this.
        Phase::Ready => ("stalled (no seeds)", total, 0, 0),
        Phase::Failed { done, state } => (state.as_str(), *done, 0, 0),
        Phase::Expired => ("expired", total, 0, 0),
    };
    let size = match (known, searching) {
        (true, _) => json!(total),
        (false, false) => json!(0),
        (false, true) => json!(-1),
    };
    let name = if known { item.name() } else { &item.hash };
    let ready = phase == Phase::Ready;
    // Measured: an item that lost its files still says that its download has finished.
    let whole = matches!(
        phase,
        Phase::Ready | Phase::Finishing { .. } | Phase::Expired
    ) || state == "reported missing";
    let progress = ratio(done, total);
    let left = total.saturating_sub(done);
    let since = item.ready_at(timings);
    let (hash, others) = if item.has_shape(Shape::OtherHash) {
        (sha1_hex(item.hash.as_bytes()), vec![item.hash.as_str()])
    } else {
        (item.hash.clone(), Vec::new())
    };
    let mut entry = json!({
        "id": item.id.parse::<u64>().unwrap_or_default(),
        "auth_id": auth_id(account),
        "server": 1,
        "hash": hash,
        "name": name,
        "magnet": item.magnet,
        "size": size,
        "active": item.is_active(now, timings),
        "created_at": api.clock.utc(item.added),
        "updated_at": api.clock.utc(now),
        "download_state": state,
        "seeds": seeds,
        "peers": seeds,
        "ratio": 0,
        "progress": progress,
        "download_speed": speed,
        "upload_speed": 0,
        "eta": if whole { Some(0) } else { left.checked_div(speed) }.unwrap_or(UNKNOWN_ETA),
        "torrent_file": item.magnet.is_none(),
        "download_present": ready,
        "download_path": ready.then(|| item.name()),
        "availability": 0,
        "download_finished": whole,
        "tracker": null,
        "total_uploaded": 0,
        "total_downloaded": done,
        // Measured: true once the files are there, whoever fetched them.
        "cached": ready || item.cached(),
        "owner": auth_id(account),
        "seed_torrent": item.seeds,
        "allow_zipped": true,
        "long_term_seeding": false,
        "tracker_message": null,
        "cached_at": ready.then(|| api.clock.utc(since)),
        "private": item.pack.as_ref().is_some_and(Pack::is_private),
        "alternative_hashes": others,
        "tags": [],
        "airlocked": false,
    });
    if with_files {
        let top = item
            .pack
            .as_ref()
            .filter(|_| api.options.top_folder)
            .map(Pack::name);
        // Documented: `files` is null until the download has finished.
        // Measured: they do not come in the order of their ids. Here no position is an id.
        let mut files: Vec<&RemoteFile> = item.files.iter().collect();
        files.rotate_left(1.min(item.files.len()));
        let files = files.into_iter().map(|f| file(&hash, f, top));
        entry["files"] = json!(ready.then(|| files.collect::<Vec<_>>()));
        // Measured: null for an item from the cache.
        let end = since.checked_add(timings.keep);
        let end = end.filter(|_| ready && !item.cached());
        entry["expires_at"] = json!(end.map(|end| api.clock.utc(end)));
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

/// Measured: an `&` in a file name is listed as `and`, and the folder keeps its own.
fn listed(path: &str) -> String {
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
    let name = name.replace('&', "and");
    if folders.is_empty() {
        name
    } else {
        format!("{folders}/{name}")
    }
}

fn file(hash: &str, file: &RemoteFile, top: Option<&str>) -> Value {
    // MODEL: an archive has no folder.
    let name = match top {
        Some(top) if !file.zipped => format!("{top}/{}", listed(&file.path)),
        _ => listed(&file.path),
    };
    json!({
        "id": file.id,
        "md5": null,
        // Measured: the info hash, for every file. It says nothing about the file.
        "hash": hash,
        "name": name,
        "size": file.size,
        "zipped": file.zipped,
        "s3_path": format!("{hash}/{name}"),
        "infected": false,
        "mimetype": media_type(file.name()),
        "short_name": listed(file.name()),
        "absolute_path": format!("/downloads/{name}"),
        "opensubtitles_hash": null,
    })
}

/// The items as they are now, or as somebody last read them without `bypass_cache`.
// Measured: `bypass_cache` is up to date, and progress does not refresh the other answer.
// MODEL: neither does a read with `bypass_cache`. This catches a client that forgets it.
fn snapshot(
    account: &mut Account,
    key: &str,
    fresh: bool,
    now: Duration,
    read: impl Fn(&Account) -> Vec<Item>,
) -> (Duration, Vec<Item>) {
    let known = account.user.snapshots.get(key);
    let known = known.filter(|(taken, _)| !fresh && now.saturating_sub(*taken) < LIST_AGE);
    if let Some(known) = known {
        return known.clone();
    }
    let seen = (now, read(account));
    if !fresh {
        account.user.snapshots.insert(key.to_owned(), seen.clone());
    }
    seen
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
    let offset = number(ask, "offset")?.unwrap_or(0);
    // Measured: 1000 is the most as well as the documented default.
    let limit = number(ask, "limit")?.unwrap_or(1000).min(1000);

    let (seen, items) = snapshot(account, "list", fresh, now, |account| account.listed(now));
    // Measured: an account without torrents gets a 404. A page past the end is empty.
    if items.is_empty() {
        return Ok(nothing("No torrents found for this user."));
    }
    let page: Vec<Value> = items
        .iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(1000))
        .map(|item| entry(api, account, item, seen, files))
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
    let read = |account: &Account| {
        let item = account.user.item(&id).filter(|item| item.appears <= now);
        item.cloned().into_iter().collect()
    };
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
        // Measured: an uncached hash is left out of the reply.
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
                            "name": listed(&file.joined()),
                            "size": file.size,
                            "opensubtitles_hash": null,
                            "short_name": listed(name),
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
    // Documented: without `file_id` this is file 0.
    let file_id = number(ask, "file_id")?.unwrap_or(0);
    let redirect = flag("query", "redirect", ask.param("redirect"), false)?;
    for name in ["zip_link", "append_name"] {
        if flag("query", name, ask.param(name), false)? {
            return Err(not_modelled(&format!("the requestdl parameter {name}")));
        }
    }

    let Some(item) = account.user.item_or_gone(&id.to_string()) else {
        return Err(named_error("ITEM_NOT_FOUND"));
    };
    if item.phase(now, &account.timings) != Phase::Ready {
        let detail = "This torrent has no files to request. It has not finished downloading, \
                      or it failed, expired or was removed.";
        return Err(error("DOWNLOAD_NOT_CACHED", detail));
    }
    let mut files = item.files.iter();
    let Some(file) = files.find(|file| u64::from(file.id) == file_id) else {
        let detail = "File not found in this torrent. Please check the file ID and try again.";
        return Err(error("ITEM_NOT_FOUND", detail));
    };
    if account.user.quota_spent {
        return Err(limit_error(api, account, "DAILY_BANDWIDTH_LIMIT_EXCEEDED"));
    }
    let url = api.host.link(&item.id, file.served(&item.hash));
    if redirect {
        return Ok(Reply::new(307, None).with("location", &url));
    }
    Ok(success(
        "Torrent download requested successfully.",
        url.into(),
    ))
}

fn control(account: &mut Account, ask: &Ask) -> Result<Reply, Reply> {
    let body = ask.json.clone().unwrap_or_default();
    let (operation, id) = (body["operation"].as_str(), body["torrent_id"].as_u64());
    let (Some("delete"), Some(id)) = (operation, id) else {
        return Err(not_modelled("anything but the delete of one torrent"));
    };
    let id = id.to_string();
    if account.change(&id, Call::Control).is_none() {
        // Measured in late 2026. Before that it was a 500, and the document says 409.
        return Err(named_error("ITEM_NOT_FOUND"));
    }
    account.remove(&id);
    account.deleted.push(id);
    Ok(success("Torrent deleted successfully.", Value::Null))
}

fn queued(api: &Api, account: &Account, ask: &Ask) -> Result<Reply, Reply> {
    let wanted = number(ask, "id")?;
    let offset = number(ask, "offset")?.unwrap_or(0);
    let limit = number(ask, "limit")?.unwrap_or(1000);
    let torrents = ask.param("type").is_none_or(|kind| kind == "torrent");
    let mut entries: Vec<Value> = account
        .user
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
