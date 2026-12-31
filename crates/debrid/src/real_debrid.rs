//! Real-Debrid, from <https://api.real-debrid.com/>.

use std::time::Duration;

use infinidysk_core::InfoHash;
use infinidysk_core::torrent::Source;
use reqwest::header::HeaderName;
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Number;

use crate::api::{Answer, Api, count, unix};
use crate::error::{Error, explanation};
use crate::gate::{Limits, Urgency};
use crate::listing::{Entries, Listed, whole};
use crate::net::{header, retry_after};
use crate::remote::{
    FileRef, FileState, Lookup, Profile, Remote, RemoteFile, RemoteFileId, RemoteId, RemoteState,
    compatible, split_path,
};

pub(crate) const ORIGIN: &str = "https://api.real-debrid.com/rest/1.0/";
/// The documented limit is 250 calls a minute, and refused calls count too. This starts at
/// most 220.
pub(crate) const LIMITS: Limits = Limits {
    concurrent: 4,
    every: Duration::from_millis(333),
    burst: 40,
};
/// Items per page when the whole list is read.
const LIST: u64 = 1000;
const TOTAL: HeaderName = HeaderName::from_static("x-total-count");
const PAUSE: Duration = Duration::from_mins(1);
/// Most links opened to find a file whose link is not where the documentation suggests.
// ponytail: the place is not remembered, so each new link to such a file searches again.
const MAX_SEARCH: usize = 64;

const DENIED: &str =
    "Real-Debrid denies this account access. It may be locked or without a premium plan.";

#[derive(Deserialize)]
struct Problem {
    error: String,
    error_code: Option<i64>,
}

/// Sends `request`. Every documented error becomes one of ours.
async fn call(api: &Api, urgency: &Urgency, request: RequestBuilder) -> Result<Answer, Error> {
    settled(api, api.send(urgency, request).await?)
}

fn settled(api: &Api, answer: Answer) -> Result<Answer, Error> {
    if answer.status.is_success() {
        return Ok(answer);
    }
    let error = match answer.json::<Problem>() {
        Some(problem) => refusal(api, &answer, &problem),
        None => by_status(&answer),
    };
    if let Error::Throttled { after } = error {
        api.pause(after);
    }
    Err(error)
}

fn throttled(answer: &Answer) -> Error {
    Error::Throttled {
        after: retry_after(&answer.headers).unwrap_or(PAUSE),
    }
}

/// The error behind a status that means the same with or without an explanation. The last
/// two are not in the documentation, but public clients rely on them: too many active
/// downloads, and a torrent that may not be added.
fn by_status(answer: &Answer) -> Error {
    match answer.status.as_u16() {
        429 => throttled(answer),
        509 => Error::Busy,
        451 => Error::Refused("Real-Debrid does not allow this torrent.".to_owned()),
        _ => answer.unexplained(),
    }
}

/// The error behind a documented error code, or behind the status without one.
fn refusal(api: &Api, answer: &Answer, problem: &Problem) -> Error {
    let plan = |why: &str| Error::Plan(why.to_owned());
    let failing = |why: &str| Error::unavailable(why);
    match problem.error_code {
        Some(8 | 10..=13) => Error::Unauthorized,
        Some(9) => plan(DENIED),
        Some(20) => plan("Real-Debrid allows this only with a premium account."),
        Some(14) => plan("Real-Debrid has locked this account."),
        Some(15) => plan("This Real-Debrid account is not activated."),
        Some(22) => plan("Real-Debrid does not allow this account from this IP address."),
        Some(5 | 34) => throttled(answer),
        Some(21) => Error::Busy,
        Some(18 | 23 | 36) => Error::Quota { until: None },
        Some(1 | 2 | 16 | 26 | 28 | 29 | 30 | 35) => {
            Error::Refused(explanation(&problem.error, api.token()).map_or_else(
                || "Real-Debrid refused the request.".to_owned(),
                |why| format!("Real-Debrid refused the request: {why}"),
            ))
        }
        // The torrent runs already, so look before anything else.
        Some(33) => failing("Real-Debrid already has this torrent active"),
        Some(3 | 4 | 37) => failing("Real-Debrid no longer offers this function"),
        // The item can still say "downloaded" when its file is gone. No use to try again.
        Some(24) => Error::Refused("Real-Debrid no longer has this file.".to_owned()),
        Some(17 | 19 | 25) => failing("Real-Debrid cannot serve this file right now"),
        Some(-1 | 6 | 7 | 27 | 31 | 32) => failing("Real-Debrid could not handle the request"),
        _ => match answer.status {
            StatusCode::UNAUTHORIZED => Error::Unauthorized,
            StatusCode::FORBIDDEN => plan(DENIED),
            _ => by_status(answer),
        },
    }
}

fn read<T: DeserializeOwned>(answer: &Answer) -> Result<T, Error> {
    let odd = Error::Malformed("data that does not match its documentation");
    answer.json().ok_or(odd)
}

#[derive(Deserialize)]
struct User {
    id: u64,
    #[serde(rename = "type")]
    plan: String,
    expiration: Option<String>,
}

pub(crate) async fn profile(api: &Api, urgency: &Urgency) -> Result<Profile, Error> {
    let answer = call(api, urgency, api.request(Method::GET, "user")?).await?;
    let user: User = read(&answer)?;
    Ok(Profile {
        user_id: user.id.to_string(),
        paid: user.plan == "premium",
        plan: match user.plan.as_str() {
            "premium" => "Premium",
            "free" => "Free",
            _ => "Unknown",
        }
        .to_owned(),
        expires_at: unix(user.expiration.as_deref()),
        cooldown_until: None,
        max_torrent_bytes: None,
    })
}

#[derive(Deserialize)]
struct Item {
    id: String,
    filename: Option<String>,
    original_filename: Option<String>,
    hash: String,
    bytes: Option<Number>,
    progress: Option<Number>,
    status: String,
    added: Option<String>,
    speed: Option<Number>,
    seeders: Option<Number>,
    #[serde(default)]
    files: Vec<ItemFile>,
    #[serde(default)]
    links: Vec<String>,
}

#[derive(Deserialize)]
struct ItemFile {
    id: u64,
    path: String,
    bytes: u64,
    selected: u8,
}

/// `item`, or `None` when it names no v1 torrent and so cannot be one of ours.
fn remote(item: Item) -> Option<Remote> {
    let state = match item.status.as_str() {
        "magnet_conversion" => RemoteState::Resolving,
        "waiting_files_selection" => RemoteState::NeedsSelection,
        "downloaded" => RemoteState::Complete,
        "magnet_error" => failed("could not read the magnet link"),
        "virus" => failed("found a virus in the torrent"),
        "dead" => failed("found no one who shares the torrent"),
        "error" => failed("failed to fetch the torrent"),
        // Queued, downloading, compressing and uploading, and any later addition.
        _ => {
            let total = count(item.bytes.as_ref());
            RemoteState::Downloading {
                done: total / 100 * count(item.progress.as_ref()).min(100),
                total,
                speed: count(item.speed.as_ref()),
                seeds: u32::try_from(count(item.seeders.as_ref())).unwrap_or(u32::MAX),
            }
        }
    };
    let name = item.original_filename.filter(|n| !n.is_empty());
    Some(Remote {
        id: item.id.into(),
        hash: item.hash.parse().ok()?,
        name: name.or(item.filename).unwrap_or_default(),
        state,
        files: item
            .files
            .into_iter()
            .map(|f| RemoteFile {
                id: f.id.to_string().into(),
                path: split_path(&f.path),
                size: f.bytes,
                selected: f.selected != 0,
            })
            .collect(),
        added_at: unix(item.added.as_deref()),
    })
}

fn failed(why: &str) -> RemoteState {
    RemoteState::Failed(format!("Real-Debrid {why}."))
}

/// The item's own path below the API. An id goes into a path, so it may hold nothing that
/// leads elsewhere.
fn item_path(prefix: &str, id: &RemoteId) -> Result<String, Error> {
    let id = id.as_str();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Error::Malformed("an id that is no Real-Debrid id"));
    }
    Ok(format!("torrents/{prefix}/{id}"))
}

/// The item with its host links, or `None` when the service says that it does not exist.
async fn info(
    api: &Api,
    urgency: &Urgency,
    id: &RemoteId,
) -> Result<Option<(Remote, Vec<String>)>, Error> {
    let request = api.request(Method::GET, &item_path("info", id)?)?;
    let answer = api.send(urgency, request).await?;
    if answer.status == StatusCode::NOT_FOUND
        && answer.json::<Problem>().and_then(|p| p.error_code) == Some(7)
    {
        return Ok(None);
    }
    let answer = settled(api, answer)?;
    let mut item: Item = read(&answer)?;
    if item.id != id.as_str() {
        return Err(Error::Malformed("another item than the requested one"));
    }
    let links = std::mem::take(&mut item.links);
    remote(item)
        .map(|remote| Some((remote, links)))
        .ok_or(Error::Malformed("an item without an info hash"))
}

pub(crate) async fn lookup(api: &Api, urgency: &Urgency, id: &RemoteId) -> Result<Lookup, Error> {
    let item = info(api, urgency, id).await?;
    Ok(item.map_or(Lookup::Gone, |(remote, _)| Lookup::Found(remote)))
}

/// Items `offset..` of the list, at most `limit`, and the length of the whole list. The
/// list never names files.
pub(crate) async fn list(
    api: &Api,
    urgency: &Urgency,
    offset: u64,
    limit: u64,
) -> Result<Entries, Error> {
    let request = api
        .request(Method::GET, "torrents")?
        .query(&[("offset", offset), ("limit", limit)]);
    let answer = call(api, urgency, request).await?;
    let total = header(&answer.headers, &TOTAL).and_then(|t| t.parse().ok());
    // An empty list has no content to send.
    let items: Vec<Item> = if answer.status == StatusCode::NO_CONTENT && total.unwrap_or(0) == 0 {
        Vec::new()
    } else {
        read(&answer)?
    };
    let listed = items.into_iter().map(|item| Listed {
        id: item.id.clone(),
        remote: remote(item),
    });
    Ok((listed.collect(), total))
}

/// Everything the account holds of `hash`, with details.
pub(crate) async fn find(
    api: &Api,
    urgency: &Urgency,
    hash: InfoHash,
) -> Result<Vec<Remote>, Error> {
    let listed = whole(LIST, |at| Box::pin(list(api, urgency, at, LIST))).await?;
    let mut found = Vec::new();
    for entry in listed.into_iter().filter_map(|l| l.remote) {
        if entry.hash == hash
            && let Lookup::Found(remote) = lookup(api, urgency, &entry.id).await?
        {
            found.push(remote);
        }
    }
    Ok(found)
}

#[derive(Deserialize)]
struct Created {
    id: String,
}

/// Adds a torrent that the service may then download. There is no strict form of this, so
/// a caller without that permission must not get here.
pub(crate) async fn add(api: &Api, urgency: &Urgency, source: &Source) -> Result<RemoteId, Error> {
    let request = match source.torrent() {
        Some(torrent) => api
            .request(Method::PUT, "torrents/addTorrent")?
            .body(torrent.to_vec()),
        None => api
            .request(Method::POST, "torrents/addMagnet")?
            .form(&[("magnet", source.magnet().to_uri())]),
    };
    let created: Created = read(&call(api, urgency, request).await?)?;
    Ok(created.id.into())
}

/// Tells the service which files to fetch, which starts the download.
pub(crate) async fn select(
    api: &Api,
    urgency: &Urgency,
    id: &RemoteId,
    files: &[RemoteFileId],
) -> Result<(), Error> {
    let (remote, _) = info(api, urgency, id).await?.ok_or(Error::Gone)?;
    if remote.state == RemoteState::Resolving {
        return Err(Error::unavailable(
            "Real-Debrid does not know the files yet",
        ));
    }
    let mut chosen: Vec<&RemoteFile> = Vec::new();
    for file in &remote.files {
        if files.contains(&file.id) {
            chosen.push(file);
        }
    }
    if files.is_empty() || chosen.len() != files.len() {
        return Err(Error::Refused(
            "The selected files are not the files of this torrent.".to_owned(),
        ));
    }
    if chosen
        .iter()
        .any(|file| has_twin(file, chosen.iter().copied()))
    {
        return Err(Error::Refused(
            "Two selected files have the same name and size, and Real-Debrid gives no way to \
             tell them apart."
                .to_owned(),
        ));
    }
    if remote.state != RemoteState::NeedsSelection {
        // Selected before, perhaps by a call whose answer got lost.
        let same = remote
            .files
            .iter()
            .all(|f| f.selected == files.contains(&f.id));
        return if same {
            Ok(())
        } else {
            Err(Error::Refused(
                "This torrent is already in the account with other files selected.".to_owned(),
            ))
        };
    }
    let ids: Vec<&str> = files.iter().map(RemoteFileId::as_str).collect();
    let request = api
        .request(Method::POST, &item_path("selectFiles", id)?)?
        .form(&[("files", ids.join(","))]);
    // 204, or 202 when it was done before.
    call(api, urgency, request).await.map(drop)
}

/// Whether another of `files` could have the same link name and size as `file`.
fn has_twin<'a>(file: &RemoteFile, files: impl IntoIterator<Item = &'a RemoteFile>) -> bool {
    files.into_iter().any(|other| {
        other.id != file.id && other.size == file.size && compatible(base(other), base(file))
    })
}

fn base(file: &RemoteFile) -> &str {
    file.path.last().map_or("", String::as_str)
}

/// The selected files of `remote` and the place of `file` among them. Fails unless the item
/// has one link for each, as an archive in their place is another file.
fn linked<'a>(
    remote: &'a Remote,
    links: &[String],
    file: &FileRef,
) -> Result<(Vec<&'a RemoteFile>, usize), Error> {
    let selected: Vec<&RemoteFile> = remote.files.iter().filter(|f| f.selected).collect();
    let place = selected
        .iter()
        .position(|f| f.id == file.file)
        .ok_or(Error::Changed)?;
    if links.len() < selected.len() {
        return Err(Error::Refused(
            "Real-Debrid packed several files of this torrent into one archive.".to_owned(),
        ));
    }
    let repeated = (1..links.len()).any(|i| links[..i].contains(&links[i]));
    if links.len() > selected.len() || repeated {
        return Err(Error::Refused(
            "Real-Debrid does not give each file of this torrent its own link.".to_owned(),
        ));
    }
    Ok((selected, place))
}

/// The order in which to try the links of an item for the file at `place`.
fn likely_first(place: usize, links: usize) -> impl Iterator<Item = usize> {
    std::iter::once(place).chain((0..links).filter(move |&i| i != place))
}

#[derive(Deserialize)]
struct Checked {
    filename: String,
    filesize: u64,
    supported: u8,
}

/// Whether the file behind a link of `file`'s item is still there. Makes no delivery link
/// and uses no traffic.
///
/// The order of the links is only a hint. So a dead link proves that this very file is
/// missing only once every other link is known to lead to another file.
pub(crate) async fn check(
    api: &Api,
    urgency: &Urgency,
    file: &FileRef,
) -> Result<FileState, Error> {
    let Some((remote, links)) = info(api, urgency, &file.remote).await? else {
        return Ok(FileState::Missing);
    };
    let listed = file.listed(&remote)?;
    if listed != FileState::Present {
        return Ok(listed);
    }
    let (selected, place) = linked(&remote, &links, file)?;
    if has_twin(selected[place], selected.iter().copied()) || links.len() > MAX_SEARCH {
        return Ok(FileState::Unknown);
    }
    let (mut missing, mut unknown) = (false, false);
    for i in likely_first(place, links.len()) {
        let request = api
            .request(Method::POST, "unrestrict/check")?
            .form(&[("link", &links[i])]);
        let answer = api.send(urgency, request).await?;
        if answer.status.is_success() {
            let found: Checked = read(&answer)?;
            let ours =
                found.filesize == file.size && compatible(&found.filename, base(selected[place]));
            if found.supported == 0 || found.filesize == 0 {
                unknown = true;
            } else if ours {
                return Ok(FileState::Present);
            }
            continue;
        }
        let code = answer.json::<Problem>().map(|problem| problem.error_code);
        match (answer.status, code) {
            // The documented "File unavailable", and a resource that does not exist.
            (_, Some(Some(7 | 24 | 35))) | (StatusCode::NOT_FOUND, Some(None)) => missing = true,
            // The host is down for a while, or the answer explains nothing.
            (_, Some(Some(17 | 19 | 25) | None)) => unknown = true,
            (status, None) if !matches!(status.as_u16(), 429) => unknown = true,
            _ => {
                settled(api, answer)?;
            }
        }
    }
    Ok(if missing && !unknown {
        FileState::Missing
    } else {
        FileState::Unknown
    })
}

#[derive(Deserialize)]
struct Unrestricted {
    filename: String,
    filesize: u64,
    download: String,
}

/// A new delivery link for `file`, after checking that the account still holds it. The
/// order of the item's links is a hint. Name and size decide.
pub(crate) async fn link(api: &Api, urgency: &Urgency, file: &FileRef) -> Result<Url, Error> {
    let (remote, links) = info(api, urgency, &file.remote).await?.ok_or(Error::Gone)?;
    file.confirm(&remote)?;
    let (selected, place) = linked(&remote, &links, file)?;
    if has_twin(selected[place], selected.iter().copied()) {
        return Err(Error::Refused(
            "Another file of this torrent has the same name and size, and Real-Debrid gives no \
             way to tell them apart."
                .to_owned(),
        ));
    }
    for i in likely_first(place, links.len()).take(MAX_SEARCH) {
        let request = api
            .request(Method::POST, "unrestrict/link")?
            .form(&[("link", &links[i])]);
        let link: Unrestricted = read(&call(api, urgency, request).await?)?;
        if link.filesize == file.size && compatible(&link.filename, base(selected[place])) {
            return link
                .download
                .parse()
                .map_err(|_| Error::Malformed("no file link"));
        }
    }
    Err(Error::Refused(
        "None of Real-Debrid's links for this torrent has the name and size of this file."
            .to_owned(),
    ))
}
