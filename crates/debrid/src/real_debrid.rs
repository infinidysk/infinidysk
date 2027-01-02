//! Real-Debrid, from <https://api.real-debrid.com/> and from what public clients found out
//! about it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use infinidysk_core::InfoHash;
use infinidysk_core::torrent::Source;
use jiff::Timestamp;
use reqwest::header::HeaderName;
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Number, Value};

use crate::api::{Answer, Api, Rates, count, unix};
use crate::error::Error;
use crate::gate::Limits;
use crate::listing::{Entries, Listed, whole};
use crate::net::{Fault, header};
use crate::remote::{
    FileRef, FileState, Lookup, Profile, Remote, RemoteFile, RemoteFileId, RemoteId, RemoteState,
    Says, compatible, letters, split_path,
};

pub(crate) const ORIGIN: &str = "https://api.real-debrid.com/rest/1.0/";
/// The documented limit is 250 calls a minute, and refused calls count too. This starts at
/// most 220, and at most 75 for new links, which have a tighter limit of their own.
pub(crate) const RATES: Rates = Rates {
    total: Limits {
        concurrent: 4,
        every: Duration::from_millis(333),
        burst: 40,
    },
    // No limit for one path is known, but for new links.
    path: Limits::rate(Duration::from_millis(333), 40),
    links: (
        "unrestrict/link",
        Limits::rate(Duration::from_millis(1200), 25),
    ),
    careful: Limits::rate(Duration::from_millis(1200), 25),
};
/// Items per page when the whole list is read.
const LIST: u64 = 1000;
const TOTAL: HeaderName = HeaderName::from_static("x-total-count");
/// Most links asked about to find a file whose link is not in its place, or to prove that
/// it is lost.
// ponytail: the place is not remembered, so each new link to such a file searches again.
const MAX_SEARCH: usize = 64;
/// The files that get a link of their own. One other selected file, such as a subtitle,
/// and the service packs the whole selection into one archive.
const STREAMS: [&str; 15] = [
    "avi", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpg", "mpeg", "ts", "webm", "wmv", "mp3",
    "flac", "m4a",
];

pub(crate) fn streams(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ending)| STREAMS.iter().any(|s| s.eq_ignore_ascii_case(ending)))
}

const DENIED: &str =
    "Real-Debrid denies this account access. It may be locked or without a premium plan.";
const BLOCKED: &str = "Real-Debrid calls this torrent an infringing file and refused it. It gives \
                       the same answer for some minutes after many adds.";

const FIREWALL: &str = "Real-Debrid's firewall refused the request";

/// An error answer. `error` is a slug for programs, so it is never shown to anyone.
#[derive(Deserialize)]
struct Problem {
    #[serde(rename = "error")]
    _slug: String,
    error_code: Option<i64>,
}

/// Sends `request`, which counts for `path`. Every documented error becomes one of ours.
async fn call(api: Api<'_>, path: &'static str, request: RequestBuilder) -> Result<Answer, Error> {
    settled(api, api.send(path, request).await?)
}

fn settled(api: Api<'_>, answer: Answer) -> Result<Answer, Error> {
    if answer.status.is_success() {
        api.line.verified();
        return Ok(answer);
    }
    Err(match answer.json::<Problem>() {
        Some(problem) => refusal(api, &answer, &problem),
        None => by_status(api, &answer),
    })
}

/// The error behind a status that means the same with or without an explanation.
fn by_status(api: Api<'_>, answer: &Answer) -> Error {
    // Any other call can get a 451 only from the firewall.
    let torrent = ["torrents/add", "torrents/selectFiles", "unrestrict/"];
    match answer.status.as_u16() {
        429 => api.throttled(answer),
        451 if torrent.iter().any(|path| answer.path.starts_with(path)) => {
            Error::Refused(BLOCKED.to_owned())
        }
        451 => Error::unavailable(FIREWALL),
        509 => Error::Busy,
        _ => answer.unexplained(),
    }
}

/// The error behind an error code, or behind the status without one.
fn refusal(api: Api<'_>, answer: &Answer, problem: &Problem) -> Error {
    let plan = |why: &str| Error::Plan(why.to_owned());
    let refused = |why: &str| Error::Refused(why.to_owned());
    let failing = |why: &str| Error::unavailable(why);
    match problem.error_code {
        Some(8 | 10..=13) => Error::Unauthorized,
        Some(9) if answer.status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => failing(FIREWALL),
        Some(9) => plan(DENIED),
        Some(20) => plan("Real-Debrid allows this only with a premium account."),
        Some(14) => plan("Real-Debrid has locked this account."),
        Some(15) => plan("This Real-Debrid account is not activated."),
        Some(22) => plan("Real-Debrid does not allow this account from this IP address."),
        Some(5 | 34) => api.throttled(answer),
        Some(21) => Error::Busy,
        Some(18 | 23 | 36) => Error::Quota { until: None },
        Some(2 | 16) => refused("Real-Debrid did not understand the request."),
        Some(26 | 29) => refused("This torrent is too large for Real-Debrid."),
        Some(28) => refused("Real-Debrid does not allow this file."),
        Some(30) => refused("Real-Debrid could not read this torrent."),
        Some(35) => refused(BLOCKED),
        // The item can still say "downloaded" when its file is gone.
        Some(24) => refused("Real-Debrid no longer has this file."),
        // The torrent runs already, so look before anything else.
        Some(33) => failing("Real-Debrid already has this torrent active"),
        Some(3 | 4 | 37) => failing("Real-Debrid no longer offers this function"),
        Some(17 | 19 | 25) => failing("Real-Debrid cannot serve this file right now"),
        // Also its answer to a selection before it knows the files.
        Some(-1 | 1 | 6 | 7 | 27 | 31 | 32) => failing("Real-Debrid could not handle the request"),
        _ => match answer.status {
            StatusCode::UNAUTHORIZED => Error::Unauthorized,
            StatusCode::FORBIDDEN => plan(DENIED),
            _ => by_status(api, answer),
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
    /// Seconds left of the plan. The date beside it is local time that calls itself UTC.
    premium: Option<i64>,
}

pub(crate) async fn profile(api: Api<'_>) -> Result<Profile, Error> {
    let answer = call(api, "user", api.request(Method::GET, "user")?).await?;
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
        expires_at: user
            .premium
            .filter(|left| *left > 0)
            .map(|left| Timestamp::now().as_second().saturating_add(left)),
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
        // Queued, downloading, compressing and uploading, and any later addition. In
        // "uploading" the progress starts again at 0.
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
        other_hashes: Vec::new(),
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
    Ok(format!("{prefix}/{id}"))
}

/// The item with its host links, or `None` when the service says that it does not exist.
async fn info(api: Api<'_>, id: &RemoteId) -> Result<Option<(Remote, Vec<String>)>, Error> {
    let path = "torrents/info";
    let request = api.request(Method::GET, &item_path(path, id)?)?;
    let answer = api.send(path, request).await?;
    if answer.status == StatusCode::NOT_FOUND
        && answer.json::<Problem>().and_then(|p| p.error_code) == Some(7)
    {
        return api.line.unknown(id).map(|_| None);
    }
    let answer = settled(api, answer)?;
    let mut item: Item = read(&answer)?;
    if item.id != id.as_str() {
        return Err(Error::Malformed("another item than the requested one"));
    }
    let links = std::mem::take(&mut item.links);
    remote(item)
        .ok_or(Error::Malformed("an item without an info hash"))?
        .with_distinct_files()
        .map(|remote| Some((remote, links)))
}

/// Whether a finished item lacks links, so that its entry in the list decides. When the
/// service fails to store a file, its link never comes. The item's own page can go on to say
/// "downloaded" then, and only the list says "error".
fn lacks_links(remote: &Remote, links: &[String]) -> bool {
    let chosen = remote.files.iter().filter(|f| f.selected).count();
    remote.state == RemoteState::Complete && links.len() < chosen
}

pub(crate) async fn lookup(api: Api<'_>, id: &RemoteId) -> Result<Lookup, Error> {
    let Some((mut remote, links)) = info(api, id).await? else {
        return Ok(Lookup::Gone);
    };
    if lacks_links(&remote, &links) {
        // The newest come first.
        let (listed, _) = list(api, 0, LIST).await?;
        let mut listed = listed.into_iter().filter_map(|entry| entry.remote);
        if let Some(entry) = listed.find(|entry| entry.id == *id)
            && matches!(entry.state, RemoteState::Failed(_))
        {
            remote.state = entry.state;
        }
    }
    Ok(Lookup::Found(remote))
}

/// An empty page has no content, whatever the total says. One client also saw an empty object.
fn items(answer: &Answer) -> Result<Vec<Item>, Error> {
    let nothing = answer.json::<Map<String, Value>>();
    if answer.status == StatusCode::NO_CONTENT || nothing.is_some_and(|fields| fields.is_empty()) {
        return Ok(Vec::new());
    }
    read(answer)
}

/// Items `offset..` of the list, at most `limit`, and the length of the whole list. The
/// list never names files.
pub(crate) async fn list(api: Api<'_>, offset: u64, limit: u64) -> Result<Entries, Error> {
    let mut query = vec![("limit", limit)];
    // With `offset=0` the answer is empty, whatever the account holds.
    if offset > 0 {
        query.push(("offset", offset));
    }
    let request = api.request(Method::GET, "torrents")?.query(&query);
    let answer = call(api, "torrents", request).await?;
    let total = header(&answer.headers, &TOTAL).and_then(|t| t.parse().ok());
    let listed = items(&answer)?.into_iter().map(|item| Listed {
        id: item.id.clone(),
        remote: remote(item),
    });
    Ok((listed.collect(), total))
}

/// Everything the account holds of `hash`, with details.
pub(crate) async fn find(api: Api<'_>, hash: InfoHash) -> Result<Vec<Remote>, Error> {
    let listed = whole(LIST, |at, limit| Box::pin(list(api, at, limit))).await?;
    let mut found = Vec::new();
    for entry in listed.into_iter().filter_map(|l| l.remote) {
        if entry.is(hash)
            && let Some((mut remote, links)) = info(api, &entry.id).await?
            && remote.is(hash)
        {
            if lacks_links(&remote, &links) && matches!(entry.state, RemoteState::Failed(_)) {
                remote.state = entry.state;
            }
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
pub(crate) async fn add(api: Api<'_>, source: &Source) -> Result<RemoteId, Error> {
    let _turn = api.line.add_turn()?;
    let answer = if let Some(torrent) = source.torrent() {
        let path = "torrents/addTorrent";
        let request = api.request(Method::PUT, path)?.body(torrent.to_vec());
        call(api, path, request).await?
    } else {
        let path = "torrents/addMagnet";
        let form = [("magnet", source.magnet().to_uri())];
        call(api, path, api.request(Method::POST, path)?.form(&form)).await?
    };
    let created: Created = read(&answer)?;
    Ok(created.id.into())
}

/// Tells the service which files to fetch, which starts the download.
pub(crate) async fn select(
    api: Api<'_>,
    id: &RemoteId,
    files: &[RemoteFileId],
) -> Result<(), Error> {
    let refused = |why: &str| Err(Error::Refused(why.to_owned()));
    let (remote, _) = info(api, id).await?.ok_or(Error::Gone)?;
    if remote.state == RemoteState::Resolving {
        return Err(Error::unavailable(
            "Real-Debrid does not know the files yet",
        ));
    }
    let wanted: HashSet<&RemoteFileId> = files.iter().collect();
    let chosen = remote.files.iter().filter(|f| wanted.contains(&f.id));
    let chosen: Vec<&RemoteFile> = chosen.collect();
    if files.is_empty() || chosen.len() != files.len() {
        return refused("The selected files are not the files of this torrent.");
    }
    if chosen.iter().any(|file| !streams(base(file))) {
        return refused(
            "Real-Debrid packs a selection into one archive when a file in it is not video or \
             audio. Select only video and audio files.",
        );
    }
    if !twins(&chosen).is_empty() {
        return refused(
            "Two selected files have the same name and size, and Real-Debrid gives no way to \
             tell them apart.",
        );
    }
    if remote.state != RemoteState::NeedsSelection {
        // Selected before, perhaps by a call whose answer got lost. The service would say
        // yes to another selection and change nothing.
        return if remote
            .files
            .iter()
            .all(|f| f.selected == wanted.contains(&f.id))
        {
            Ok(())
        } else {
            refused("This torrent is already in the account with other files selected.")
        };
    }
    let ids: Vec<&str> = files.iter().map(RemoteFileId::as_str).collect();
    let path = "torrents/selectFiles";
    let request = api
        .request(Method::POST, &item_path(path, id)?)?
        .form(&[("files", ids.join(","))]);
    call(api, path, request).await.map(drop)
}

/// Those of `files` that could have the same link name and size as another one.
fn twins<'a>(files: &[&'a RemoteFile]) -> HashSet<&'a RemoteFileId> {
    let mut alike: HashMap<(u64, String), Vec<&RemoteFileId>> = HashMap::new();
    for file in files {
        let name = letters(base(file));
        if !name.is_empty() {
            alike.entry((file.size, name)).or_default().push(&file.id);
        }
    }
    let twins = alike.into_values().filter(|ids| ids.len() > 1);
    twins.flatten().collect()
}

fn base(file: &RemoteFile) -> &str {
    file.path.last().map_or("", String::as_str)
}

/// The selected files of an item and the place of `file` among them, if each has a link.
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
    // A selection with another kind of file in it always becomes one archive.
    if links.len() == 1 && selected.len() > 1 && selected.iter().any(|f| !streams(base(f))) {
        return Err(Error::Refused(PACKED.to_owned()));
    }
    if links.len() != selected.len() {
        // The list fills up while the service finishes the torrent.
        return Err(Error::unavailable(
            "Real-Debrid does not have a link for each file of this torrent yet",
        ));
    }
    let mut seen = HashSet::new();
    if !links.iter().all(|link| seen.insert(link)) {
        return Err(Error::Refused(
            "Real-Debrid does not give each file of this torrent its own link.".to_owned(),
        ));
    }
    Ok((selected, place))
}

/// Where a link leads.
#[derive(Deserialize)]
struct Checked {
    filename: String,
    filesize: u64,
    supported: u8,
}

impl Checked {
    fn is(&self, file: &RemoteFile) -> bool {
        self.filesize == file.size && compatible(&self.filename, base(file))
    }
}

/// Asks where `link` leads. Makes no delivery link and uses no traffic. An error is what a
/// link that leads nowhere says about the file it belongs to.
async fn ask(api: Api<'_>, link: &str) -> Result<Result<Checked, FileState>, Error> {
    let path = "unrestrict/check";
    let request = api.request(Method::POST, path)?.form(&[("link", link)]);
    let answer = api.send(path, request).await?;
    if answer.status.is_success() {
        let found: Checked = read(&answer)?;
        return Ok(if found.supported == 0 || found.filesize == 0 {
            Err(FileState::Unknown)
        } else {
            Ok(found)
        });
    }
    let state = match answer.json::<Problem>().and_then(|p| p.error_code) {
        Some(24) => FileState::Missing,
        // Links die of age with these, but an outage sounds the same.
        Some(7 | 19 | 35) => FileState::Unavailable,
        Some(17 | 25) => FileState::Unknown,
        None if answer.status != StatusCode::TOO_MANY_REQUESTS => FileState::Unknown,
        _ => return settled(api, answer).map(|_| Err(FileState::Unknown)),
    };
    Ok(Err(state))
}

/// Whether the files of a finished item can still be had. Real-Debrid goes on listing items
/// for years after it has thrown their files away: in January 2027 about half of those from
/// 2024 to 2026 were empty. The files of one torrent go together, so one link tells.
pub(crate) async fn delivers(api: Api<'_>, id: &RemoteId) -> Result<bool, Error> {
    let Some((_, links)) = info(api, id).await? else {
        return Ok(false);
    };
    let Some(link) = links.first() else {
        // It has only just finished. Old items keep their links, also the dead ones.
        return Ok(true);
    };
    match ask(api, link).await? {
        Ok(_) => Ok(true),
        Err(FileState::Missing) => Ok(false),
        // The dead ones said so. Anything else can be an outage.
        Err(_) => Err(Error::unavailable(LOST)),
    }
}

/// The weaker of two statements about links that may be the one of a file.
const fn weaker(one: FileState, other: FileState) -> FileState {
    match (one, other) {
        (FileState::Unknown, _) | (_, FileState::Unknown) => FileState::Unknown,
        (FileState::Unavailable, _) | (_, FileState::Unavailable) => FileState::Unavailable,
        _ => one,
    }
}

/// Whether the file behind a link of `first`'s item is still there, and what that showed about
/// the others of `files`.
///
/// The order of the links is only a hint. So a dead link proves something about a file only
/// once every other link is known to lead elsewhere. That takes a call for each link, and
/// then they tell about every file: links of one torrent have one age and die together.
pub(crate) async fn check(
    api: Api<'_>,
    first: &FileRef,
    files: &[FileRef],
) -> Result<Vec<Option<Says>>, Error> {
    let only = |state: FileState| -> Vec<Option<Says>> {
        let said = |file| (file == first).then_some(Ok(state));
        files.iter().map(said).collect()
    };
    let Some((remote, links)) = info(api, &first.remote).await? else {
        return Ok(files.iter().map(|_| Some(Ok(FileState::Missing))).collect());
    };
    let listed: Vec<Says> = files.iter().map(|file| file.listed(&remote)).collect();
    if first.listed(&remote) != Ok(FileState::Present) {
        // The detail says it. A file that it calls present needs a look at its link.
        let present = |says: &Says| *says == Ok(FileState::Present);
        let says = listed
            .into_iter()
            .map(|says| (!present(&says)).then_some(says));
        return Ok(says.collect());
    }
    let Ok((selected, place)) = linked(&remote, &links, first) else {
        return Ok(only(FileState::Unknown));
    };
    let ours = selected[place];
    let twins = twins(&selected);
    if twins.contains(&ours.id) {
        return Ok(only(FileState::Unknown));
    }
    let mut living = Vec::new();
    let mut dead = None;
    match ask(api, &links[place]).await? {
        Ok(found) if found.is(ours) => return Ok(only(FileState::Present)),
        Ok(found) => living.push(found),
        Err(state) => dead = Some(state),
    }
    if links.len() > MAX_SEARCH {
        // Too many calls for a proof, so it stays a suspicion.
        return Ok(only(match dead {
            Some(FileState::Missing | FileState::Unavailable) => FileState::Unavailable,
            _ => FileState::Unknown,
        }));
    }
    for link in others(&links, place) {
        match ask(api, link).await? {
            Ok(found) if found.is(ours) => return Ok(only(FileState::Present)),
            Ok(found) => living.push(found),
            Err(state) => dead = Some(dead.map_or(state, |before| weaker(before, state))),
        }
    }
    let says = files.iter().zip(listed).map(|(file, listed)| {
        let file = selected.iter().find(|f| f.id == file.file);
        Some(match file.filter(|_| listed == Ok(FileState::Present)) {
            None => listed,
            Some(file) if twins.contains(&file.id) => Ok(FileState::Unknown),
            Some(file) if living.iter().any(|found| found.is(file)) => Ok(FileState::Present),
            // Any of the dead links may be its own. Without one, every link lives and none is
            // this file.
            Some(_) => Ok(dead.unwrap_or(FileState::Unknown)),
        })
    });
    Ok(says.collect())
}

fn others(links: &[String], place: usize) -> impl Iterator<Item = &String> {
    let others = links.iter().enumerate().filter(move |(i, _)| *i != place);
    others.map(|(_, link)| link)
}

#[derive(Deserialize)]
struct Unrestricted {
    filename: String,
    filesize: u64,
    download: String,
}

/// Makes a delivery link from `link`. `None` if it leads to another file than `file`.
async fn unrestrict(api: Api<'_>, link: &str, file: &RemoteFile) -> Result<Option<Url>, Fault> {
    let path = RATES.links.0;
    let request = api.request(Method::POST, path)?.form(&[("link", link)]);
    let answer = api.send(path, request).await?;
    if !answer.status.is_success() {
        // Trying again within one read is no use for these, or a media scan hangs at every
        // such file.
        let refused = |why: &str| Fault::Final(Error::Refused(why.to_owned()));
        match answer.json::<Problem>().and_then(|p| p.error_code) {
            Some(35) => {
                return Err(refused(
                    "Real-Debrid calls this an infringing file and does not hand it out.",
                ));
            }
            Some(24) => return Err(refused("Real-Debrid no longer has this file.")),
            Some(7 | 19) => return Err(Fault::Final(Error::unavailable(LOST))),
            _ => {}
        }
    }
    let made: Unrestricted = read(&settled(api, answer)?)?;
    if made.filesize != file.size || !compatible(&made.filename, base(file)) {
        return Ok(None);
    }
    let url = made.download.parse();
    url.map(Some)
        .map_err(|_| Error::Malformed("no file link").into())
}

const LOST: &str = "Real-Debrid cannot serve this file right now";
const PACKED: &str = "Real-Debrid packed several files of this torrent into one archive.";

/// Whether the only link of a finished item leads to an archive and to none of its files.
/// Real-Debrid packs some selections of videos too, such as clips of a few MB.
async fn is_packed(api: Api<'_>, remote: &Remote, links: &[String]) -> Result<bool, Error> {
    let [link] = links else {
        return Ok(false);
    };
    let several = remote.files.iter().filter(|f| f.selected).count() > 1;
    if !several || remote.state != RemoteState::Complete {
        return Ok(false);
    }
    let found = ask(api, link).await?;
    Ok(found.is_ok_and(|found| !remote.files.iter().any(|file| found.is(file))))
}

/// A new delivery link for `file`, after checking that the account still holds it. The
/// order of the item's links is a hint. Name and size decide.
pub(crate) async fn link(api: Api<'_>, file: &FileRef) -> Result<Url, Fault> {
    let (remote, links) = info(api, &file.remote).await?.ok_or(Error::Gone)?;
    file.confirm_for_link(&remote)?;
    let (selected, place) = match linked(&remote, &links, file) {
        Err(Error::Unavailable(_)) if is_packed(api, &remote, &links).await? => {
            return Err(Fault::Final(Error::Refused(PACKED.to_owned())));
        }
        found => found.map_err(Fault::Final)?,
    };
    let ours = selected[place];
    if twins(&selected).contains(&ours.id) {
        return Err(Error::Refused(
            "Another file of this torrent has the same name and size, and Real-Debrid gives no \
             way to tell them apart."
                .to_owned(),
        )
        .into());
    }
    // A dead link in the right place is the answer. Every pack was in order so far.
    if let Some(url) = unrestrict(api, &links[place], ours).await? {
        return Ok(url);
    }
    // It leads to another file, so the order is of no help. Ask before making links.
    // Links that nobody looked at prove nothing.
    let mut lost = links.len() > MAX_SEARCH + 1;
    for link in others(&links, place).take(MAX_SEARCH) {
        match ask(api, link).await? {
            Ok(found) if found.is(ours) => {
                if let Some(url) = unrestrict(api, link, ours).await? {
                    return Ok(url);
                }
            }
            Ok(_) => {}
            Err(_) => lost = true,
        }
    }
    Err(Fault::Final(if lost {
        Error::unavailable(LOST)
    } else {
        Error::Refused(
            "None of Real-Debrid's links for this torrent has the name and size of this file."
                .to_owned(),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::line;
    use crate::gate::{Class, Urgency};

    /// Shapes others recorded, with invented values.
    #[test]
    fn recorded_answers_are_understood() {
        let (line, urgency) = (line(), Urgency::call(Class::Health));
        let api = Api {
            line: &line,
            urgency: &urgency,
            always: false,
        };
        let denied = r#"{"error":"permission_denied","error_code":9}"#;
        let error = |status, path, body| {
            let answer = Answer::recorded(status, path, body);
            settled(api, answer).err().unwrap()
        };
        assert!(matches!(error(403, "user", denied), Error::Plan(_)));
        // The firewall, which knows nothing about the account or the torrent.
        for (path, body) in [("user", denied), ("user", ""), ("torrents", "<html>")] {
            let error = error(451, path, body);
            assert!(matches!(error, Error::Unavailable(_)), "{path}: {error:?}");
        }
        for path in [
            "torrents/addMagnet",
            "torrents/selectFiles",
            "unrestrict/link",
        ] {
            assert!(matches!(error(451, path, ""), Error::Refused(_)), "{path}");
            assert!(matches!(error(451, path, denied), Error::Unavailable(_)));
        }

        // The list of an empty account.
        let list = |status, body| items(&Answer::recorded(status, "torrents", body));
        for (status, body) in [(204, ""), (200, "{}"), (200, "[]")] {
            assert!(list(status, body).unwrap().is_empty(), "{body}");
        }
        assert!(list(200, r#"{"torrents":[]}"#).is_err());
    }

    #[test]
    fn only_video_and_audio_get_links_of_their_own() {
        for name in ["a.mkv", "a.b.MP4", "a.flac"] {
            assert!(streams(name), "{name}");
        }
        for name in ["a.srt", "a.iso", "mkv", "a.", "a.mkv.nfo", ""] {
            assert!(!streams(name), "{name}");
        }
    }
}
