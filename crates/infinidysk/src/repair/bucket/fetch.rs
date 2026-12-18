//! One committed repair read back from the bound bucket (`infinidysk-lab:plans/issue-2236.md`
//! §§5, 8).
//!
//! [`patch`] reads exactly the object a repair's copy record names, with the session's
//! client, and returns the article's posted bytes only after the whole object matched the
//! committed descriptor and the recorded digest. It takes no permit, slot or lock; the
//! caller holds none across the call and decides what a failure means.

use bytes::Bytes;
use infinidysk_core::repair::Patch;
use infinidysk_db::repair_bucket::PatchCopy;
use tokio::time::Instant;

use super::{
    Lane, Problem, Session,
    read::{Failure, fetch_patch},
};

/// Why a repair could not be read from the bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Error {
    /// The copy record does not describe this repair; nothing was requested.
    #[error("the repair's bucket record does not match the repair")]
    Reference,
    /// The copy is at another destination than the session's; nothing was requested.
    #[error("the repair is kept at another bucket destination")]
    Elsewhere,
    /// The session was replaced or ended.
    #[error("the bucket connection changed during the read")]
    Cancelled,
    /// The service answered `NoSuchKey`. One answer does not prove a loss.
    #[error("the repair is missing from the bucket")]
    Missing,
    /// The object at the key is not the recorded one.
    #[error("the repair in the bucket holds other bytes than expected")]
    Corrupt,
    #[error(transparent)]
    Bucket(Problem),
}

/// Reads the object `copy` names for `patch` and returns exactly the article's posted
/// bytes. Checks the destination, key, encoded size and article bound before the request,
/// and the envelope, IDs, version, range and both digests after it.
pub(crate) async fn patch(
    session: &Session,
    lane: Lane,
    patch: &Patch,
    copy: &PatchCopy,
    deadline: Option<Instant>,
) -> Result<Bytes, Error> {
    if copy.destination != session.binding.destination {
        return Err(Error::Elsewhere);
    }
    tokio::select! {
        biased;
        () = session.cancel.cancelled() => Err(Error::Cancelled),
        result = fetch_patch(&session.client, lane, patch, &copy.object, deadline) => match result {
            Ok(body) => Ok(body.data),
            Err(Failure::Reference) => Err(Error::Reference),
            Err(Failure::Missing) => Err(Error::Missing),
            Err(Failure::Corrupt) => Err(Error::Corrupt),
            Err(Failure::Unavailable(Some(problem))) => Err(Error::Bucket(problem)),
            Err(Failure::Unavailable(None)) => Err(Error::Cancelled),
        }
    }
}
