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
use infinidysk_nntp::MAX_DECODED_LEN;
use tokio::time::Instant;

use super::format::{Header, verify_patch};
use super::{Key, Lane, OBJECT_MAX, Problem, Session};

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
    if patch.source.range.len() > MAX_DECODED_LEN as u64 {
        return Err(Error::Reference);
    }
    let header = Header::patch(patch).map_err(|_| Error::Reference)?;
    let size = copy.object.encoded_bytes;
    if copy.object.key != header.key(&copy.object.sha256)
        || size != header.object_len()
        || size > OBJECT_MAX
    {
        return Err(Error::Reference);
    }
    let key = Key::new(copy.object.key.clone()).ok_or(Error::Reference)?;
    let object = tokio::select! {
        biased;
        () = session.cancel.cancelled() => return Err(Error::Cancelled),
        object = session.client.get(lane, &key, size, deadline) => object,
    };
    let object = match object {
        Ok(Some(object)) => object,
        Ok(None) => return Err(Error::Missing),
        Err(Problem::TooLarge | Problem::Mismatch) => return Err(Error::Corrupt),
        Err(problem) => return Err(Error::Bucket(problem)),
    };
    let payload = verify_patch(&object, patch, &copy.object.sha256)
        .map_err(|_| Error::Corrupt)?
        .len();
    Ok(object.slice(object.len() - payload..))
}
