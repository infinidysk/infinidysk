//! Files at a debrid service: which account serves them, and the job they become.
//!
//! Everything comes from the old database. No service is asked, so what the import writes
//! is unproved until the account is looked at for the first time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use infinidysk_core::torrent::{Magnet, Manifest, Source};
use infinidysk_core::{InfoHash, format_decimal_bytes, name};
use infinidysk_queue::names;
use uuid::Uuid;

use super::config::{Debrid, non_empty};
use super::meta::Skip;
use super::proto::{EntryProto, ProviderEntryProto};
use super::{Config, is_safe_component};
use crate::model::{DebridAccount, DebridService, TorrentClient};

/// Longest id of an item or file that is taken over.
const MAX_REMOTE_ID: usize = 128;
const MAX_TOKEN: usize = 1000;
/// Longest folder name that is kept. A number still fits behind it in the 255 bytes that a
/// file system allows.
const MAX_FOLDER: usize = 248;
/// Longest old path that is taken over.
pub(super) const MAX_PATH: usize = 4096;
/// Most parts of a path. A torrent may have no more.
const MAX_PARTS: usize = 32;
/// Longest file name of a file system.
const MAX_NAME: usize = 255;
/// Longest new path or name. PostgreSQL refuses a row with a longer one, because its
/// indexes hold at most 2,704 bytes.
const MAX_INDEXED: usize = 2600;

/// The service of an account as the report names it. An account's own name can say who its
/// owner is, so it is never shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Home {
    TorBox,
    RealDebrid,
    AllDebrid,
    DebridLink,
    Premiumize,
    /// A service this importer does not know, or an account that is no longer set up.
    Unknown,
}

impl Home {
    fn named(provider: &str) -> Self {
        match provider {
            "torbox" => Self::TorBox,
            "realdebrid" => Self::RealDebrid,
            "alldebrid" => Self::AllDebrid,
            "debridlink" => Self::DebridLink,
            "premiumize" => Self::Premiumize,
            _ => Self::Unknown,
        }
    }

    const fn service(self) -> Option<DebridService> {
        match self {
            Self::TorBox => Some(DebridService::TorBox),
            Self::RealDebrid => Some(DebridService::RealDebrid),
            _ => None,
        }
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::TorBox => "TorBox",
            Self::RealDebrid => "Real-Debrid",
            Self::AllDebrid => "AllDebrid",
            Self::DebridLink => "Debrid-Link",
            Self::Premiumize => "Premiumize",
            Self::Unknown => "unknown service",
        }
    }
}

/// Jobs, their files and the bytes of those.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub jobs: u64,
    pub files: u64,
    pub bytes: u64,
}

impl Counts {
    pub(super) const fn add_file(&mut self, size: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(size);
    }
}

/// What an install holds at debrid services.
#[derive(Debug, Default)]
pub struct DebridSurvey {
    /// Accounts in the settings.
    pub accounts: BTreeMap<Home, u64>,
    pub accounts_without_token: u64,
    /// What the mount shows, by the service it is served from.
    pub shown: BTreeMap<Home, Counts>,
    /// The part of `shown` that is imported.
    pub imported: BTreeMap<Home, Counts>,
    /// The files that are not, by reason.
    pub skipped: BTreeMap<Skip, u64>,
    /// Files that Decypharr serves although its records contradict each other, or share a
    /// key that differs only in case.
    pub inconsistent: u64,
    /// Left out files that Decypharr serves from a stored link, although it has no id for
    /// them or their download did not finish.
    pub linked: u64,
    /// Jobs that made no links, so a library may read their files straight from the old
    /// mount.
    pub direct: u64,
    /// Files that were deleted in the mount.
    pub deleted: u64,
    /// Jobs that several accounts hold. The one in use is taken over.
    pub several_accounts: u64,
    /// Imported jobs whose trackers all need a passkey.
    pub private: u64,
    pub bad: u64,
    /// Imported files that no path of the mount shows, for their signed STRM links.
    pub stream_only: u64,
    /// Logins for the Arrs that used the qBittorrent interface.
    pub clients: u64,
    /// An account has tokens besides its main one.
    pub more_tokens: bool,
    /// An account or filtered view is named like a folder of our own mount.
    pub own_names: bool,
}

impl DebridSurvey {
    #[must_use]
    pub fn importable(&self) -> Counts {
        total(&self.imported)
    }

    #[must_use]
    pub fn total(&self) -> Counts {
        total(&self.shown)
    }

    /// Whether Decypharr still serves something that this import leaves behind.
    #[must_use]
    pub fn needs_source(&self) -> bool {
        self.inconsistent > 0 || self.linked > 0 || self.skipped.keys().any(|skip| skip.is_served())
    }
}

impl fmt::Display for DebridSurvey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.accounts.is_empty() && self.shown.is_empty() {
            return Ok(());
        }
        write!(f, "  debrid accounts:")?;
        for (home, count) in &self.accounts {
            write!(f, " {}={count}", home.title())?;
        }
        if self.accounts_without_token > 0 {
            write!(f, " ({} without a token)", self.accounts_without_token)?;
        }
        writeln!(f)?;
        writeln!(f, "  debrid jobs and files:")?;
        for (home, shown) in &self.shown {
            let imported = self.imported.get(home).copied().unwrap_or_default();
            writeln!(
                f,
                "    {}: {} jobs, {} files ({}); importable {} jobs, {} files ({})",
                home.title(),
                shown.jobs,
                shown.files,
                format_decimal_bytes(shown.bytes),
                imported.jobs,
                imported.files,
                format_decimal_bytes(imported.bytes)
            )?;
        }
        let left: u64 = self.skipped.values().sum();
        if left > 0 {
            writeln!(f, "  debrid files not importable: {left}")?;
            for (skip, count) in &self.skipped {
                writeln!(f, "    {count}: {}", skip.reason())?;
            }
        }
        writeln!(
            f,
            "  debrid details: {} jobs on several accounts, {} deleted files, {} jobs with only passkey trackers, {} files only signed links reach, {} new torrent client logins",
            self.several_accounts, self.deleted, self.private, self.stream_only, self.clients
        )
    }
}

fn total(by_home: &BTreeMap<Home, Counts>) -> Counts {
    by_home.values().fold(Counts::default(), |sum, c| Counts {
        jobs: sum.jobs + c.jobs,
        files: sum.files + c.files,
        bytes: sum.bytes.saturating_add(c.bytes),
    })
}

/// Decypharr takes the name for the service when that is not set.
fn provider(debrid: &Debrid) -> &str {
    non_empty(&debrid.provider).unwrap_or(&debrid.name)
}

/// The token, if it is one: an HTTP header has to carry it.
fn token(debrid: &Debrid) -> Option<&str> {
    let token = debrid.api_key.trim();
    let usable = !token.is_empty() && token.len() <= MAX_TOKEN;
    (usable && token.bytes().all(|b| b.is_ascii_graphic())).then_some(token)
}

/// Whether Decypharr used other tokens too, to spread delivery links over several users.
pub(super) fn has_more_tokens(debrid: &Debrid) -> bool {
    let main = debrid.api_key.trim();
    let other = |key: &String| non_empty(key).is_some_and(|key| key != main);
    debrid.download_api_keys.iter().any(other)
}

/// The accounts in the old settings, by the name entries use.
#[derive(Default)]
pub(super) struct Logins {
    by_name: HashMap<String, (Home, Result<Uuid, Skip>)>,
    pub accounts: Vec<DebridAccount>,
}

impl Logins {
    pub fn of(config: &Config) -> Self {
        // Persistent: files name these ids, also those of an attempt that was interrupted.
        const NAMESPACE: Uuid = uuid::uuid!("0d1b6f3a-7f0e-4c0c-9a52-2a6b0f6f3c51");
        let mut logins = Self::default();
        for (n, debrid) in config.debrids.iter().enumerate() {
            // Decypharr keeps the last account of a name.
            if config.debrids[n + 1..]
                .iter()
                .any(|d| d.name == debrid.name)
            {
                continue;
            }
            let provider = provider(debrid);
            let home = Home::named(provider);
            let account = match (home.service(), token(debrid)) {
                (None, _) => Err(Skip::OtherService),
                (_, None) => Err(Skip::NoToken),
                (Some(service), Some(token)) => {
                    // Two names for one login are one account.
                    let same = |a: &&DebridAccount| a.service == service && a.token == token;
                    let known = logins.accounts.iter().find(same).map(|a| a.id);
                    let id = known.unwrap_or_else(|| {
                        let key = format!("{provider}/{}", debrid.name);
                        Uuid::new_v5(&NAMESPACE, key.as_bytes())
                    });
                    if known.is_none() {
                        logins.accounts.push(DebridAccount {
                            id,
                            service,
                            name: non_empty(&debrid.name)
                                .unwrap_or_else(|| home.title())
                                .to_owned(),
                            token: token.to_owned(),
                        });
                    }
                    Ok(id)
                }
            };
            logins.by_name.insert(debrid.name.clone(), (home, account));
        }
        logins
    }

    /// The accounts by service, and how many have no usable token.
    pub fn counts(&self) -> (BTreeMap<Home, u64>, u64) {
        let (mut homes, mut without_token) = (BTreeMap::new(), 0);
        for (home, account) in self.by_name.values() {
            *homes.entry(*home).or_default() += 1;
            without_token += u64::from(*account == Err(Skip::NoToken));
        }
        (homes, without_token)
    }

    fn get(&self, name: &str) -> (Home, Result<Uuid, Skip>) {
        self.by_name
            .get(name)
            .copied()
            .unwrap_or_else(|| (Home::named(name), Err(Skip::NoAccount)))
    }

    /// Whether the account that `entry` is served from comes along.
    pub fn takes(&self, entry: &EntryProto) -> bool {
        placement(entry).is_ok_and(|(name, _)| self.get(name).1.is_ok())
    }

    /// A login for everything that used the qBittorrent interface with an account that comes
    /// along. That interface knew an Arr only by its category, so a job in one of `categories`
    /// proves the use, and so does a debrid choice in the settings. Letter case does not
    /// count. An Arr that is bound to any other account gets none: Decypharr still has to do
    /// its grabs.
    pub fn clients(&self, config: &Config, categories: &BTreeSet<String>) -> Vec<TorrentClient> {
        let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
        let only = match self.accounts.as_slice() {
            [] => return Vec::new(),
            [only] => Some(only.id),
            _ => None,
        };
        let mut clients: Vec<TorrentClient> = Vec::new();
        let mut stay = Vec::new();
        let mut add = |name: &str, account| {
            if !clients.iter().any(|c| same(&c.name, name)) {
                clients.push(TorrentClient {
                    name: name.to_owned(),
                    account,
                });
            }
        };
        for arr in &config.arrs {
            let Some(name) = non_empty(&arr.name) else {
                continue;
            };
            let selected = non_empty(&arr.selected_debrid).map(|selected| self.get(selected).1);
            if matches!(selected, Some(Err(_))) {
                stay.push(name);
                continue;
            }
            if selected.is_some()
                || arr.download_uncached.is_some()
                || categories.iter().any(|category| same(category, name))
            {
                add(name, selected.map_or(only, Result::ok));
            }
        }
        // An Arr that the settings do not name was still one of these.
        for category in categories.iter().filter_map(|c| non_empty(c)) {
            if !stay.iter().any(|name| same(name, category)) {
                add(category, only);
            }
        }
        clients
    }
}

/// A file of an entry, joined from both indexes.
pub(super) struct Shown {
    pub name: String,
    pub size: i64,
    /// Unix seconds; 0 when unknown.
    pub added: i64,
    /// The id signed links name; empty before Decypharr had them.
    pub file_id: String,
    /// One of its records says that it is a range of an archive.
    pub ranged: bool,
    /// The paths old links use, never none. The one the folder setting gives today is first.
    pub legacy: Vec<String>,
}

/// A file that a debrid account serves.
pub(super) struct HostedFile {
    pub shown: Shown,
    pub size: u64,
    /// Its path in the torrent, whose first part is the torrent's name. Folders between that
    /// and the file name are there only if the old database has them, never as a guess: the
    /// account accepts the end of a path, but no wrong one.
    pub path: Vec<String>,
    pub remote_file_id: String,
}

/// One entry of the old database as the job that would have made it.
pub(super) struct HostedJob {
    /// The entry's key as signed links spell it.
    pub key: String,
    pub hash: InfoHash,
    pub account: Uuid,
    pub remote_id: String,
    /// Valid names of its folder and its category's, before one is added to a taken name.
    pub folder: String,
    pub category: String,
    /// Unix seconds; 0 when unknown.
    pub created: i64,
    pub finished: i64,
    pub source: Source,
    pub manifest: Manifest,
    pub files: Vec<HostedFile>,
}

pub(super) struct Plan {
    pub home: Home,
    pub several_accounts: bool,
    pub private: bool,
    pub job: Option<HostedJob>,
    pub skipped: Vec<(Shown, Skip)>,
}

/// What the import makes of `entry`, whose files `shown` old links can name. `folder` is
/// where the mount shows it today. Every name of the job is valid, so that none of them can
/// stop the import once it writes.
pub(super) fn plan(
    entry: &EntryProto,
    folder: String,
    mut shown: Vec<Shown>,
    logins: &Logins,
    config: &Config,
) -> Plan {
    let placed = placement(entry);
    let name = placed
        .as_ref()
        .map_or(entry.active_provider.as_str(), |(name, _)| name.as_str());
    let (home, account) = logins.get(name);
    let magnet = Magnet::parse(&entry.magnet).ok();
    let mut plan = Plan {
        home,
        several_accounts: entry.providers.len() > 1,
        private: magnet.as_ref().is_some_and(|m| m.lost_trackers),
        job: None,
        skipped: Vec::new(),
    };
    if entry.action.eq_ignore_ascii_case("download") {
        // The library has copies of these files, so only the export still streams any.
        let copied = shown.extract_if(.., |file| !config.exports(&file.name, &file.file_id));
        plan.skipped = copied.map(|file| (file, Skip::LocalDownload)).collect();
    }
    let checked = placed.and_then(|(_, placed)| {
        let hash = info_hash(&entry.info_hash)?;
        let account = account?;
        if !is_remote_id(&placed.id) {
            return Err(Skip::NoRemoteItem);
        }
        if !placed.status.eq_ignore_ascii_case("downloaded") {
            return Err(Skip::NotFinished);
        }
        Ok((placed, hash, account))
    });
    let (placed, hash, account) = match checked {
        Ok(checked) => checked,
        Err(skip) => {
            plan.skipped
                .extend(shown.into_iter().map(|file| (file, skip)));
            return plan;
        }
    };
    let top = top_folder(&entry.name, hash);
    let folder = job_folder(folder, &shown, &entry.name, hash);
    let category = destination_category(&entry.category);
    let dir = format!("/content/{category}/{folder} (1000)/");
    let mut files = Vec::new();
    for file in shown {
        match hosted(placed, home, &top, &dir, &file) {
            Ok((path, size, remote_file_id)) => files.push(HostedFile {
                shown: file,
                size,
                path,
                remote_file_id,
            }),
            Err(skip) => plan.skipped.push((file, skip)),
        }
    }
    if files.is_empty() {
        return plan;
    }
    let Some(manifest) = manifest(entry, placed, home, &top, hash, &files) else {
        let refused = files
            .into_iter()
            .map(|file| (file.shown, Skip::InvalidNames));
        plan.skipped.extend(refused);
        return plan;
    };
    let created = first_set([
        entry.added_on_unix,
        entry.created_at_unix,
        placed.added_at_unix,
    ]);
    plan.job = Some(HostedJob {
        key: entry.info_hash.clone(),
        hash,
        account,
        remote_id: placed.id.clone(),
        folder,
        category,
        created,
        finished: first_set([entry.completed_at_unix, placed.downloaded_at_unix]).max(created),
        // A link to another torrent says nothing about this one.
        source: magnet
            .filter(|magnet| magnet.hash == hash)
            .unwrap_or_else(|| Magnet {
                hash,
                name: non_empty(&entry.name).map(str::to_owned),
                trackers: Vec::new(),
                lost_trackers: false,
            })
            .into(),
        manifest,
        files,
    });
    plan
}

/// The account an entry is served from. Decypharr serves nothing without its mark, but a
/// single account leaves no doubt.
fn placement(entry: &EntryProto) -> Result<(&String, &ProviderEntryProto), Skip> {
    if let Some(active) = entry.providers.get_key_value(&entry.active_provider) {
        return Ok(active);
    }
    let mut held = entry.providers.iter();
    match (held.next(), held.next()) {
        (None, _) => Err(Skip::NoRemoteItem),
        (Some(only), None) => Ok(only),
        _ => Err(Skip::SeveralAccounts),
    }
}

/// Only hex, as Decypharr writes it. Text of 32 characters could also read as base32.
pub(super) fn info_hash(key: &str) -> Result<InfoHash, Skip> {
    let hex = key.bytes().all(|b| b.is_ascii_hexdigit());
    match key.len() {
        40 if hex => key.parse().map_err(|_| Skip::NoInfoHash),
        64 if hex => Err(Skip::Version2),
        _ => Err(Skip::NoInfoHash),
    }
}

/// Both services use letters and digits. Anything else has no place in a request.
fn is_remote_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REMOTE_ID && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_archive(name: &str) -> bool {
    matches!(
        names::classify(name),
        names::Kind::Rar { .. } | names::Kind::SevenZip { .. }
    ) || name
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("zip"))
}

/// The path, size and remote id of a file that can be read by itself and gets a valid path
/// below `dir`.
fn hosted(
    placed: &ProviderEntryProto,
    home: Home,
    top: &str,
    dir: &str,
    file: &Shown,
) -> Result<(Vec<String>, u64, String), Skip> {
    // Real-Debrid packs some selections. Decypharr then shows the archive as file 0, or a
    // range of it as the file.
    let remote = placed.files.get(&file.name);
    let packed = home == Home::RealDebrid && remote.is_some_and(|f| f.id == "0");
    if file.ranged || packed || is_archive(&file.name) {
        return Err(Skip::InsideArchive);
    }
    let remote = remote
        .filter(|f| is_remote_id(&f.id))
        .ok_or(Skip::NoRemoteFile)?;
    let size = u64::try_from(file.size)
        .ok()
        .filter(|&size| size > 0)
        .ok_or(Skip::NoSize)?;
    let path = torrent_path(home, top, &remote.path, &file.name);
    let length = path.iter().map(|part| part.len() + 1).sum::<usize>();
    // Some letters take more bytes once their case is folded.
    let fits = length <= MAX_INDEXED
        && dir.len() + file.name.len() <= MAX_INDEXED
        && name::fold(&file.name).len() <= MAX_INDEXED
        && file.legacy.iter().all(|path| path.len() <= MAX_PATH);
    if !fits || !is_safe_component(&file.name) {
        return Err(Skip::InvalidNames);
    }
    Ok((path, size, remote.id.clone()))
}

/// The name of a job's folder: where the mount shows it today, else a folder that showed it
/// before, else its cleaned name.
fn job_folder(today: String, shown: &[Shown], name: &str, hash: InfoHash) -> String {
    let earlier = shown
        .iter()
        .flat_map(|file| &file.legacy)
        .filter_map(|path| {
            let (folder, _) = path.strip_prefix("__all__/")?.split_once('/')?;
            Some(folder.to_owned())
        });
    std::iter::once(today)
        .chain(earlier)
        .find(|folder| folder.len() <= MAX_FOLDER && is_safe_component(folder))
        .or_else(|| names::sanitize(name))
        .unwrap_or_else(|| hash.to_string())
}

/// The `/content` folder for a Decypharr category. A nested label such as `tv/hd` becomes
/// `tv_hd`, the folder the queue gives the same SAB category, so its files still import.
pub(super) fn destination_category(category: &str) -> String {
    names::sanitize(category).unwrap_or_else(|| "uncategorized".to_owned())
}

/// The name of a torrent as the first part of its paths, which all repeat it.
fn top_folder(name: &str, hash: InfoHash) -> String {
    if name.len() > MAX_NAME {
        return hash.to_string();
    }
    let name = name.replace('/', "_");
    if is_safe_component(&name) && !name.contains('\\') {
        name
    } else {
        hash.to_string()
    }
}

/// The path in the torrent of the file `name`, from what was recorded for it.
fn torrent_path(home: Home, top: &str, recorded: &str, name: &str) -> Vec<String> {
    // Measured before it is split and copied: a damaged record can hold anything.
    let bounded = recorded.len() <= MAX_PATH && recorded.split('/').nth(MAX_PARTS).is_none();
    let recorded = if bounded { recorded } else { "" };
    let recorded: Vec<&str> = recorded
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let usable =
        recorded.last() == Some(&name) && !recorded.iter().any(|part| matches!(*part, "." | ".."));
    let path = match recorded.as_slice() {
        // `TorBox` lists the top folder, also for a single file. Real-Debrid leaves it out.
        whole @ [_, _, ..] if usable && home == Home::TorBox => whole.to_vec(),
        below if usable => [&[top], below].concat(),
        _ => vec![top, name],
    };
    path.into_iter().map(str::to_owned).collect()
}

/// The layout as far as the old database knows it. Decypharr leaves out files its settings
/// do not allow, so it is a listing, never the torrent's own.
fn manifest(
    entry: &EntryProto,
    placed: &ProviderEntryProto,
    home: Home,
    top: &str,
    hash: InfoHash,
    files: &[HostedFile],
) -> Option<Manifest> {
    let known: BTreeMap<Vec<String>, u64> = placed
        .files
        .iter()
        .filter_map(|(name, remote)| {
            let size = u64::try_from(entry.files.get(name)?.size).ok()?;
            Some((torrent_path(home, top, &remote.path, name), size))
        })
        .collect();
    // A file that is not imported must not cost those that are.
    Manifest::from_listing(hash, &entry.name, known)
        .or_else(|_| {
            let files = files.iter().map(|f| (f.path.clone(), f.size));
            Manifest::from_listing(hash, &entry.name, files)
        })
        .ok()
}

fn first_set<const N: usize>(times: [i64; N]) -> i64 {
    times.into_iter().find(|&at| at > 0).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decypharr::proto::{FileProto, ProviderFileProto};

    fn config(json: &str) -> Config {
        Config::parse(json).unwrap()
    }

    #[test]
    fn only_a_full_hex_hash_names_a_torrent() {
        assert!(info_hash(&"aB".repeat(20)).is_ok());
        assert_eq!(info_hash(&"ab".repeat(32)), Err(Skip::Version2));
        // Would also read as base32.
        assert!("abcdef23".repeat(4).parse::<InfoHash>().is_ok());
        assert_eq!(info_hash(&"abcdef23".repeat(4)), Err(Skip::NoInfoHash));
        assert_eq!(info_hash("deb-1"), Err(Skip::NoInfoHash));
    }

    #[test]
    fn a_path_starts_with_the_torrent_and_holds_only_known_folders() {
        let torbox = |recorded: &str| torrent_path(Home::TorBox, "1", recorded, "2.mkv").join("/");
        assert_eq!(torbox("/own/a/2.mkv"), "own/a/2.mkv");
        for recorded in ["", "2.mkv", "1/3.mkv", "1/../2.mkv"] {
            assert_eq!(torbox(recorded), "1/2.mkv", "{recorded}");
        }
        let real_debrid = torrent_path(Home::RealDebrid, "1", "a/2.mkv", "2.mkv");
        assert_eq!(real_debrid, ["1", "a", "2.mkv"]);

        // A path that no torrent can have says nothing.
        let (deep, long) = ("a/".repeat(MAX_PARTS), format!("{}/", "a".repeat(MAX_PATH)));
        for damaged in [deep, long] {
            let recorded = damaged + "2.mkv";
            assert_eq!(torbox(&recorded), "1/2.mkv");
        }

        let hash = InfoHash([7; 20]);
        assert_eq!(top_folder("a/b", hash), "a_b");
        let longest = "a".repeat(MAX_NAME);
        assert_eq!(top_folder(&longest, hash), longest);
        assert_eq!(top_folder(&(longest + "a"), hash), hash.to_string());
        for name in ["", "..", "..\\a"] {
            assert_eq!(top_folder(name, hash), hash.to_string(), "{name}");
        }
    }

    #[test]
    fn one_login_under_two_names_is_one_account_and_ids_do_not_change() {
        let json = r#"{"debrids": [
            {"name": "torbox", "api_key": "placeholder-one"},
            {"provider": "torbox", "name": "again", "api_key": "placeholder-one"},
            {"provider": "torbox", "name": "other", "api_key": "placeholder-two"},
            {"provider": "realdebrid", "name": "empty"},
            {"provider": "premiumize", "name": "p", "api_key": "placeholder-three"}
        ]}"#;
        let logins = Logins::of(&config(json));
        assert_eq!(logins.accounts.len(), 2);
        assert_eq!(logins.get("again"), logins.get("torbox"));
        assert_ne!(logins.get("other"), logins.get("torbox"));
        assert_eq!(logins.get("empty"), (Home::RealDebrid, Err(Skip::NoToken)));
        assert_eq!(logins.get("p"), (Home::Premiumize, Err(Skip::OtherService)));
        assert_eq!(logins.get("gone").1, Err(Skip::NoAccount));
        // A corrected token keeps the files of an interrupted import.
        let retried = Logins::of(&config(&json.replace("placeholder-one", "placeholder-new")));
        assert_eq!(retried.get("torbox"), logins.get("torbox"));
    }

    #[test]
    fn every_arr_and_category_that_used_debrid_gets_one_client() {
        let cfg = config(
            r#"{"debrids": [
                {"name": "torbox", "api_key": "placeholder-one"},
                {"name": "realdebrid", "api_key": "placeholder-two"}
            ], "arrs": [
                {"name": "tv"}, {"name": "TV", "download_uncached": false}, {"name": "usenet"},
                {"name": "movies", "selected_debrid": "realdebrid"},
                {"name": "music", "selected_debrid": "alldebrid"}
            ]}"#,
        );
        let logins = Logins::of(&cfg);
        let categories = ["Tv", "MOVIES", "Music", "anime", " "].map(str::to_owned);
        let clients = logins.clients(&cfg, &BTreeSet::from(categories));
        let found: Vec<_> = clients
            .iter()
            .map(|c| (c.name.as_str(), c.account))
            .collect();
        assert_eq!(
            found,
            [
                ("tv", None),
                ("movies", Some(logins.accounts[1].id)),
                // No Arr in the settings has this category.
                ("anime", None),
            ]
        );
        // Without an account of ours every login would only refuse.
        let other = config(r#"{"debrids": [{"name": "alldebrid", "api_key": "placeholder-x"}]}"#);
        let logins = Logins::of(&other);
        assert_eq!(logins.clients(&cfg, &BTreeSet::from(["tv".to_owned()])), []);
    }

    #[test]
    fn the_last_account_of_a_name_is_the_one_in_use() {
        let json = r#"{"debrids": [
            {"name": "torbox", "api_key": "placeholder-old"},
            {"name": "torbox", "api_key": "placeholder-new"},
            {"name": "x", "provider": "alldebrid", "api_key": "placeholder-x"},
            {"name": "x", "provider": "realdebrid", "api_key": "placeholder-y"}
        ]}"#;
        let logins = Logins::of(&config(json));
        let tokens: Vec<_> = logins.accounts.iter().map(|a| a.token.as_str()).collect();
        assert_eq!(tokens, ["placeholder-new", "placeholder-y"]);
        let homes = BTreeMap::from([(Home::TorBox, 1), (Home::RealDebrid, 1)]);
        assert_eq!(logins.counts(), (homes, 0));
    }

    #[test]
    fn several_accounts_need_a_mark_and_one_does_not() {
        let held = |id: &str| ProviderEntryProto {
            id: id.to_owned(),
            status: "downloaded".to_owned(),
            files: HashMap::from([(
                "1.mkv".to_owned(),
                ProviderFileProto {
                    id: "0".to_owned(),
                    path: "1.mkv".to_owned(),
                    ..ProviderFileProto::default()
                },
            )]),
            ..ProviderEntryProto::default()
        };
        let mut entry = EntryProto {
            info_hash: "0a".repeat(20),
            name: "1".to_owned(),
            files: HashMap::from([("1.mkv".to_owned(), FileProto::default())]),
            providers: HashMap::from([("torbox".to_owned(), held("7"))]),
            ..EntryProto::default()
        };
        let cfg = config(
            r#"{"debrids": [{"name": "torbox", "api_key": "placeholder-one"},
                {"name": "tb2", "provider": "torbox", "api_key": "placeholder-two"}]}"#,
        );
        let logins = Logins::of(&cfg);
        let made = |entry: &EntryProto| {
            let shown = Shown {
                name: "1.mkv".to_owned(),
                size: 5,
                added: 0,
                file_id: String::new(),
                ranged: false,
                legacy: Vec::new(),
            };
            let plan = plan(entry, "1".to_owned(), vec![shown], &logins, &cfg);
            match plan.job {
                Some(job) => Ok(job.remote_id),
                None => Err(plan.skipped[0].1),
            }
        };
        assert_eq!(made(&entry).as_deref(), Ok("7"));
        entry.providers.insert("tb2".to_owned(), held("8"));
        assert_eq!(made(&entry), Err(Skip::SeveralAccounts));
        entry.active_provider = "tb2".to_owned();
        assert_eq!(made(&entry).as_deref(), Ok("8"));
        entry.providers.get_mut("tb2").unwrap().id = "8/../9".to_owned();
        assert_eq!(made(&entry), Err(Skip::NoRemoteItem));
    }

    #[test]
    fn nested_and_empty_categories_map_to_one_safe_folder() {
        assert_eq!(destination_category("tv"), "tv");
        assert_eq!(destination_category("tv/hd"), "tv_hd");
        assert_eq!(destination_category(""), "uncategorized");
        assert_eq!(destination_category(".."), "uncategorized");
    }
}
