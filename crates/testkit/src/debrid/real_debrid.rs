//! Real-Debrid, from its API page. Comments say `Documented:` where the page asks for
//! something surprising, and `MODEL:` where it does not say.

use std::time::Duration;

use serde_json::{Value, json};

use super::account::{Account, Item, Phase, Supply};
use super::api::{Api, Ask, Reply, not_modelled};
use super::content::{Pack, media_type, parse_magnet};
use super::faults::Call;
use super::{InstantAvailability, RepeatAdd};

/// The documented error numbers with their text.
// MODEL: the status of each number. The page gives a status and a number separately, and
// joins them only in the description of single endpoints.
const ERRORS: &[(i32, u16, &str)] = &[
    (-1, 500, "Internal error"),
    (1, 400, "Missing parameter"),
    (2, 400, "Bad parameter value"),
    (3, 404, "Unknown method"),
    (4, 405, "Method not allowed"),
    (5, 429, "Slow down"),
    (6, 503, "Ressource unreachable"),
    (7, 404, "Resource not found"),
    (8, 401, "Bad token"),
    (9, 403, "Permission denied"),
    (10, 401, "Two-Factor authentication needed"),
    (11, 401, "Two-Factor authentication pending"),
    (12, 401, "Invalid login"),
    (13, 401, "Invalid password"),
    (14, 403, "Account locked"),
    (15, 403, "Account not activated"),
    (16, 503, "Unsupported hoster"),
    (17, 503, "Hoster in maintenance"),
    (18, 503, "Hoster limit reached"),
    (19, 503, "Hoster temporarily unavailable"),
    (20, 403, "Hoster not available for free users"),
    (21, 503, "Too many active downloads"),
    (22, 403, "IP Address not allowed"),
    (23, 503, "Traffic exhausted"),
    (24, 503, "File unavailable"),
    (25, 503, "Service unavailable"),
    (26, 400, "Upload too big"),
    (27, 400, "Upload error"),
    (28, 400, "File not allowed"),
    (29, 400, "Torrent too big"),
    (30, 400, "Torrent file invalid"),
    (31, 202, "Action already done"),
    (32, 400, "Image resolution error"),
    (33, 503, "Torrent already active"),
    (34, 429, "Too many requests"),
    (35, 403, "Infringing file"),
    (36, 503, "Fair Usage Limit"),
    (37, 403, "Disabled endpoint"),
];

/// Documented groups of endpoints this simulation does not answer, or not all of.
const NOT_MODELLED: &[&str] = &[
    "downloads",
    "hosts",
    "settings",
    "streaming",
    "time",
    "traffic",
    "unrestrict",
];

/// Documented: the most entries of one list page, and how many come without a `limit`.
const LARGEST_PAGE: u64 = 5000;
const PAGE: u64 = 100;
// MODEL: the host of generated links, and the unit of `split`, which is their largest size.
const HOST: &str = "real-debrid.com";
const SPLIT: u64 = 2000;

fn error(number: i32) -> Reply {
    ERRORS
        .iter()
        .find(|(known, ..)| *known == number)
        .map_or_else(
            || not_modelled(&format!("the error {number}")),
            |(_, status, text)| {
                Reply::json(*status, json!({ "error": text, "error_code": number }))
            },
        )
}

/// An error by its number as text, for a fault.
pub(super) fn numbered_error(number: &str) -> Reply {
    number
        .parse()
        .map_or_else(|_| not_modelled(&format!("the error {number}")), error)
}

/// The verb and the path below the API's base.
fn target(ask: &Ask) -> (&str, Vec<&str>) {
    // Documented: a client may send any verb as a header.
    let verb = ask
        .headers
        .get("x-http-verb")
        .and_then(|verb| verb.to_str().ok())
        .unwrap_or(&ask.method);
    let path = ask.path.strip_prefix("/rest/1.0/").unwrap_or_default();
    (verb, path.trim_end_matches('/').split('/').collect())
}

pub(super) fn call(ask: &Ask) -> Call {
    match target(ask).1.as_slice() {
        ["user"] => Call::User,
        ["torrents"] => Call::List,
        ["torrents", "info", _] => Call::Item,
        ["torrents", "instantAvailability", ..] => Call::Cached,
        ["torrents", "activeCount" | "availableHosts"] => Call::Limits,
        ["torrents", "addTorrent" | "addMagnet"] => Call::Add,
        ["torrents", "selectFiles", _] => Call::Select,
        ["torrents", "delete", _] => Call::Control,
        ["unrestrict", "link"] => Call::Link,
        _ => Call::Other,
    }
}

pub(super) fn answer(api: &Api, ask: &Ask) -> Reply {
    let now = api.clock.now();
    let mut account = api.account();
    // Documented: refused requests count in the limit as well.
    if account.requests.hit(now).is_err() {
        // MODEL: without a Retry-After.
        return error(34);
    }
    // Documented: the token may come as a parameter instead of a header.
    let token = ask.bearer().or_else(|| ask.param("auth_token"));
    if token != Some(account.token.as_str()) || !account.token_works {
        return error(8);
    }
    let reply = handle(api, &mut account, ask, now).unwrap_or_else(|refusal| refusal);
    drop(account);
    if ask.method == "GET" && reply.status == 200 {
        return tagged(ask, reply);
    }
    reply
}

/// Documented: the API sends an `ETag` and honors `If-None-Match`.
fn tagged(ask: &Ask, reply: Reply) -> Reply {
    let text = reply.body.as_ref().map(Value::to_string);
    let digest = super::bencode::sha1_hex(text.unwrap_or_default().as_bytes());
    let etag = format!("\"{digest}\"");
    let known = ask.headers.get("if-none-match");
    if known.is_some_and(|known| known.as_bytes() == etag.as_bytes()) {
        return Reply::new(304, None).with("etag", &etag);
    }
    reply.with("etag", &etag)
}

fn handle(api: &Api, account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let (verb, path) = target(ask);
    match (verb, path.as_slice()) {
        ("GET", ["user"]) => Ok(user(api, account, now)),
        ("GET", ["torrents"]) => list(api, account, ask, now),
        ("GET", ["torrents", "info", id]) => {
            // MODEL: an unknown id. The page gives this endpoint no 404.
            let item = account.item(id).ok_or_else(|| error(7))?;
            Ok(Reply::json(200, info(api, account, item, now)))
        }
        ("GET", ["torrents", "instantAvailability", hashes @ ..]) => Ok(availability(api, hashes)),
        ("GET", ["torrents", "activeCount"]) => Ok(Reply::json(
            200,
            json!({ "nb": account.active(now), "limit": api.options.active_limit }),
        )),
        ("GET", ["torrents", "availableHosts"]) => Ok(Reply::json(
            200,
            json!([{ "host": HOST, "max_file_size": SPLIT }]),
        )),
        ("PUT", ["torrents", "addTorrent"]) => {
            // MODEL: the request body is the torrent file itself.
            let pack = Pack::from_torrent(&ask.body).ok_or_else(|| error(30))?;
            api.submitted(pack.hash(), &ask.body);
            let name = pack.name().to_owned();
            let hash = pack.hash().to_owned();
            add(api, account, ask, (hash, Some(name), None, Some(pack)), now)
        }
        ("POST", ["torrents", "addMagnet"]) => {
            let magnet = ask.field("magnet").ok_or_else(|| error(1))?;
            let (hash, name) = parse_magnet(magnet).ok_or_else(|| error(2))?;
            api.submitted(&hash, magnet.as_bytes());
            let magnet = Some(magnet.to_owned());
            add(api, account, ask, (hash, name, magnet, None), now)
        }
        ("POST", ["torrents", "selectFiles", id]) => select(account, ask, id, now),
        ("DELETE", ["torrents", "delete", id]) => {
            let hash = match account.change(id, Call::Control) {
                None => return Err(error(7)),
                Some(item) => item.hash.clone(),
            };
            account.remove(id);
            account.deleted.push((*id).to_owned());
            if !api.options.links_outlive_item {
                api.host.end_links(&hash);
            }
            Ok(Reply::new(204, None))
        }
        ("POST", ["unrestrict", "link"]) => unrestrict(api, account, ask, now),
        ("GET", ["disable_access_token"]) => {
            account.token_works = false;
            Ok(Reply::new(204, None))
        }
        _ if call(ask) != Call::Other => Err(error(4)),
        (_, [group, ..]) if NOT_MODELLED.contains(group) => Err(not_modelled(&ask.path)),
        _ => Err(error(3)),
    }
}

fn user(api: &Api, account: &Account, now: Duration) -> Reply {
    let left = if account.subscribed {
        Duration::from_hours(30 * 24)
    } else {
        Duration::ZERO
    };
    let body = json!({
        "id": account.user_id,
        "username": format!("placeholder-user-{}", account.user_id),
        "email": "user@example.com",
        "points": 0,
        "locale": "en",
        "avatar": "https://example.com/avatar.png",
        "type": if account.subscribed { "premium" } else { "free" },
        "premium": left.as_secs(),
        "expiration": api.clock.json_date(now + left),
    });
    Reply::json(200, body)
}

fn availability(api: &Api, hashes: &[&str]) -> Reply {
    match api.options.instant_availability {
        InstantAvailability::Disabled => error(37),
        InstantAvailability::Empty => {
            let known = hashes.iter().map(|hash| (hash.to_lowercase(), json!([])));
            Reply::json(200, Value::Object(known.collect()))
        }
    }
}

type Submitted = (String, Option<String>, Option<String>, Option<Pack>);

fn add(
    api: &Api,
    account: &mut Account,
    ask: &Ask,
    (hash, name, magnet, torrent): Submitted,
    now: Duration,
) -> Result<Reply, Reply> {
    // Documented: 403 also means "not premium".
    if !account.subscribed {
        return Err(error(9));
    }
    if account.active(now) >= api.options.active_limit {
        return Err(error(21));
    }
    let known = account.items.iter().find(|item| item.hash == hash);
    // MODEL: what an add of a hash does that is in the account already.
    let id = match (api.options.repeat_add, known) {
        (RepeatAdd::SameItem, Some(item)) => item.id.clone(),
        (RepeatAdd::Refuse, Some(_)) => return Err(error(33)),
        _ => {
            let source = account.source(hash, name, magnet, torrent);
            let id = account.add(source, now).id.clone();
            account.created.push(id.clone());
            id
        }
    };
    let uri = format!("{}/rest/1.0/torrents/info/{id}", ask.origin);
    Ok(Reply::json(201, json!({ "id": id, "uri": uri })))
}

fn select(account: &mut Account, ask: &Ask, id: &str, now: Duration) -> Result<Reply, Reply> {
    if !account.subscribed {
        return Err(error(9));
    }
    let timings = account.timings;
    let item = account.item(id).ok_or_else(|| error(7))?;
    let wanted = ask.field("files").ok_or_else(|| error(1))?;
    match item.phase(now, &timings) {
        Phase::Waiting => {}
        // MODEL: files cannot be chosen before they are known, and this is the refusal.
        Phase::Resolving => return Err(wrong_files()),
        // Documented: 202 when it is done already.
        _ => return Err(error(31)),
    }
    let known: Vec<u32> = item.files.iter().map(|file| file.id).collect();
    let chosen: Vec<u32> = if wanted == "all" {
        known
    } else {
        // Documented: 404 for an id the torrent does not have.
        wanted
            .split(',')
            .map(|id| id.trim().parse().ok().filter(|id| known.contains(id)))
            .collect::<Option<_>>()
            .ok_or_else(wrong_files)?
    };
    if let Some(item) = account.change(id, Call::Select) {
        item.select(&chosen, now + timings.queue);
        if item.supply != Supply::Cached {
            let hash = item.hash.clone();
            account.downloads_started.push(hash);
        }
    }
    Ok(Reply::new(204, None))
}

/// Documented: "404 Wrong parameter (invalid file id(s))".
fn wrong_files() -> Reply {
    let mut reply = error(2);
    reply.status = 404;
    reply
}

fn list(api: &Api, account: &mut Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let number = |name: &str| {
        ask.param(name)
            .map(|value| value.parse::<u64>().map_err(|_| error(2)))
            .transpose()
    };
    let limit = number("limit")?.unwrap_or(PAGE);
    if limit > LARGEST_PAGE {
        return Err(error(2));
    }
    let only_active = match ask.param("filter") {
        None => false,
        Some("active") => true,
        Some(_) => return Err(error(2)),
    };
    let items: Vec<Item> = account
        .listed(now)
        .into_iter()
        .filter(|item| !only_active || item.phase(now, &account.timings).is_active())
        .collect();
    let total = items.len() as u64;
    // Documented: `page` wins over `offset`. MODEL: pages count from 1.
    let offset = match number("page")? {
        Some(page) => page.saturating_sub(1).saturating_mul(limit),
        None => match number("offset")? {
            // Documented: an offset must be within the total.
            Some(offset) if offset > total => return Err(error(2)),
            offset => offset.unwrap_or(0),
        },
    };
    let page: Vec<Value> = items
        .iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|item| summary(api, account, item, now))
        .collect();
    account.page_served(now);
    let reply = if page.is_empty() && api.options.empty_list_is_204 {
        Reply::new(204, None)
    } else {
        Reply::json(200, page.into())
    };
    Ok(reply.with("x-total-count", &total))
}

/// An item as the list shows it.
fn summary(api: &Api, account: &Account, item: &Item, now: Duration) -> Value {
    let phase = item.phase(now, &account.timings);
    let total = item.total();
    let (status, done) = match &phase {
        Phase::Resolving => ("magnet_conversion", 0),
        Phase::Waiting => ("waiting_files_selection", 0),
        Phase::Queued => ("queued", 0),
        Phase::Downloading { done, .. } => ("downloading", *done),
        // MODEL: which of the documented words follows a download.
        Phase::Finishing => ("uploading", total),
        Phase::Ready => ("downloaded", total),
        Phase::Failed { done, state } => (state.as_str(), *done),
        // MODEL: a torrent whose files are gone.
        Phase::Expired => ("error", total),
    };
    let percent = (u128::from(done) * 100).checked_div(u128::from(total));
    let links: Vec<String> = if phase == Phase::Ready {
        item.links.iter().map(|(id, _)| host_link(id)).collect()
    } else {
        Vec::new()
    };
    let mut body = json!({
        "id": item.id,
        "filename": item.name(),
        "hash": item.hash,
        // Documented: the size of the selected files only.
        "bytes": total,
        "host": HOST,
        "split": SPLIT,
        "progress": u64::try_from(percent.unwrap_or_default()).unwrap_or(100),
        "status": status,
        "added": api.clock.json_date(item.added),
        "links": links,
    });
    // Documented: these three are only there in some states.
    if phase == Phase::Ready {
        body["ended"] = json!(api.clock.json_date(item.ready_at(&account.timings)));
    }
    if ["downloading", "compressing", "uploading"].contains(&status) {
        body["speed"] = json!(match phase {
            Phase::Downloading { speed, .. } => speed,
            _ => 0,
        });
    }
    if ["downloading", "magnet_conversion"].contains(&status) {
        body["seeders"] = json!(match phase {
            Phase::Downloading { seeds, .. } => seeds,
            _ => 0,
        });
    }
    body
}

/// An item as its own page shows it.
// MODEL: one object. The page draws an array around it, which contradicts its own rule
// that a successful call returns an object.
fn info(api: &Api, account: &Account, item: &Item, now: Duration) -> Value {
    let mut body = summary(api, account, item, now);
    let known = item.phase(now, &account.timings) != Phase::Resolving;
    let files: Vec<Value> = item
        .files
        .iter()
        .filter(|_| known)
        .map(|file| {
            // Documented: the path starts with a slash and is inside the torrent.
            let path = match &item.pack {
                Some(pack) if pack.has_folder() && api.options.top_folder => {
                    format!("/{}/{}", pack.name(), file.path)
                }
                _ => format!("/{}", file.path),
            };
            json!({
                "id": file.id,
                "path": path,
                "bytes": file.size,
                "selected": u8::from(file.selected),
            })
        })
        .collect();
    let original: u64 = item.files.iter().map(|file| file.size).sum();
    body["original_filename"] = json!(item.name());
    body["original_bytes"] = json!(if known { original } else { 0 });
    body["files"] = files.into();
    body
}

fn host_link(id: &str) -> String {
    format!("https://{HOST}/d/{id}")
}

fn unrestrict(api: &Api, account: &Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let link = ask.field("link").ok_or_else(|| error(1))?;
    if !account.subscribed {
        return Err(error(20));
    }
    if account.quota_spent {
        return Err(error(36));
    }
    // MODEL: a link works while its item is in the account and complete.
    let served = account
        .items
        .iter()
        .filter(|item| item.phase(now, &account.timings) == Phase::Ready)
        .flat_map(|item| &item.links)
        .find(|(id, _)| host_link(id) == link)
        .map(|(_, served)| served.clone())
        .ok_or_else(|| error(24))?;
    // MODEL: every call makes a new link.
    let url = api.host.link(served.clone());
    let id = super::bencode::sha1_hex(url.as_bytes())[..13].to_uppercase();
    let body = json!({
        "id": id,
        "filename": served.name,
        "mimeType": media_type(&served.name),
        "filesize": served.size,
        "link": link,
        "host": HOST,
        "chunks": 32,
        "crc": 1,
        "download": url,
        "streamable": u8::from(media_type(&served.name).starts_with("video/")),
    });
    Ok(Reply::json(200, body))
}
