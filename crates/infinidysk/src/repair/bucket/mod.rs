//! The S3-compatible bucket for PAR2 repairs (`infinidysk-lab:plans/issue-2236.md`).
//!
//! One session owns access to the bound destination. Background copies use the
//! local repair catalog and never delete bucket objects.
//!
//! - [`Bucket::connect`] builds a client from checked [`Par2Bucket`] settings. Requests
//!   go directly over HTTPS with normal certificate and host name checks: no proxy (not
//!   the provider proxy, not a system or environment proxy), no redirects, and only the
//!   configured keys, signed with `SigV4`. No cloud credential discovery.
//! - [`Bucket::get`] reads one exact key, bounded in bytes and time. Only an S3
//!   `NoSuchKey` answer is `Ok(None)`; every other failure is a [`Problem`]. Declaring
//!   a copy lost needs that answer repeatably, plus a good marker: the caller's call.
//! - [`Bucket::store`] writes without replacing ([`WriteMode`]) and accepts the object
//!   only after a complete read-back matches the bytes. After a lost reply it reads
//!   the exact key before the caller retries.
//! - [`Bucket::write_marker`] and [`Bucket::check_marker`] keep the destination marker.
//! - [`Bucket::probe`] is the connection test.
//! - [`Runtime`] decides when the bucket may be used and publishes a [`Session`] for it.
//! - [`read::Reads`] reads confirmed repair copies back for readers, below the shared
//!   repair lookup; [`read::fetch_patch`] is the same verified read for background work.
//! - [`detach`] brings every bucket-only repair back to disk, then clears the binding.
//!
//! [`Lane::Playback`] fails fast for reads under a player; [`Lane::Background`] waits
//! longer and retries more for uploads and checks. Both share one connection pool.
//!
//! Errors never carry service text, URLs, keys or the bucket name, so a [`Problem`]
//! may be logged and shown as it is.

pub mod api;
pub(crate) mod archive;
pub(crate) mod collect;
pub(crate) mod copy;
pub mod detach;
pub mod estimate;
pub(crate) mod fetch;
pub mod format;
pub(crate) mod idle;
pub(crate) mod kept;
mod probe;
pub(crate) mod read;
mod runtime;
mod transport;
pub(crate) mod trim;

#[cfg(test)]
mod tests;

use std::time::Duration;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::config::Par2Bucket;

pub(crate) use probe::Probe;
pub(crate) use runtime::{Connect, Experiments, Runtime, Session};
pub(crate) use transport::Bucket;

/// The experiment that shows the bucket settings and allows bucket traffic; its entry is
/// in [`crate::config::EXPERIMENTS`].
pub const EXPERIMENT: &str = "par2-bucket";

/// Bucket objects are at most this large; a read stops at the caller's smaller limit.
pub(crate) const OBJECT_MAX: u64 = 64_000_000;

/// How long a request may take, by who waits for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    /// A reader is waiting: 2 s to the first body byte, 5 s in total, at most one
    /// quick retry. Initial limits to validate against real storage.
    Playback,
    /// Uploads, checks and repair: patient, with a few retries.
    Background,
}

impl Lane {
    /// Time to the first byte of the response body.
    pub(crate) const fn first_byte(self) -> Duration {
        match self {
            Self::Playback => Duration::from_secs(2),
            Self::Background => Duration::from_secs(30),
        }
    }

    /// Time for the whole request, retries included.
    pub(crate) const fn total(self) -> Duration {
        match self {
            Self::Playback => Duration::from_secs(5),
            Self::Background => Duration::from_secs(120),
        }
    }
}

/// How [`Bucket::store`] avoids replacing an object; the connection test picks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    /// One `PUT` with `If-None-Match: *`.
    Conditional,
    /// The service ignores or rejects conditional writes: read the exact key, and write
    /// only on a clear miss. Safe only with a single writer for the prefix.
    CheckThenWrite,
}

/// What [`Bucket::store`] found. Either way the object at the key now holds the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stored {
    Created,
    AlreadyPresent,
}

/// A key below the configured prefix: folder names of letters, digits, `.`, `-` and
/// `_`, separated by `/`, never `.` or `..`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key(String);

impl Key {
    pub(crate) fn new(key: impl Into<String>) -> Option<Self> {
        let key = key.into();
        let ok = key.len() <= 512
            && key.split('/').all(|name| {
                !name.is_empty()
                    && name != "."
                    && name != ".."
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            });
        ok.then_some(Self(key))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A small random object outside `probe/`, written once on enable and read back to
/// tell a lost object from a lost destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Marker {
    pub key: Key,
    pub sha256: [u8; 32],
}

/// Why a bucket request failed, without any text from the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema, thiserror::Error)]
#[serde(rename_all = "snake_case")]
#[schema(as = BucketProblem)]
pub enum Problem {
    #[error("The settings are incomplete or not valid.")]
    Settings,
    #[error(
        "Cannot connect to the storage endpoint. Check the address, the port and any firewall."
    )]
    Unreachable,
    #[error("The storage service did not answer in time.")]
    Timeout,
    #[error("The connection to the storage service broke during the request.")]
    Network,
    #[error(
        "The storage certificate is not trusted. Use a certificate from a public authority, or add its CA to the system's trusted certificates."
    )]
    TlsUntrusted,
    #[error(
        "The storage certificate does not match the host name. With virtual-hosted addressing the name starts with the bucket; try path-style addressing."
    )]
    TlsName,
    #[error(
        "The storage certificate has expired or is not valid yet. Check the certificate and this computer's clock."
    )]
    TlsExpired,
    #[error("The secure connection to the storage service failed.")]
    Tls,
    #[error(
        "The storage service redirected the request, and redirects are not followed. Check the endpoint and the region."
    )]
    Redirect,
    #[error(
        "The storage service expects another region. Set the region the bucket was created in."
    )]
    Region,
    #[error("The storage service rejected the request time. Sync this computer's clock.")]
    Clock,
    #[error("The storage service rejected the access key ID or the secret access key.")]
    Credentials,
    #[error(
        "The key may not do this. Grant object read and write below the prefix in this bucket."
    )]
    Permission,
    #[error(
        "The bucket does not exist at this endpoint. Check the bucket name, the region and the addressing."
    )]
    NoBucket,
    #[error("The storage account is full or over its quota.")]
    Capacity,
    #[error("The storage service is limiting requests. Try again later.")]
    Throttled,
    #[error("The storage service reported an internal error. Try again later.")]
    Server,
    #[error("The storage service does not support this request.")]
    Unsupported,
    #[error("The storage service rejected the request.")]
    Rejected,
    #[error("The object is missing from the bucket.")]
    Missing,
    #[error("The object in the bucket is larger than expected.")]
    TooLarge,
    #[error("The object in the bucket holds other bytes than expected.")]
    Mismatch,
    #[error(
        "Without create-only writes a missing object must read as missing, but it reads as access denied. Grant list permission on the prefix, or use storage that supports conditional writes."
    )]
    AbsenceUnclear,
    #[error("The storage service gave an unclear answer, so nothing was assumed.")]
    Ambiguous,
}

/// A hex SHA-256.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            // Writing to a String cannot fail.
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// Settings checked for a connection, as a check or a client needs them.
pub(crate) fn checked(settings: &Par2Bucket) -> Result<Par2Bucket, crate::config::Error> {
    let mut settings = settings.clone();
    settings.check_values()?;
    settings.check_connection()?;
    Ok(settings)
}
