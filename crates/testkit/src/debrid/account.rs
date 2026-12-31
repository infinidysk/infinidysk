//! The user's account at a simulated service: its items, what the service can supply, and
//! what happened to both. Nothing runs in the background. The stage of an item follows
//! from the clock whenever somebody asks.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::content::{Content, Pack};
use super::faults::Call;
use super::host::Served;

/// What the service can do with a torrent.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Supply {
    /// Another user has it already, so an add is complete at once.
    Cached,
    /// The service downloads it at this many bytes per second.
    Download { rate: u64 },
    /// The download stops for good after `at` bytes: no seeds are left.
    Stalls { rate: u64, at: u64 },
    /// The download fails after `at` bytes. `state` is the word the service then shows,
    /// for example `error`, `dead` or `virus` at Real-Debrid.
    Fails { rate: u64, at: u64, state: String },
    /// Nobody has it: a magnet never gets its file list, and a torrent file never gets
    /// any seeds.
    NoMetadata,
}

/// How a service presents a pack in a way that no longer matches the torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// The files in reverse, so an id or position leads to another file. Every entry is
    /// still right in itself.
    FilesReversed,
    /// The first two files of equal size deliver each other's bytes. Nothing in the API
    /// shows it.
    BytesSwapped,
    /// The first file has another name.
    Renamed,
    /// The first file is one byte shorter.
    Resized,
    /// The first file is not there.
    FileMissing,
    /// There is one file more.
    FileExtra,
    /// Files lose their folders, so some names repeat.
    Flattened,
    /// One archive stands in for all files.
    Zipped,
    /// One RAR archive stands in for all files.
    Rar,
    /// Real-Debrid only: `links` in reverse.
    LinksReversed,
    /// Real-Debrid only: the first link repeats for every file.
    LinkShared,
    /// Real-Debrid only: the last link is not there.
    LinkMissing,
}

/// The stage of an item the user put in the account without us. It stays there until
/// somebody changes the item.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// The service still looks for the file list.
    Resolving,
    /// Real-Debrid only: the user has not chosen files yet.
    WaitingForSelection,
    Queued,
    /// Half done, with seeds.
    Downloading,
    /// Half done, without seeds.
    Stalled,
    Ready,
    /// Failed, with the word the service shows for it.
    Failed(String),
    /// Still listed, but the service has thrown the files away.
    Expired,
}

/// Where an item is, seen at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Resolving,
    Waiting,
    Queued,
    Downloading {
        done: u64,
        speed: u64,
        seeds: u32,
    },
    /// Everything is there, but the files cannot be fetched yet.
    Finishing,
    Ready,
    Failed {
        done: u64,
        state: String,
    },
    Expired,
}

impl Phase {
    /// Whether the item takes one of the account's download slots.
    // MODEL: which stages count.
    pub(super) const fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Resolving
                | Self::Waiting
                | Self::Queued
                | Self::Downloading { .. }
                | Self::Finishing
        )
    }
}

/// How long the service takes for steps no document gives a time for.
#[derive(Clone, Copy, Debug)]
pub struct Timings {
    // MODEL: a magnet needs this long until its files are known.
    pub resolve: Duration,
    // MODEL: a torrent stays queued this long. At TorBox only one added with `as_queued`.
    pub queue: Duration,
    // MODEL: a finished download needs this long until its files can be fetched.
    pub finish: Duration,
    // MODEL: Real-Debrid gives up on a magnet without metadata after this long.
    pub give_up: Duration,
    // MODEL: a new item shows up in lists after this long. Its own page knows it at once.
    pub list_delay: Duration,
}

/// A file as the service presents it.
#[derive(Clone, Debug)]
pub(super) struct RemoteFile {
    pub(super) id: u32,
    /// Below the top folder, with `/` between the parts.
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) zipped: bool,
    pub(super) selected: bool,
    /// The file in the pack. `None` for something the pack does not have.
    index: Option<u32>,
    pub(super) content: Content,
}

impl RemoteFile {
    pub(super) fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub(super) fn served(&self, hash: &str) -> Served {
        Served {
            hash: hash.to_owned(),
            index: self.index,
            name: self.name().to_owned(),
            size: self.size,
            content: self.content,
        }
    }
}

/// An item of the account.
#[derive(Clone, Debug)]
pub(super) struct Item {
    pub(super) id: String,
    pub(super) hash: String,
    /// The name from the magnet until the torrent is known.
    pub(super) label: String,
    /// `None` when the service only has a magnet it knows nothing about.
    pub(super) pack: Option<Pack>,
    pub(super) magnet: Option<String>,
    pub(super) supply: Supply,
    pub(super) added: Duration,
    /// When the download starts: with the add at `TorBox`, with the selection at
    /// Real-Debrid.
    pub(super) started: Option<Duration>,
    pub(super) files: Vec<RemoteFile>,
    /// Real-Debrid's links: an id, and what it leads to.
    pub(super) links: Vec<(String, Served)>,
    shapes: Vec<Shape>,
    /// The user's own item, which no client of ours may change.
    users: bool,
    /// The stage of such an item until somebody changes it.
    fixed: Option<Phase>,
    expired: bool,
    hidden: bool,
}

impl Item {
    pub(super) fn name(&self) -> &str {
        self.pack.as_ref().map_or(&self.label, |pack| pack.name())
    }

    /// The bytes the service fetches: the selected files.
    pub(super) fn total(&self) -> u64 {
        self.files
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.size)
            .sum()
    }

    /// Whether the service had the content before this item.
    pub(super) fn cached(&self) -> bool {
        self.supply == Supply::Cached
    }

    /// When the files could first be fetched.
    pub(super) fn ready_at(&self, timings: &Timings) -> Duration {
        let start = self.started.unwrap_or(self.added);
        match self.supply {
            Supply::Download { rate } => start + transfer_time(self.total(), rate) + timings.finish,
            _ => start,
        }
    }

    pub(super) fn phase(&self, now: Duration, timings: &Timings) -> Phase {
        if self.expired {
            return Phase::Expired;
        }
        if let Some(fixed) = &self.fixed {
            return fixed.clone();
        }
        // A torrent file brings its file list along. A magnet has to find it first.
        let found = now >= self.added + timings.resolve && self.supply != Supply::NoMetadata;
        let resolved = self.pack.is_some() && (self.magnet.is_none() || found);
        if !resolved && now >= self.added.saturating_add(timings.give_up) {
            return Phase::Failed {
                done: 0,
                state: "magnet_error".to_owned(),
            };
        }
        if !resolved {
            return Phase::Resolving;
        }
        let Some(started) = self.started else {
            return Phase::Waiting;
        };
        if self.supply == Supply::Cached {
            return Phase::Ready;
        }
        if now < started {
            return Phase::Queued;
        }
        let total = self.total();
        let fetched = |rate: u64, most: u64| {
            let bytes = u128::from(rate) * now.saturating_sub(started).as_millis() / 1000;
            u64::try_from(bytes)
                .unwrap_or(u64::MAX)
                .min(most.min(total))
        };
        match &self.supply {
            Supply::Download { rate } => {
                let done = fetched(*rate, total);
                if now >= self.ready_at(timings) {
                    Phase::Ready
                } else if done == total {
                    Phase::Finishing
                } else {
                    Phase::Downloading {
                        done,
                        speed: *rate,
                        seeds: 12,
                    }
                }
            }
            Supply::Stalls { rate, at } => {
                let done = fetched(*rate, *at);
                let going = done < (*at).min(total);
                Phase::Downloading {
                    done,
                    speed: if going { *rate } else { 0 },
                    seeds: u32::from(going),
                }
            }
            Supply::Fails { rate, at, state } => {
                let done = fetched(*rate, *at);
                if done < (*at).min(total) {
                    Phase::Downloading {
                        done,
                        speed: *rate,
                        seeds: 1,
                    }
                } else {
                    Phase::Failed {
                        done,
                        state: state.clone(),
                    }
                }
            }
            Supply::NoMetadata => Phase::Downloading {
                done: 0,
                speed: 0,
                seeds: 0,
            },
            Supply::Cached => Phase::Ready,
        }
    }

    /// One archive with everything in it.
    pub(super) fn archive(&self, extension: &str) -> Option<RemoteFile> {
        let pack = self.pack.as_ref()?;
        Some(RemoteFile {
            id: 0,
            path: format!("{}.{extension}", pack.name()),
            size: self.total() + 1_024,
            zipped: true,
            selected: true,
            index: None,
            content: Content::archive(pack),
        })
    }

    /// Chooses files by id, starts the item and gives each chosen file a link.
    pub(super) fn select(&mut self, ids: &[u32], start: Duration) {
        for file in &mut self.files {
            file.selected = ids.contains(&file.id);
        }
        self.started = Some(start);
        if self.fixed.take().is_some() {
            self.supply = Supply::Cached;
        }
        self.relink();
    }

    /// Gives every selected file its link again.
    fn relink(&mut self) {
        // MODEL: the ids inside links, that they last as long as the item, and that they
        // follow the order of the selected files.
        self.links = self
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| (link_id(&self.id, file.id), file.served(&self.hash)))
            .collect();
        for shape in self.shapes.clone() {
            self.reshape_links(shape);
        }
    }

    fn reshape_links(&mut self, shape: Shape) {
        match shape {
            Shape::LinksReversed => self.links.reverse(),
            Shape::LinkShared => {
                if let Some(first) = self.links.first().cloned() {
                    self.links.fill(first);
                }
            }
            Shape::LinkMissing => {
                self.links.pop();
            }
            // MODEL: an archive replaces the links at Real-Debrid. The file list stays.
            Shape::Zipped | Shape::Rar if !self.links.is_empty() => {
                let extension = if shape == Shape::Rar { "rar" } else { "zip" };
                if let Some(archive) = self.archive(extension) {
                    self.links = vec![(link_id(&self.id, 0), archive.served(&self.hash))];
                }
            }
            _ => {}
        }
    }

    fn reshape_files(&mut self, shape: Shape, real_debrid: bool) {
        match shape {
            Shape::FilesReversed => {
                let ids: Vec<u32> = self.files.iter().map(|file| file.id).collect();
                self.files.reverse();
                for (file, id) in self.files.iter_mut().zip(ids) {
                    file.id = id;
                }
            }
            Shape::BytesSwapped => {
                let pair = (0..self.files.len()).find_map(|a| {
                    let same = |b: &usize| self.files[*b].size == self.files[a].size;
                    (a + 1..self.files.len()).find(same).map(|b| (a, b))
                });
                if let Some((a, b)) = pair {
                    let (first, second) = (self.files[a].clone(), self.files[b].clone());
                    (self.files[a].index, self.files[a].content) = (second.index, second.content);
                    (self.files[b].index, self.files[b].content) = (first.index, first.content);
                }
            }
            Shape::Renamed => {
                if let Some(first) = self.files.first_mut() {
                    first.path = format!("{}.renamed.mkv", first.path);
                }
            }
            Shape::Resized => {
                if let Some(first) = self.files.first_mut() {
                    first.size = first.size.saturating_sub(1);
                }
            }
            Shape::FileMissing if !self.files.is_empty() => {
                self.files.remove(0);
            }
            Shape::FileExtra => {
                if let Some(mut extra) = self.files.last().cloned() {
                    extra.id += 1;
                    "extra.txt".clone_into(&mut extra.path);
                    extra.index = None;
                    self.files.push(extra);
                }
            }
            Shape::Flattened => {
                for file in &mut self.files {
                    file.path = file.name().to_owned();
                }
            }
            Shape::Zipped | Shape::Rar if !real_debrid => {
                let extension = if shape == Shape::Rar { "rar" } else { "zip" };
                self.files = self.archive(extension).into_iter().collect();
            }
            _ => {}
        }
    }
}

fn transfer_time(bytes: u64, rate: u64) -> Duration {
    let millis = u128::from(bytes) * 1000 / u128::from(rate.max(1));
    Duration::from_millis(u64::try_from(millis).unwrap_or(u64::MAX))
}

/// A stable id for the link to one file of one item.
fn link_id(item: &str, file: u32) -> String {
    let digest = super::bencode::sha1_hex(format!("{item}/{file}").as_bytes());
    digest[..16].to_uppercase()
}

/// A torrent waiting in `TorBox`'s queue.
#[derive(Clone, Debug)]
pub(super) struct Waiting {
    pub(super) id: u64,
    pub(super) source: Source,
    pub(super) since: Duration,
    /// The user's own entry, which stays queued.
    pub(super) users: bool,
}

/// What a client sent to add: a pack we know or can read, or only a magnet.
#[derive(Clone, Debug)]
pub(super) struct Source {
    pub(super) hash: String,
    pub(super) label: String,
    pub(super) magnet: Option<String>,
    pub(super) pack: Option<Pack>,
    pub(super) supply: Supply,
    /// `TorBox`: whether the client accepts a zip for a large pack.
    pub(super) allow_zip: bool,
}

/// What the service knows about a torrent.
#[derive(Clone, Debug)]
struct Known {
    pack: Pack,
    supply: Supply,
    shapes: Vec<Shape>,
}

/// Items as they were at one moment.
#[derive(Clone, Debug)]
pub(super) struct Snapshot {
    pub(super) taken: Duration,
    pub(super) items: Vec<Item>,
    /// Something changed since, and not through the API.
    pub(super) outdated: bool,
}

/// Counts requests over the last `period`.
#[derive(Clone, Debug)]
pub(super) struct Window {
    pub(super) limit: usize,
    pub(super) period: Duration,
    /// Real-Debrid documents that refused requests count as well.
    refused_count: bool,
    hits: VecDeque<Duration>,
}

impl Window {
    pub(super) fn new(limit: usize, period: Duration, refused_count: bool) -> Self {
        Self {
            limit,
            period,
            refused_count,
            hits: VecDeque::new(),
        }
    }

    /// Counts a request. An error says how long to wait for a free place.
    pub(super) fn hit(&mut self, now: Duration) -> Result<(), Duration> {
        while self.hits.front().is_some_and(|&at| at + self.period <= now) {
            self.hits.pop_front();
        }
        let free = self.hits.len() < self.limit;
        if free || self.refused_count {
            self.hits.push_back(now);
        }
        if free {
            return Ok(());
        }
        // A place is free once fewer than `limit` of the hits are left in the period.
        let blocking = self.hits.len().saturating_sub(self.limit);
        Err(self
            .hits
            .get(blocking)
            .map_or(self.period, |&at| (at + self.period).saturating_sub(now)))
    }

    pub(super) fn left(&self) -> usize {
        self.limit.saturating_sub(self.hits.len())
    }
}

/// What a change during a listing does.
#[derive(Clone, Debug)]
pub enum ListChange {
    /// The first item goes away, so an offset skips one.
    RemoveFirst,
    /// A new item appears in front, so an offset repeats one.
    AddFirst(Pack),
}

/// A change somebody made to an item that was in the account before.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Touch {
    pub id: String,
    pub call: Call,
}

/// An item of the account, as a test sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemView {
    /// The service's id: a number at `TorBox`, letters and digits at Real-Debrid.
    pub id: String,
    pub hash: String,
    /// Whether the files can be fetched now.
    pub ready: bool,
    /// Whether the user put it there, and no client of ours.
    pub users: bool,
}

/// Everything about the account that requests and tests change.
#[allow(clippy::struct_excessive_bools)] // Independent switches, not a state machine.
pub(super) struct Account {
    pub(super) real_debrid: bool,
    pub(super) timings: Timings,
    pub(super) lists_padding: bool,
    pub(super) unknown: Supply,
    known: HashMap<String, Known>,
    /// Newest first.
    // MODEL: the order of both services' lists.
    pub(super) items: Vec<Item>,
    pub(super) queue: Vec<Waiting>,
    next_id: u64,
    pub(super) token: String,
    pub(super) token_works: bool,
    pub(super) user_id: u64,
    pub(super) subscribed: bool,
    pub(super) quota_spent: bool,
    pub(super) requests: Window,
    /// `TorBox`: uncached adds per hour.
    pub(super) uncached_adds: Window,
    /// `TorBox`: what `checkcached` answered, and when.
    pub(super) cache_answers: HashMap<String, (Duration, bool)>,
    /// `TorBox`: the list and the item pages as last read.
    pub(super) snapshots: HashMap<String, Snapshot>,
    /// How many more list pages to serve before the change.
    pub(super) list_change: Option<(u32, ListChange)>,
    pub(super) downloads_started: Vec<String>,
    pub(super) created: Vec<String>,
    pub(super) deleted: Vec<String>,
    pub(super) touched: Vec<Touch>,
}

impl Account {
    pub(super) fn new(real_debrid: bool, token: String, user_id: u64, timings: Timings) -> Self {
        let minute = Duration::from_mins(1);
        Self {
            real_debrid,
            timings,
            lists_padding: false,
            unknown: Supply::NoMetadata,
            known: HashMap::new(),
            items: Vec::new(),
            queue: Vec::new(),
            next_id: 1,
            token,
            token_works: true,
            user_id,
            subscribed: true,
            quota_spent: false,
            // Both limits are documented: 250 and 300 requests per minute.
            requests: Window::new(if real_debrid { 250 } else { 300 }, minute, real_debrid),
            uncached_adds: Window::new(60, minute * 60, false),
            cache_answers: HashMap::new(),
            snapshots: HashMap::new(),
            list_change: None,
            downloads_started: Vec::new(),
            created: Vec::new(),
            deleted: Vec::new(),
            touched: Vec::new(),
        }
    }

    pub(super) fn hold(&mut self, pack: &Pack, supply: Supply) {
        self.known
            .entry(pack.hash().to_owned())
            .or_insert_with(|| Known {
                pack: pack.clone(),
                supply: Supply::Cached,
                shapes: Vec::new(),
            })
            .supply = supply;
    }

    pub(super) fn knows(&self, hash: &str) -> bool {
        self.known.contains_key(hash)
    }

    /// Whether the service really has the content of `hash`.
    pub(super) fn is_cached(&self, hash: &str) -> bool {
        self.known
            .get(hash)
            .is_some_and(|known| known.supply == Supply::Cached)
    }

    pub(super) fn pack(&self, hash: &str) -> Option<&Pack> {
        self.known.get(hash).map(|known| &known.pack)
    }

    /// Presents a pack differently, in the account and in later adds.
    pub(super) fn shape(&mut self, hash: &str, shape: Shape) {
        if let Some(known) = self.known.get_mut(hash) {
            known.shapes.push(shape);
        }
        let real_debrid = self.real_debrid;
        for item in self.items.iter_mut().filter(|item| item.hash == hash) {
            item.shapes.push(shape);
            item.reshape_files(shape, real_debrid);
            if !item.links.is_empty() {
                item.relink();
            }
        }
        self.outdate();
    }

    /// What a client's magnet or torrent file means to this service.
    pub(super) fn source(
        &self,
        hash: String,
        label: Option<String>,
        magnet: Option<String>,
        torrent: Option<Pack>,
    ) -> Source {
        let known = self.known.get(&hash);
        let supply = known.map_or(&self.unknown, |known| &known.supply).clone();
        let pack = known.map(|known| known.pack.clone()).or(torrent);
        Source {
            // MODEL: the name of a magnet that has none.
            label: label.unwrap_or_else(|| hash.clone()),
            hash,
            magnet,
            pack,
            supply,
            allow_zip: true,
        }
    }

    pub(super) fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Puts a new item in front of the others. At `TorBox` it starts at once.
    pub(super) fn add(&mut self, source: Source, now: Duration) -> &mut Item {
        let number = self.new_id();
        let id = if self.real_debrid {
            // MODEL: 13 capital letters and digits.
            super::bencode::sha1_hex(&number.to_le_bytes())[..13].to_uppercase()
        } else {
            number.to_string()
        };
        let mut item = Item {
            id,
            // MODEL: files are numbered in torrent order, from 1 at Real-Debrid and from 0
            // at TorBox. Both leave padding files out.
            files: files_of(
                source.pack.as_ref(),
                u32::from(self.real_debrid),
                self.lists_padding,
            ),
            links: Vec::new(),
            shapes: self
                .known
                .get(&source.hash)
                .map_or_default(|known| known.shapes.clone()),
            hash: source.hash,
            label: source.label,
            pack: source.pack,
            magnet: source.magnet,
            supply: source.supply,
            added: now,
            started: None,
            users: false,
            fixed: None,
            expired: false,
            hidden: false,
        };
        for shape in item.shapes.clone() {
            item.reshape_files(shape, self.real_debrid);
        }
        if !self.real_debrid {
            // Documented: only packs of 100 files or more, unless the client says no.
            if source.allow_zip && item.files.len() >= 100 {
                item.files = item.archive("zip").into_iter().collect();
            }
            for file in &mut item.files {
                file.selected = true;
            }
            let resolve = if item.magnet.is_some() && !item.cached() {
                self.timings.resolve
            } else {
                // A cached add is complete at once, magnet or not.
                item.magnet = None;
                Duration::ZERO
            };
            item.started = Some(now + resolve);
        }
        self.items.insert(0, item);
        &mut self.items[0]
    }

    /// Adds an item as the user, in `stage`. `selected` holds indexes in the torrent, or
    /// `None` for all visible files.
    pub(super) fn add_users(
        &mut self,
        pack: &Pack,
        stage: Stage,
        selected: Option<&[u32]>,
        now: Duration,
    ) -> String {
        if !self.knows(pack.hash()) {
            self.hold(pack, Supply::Cached);
        }
        let mut source = self.source(pack.hash().to_owned(), None, None, None);
        source.supply = Supply::Cached;
        source.allow_zip = false;
        if stage == Stage::Queued && !self.real_debrid {
            let id = self.new_id();
            self.queue.push(Waiting {
                id,
                source,
                since: now,
                users: true,
            });
            return id.to_string();
        }
        let half = pack.size() / 2;
        let item = self.add(source, now);
        let ids: Vec<u32> = item
            .files
            .iter()
            .filter(|file| {
                selected.is_none_or(|wanted| file.index.is_some_and(|i| wanted.contains(&i)))
            })
            .map(|file| file.id)
            .collect();
        if item.started.is_none() && !matches!(stage, Stage::Resolving | Stage::WaitingForSelection)
        {
            item.select(&ids, now);
        }
        item.users = true;
        item.expired = stage == Stage::Expired;
        item.fixed = match stage {
            Stage::Resolving => Some(Phase::Resolving),
            Stage::WaitingForSelection => Some(Phase::Waiting),
            Stage::Queued => Some(Phase::Queued),
            Stage::Downloading => Some(Phase::Downloading {
                done: half,
                speed: 1_000_000,
                seeds: 12,
            }),
            Stage::Stalled => Some(Phase::Downloading {
                done: half,
                speed: 0,
                seeds: 0,
            }),
            Stage::Failed(state) => Some(Phase::Failed { done: half, state }),
            Stage::Ready | Stage::Expired => None,
        };
        item.id.clone()
    }

    /// Starts queued torrents that are due while slots are free.
    pub(super) fn start_queued(&mut self, now: Duration, slots: usize) {
        while self.active(now) < slots {
            let due = |w: &Waiting| !w.users && w.since + self.timings.queue <= now;
            let Some(position) = self.queue.iter().position(due) else {
                break;
            };
            let waiting = self.queue.remove(position);
            self.add(waiting.source, now);
            self.outdate();
        }
    }

    /// Items that take a download slot.
    pub(super) fn active(&self, now: Duration) -> usize {
        self.items
            .iter()
            .filter(|item| item.phase(now, &self.timings).is_active())
            .count()
    }

    pub(super) fn item(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|item| item.id == id)
    }

    /// The item for a call that changes it. Remembers when the item is the user's.
    pub(super) fn change(&mut self, id: &str, call: Call) -> Option<&mut Item> {
        let item = self.items.iter_mut().find(|item| item.id == id)?;
        if item.users {
            self.touched.push(Touch {
                id: id.to_owned(),
                call,
            });
        }
        self.snapshots.clear();
        Some(item)
    }

    /// Takes an item out of the account. Tells whether it was there.
    pub(super) fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() < before
    }

    /// Call after a change that did not come through the API. A client that accepts old
    /// answers goes on without it.
    // MODEL: `bypass_cache` shows such a change at once, not after 3 seconds.
    pub(super) fn outdate(&mut self) {
        for snapshot in self.snapshots.values_mut() {
            snapshot.outdated = true;
        }
    }

    pub(super) fn hide(&mut self, id: &str, hidden: bool) {
        for item in self.items.iter_mut().filter(|item| item.id == id) {
            item.hidden = hidden;
        }
        self.outdate();
    }

    pub(super) fn expire(&mut self, id: &str) {
        for item in self.items.iter_mut().filter(|item| item.id == id) {
            item.expired = true;
        }
        self.outdate();
    }

    /// The items a list shows now.
    pub(super) fn listed(&self, now: Duration) -> Vec<Item> {
        self.items
            .iter()
            .filter(|item| !item.hidden && item.added + self.timings.list_delay <= now)
            .cloned()
            .collect()
    }

    /// Call after each list page: makes the planned change when it is due.
    pub(super) fn page_served(&mut self, now: Duration) {
        match self.list_change.take() {
            None => {}
            Some((0 | 1, ListChange::RemoveFirst)) => {
                if let Some(first) = self.items.first().map(|item| item.id.clone()) {
                    self.remove(&first);
                }
                self.snapshots.clear();
            }
            Some((0 | 1, ListChange::AddFirst(pack))) => {
                self.add_users(&pack, Stage::Ready, None, now);
                self.snapshots.clear();
            }
            Some((pages, change)) => self.list_change = Some((pages - 1, change)),
        }
    }

    pub(super) fn views(&self, now: Duration) -> Vec<ItemView> {
        self.items
            .iter()
            .map(|item| ItemView {
                id: item.id.clone(),
                hash: item.hash.clone(),
                ready: item.phase(now, &self.timings) == Phase::Ready,
                users: item.users,
            })
            .collect()
    }
}

fn files_of(pack: Option<&Pack>, first_id: u32, padding: bool) -> Vec<RemoteFile> {
    let Some(pack) = pack else {
        return Vec::new();
    };
    pack.files()
        .iter()
        .filter(|file| padding || !file.padding)
        .zip(first_id..)
        .map(|(file, id)| RemoteFile {
            id,
            path: file.joined(),
            size: file.size,
            zipped: false,
            selected: false,
            index: Some(file.index),
            content: Content::of(pack, file.index),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn refused_requests_keep_a_strict_limit_closed() {
        let mut strict = Window::new(2, 10 * SECOND, true);
        let mut fair = Window::new(2, 10 * SECOND, false);
        for (window, wait) in [(&mut strict, 7 * SECOND), (&mut fair, 6 * SECOND)] {
            assert!(window.hit(Duration::ZERO).is_ok());
            assert!(window.hit(SECOND).is_ok());
            assert_eq!(window.hit(4 * SECOND), Err(wait));
        }
        // The first two requests have left the period. Only the refused one can still count.
        assert!(fair.hit(11 * SECOND).is_ok());
        assert!(fair.hit(11 * SECOND).is_ok());
        assert!(strict.hit(11 * SECOND).is_ok());
        assert!(strict.hit(11 * SECOND).is_err());
    }

    #[test]
    fn a_download_goes_through_its_stages() {
        let pack = Pack::builder("placeholder-pack")
            .file("a.mkv", 1_000)
            .build();
        let at = |millis| Duration::from_millis(millis);
        let timings = Timings {
            resolve: at(200),
            queue: Duration::ZERO,
            finish: at(200),
            give_up: Duration::MAX,
            list_delay: Duration::ZERO,
        };
        let mut account = Account::new(false, String::new(), 1, timings);
        account.hold(&pack, Supply::Download { rate: 1_000 });
        let source = account.source(pack.hash().to_owned(), None, Some(pack.magnet()), None);
        let item = account.add(source, Duration::ZERO).clone();
        let phase = |millis| item.phase(at(millis), &account.timings);
        assert_eq!(phase(0), Phase::Resolving);
        assert_eq!(
            phase(700),
            Phase::Downloading {
                done: 500,
                speed: 1_000,
                seeds: 12
            }
        );
        assert_eq!(phase(1_200), Phase::Finishing);
        assert_eq!(phase(1_400), Phase::Ready);
    }
}
