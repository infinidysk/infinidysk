//! Client for the debrid services that hold torrent files for a user, `TorBox` and
//! Real-Debrid. It asks an account what it holds, adds torrents to it and reads their
//! files as bounded, checked ranges.
//!
//! - Nothing here starts a download without permission, repeats an add or deletes
//!   anything. There is no delete call at all.
//! - A reader serves only bytes of a response that was checked against the file it was
//!   opened for, and ends the file only at its real end.
//! - Tokens and delivery links never appear in an error, a log line or `Debug` output. A
//!   `TorBox` link holds the account's token, so a link is a secret like the token itself.

mod account;
mod api;
mod error;
mod gate;
mod links;
mod listing;
mod memory;
mod net;
mod reader;
mod real_debrid;
mod remote;
mod sign_in;
mod torbox;

pub use account::{
    Account, AccountConfig, Accounts, Endpoints, Service, Suspended, UnknownService, Usage,
};
pub use error::{Error, Suspension};
pub use reader::{RangeReader, ReadEvent, ReadEvents, ReadLimits, ReadMode};
pub use remote::{
    Added, Cursor, FileRef, FileState, InvalidCursor, Lookup, Page, Profile, Proof, Remote,
    RemoteFile, RemoteFileId, RemoteId, RemoteState, Says, match_files,
};
pub use sign_in::SignIn;
