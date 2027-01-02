//! The user's account at a simulated service: its items, what the service can supply, and
//! what happened to both. Nothing runs in the background. The stage of an item follows
//! from the clock whenever somebody asks.

use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::content::{Content, Pack};
use super::faults::Call;
use super::host::{Host, Served};
use super::pace::Window;
use super::sign_in::SignIns;
use super::{Options, Service};

/// How fast Real-Debrid fetches a part of a pack that it has only as a whole.
const PART_RATE: u64 = 10_000_000;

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
    /// `TorBox` only: items show another info hash, and the one that was added stands in
    /// `alternative_hashes`. Measured in December 2026.
    OtherHash,
    /// Real-Debrid only: `links` in reverse.
    LinksReversed,
    /// Real-Debrid only: the first link repeats for every file.
    LinkShared,
    /// Real-Debrid only: the last link is not there.
    LinkMissing,
    /// Real-Debrid only: the service failed to store the last file. Measured in January 2027:
    /// its link never comes, the item's own page says `downloaded` and the list `error`.
    NotStored,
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
    /// Everything is there, but the files cannot be fetched yet. `done` of 1000 parts of
    /// this step are over.
    Finishing {
        done: u32,
    },
    Ready,
    Failed {
        done: u64,
        state: String,
    },
    Expired,
}

impl Phase {
    /// Whether the service works on the item.
    // MODEL: at Real-Debrid an item without a selection does not count.
    pub(super) const fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Resolving | Self::Queued | Self::Downloading { .. } | Self::Finishing { .. }
        )
    }
}

/// How long the service takes.
#[derive(Clone, Copy, Debug)]
pub struct Timings {
    // MODEL: finding the files of an uncached magnet takes this long.
    pub resolve: Duration,
    /// How long a torrent stays queued. `TorBox` looks at its queue about every 3 hours.
    /// MODEL: a selected torrent starts at once at Real-Debrid.
    pub queue: Duration,
    /// Measured: 10 to 17 seconds pass at `TorBox` between a complete download and its
    /// files, about 30 at Real-Debrid.
    pub finish: Duration,
    /// Measured: Real-Debrid gives up on a magnet without metadata after 318 seconds,
    /// `TorBox` never does.
    pub give_up: Duration,
    /// How long the lists and the item's own page do not know a new item. Clients report
    /// a second at Real-Debrid and up to 3.5 at `TorBox`. The default is none.
    pub appear: Duration,
    /// How long `TorBox` keeps a download. Documented: 30 days. Measured: an item from the
    /// cache shows no end.
    pub keep: Duration,
    /// How long an access token of a sign-in at Real-Debrid works. Public clients report a
    /// day.
    pub access: Duration,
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
#[allow(clippy::struct_excessive_bools)] // Independent facts, not a state machine.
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
    /// When the API knows it.
    pub(super) appears: Duration,
    /// When the file list is known. `None` is never.
    resolved: Option<Duration>,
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
    /// `TorBox`: whether it seeds once it is complete, which keeps its slot.
    pub(super) seeds: bool,
    /// Whether the service has noted that it has the content now.
    noted: bool,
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
            Supply::Cached => start,
            _ => Duration::MAX,
        }
    }

    /// Whether these file ids are what the cache holds.
    // MODEL: other users chose everything, or everything that streams.
    fn is_usual_choice(&self, ids: &[u32]) -> bool {
        let chosen = |file: &RemoteFile| ids.contains(&file.id);
        let mut files = self.files.iter();
        files.clone().all(chosen) || files.all(|file| chosen(file) == can_stream(file.name()))
    }

    /// The ids of the selected files.
    fn chosen(&self) -> Vec<u32> {
        let chosen = self.files.iter().filter(|file| file.selected);
        chosen.map(|file| file.id).collect()
    }

    pub(super) fn has_shape(&self, shape: Shape) -> bool {
        self.shapes.contains(&shape)
    }

    /// Whether the item takes one of the account's download slots.
    pub(super) fn is_active(&self, now: Duration, timings: &Timings) -> bool {
        let phase = self.phase(now, timings);
        phase.is_active() || (self.seeds && phase == Phase::Ready)
    }

    pub(super) fn phase(&self, now: Duration, timings: &Timings) -> Phase {
        if self.expired {
            return Phase::Expired;
        }
        if let Some(fixed) = &self.fixed {
            return fixed.clone();
        }
        if self.resolved.is_none_or(|at| now < at) {
            return if now < self.added.saturating_add(timings.give_up) {
                Phase::Resolving
            } else {
                Phase::Failed {
                    done: 0,
                    state: "magnet_error".to_owned(),
                }
            };
        }
        let Some(started) = self.started else {
            return Phase::Waiting;
        };
        let ready = self.ready_at(timings);
        if self.supply == Supply::Cached {
            return Phase::Ready;
        }
        if now >= ready.saturating_add(timings.keep) {
            return Phase::Expired;
        }
        if now < started {
            return Phase::Queued;
        }
        let total = self.total();
        let (rate, end) = match &self.supply {
            Supply::Download { rate } => (*rate, total),
            Supply::Stalls { rate, at } | Supply::Fails { rate, at, .. } => (*rate, *at),
            Supply::Cached | Supply::NoMetadata => (0, 0),
        };
        let end = end.min(total);
        let fetched = u128::from(rate) * now.saturating_sub(started).as_millis() / 1000;
        let done = u64::try_from(fetched).unwrap_or(u64::MAX).min(end);
        match &self.supply {
            _ if done < end => Phase::Downloading {
                done,
                speed: rate,
                seeds: 12,
            },
            Supply::Download { .. } if now >= ready => Phase::Ready,
            Supply::Download { .. } => {
                let left = ready.saturating_sub(now).as_millis() * 1000;
                let left = left / timings.finish.as_millis().max(1);
                let done = 1000 - u32::try_from(left).unwrap_or(1000).min(1000);
                Phase::Finishing { done }
            }
            Supply::Fails { state, .. } => Phase::Failed {
                done,
                state: state.clone(),
            },
            _ => Phase::Downloading {
                done,
                speed: 0,
                seeds: 0,
            },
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
        self.fixed = None;
        self.relink();
    }

    /// Gives every selected file its link again.
    fn relink(&mut self) {
        let chosen = self.files.iter().filter(|file| file.selected);
        // Measured: one link for each selected file, in their order. If one of them cannot
        // be streamed, a single RAR archive holds them all.
        let streams = chosen.clone().all(|file| can_stream(file.name()));
        self.links = chosen
            .map(|file| (link_id(&self.id, file.id), file.served(&self.hash)))
            .collect();
        if !streams {
            self.reshape_links(Shape::Rar);
        }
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
            Shape::LinkMissing | Shape::NotStored => {
                self.links.pop();
            }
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
    // Measured: 13 characters.
    digest[..13].to_uppercase()
}

/// Whether Real-Debrid leaves a file as it is instead of packing it.
fn can_stream(name: &str) -> bool {
    // Measured: exactly these.
    const PLAYABLE: &str = "avi flv m2ts m4v mkv mov mp4 mpg mpeg ts webm wmv mp3 flac m4a";
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    PLAYABLE
        .split(' ')
        .any(|known| known.eq_ignore_ascii_case(extension))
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
    /// `TorBox`: whether the client accepts a zip for a large pack, and lets it seed.
    pub(super) allow_zip: bool,
    pub(super) seeds: bool,
}

/// What the service knows about a torrent.
#[derive(Clone, Debug)]
struct Known {
    pack: Pack,
    supply: Supply,
    shapes: Vec<Shape>,
    /// Real-Debrid: the choices of files that finished, by their ids.
    finished: Vec<Vec<u32>>,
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

/// What belongs to one user of the service.
pub(super) struct User {
    pub(super) id: u64,
    /// Measured: newest first at both services.
    pub(super) items: Vec<Item>,
    /// Deleted items. Measured: both services still make links to their files.
    pub(super) gone: Vec<Item>,
    pub(super) queue: Vec<Waiting>,
    pub(super) subscribed: bool,
    pub(super) quota_spent: bool,
    /// Requests a minute. At `TorBox` each path has its own count.
    pub(super) request_limit: usize,
    requests: HashMap<String, Window>,
    /// Uncached adds in an hour at `TorBox`, all adds in a minute at Real-Debrid.
    pub(super) adds: Window,
    /// `TorBox`: the list and the item pages as last read, and when.
    pub(super) snapshots: HashMap<String, (Duration, Vec<Item>)>,
    /// How many more list pages to serve before the change.
    pub(super) list_change: Option<(u32, ListChange)>,
}

impl User {
    fn new(id: u64, service: Service) -> Self {
        let minute = Duration::from_mins(1);
        let torbox = service == Service::TorBox;
        Self {
            id,
            items: Vec::new(),
            gone: Vec::new(),
            queue: Vec::new(),
            subscribed: true,
            quota_spent: false,
            // Documented, and measured in January 2027: 300 for each path at `TorBox`.
            // Real-Debrid documents 250.
            request_limit: if torbox { 300 } else { 250 },
            requests: HashMap::new(),
            // Documented by `TorBox`. Measured at Real-Debrid.
            adds: if torbox {
                Window::new(60, minute * 60, false)
            } else {
                Window::new(30, minute, true)
            },
            snapshots: HashMap::new(),
            list_change: None,
        }
    }

    /// Counts a request to `path`. Tells whether there was a place for it, how many are
    /// left, and how long until the next one or the end of the window.
    pub(super) fn request(&mut self, path: &str, now: Duration) -> (bool, usize, Duration) {
        let window = self.requests.entry(path.to_owned()).or_insert_with(|| {
            // Documented: refused requests count at Real-Debrid, which has one count.
            Window::new(0, Duration::from_mins(1), path.is_empty())
        });
        window.limit = self.request_limit;
        (window.hit(now), window.left(), window.wait(now))
    }

    /// The item with this id, or a deleted one.
    pub(super) fn item_or_gone(&self, id: &str) -> Option<&Item> {
        self.item(id)
            .or_else(|| self.gone.iter().find(|item| item.id == id))
    }

    pub(super) fn item(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|item| item.id == id)
    }

    pub(super) fn item_mut(&mut self, id: &str) -> Option<&mut Item> {
        self.items.iter_mut().find(|item| item.id == id)
    }
}

/// What the service knows, and the user who is logged in.
pub(super) struct Account {
    service: Service,
    pub(super) timings: Timings,
    lists_padding: bool,
    unknown: Supply,
    host: Arc<Host>,
    known: HashMap<String, Known>,
    next_id: u64,
    pub(super) token: String,
    pub(super) token_works: bool,
    pub(super) sign_ins: SignIns,
    pub(super) user: User,
    others: HashMap<u64, User>,
    /// `TorBox`: what `checkcached` answered, and when.
    pub(super) cache_answers: HashMap<String, (Duration, bool)>,
    pub(super) downloads_started: Vec<String>,
    pub(super) created: Vec<String>,
    pub(super) deleted: Vec<String>,
    pub(super) touched: Vec<Touch>,
}

impl Account {
    pub(super) fn new(options: &Options, host: Arc<Host>) -> Self {
        Self {
            service: options.service,
            timings: options.timings,
            lists_padding: options.lists_padding,
            unknown: options.unknown.clone(),
            host,
            known: HashMap::new(),
            next_id: 1,
            token: options.token.clone(),
            token_works: true,
            sign_ins: SignIns::default(),
            user: User::new(options.user_id, options.service),
            others: HashMap::new(),
            cache_answers: HashMap::new(),
            downloads_started: Vec::new(),
            created: Vec::new(),
            deleted: Vec::new(),
            touched: Vec::new(),
        }
    }

    /// Makes `token` the only one that works, and `user_id` its owner.
    pub(super) fn log_in(&mut self, token: &str, user_id: u64) {
        if token != self.token {
            self.host.token_ended();
        }
        token.clone_into(&mut self.token);
        self.token_works = true;
        if user_id != self.user.id {
            let new = User::new(user_id, self.service);
            let next = self.others.remove(&user_id).unwrap_or(new);
            let last = mem::replace(&mut self.user, next);
            self.others.insert(last.id, last);
        }
        self.host.set_spent(self.user.quota_spent);
    }

    pub(super) fn set_quota_spent(&mut self, spent: bool) {
        self.user.quota_spent = spent;
        self.host.set_spent(spent);
    }

    pub(super) fn revoke_token(&mut self) {
        self.token_works = false;
        self.host.token_ended();
    }

    pub(super) fn hold(&mut self, pack: &Pack, supply: Supply) {
        self.known
            .entry(pack.hash().to_owned())
            .or_insert_with(|| Known {
                pack: pack.clone(),
                supply: Supply::Cached,
                shapes: Vec::new(),
                finished: Vec::new(),
            });
        if let Some(known) = self.known.get_mut(pack.hash()) {
            known.supply = supply;
            known.finished.clear();
        }
    }

    pub(super) fn knows(&self, hash: &str) -> bool {
        self.known.contains_key(hash)
    }

    pub(super) fn pack(&self, hash: &str) -> Option<&Pack> {
        self.known.get(hash).map(|known| &known.pack)
    }

    /// What `checkcached` says about `hash`. Measured: a pack that is only there as a zip
    /// counts as a miss, although a strict add gets it.
    pub(super) fn is_cached(&self, hash: &str) -> bool {
        self.known.get(hash).is_some_and(|known| {
            known.supply == Supply::Cached && !known.shapes.contains(&Shape::Zipped)
        })
    }

    /// Presents a pack differently, in the account and in later adds.
    pub(super) fn shape(&mut self, hash: &str, shape: Shape) {
        if let Some(known) = self.known.get_mut(hash) {
            known.shapes.push(shape);
        }
        for item in self.user.items.iter_mut().filter(|item| item.hash == hash) {
            item.shapes.push(shape);
            item.reshape_files(shape, self.service == Service::RealDebrid);
            if !item.links.is_empty() {
                item.relink();
            }
        }
    }

    /// Brings the account up to `now`: what has finished is cached for everybody, and what
    /// waits starts while slots are free.
    pub(super) fn settle(&mut self, now: Duration, slots: usize) {
        for item in self.user.items.iter_mut().filter(|item| !item.noted) {
            if item.phase(now, &self.timings) == Phase::Ready {
                item.noted = true;
                match self.known.get_mut(&item.hash) {
                    Some(known) if self.service == Service::TorBox => {
                        known.supply = Supply::Cached;
                    }
                    Some(known) => known.finished.push(item.chosen()),
                    None => {}
                }
            }
        }
        while self.active(now) < slots {
            let due = |w: &Waiting| !w.users && w.since.saturating_add(self.timings.queue) <= now;
            let Some(next) = self.user.queue.iter().position(due) else {
                break;
            };
            let waiting = self.user.queue.remove(next);
            let item = self.add(waiting.source, now);
            item.appears = now;
            let id = item.id.clone();
            self.created.push(id);
        }
    }

    /// Starts a Real-Debrid item with these file ids. False when that needs a download and
    /// all slots are taken.
    pub(super) fn select(&mut self, id: &str, ids: &[u32], now: Duration, slots: usize) -> bool {
        let Some(item) = self.user.item(id) else {
            return true;
        };
        let hash = item.hash.clone();
        // Measured: the cache is per selection. A part of a cached pack is downloaded anew.
        let known = self.known.get(&hash);
        let finished = known.is_some_and(|known| known.finished.iter().any(|f| f == ids));
        let cached = finished || (item.cached() && item.is_usual_choice(ids));
        if !cached && self.active(now) >= slots {
            return false;
        }
        let start = now.saturating_add(self.timings.queue);
        if let Some(item) = self.change(id, Call::Select) {
            if cached {
                item.supply = Supply::Cached;
            } else if item.cached() {
                item.supply = Supply::Download { rate: PART_RATE };
            }
            item.noted = cached;
            item.select(ids, start);
        }
        if !cached {
            self.downloads_started.push(hash);
        }
        true
    }

    /// What a client's magnet or torrent file means to this service.
    pub(super) fn source(
        &mut self,
        hash: String,
        label: Option<String>,
        magnet: Option<String>,
        torrent: Option<Pack>,
    ) -> Source {
        if let Some(pack) = torrent
            && !self.knows(&hash)
        {
            self.hold(&pack, self.unknown.clone());
        }
        let known = self.known.get(&hash);
        Source {
            label: label.unwrap_or_else(|| hash.clone()),
            hash,
            magnet,
            pack: known.map(|known| known.pack.clone()),
            // Nobody can have the content of a magnet that nobody can name.
            supply: known.map_or(Supply::NoMetadata, |known| known.supply.clone()),
            allow_zip: true,
            seeds: true,
        }
    }

    pub(super) fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Puts a new item in front of the others. At `TorBox` it starts at once.
    pub(super) fn add(&mut self, source: Source, now: Duration) -> &mut Item {
        let real_debrid = self.service == Service::RealDebrid;
        let number = self.new_id();
        let id = if real_debrid {
            // Measured: 13 capital letters and digits.
            super::bencode::sha1_hex(&number.to_le_bytes())[..13].to_uppercase()
        } else {
            number.to_string()
        };
        let cached = source.supply == Supply::Cached;
        // Measured: a cached add knows its files at once. Real-Debrid looks for the others
        // even when it got a torrent file, `TorBox` only when it got a magnet.
        let resolved = if cached || !(real_debrid || source.magnet.is_some()) {
            Some(now)
        } else {
            (source.supply != Supply::NoMetadata).then(|| now.saturating_add(self.timings.resolve))
        };
        let shapes = self.known.get(&source.hash);
        let mut item = Item {
            id,
            // Measured: files are numbered from 1 at Real-Debrid and from 0 at TorBox.
            // MODEL: in torrent order, without the padding files.
            files: self.files_of(source.pack.as_ref()),
            links: Vec::new(),
            shapes: shapes.map_or_default(|known| known.shapes.clone()),
            hash: source.hash,
            label: source.label,
            pack: source.pack,
            // Documented: an item from the cache has no magnet.
            magnet: source.magnet.filter(|_| !cached),
            seeds: source.seeds && !real_debrid && !cached,
            supply: source.supply,
            added: now,
            appears: now.saturating_add(self.timings.appear),
            resolved,
            started: resolved.filter(|_| !real_debrid),
            users: false,
            fixed: None,
            noted: cached,
            expired: false,
            hidden: false,
        };
        for shape in item.shapes.clone() {
            item.reshape_files(shape, real_debrid);
        }
        // Documented: only packs of 100 files or more, unless the client says no.
        if !real_debrid && source.allow_zip && item.files.len() >= 100 {
            item.files = item.archive("zip").into_iter().collect();
            // Measured: from now on everybody gets the zip, whatever they ask for.
            if let Some(known) = self.known.get_mut(&item.hash) {
                known.shapes.push(Shape::Zipped);
            }
        }
        self.user.items.insert(0, item);
        &mut self.user.items[0]
    }

    fn files_of(&self, pack: Option<&Pack>) -> Vec<RemoteFile> {
        let torbox = self.service == Service::TorBox;
        let Some(pack) = pack else {
            return Vec::new();
        };
        pack.files()
            .iter()
            .filter(|file| self.lists_padding || !file.padding)
            .zip(u32::from(!torbox)..)
            .map(|(file, id)| RemoteFile {
                id,
                path: file.joined(),
                size: file.size,
                zipped: false,
                selected: torbox,
                index: Some(file.index),
                content: Content::of(pack, file.index),
            })
            .collect()
    }

    /// Adds an item as the user, in `stage`. `selected` holds indexes in the torrent.
    pub(super) fn add_users(
        &mut self,
        pack: &Pack,
        stage: Stage,
        selected: Option<&[u32]>,
        now: Duration,
    ) -> String {
        if !self.knows(pack.hash()) {
            let supply = match (&stage, selected) {
                (Stage::Ready, None) => Supply::Cached,
                // The service has these files and has to fetch any others.
                (Stage::Ready, Some(_)) => Supply::Download { rate: PART_RATE },
                _ => self.unknown.clone(),
            };
            self.hold(pack, supply);
        }
        let mut source = self.source(pack.hash().to_owned(), None, None, None);
        source.allow_zip = false;
        if matches!(stage, Stage::Ready | Stage::Expired) {
            source.supply = Supply::Cached;
        }
        let real_debrid = self.service == Service::RealDebrid;
        if stage == Stage::Queued && !real_debrid {
            return self.enqueue(source, now, true);
        }
        let downloading = |speed, seeds| Phase::Downloading {
            done: pack.size() / 2,
            speed,
            seeds,
        };
        let fixed = match stage {
            Stage::Resolving => Some(Phase::Resolving),
            Stage::WaitingForSelection => Some(Phase::Waiting),
            Stage::Queued => Some(Phase::Queued),
            Stage::Downloading => Some(downloading(1_000_000, 12)),
            Stage::Stalled => Some(downloading(0, 0)),
            Stage::Failed(state) => Some(Phase::Failed {
                done: pack.size() / 2,
                state,
            }),
            Stage::Expired => Some(Phase::Expired),
            Stage::Ready => None,
        };
        let item = self.add(source, now);
        // Without a selection, everything that streams, or everything when nothing does.
        let streams = item.files.iter().any(|file| can_stream(file.name()));
        let chosen = |file: &&RemoteFile| match selected {
            Some(wanted) => file.index.is_some_and(|index| wanted.contains(&index)),
            None => !streams || can_stream(file.name()),
        };
        let ids: Vec<u32> = item.files.iter().filter(chosen).map(|f| f.id).collect();
        if real_debrid && !matches!(fixed, Some(Phase::Resolving | Phase::Waiting)) {
            item.select(&ids, now);
        }
        if fixed != Some(Phase::Resolving) {
            item.resolved = Some(now);
        }
        item.users = true;
        // A complete one counts as finished with exactly these files.
        item.noted = false;
        item.appears = now;
        item.fixed = fixed;
        item.id.clone()
    }

    /// Puts a torrent in `TorBox`'s queue and returns its id there.
    pub(super) fn enqueue(&mut self, source: Source, since: Duration, users: bool) -> String {
        let id = self.new_id();
        self.user.queue.push(Waiting {
            id,
            source,
            since,
            users,
        });
        id.to_string()
    }

    /// Items that take a download slot.
    pub(super) fn active(&self, now: Duration) -> usize {
        let items = self.user.items.iter();
        items
            .filter(|item| item.is_active(now, &self.timings))
            .count()
    }

    /// The item for a call that changes it. Remembers when the item is the user's.
    pub(super) fn change(&mut self, id: &str, call: Call) -> Option<&mut Item> {
        let item = self.user.items.iter_mut().find(|item| item.id == id)?;
        if item.users {
            self.touched.push(Touch {
                id: id.to_owned(),
                call,
            });
        }
        Some(item)
    }

    /// Takes an item or a queue entry out of the account. Tells whether it was there.
    pub(super) fn remove(&mut self, id: &str) -> bool {
        let mut items = self.user.items.iter();
        let Some(position) = items.position(|item| item.id == id) else {
            let entries = self.user.queue.len();
            self.user.queue.retain(|entry| entry.id.to_string() != id);
            return self.user.queue.len() < entries;
        };
        let item = self.user.items.remove(position);
        if self.host.item_ended(id) {
            self.user.gone.push(item);
        }
        true
    }

    pub(super) fn hide(&mut self, id: &str, hidden: bool) {
        if let Some(item) = self.user.item_mut(id) {
            item.hidden = hidden;
        }
    }

    pub(super) fn expire(&mut self, id: &str) {
        if let Some(item) = self.user.item_mut(id) {
            item.expired = true;
            self.host.item_ended(id);
        }
    }

    /// The items a list shows now.
    pub(super) fn listed(&self, now: Duration) -> Vec<Item> {
        let shown = |item: &&Item| !item.hidden && item.appears <= now;
        self.user.items.iter().filter(shown).cloned().collect()
    }

    /// Call after each list page: makes the planned change when it is due.
    pub(super) fn page_served(&mut self, now: Duration) {
        match self.user.list_change.take() {
            None => return,
            Some((pages @ 2.., change)) => {
                self.user.list_change = Some((pages - 1, change));
                return;
            }
            Some((_, ListChange::RemoveFirst)) => {
                if let Some(first) = self.user.items.first().map(|item| item.id.clone()) {
                    self.remove(&first);
                }
            }
            Some((_, ListChange::AddFirst(pack))) => {
                self.add_users(&pack, Stage::Ready, None, now);
            }
        }
        // The cached list ends at the same moment, or no page would show the change.
        self.user.snapshots.clear();
    }

    pub(super) fn views(&self, now: Duration) -> Vec<ItemView> {
        let view = |item: &Item| ItemView {
            id: item.id.clone(),
            hash: item.hash.clone(),
            ready: item.phase(now, &self.timings) == Phase::Ready,
            users: item.users,
        };
        self.user.items.iter().map(view).collect()
    }
}
