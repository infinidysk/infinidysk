//! What an account holds, in terms both services share.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use infinidysk_core::torrent::{ManifestFile, is_padding_path};
use infinidysk_core::{InfoHash, name};
use unicode_normalization::UnicodeNormalization;

use crate::error::Error;
use crate::net::Fault;

macro_rules! text_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub struct $name(pub(crate) Arc<str>);

        impl $name {
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        /// Takes the form [`Self::as_str`] stores. The service checks what it names.
        impl From<String> for $name {
            fn from(id: String) -> Self {
                Self(id.into())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_id!(
    /// An item of one account, as the service names it.
    RemoteId
);
text_id!(
    /// A file inside a [`Remote`], as the service names it.
    RemoteFileId
);

impl RemoteId {
    /// Whether it names a torrent in the service's own queue, where it can stay for many
    /// hours. That has no item yet.
    #[must_use]
    pub fn is_queued(&self) -> bool {
        self.0.starts_with(crate::torbox::QUEUED)
    }
}

/// A torrent in an account.
#[derive(Clone, PartialEq, Eq)]
pub struct Remote {
    /// The current id. It can differ from the id asked for: a torrent that waited in the
    /// service's own queue gets a new one when it starts.
    pub id: RemoteId,
    /// The hash the account shows. `TorBox` can show another one than the one added.
    pub hash: InfoHash,
    /// Other hashes of the same torrent, as `TorBox` lists them.
    pub other_hashes: Vec<InfoHash>,
    pub name: String,
    pub state: RemoteState,
    /// Every file of the torrent, or nothing while the service does not tell. Real-Debrid
    /// never lists files in a [`Page`].
    pub files: Vec<RemoteFile>,
    /// When the item was added, in Unix seconds of the service's clock.
    pub added_at: Option<i64>,
}

/// Leaves out the names, which must not reach a log.
impl fmt::Debug for Remote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Remote")
            .field("id", &self.id)
            .field("hash", &self.hash)
            .field("other_hashes", &self.other_hashes)
            .field("state", &self.state)
            .field("files", &self.files)
            .field("added_at", &self.added_at)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteState {
    /// The service has the torrent, but its files are not known yet or it waits in the
    /// service's queue.
    Resolving,
    /// The service waits for [`Account::select`](crate::Account::select).
    NeedsSelection,
    /// Bytes, bytes per second and connected seeds.
    Downloading {
        done: u64,
        total: u64,
        speed: u64,
        seeds: u32,
    },
    /// Every selected file can be read, as far as the service says. Real-Debrid says it for
    /// files it has lost too, so [`Account::check`](crate::Account::check) a file.
    Complete,
    /// Listed, but the service dropped the files.
    Expired,
    /// The item will never have usable files, and why.
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub id: RemoteFileId,
    /// Folders and file name, as the service gives them.
    pub path: Vec<String>,
    pub size: u64,
    /// The service fetches this file. Always true at `TorBox`, which fetches everything.
    pub selected: bool,
}

/// Leaves out the path, which must not reach a log.
impl fmt::Debug for RemoteFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteFile")
            .field("id", &self.id)
            .field("size", &self.size)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl Remote {
    /// Whether this is the torrent `hash`, under any of its hashes.
    #[must_use]
    pub fn is(&self, hash: InfoHash) -> bool {
        self.hash == hash || self.other_hashes.contains(&hash)
    }

    /// Refuses an item in which one id names two files.
    pub(crate) fn with_distinct_files(self) -> Result<Self, Error> {
        let mut ids = HashSet::new();
        if self.files.iter().all(|file| ids.insert(&file.id)) {
            Ok(self)
        } else {
            Err(Error::Malformed("one id for two files"))
        }
    }
}

/// Splits a path a service sent. Empty parts carry no meaning.
pub(crate) fn split_path(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The answer about one exact item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Found(Remote),
    /// The service itself said that the account does not hold the item.
    Gone,
}

/// Whether an account can still serve one exact file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    Present,
    /// The service itself said that the item or the file does not exist. Ask again later
    /// before believing it.
    Missing,
    /// The service said that it cannot serve the file now. It says so of files that aged
    /// out, and also during an outage.
    Unavailable,
    /// The answer proves nothing.
    Unknown,
}

/// What a service says about one file, or why its answer is about another one.
pub type Says = Result<FileState, Error>;

/// What came of an add.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Added {
    /// The service took the torrent. It may have held the item before, and the reply does
    /// not say so: [`Remote::added_at`] does. Compare [`Remote::hash`] of a lookup before
    /// relying on it.
    Item(RemoteId),
    /// Nothing was sent, because the account already holds the torrent. Each item is
    /// [`RemoteState::Complete`] and may cover a different selection of files.
    Existing(Vec<Remote>),
}

/// Who an account belongs to and what it may do.
#[derive(Clone, PartialEq, Eq)]
pub struct Profile {
    /// The service's stable id of the user. Two tokens with the same id open the same
    /// account.
    pub user_id: String,
    /// The plan as the service calls it.
    pub plan: String,
    /// Whether the plan is a paid one that is still running.
    pub paid: bool,
    /// Unix seconds.
    pub expires_at: Option<i64>,
    /// No new downloads before this Unix time.
    pub cooldown_until: Option<i64>,
    /// Largest torrent the plan takes, in bytes, when the service documents it.
    pub max_torrent_bytes: Option<u64>,
}

/// Leaves out who the user is, which must not reach a log.
impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("plan", &self.plan)
            .field("paid", &self.paid)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// One step through the account's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub items: Vec<Remote>,
    /// Where to go on. `None` after the last page.
    pub next: Option<Cursor>,
    /// The list moved since the page before, so items between the two may be missing here.
    pub gap: bool,
}

/// A position in the account's list. Its text form can be stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// The next page starts with the last item of this one, which shows whether the list
    /// moved.
    pub(crate) offset: u64,
    pub(crate) last: String,
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.offset, self.last)
    }
}

/// Text that is not a stored [`Cursor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a position in an account's list")]
pub struct InvalidCursor;

impl FromStr for Cursor {
    type Err = InvalidCursor;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (offset, last) = s.split_once(':').ok_or(InvalidCursor)?;
        Ok(Self {
            offset: offset.parse().map_err(|_| InvalidCursor)?,
            last: last.to_owned(),
        })
    }
}

/// Names the remote item and file that bytes came from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Proof(String);

impl Proof {
    /// The form to store, and to compare with a stored one.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The one remote file that a hosted file reads.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct FileRef {
    pub hash: InfoHash,
    pub remote: RemoteId,
    pub file: RemoteFileId,
    /// The path of [`RemoteFile::path`], not the one in the torrent. It can also be only the
    /// end of it, such as the file name alone. Letter case, Unicode composition and `&` in
    /// place of `and` do not count.
    pub path: Vec<String>,
    pub size: u64,
}

/// Leaves out the path, which must not reach a log.
impl fmt::Debug for FileRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileRef")
            .field("hash", &self.hash)
            .field("remote", &self.remote)
            .field("file", &self.file)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl FileRef {
    #[must_use]
    pub fn new(remote: &Remote, file: &RemoteFile) -> Self {
        Self {
            hash: remote.hash,
            remote: remote.id.clone(),
            file: file.id.clone(),
            path: file.path.clone(),
            size: file.size,
        }
    }

    /// What the detail of its item says about this file, short of its bytes. An entry of a
    /// [`Page`] says as much where the service lists files. [`Error::Changed`] when the item
    /// holds something else in its place.
    pub fn listed(&self, remote: &Remote) -> Result<FileState, Error> {
        if !self.is_in(remote) {
            return Err(Error::Changed);
        }
        let listed = remote.files.iter().any(|f| f.id == self.file);
        match remote.state {
            RemoteState::Expired => Ok(FileState::Missing),
            RemoteState::Complete if remote.files.is_empty() => Ok(FileState::Unknown),
            RemoteState::Complete if !listed => Ok(FileState::Missing),
            RemoteState::Complete => self.confirm(remote).map(|()| FileState::Present),
            _ => Ok(FileState::Unknown),
        }
    }

    fn is_in(&self, remote: &Remote) -> bool {
        remote.id == self.remote && remote.is(self.hash)
    }

    /// Names the remote file, to tell later whether two reads were of the same one.
    pub(crate) fn proof(&self) -> Proof {
        Proof(format!("{}/{}", self.remote, self.file))
    }

    /// [`Self::confirm`] for a new link. Without finished files another link is no use, and
    /// neither is waiting for them within one read.
    pub(crate) fn confirm_for_link(&self, remote: &Remote) -> Result<(), Fault> {
        self.confirm(remote).map_err(|error| match error {
            Error::Unavailable(_) => Fault::Final(error),
            error => Fault::Other(error),
        })
    }

    /// Checks that `remote` still holds this exact file, ready to read.
    pub(crate) fn confirm(&self, remote: &Remote) -> Result<(), Error> {
        let same = self.is_in(remote);
        if same && (remote.state != RemoteState::Complete || remote.files.is_empty()) {
            return Err(Error::unavailable(
                "the debrid service does not have the finished file right now",
            ));
        }
        let file = remote.files.iter().find(|f| f.id == self.file);
        let fold = |path: &[String]| Entry::new(path, 0).0;
        let path =
            |f: &RemoteFile| !self.path.is_empty() && fold(&f.path).ends_with(&fold(&self.path));
        match file.filter(|f| same && path(f) && f.size == self.size) {
            Some(file) if file.selected => Ok(()),
            _ => Err(Error::Changed),
        }
    }
}

/// Finds the remote file of every file of a torrent, in the order given: by full path and
/// size, with or without the torrent's top folder. Letter case, Unicode composition and `&`
/// in place of `and` do not count.
///
/// Pass every file of the torrent, not only the wanted ones: the whole layout shows
/// whether the service dropped the top folder. Anything missing, left over or listed twice
/// refuses the item. Padding files count on neither side.
pub fn match_files(remote: &Remote, files: &[ManifestFile]) -> Result<Vec<RemoteFileId>, Error> {
    let ours: Vec<Entry> = files.iter().map(|f| Entry::new(&f.path, f.size)).collect();
    let theirs = remote.files.iter().filter(|f| !is_padding_path(&f.path));
    let theirs: Vec<&RemoteFile> = theirs.collect();
    let theirs_plain: Vec<Entry> = theirs.iter().map(|f| Entry::new(&f.path, f.size)).collect();
    if ours.len() != theirs_plain.len() {
        return Err(Error::Refused(format!(
            "The debrid service lists {} files for this torrent, but it has {}.",
            theirs_plain.len(),
            ours.len()
        )));
    }
    let ours_below = below_top(&ours);
    let theirs_below = below_top(&theirs_plain);
    // At most one of these can hold, as each needs another total depth.
    let pairs = pair(&ours, &theirs_plain)
        .or_else(|| pair(&ours, theirs_below.as_ref()?))
        .or_else(|| pair(ours_below.as_ref()?, &theirs_plain));
    pairs
        .map(|pairs| pairs.iter().map(|&i| theirs[i].id.clone()).collect())
        .ok_or_else(|| {
            Error::Refused(
                "The files at the debrid service do not match the files of this torrent."
                    .to_owned(),
            )
        })
}

/// A folded path and its size.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Entry(Vec<String>, u64);

impl Entry {
    fn new(path: &[String], size: u64) -> Self {
        // `TorBox` writes an `&` in a file name as `and`.
        let part = |part: &String| folded(&part.replace('&', "and"));
        Self(path.iter().map(part).collect(), size)
    }
}

/// The entries without the folder that holds all of them, if there is one.
fn below_top(entries: &[Entry]) -> Option<Vec<Entry>> {
    let top = entries.first()?.0.first()?;
    entries
        .iter()
        .map(|Entry(path, size)| match path.as_slice() {
            [first, rest @ ..] if first == top && !rest.is_empty() => {
                Some(Entry(rest.to_vec(), *size))
            }
            _ => None,
        })
        .collect()
}

/// The index in `theirs` for each of `ours`, if both hold the same entries once each.
fn pair(ours: &[Entry], theirs: &[Entry]) -> Option<Vec<usize>> {
    let mut left: HashMap<&Entry, usize> = HashMap::new();
    for (i, entry) in theirs.iter().enumerate() {
        if left.insert(entry, i).is_some() {
            return None;
        }
    }
    let pairs: Option<Vec<usize>> = ours.iter().map(|entry| left.remove(entry)).collect();
    pairs.filter(|_| left.is_empty())
}

fn folded(name: &str) -> String {
    name::fold(&name.nfc().collect::<String>())
}

/// Whether a name a service gives a download can be the file `name`: the same letters and
/// digits in the same order. A service may replace the characters between them.
pub(crate) fn compatible(name: &str, other: &str) -> bool {
    let name = letters(name);
    !name.is_empty() && name == letters(other)
}

/// The folded letters and digits of `name`.
pub(crate) fn letters(name: &str) -> String {
    folded(name)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> Vec<String> {
        split_path(p)
    }

    fn remote(files: &[(&str, u64)]) -> Remote {
        Remote {
            id: "1".to_owned().into(),
            hash: InfoHash([7; 20]),
            other_hashes: vec![InfoHash([9; 20])],
            name: "pack".into(),
            state: RemoteState::Complete,
            files: files
                .iter()
                .enumerate()
                .map(|(i, (p, size))| RemoteFile {
                    id: i.to_string().into(),
                    path: path(p),
                    size: *size,
                    selected: true,
                })
                .collect(),
            added_at: None,
        }
    }

    fn matched(ours: &[(&str, u64)], theirs: &[(&str, u64)]) -> Result<String, String> {
        let ours: Vec<_> = ours
            .iter()
            .map(|(p, size)| ManifestFile {
                index: 0,
                path: path(p),
                offset: 0,
                size: *size,
            })
            .collect();
        match_files(&remote(theirs), &ours)
            .map(|ids| {
                ids.iter()
                    .map(RemoteFileId::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .map_err(|e| e.to_string())
    }

    #[test]
    fn files_match_by_path_and_size_with_or_without_the_top_folder() {
        let ours = [("one/a.mkv", 5), ("two/a.mkv", 5), ("b.srt", 1)];
        let same = [("b.srt", 1), ("two/a.mkv", 5), ("one/a.mkv", 5)];
        let topped = [
            ("pack/b.srt", 1),
            ("pack/two/a.mkv", 5),
            ("pack/one/a.mkv", 5),
        ];
        assert_eq!(matched(&ours, &same).as_deref(), Ok("2,1,0"));
        assert_eq!(matched(&ours, &topped).as_deref(), Ok("2,1,0"));
        assert_eq!(matched(&topped, &ours).as_deref(), Ok("2,1,0"));
        assert_eq!(
            matched(&[("a.mkv", 5)], &[("a/a.mkv", 5)]).as_deref(),
            Ok("0")
        );
        // Case and composition differ, and the service lists a padding file.
        assert_eq!(
            matched(
                &[("Caf\u{e9}.mkv", 5)],
                &[(".pad/12", 12), ("cafe\u{301}.MKV", 5)]
            )
            .as_deref(),
            Ok("1")
        );
    }

    #[test]
    fn a_missing_extra_changed_or_ambiguous_file_refuses_the_item() {
        for (ours, theirs) in [
            (&[("a", 1), ("b", 2)][..], &[("a", 1)][..]),
            (&[("a", 1)], &[("a", 1), ("b", 2)]),
            (&[("a", 1)], &[("a", 2)]),
            (&[("one/a", 1)], &[("two/b", 1)]),
            (&[("one/a", 1), ("two/a", 1)], &[("one/a", 1), ("one/a", 1)]),
        ] {
            assert!(matched(ours, theirs).is_err(), "{ours:?} {theirs:?}");
        }
        // Without the second file this would have picked the wrong one.
        assert_eq!(
            matched(&[("t/a", 1), ("a", 1)], &[("t/a", 1), ("t/t/a", 1)]).as_deref(),
            Ok("1,0")
        );
    }

    #[test]
    fn a_binding_holds_only_for_the_same_finished_file() {
        let good = remote(&[("one/a", 1), ("two/a", 1)]);
        let file = FileRef::new(&good, &good.files[1]);
        assert_eq!(file.confirm(&good), Ok(()));

        let mut moved = good.clone();
        moved.files.swap(0, 1);
        assert_eq!(file.confirm(&moved), Ok(()), "the order says nothing");
        let mut renamed = good.clone();
        renamed.hash = InfoHash([8; 20]);
        renamed.other_hashes = vec![file.hash];
        assert_eq!(
            file.confirm(&renamed),
            Ok(()),
            "ours is still among its hashes"
        );
        for (path, kept) in [
            ("a", true),
            ("TWO/A", true),
            ("one/two/a", false),
            ("", false),
        ] {
            let mut short = file.clone();
            short.path = split_path(path);
            assert_eq!(short.confirm(&good).is_ok(), kept, "{path}");
        }
        for change in [
            (|r| r.hash = InfoHash([8; 20])) as fn(&mut Remote),
            |r| r.id = "2".to_owned().into(),
            |r| r.files[1].size = 2,
            |r| r.files[1].path = split_path("one/a"),
            |r| r.files[1].selected = false,
            |r| r.files.truncate(1),
        ] {
            let mut changed = good.clone();
            change(&mut changed);
            assert_eq!(file.confirm(&changed), Err(Error::Changed));
        }
        let mut busy = good;
        busy.state = RemoteState::Resolving;
        assert!(matches!(file.confirm(&busy), Err(Error::Unavailable(_))));
    }

    #[test]
    fn an_item_says_what_became_of_a_file() {
        let good = remote(&[("one/a", 1), ("two/a", 1)]);
        let file = FileRef::new(&good, &good.files[1]);
        assert_eq!(file.proof().as_str(), "1/1");
        let check = |change: fn(&mut Remote)| {
            let mut remote = good.clone();
            change(&mut remote);
            file.listed(&remote)
        };
        assert_eq!(check(|_| {}), Ok(FileState::Present));
        assert_eq!(check(|r| r.files.truncate(1)), Ok(FileState::Missing));
        assert_eq!(
            check(|r| r.state = RemoteState::Expired),
            Ok(FileState::Missing)
        );
        assert_eq!(
            check(|r| r.state = RemoteState::Resolving),
            Ok(FileState::Unknown)
        );
        assert_eq!(check(|r| r.files.clear()), Ok(FileState::Unknown));
        // Another item or torrent proves nothing about this file.
        for other in [(|r| r.id = "2".to_owned().into()) as fn(&mut Remote), |r| {
            r.hash = InfoHash([9; 20]);
        }] {
            let mut remote = good.clone();
            other(&mut remote);
            remote.state = RemoteState::Expired;
            assert_eq!(file.listed(&remote), Err(Error::Changed));
        }
        assert!(good.is(InfoHash([9; 20])) && !good.is(InfoHash([8; 20])));
        let mut twice = good.clone();
        twice.files[0].id = twice.files[1].id.clone();
        assert!(good.with_distinct_files().is_ok() && twice.with_distinct_files().is_err());
    }

    #[test]
    fn a_service_may_rewrite_only_what_is_between_letters() {
        assert!(compatible("A b (1).mkv", "a.b.1.MKV"));
        assert!(!compatible("ab1.mkv", "ab2.mkv"));
        assert!(!compatible("...", "---"));
    }

    #[test]
    fn a_cursor_survives_storage() {
        let cursor = Cursor {
            offset: 99,
            last: "A:B".into(),
        };
        assert_eq!(cursor.to_string().parse(), Ok(cursor));
        assert_eq!("99".parse::<Cursor>(), Err(InvalidCursor));
    }
}
