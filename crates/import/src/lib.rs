//! One-time importers from C# 1.x (`/config`), altmount, and Decypharr installs, each
//! isolated in its own folder so it deletes cleanly once retired.

pub mod altmount;
pub mod csharp;
pub mod decypharr;
pub mod model;
mod pg_copy;
mod probe;
pub mod writer;

pub use crate::csharp::{
    Config, Error, Source, Survey, apply, apply_with_progress, fill_handoff_jobs, is_legacy,
    legacy_hash, legacy_repairs, postgres, source, survey, survey_with_progress, verify_legacy,
};
pub use crate::model::{
    ArrInstance, ArrKind, DebridAccount, DebridService, Provider, ProviderKind, TorrentClient,
};
pub use crate::writer::{Imported, Progress, Stage};

/// Which external app an import reads from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    CSharp,
    Altmount,
    Decypharr,
}
