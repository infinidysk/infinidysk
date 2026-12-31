//! Real-Debrid, from its API page and what others measured.

use std::time::Duration;

use serde_json::{Value, json};

use super::account::{Account, Item, Phase, Supply};
use super::api::{Api, Ask, Reply, not_modelled};
use super::content::{Pack, media_type, parse_magnet};
use super::faults::Call;
use super::{InstantAvailability, RepeatAdd};

/// The documented error numbers with the status and word they come with.
// Measured: that the text is a word, and the rows marked with a star. MODEL: the others.
#[rustfmt::skip] // One error per line reads as the table it is.
const ERRORS: &[(i32, u16, &str)] = &[
    (-1, 500, "internal_error"),
    (1, 400, "parameter_missing"), // *
    (2, 400, "bad_parameter_value"),
    (3, 404, "unknown_method"),
    (4, 405, "method_not_allowed"),
    (5, 429, "slow_down"),
    (6, 503, "ressource_unreachable"),
    (7, 404, "unknown_ressource"), // *
    (8, 401, "bad_token"), // *
    (9, 403, "permission_denied"),
    (10, 401, "two_factor_authentication_needed"),
    (11, 401, "two_factor_authentication_pending"),
    (12, 401, "invalid_login"),
    (13, 401, "invalid_password"),
    (14, 403, "account_locked"),
    (15, 403, "account_not_activated"),
    (16, 503, "unsupported_hoster"),
    (17, 503, "hoster_in_maintenance"),
    (18, 503, "hoster_limit_reached"),
    (19, 503, "hoster_unavailable"), // *
    (20, 403, "hoster_not_available_for_free_users"),
    (21, 509, "too_many_active_downloads"), // * (the status)
    (22, 403, "ip_address_not_allowed"),
    (23, 503, "traffic_exhausted"),
    (24, 503, "unavailable_file"), // * (the word)
    (25, 503, "service_unavailable"),
    (26, 400, "upload_too_big"),
    (27, 400, "upload_error"),
    (28, 400, "file_not_allowed"),
    (29, 400, "torrent_too_big"),
    (30, 400, "torrent_file_invalid"),
    (31, 202, "action_already_done"),
    (32, 400, "image_resolution_error"),
    (33, 503, "torrent_already_active"),
    (34, 429, "too_many_requests"), // *
    (35, 451, "infringing_file"), // *
    (36, 503, "fair_usage_limit"),
    (37, 403, "disabled_endpoint"), // *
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
// Measured: both. `split` is the largest size of a link.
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
    if account.user.request("", now).1.is_err() {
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
            // Measured: 404 for an unknown id, and for a new one at first.
            let item = account.user.item(id).filter(|item| item.appears <= now);
            let item = item.ok_or_else(|| error(7))?;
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
            // Measured: the request body is the torrent file itself.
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
            account.change(id, Call::Control).ok_or_else(|| error(7))?;
            account.remove(id);
            account.deleted.push((*id).to_owned());
            Ok(Reply::new(204, None))
        }
        ("POST", ["unrestrict", "link"]) => unrestrict(api, account, ask, now),
        ("GET", ["disable_access_token"]) => {
            account.revoke_token();
            Ok(Reply::new(204, None))
        }
        _ if call(ask) != Call::Other => Err(error(4)),
        (_, [group, ..]) if NOT_MODELLED.contains(group) => Err(not_modelled(&ask.path)),
        _ => Err(error(3)),
    }
}

fn user(api: &Api, account: &Account, now: Duration) -> Reply {
    let left = if account.user.subscribed {
        Duration::from_hours(30 * 24)
    } else {
        Duration::ZERO
    };
    let body = json!({
        "id": account.user.id,
        "username": format!("placeholder-user-{}", account.user.id),
        "email": "user@example.com",
        "points": 0,
        "locale": "en",
        "avatar": "https://example.com/avatar.png",
        "type": if account.user.subscribed { "premium" } else { "free" },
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
    if !account.user.subscribed {
        return Err(error(9));
    }
    if account.user.adds.hit(now).is_err() {
        return Err(error(34));
    }
    if account.active(now) >= api.options.active_limit {
        return Err(error(21));
    }
    let known = account.user.items.iter().find(|item| item.hash == hash);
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
    if !account.user.subscribed {
        return Err(error(9));
    }
    let timings = account.timings;
    let item = account.user.item(id).filter(|item| item.appears <= now);
    let item = item.ok_or_else(|| error(7))?;
    let wanted = ask.field("files").ok_or_else(|| error(1))?;
    match item.phase(now, &timings) {
        Phase::Waiting => {}
        // Measured: a 404 about a missing parameter while the files are not known, even
        // when the client sent it.
        Phase::Resolving => return Err(not_found(1)),
        // Measured: a second selection changes nothing and looks like the first. The page
        // speaks of a 202.
        _ => return Err(Reply::new(204, None)),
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
            .ok_or_else(|| not_found(2))?
    };
    if let Some(item) = account.change(id, Call::Select) {
        if item.cached() && !item.is_usual_choice(&chosen) {
            item.supply = Supply::Download { rate: 10_000_000 };
        }
        item.select(&chosen, now + timings.queue);
        if item.supply != Supply::Cached {
            let hash = item.hash.clone();
            account.downloads_started.push(hash);
        }
    }
    Ok(Reply::new(204, None))
}

/// Documented: "404 Wrong parameter (invalid file id(s))".
fn not_found(number: i32) -> Reply {
    let mut reply = error(number);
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
        .filter(|item| !only_active || item.is_active(now, &account.timings))
        .collect();
    let total = items.len() as u64;
    // Documented: `page` wins over `offset`. MODEL: pages count from 1, and 0 is refused.
    let offset = match number("page")? {
        Some(0) => return Err(error(2)),
        Some(page) => (page - 1).saturating_mul(limit),
        // Measured: an offset past the end gives an empty page.
        None => number("offset")?.unwrap_or(0),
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
        // Measured: `uploading` follows a download. Its progress starts again at 0, and the
        // links arrive one by one.
        Phase::Finishing { done } => ("uploading", total.saturating_mul(u64::from(*done)) / 1000),
        // Measured: an item stays `downloaded` when its files are gone.
        Phase::Ready | Phase::Expired => ("downloaded", total),
        Phase::Failed { done, state } => (state.as_str(), *done),
    };
    let arrived = match &phase {
        Phase::Ready | Phase::Expired => item.links.len(),
        Phase::Finishing { done } => item.links.len() * *done as usize / 1000,
        _ => 0,
    };
    let links = item.links[..arrived].iter().map(|(id, _)| host_link(id));
    let links: Vec<String> = links.collect();
    // Measured: a magnet is called "Magnet" until its files are known, and an item with one
    // selected file is called like that file.
    let known = phase != Phase::Resolving;
    let mut chosen = item.files.iter().filter(|file| file.selected);
    let name = match (known, chosen.next(), chosen.next()) {
        (false, ..) => "Magnet",
        (true, Some(only), None) => only.name(),
        _ => item.name(),
    };
    let mut body = json!({
        "id": item.id,
        "filename": name,
        "hash": item.hash,
        // Documented: the size of the selected files only.
        "bytes": total,
        "host": HOST,
        "split": SPLIT,
        "progress": percent(done, total),
        "status": status,
        "added": api.clock.json_date(item.added),
        "links": links,
    });
    // Documented: these three are only there in some states.
    if status == "downloaded" {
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

/// Measured: a percentage with a fraction, not the documented integer.
fn percent(done: u64, total: u64) -> Value {
    let tenths = (u128::from(done) * 1000).checked_div(u128::from(total));
    let tenths = tenths.and_then(|t| u32::try_from(t).ok()).unwrap_or(0);
    if tenths % 10 == 0 {
        json!(tenths / 10)
    } else {
        json!(f64::from(tenths) / 10.0)
    }
}

/// An item as its own page shows it.
// Measured: one object. The page draws an array around it, which contradicts its own rule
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
    body["original_filename"] = json!(if known { item.name() } else { "Magnet" });
    body["original_bytes"] = json!(if known { original } else { 0 });
    body["files"] = files.into();
    body
}

fn host_link(id: &str) -> String {
    format!("https://{HOST}/d/{id}")
}

fn unrestrict(api: &Api, account: &Account, ask: &Ask, now: Duration) -> Result<Reply, Reply> {
    let link = ask.field("link").ok_or_else(|| error(1))?;
    if !account.user.subscribed {
        return Err(error(20));
    }
    // Measured: a link works on after its item is deleted, and a complete item can have
    // links that are dead.
    let items = account.user.items.iter().chain(&account.user.gone);
    let (item, served) = items
        .flat_map(|item| item.links.iter().map(move |link| (item, link)))
        .find(|(_, (id, _))| host_link(id) == link)
        .map(|(item, (_, served))| (item, served))
        .ok_or_else(|| error(24))?;
    match item.phase(now, &account.timings) {
        Phase::Ready => {}
        Phase::Expired => return Err(error(19)),
        _ => return Err(error(24)),
    }
    let url = api.host.link(&item.id, served.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_has_a_fraction_only_when_it_needs_one() {
        assert_eq!(percent(1, 3).to_string(), "33.3");
        assert_eq!(percent(3, 3).to_string(), "100");
        assert_eq!(percent(0, 0).to_string(), "0");
    }
}
