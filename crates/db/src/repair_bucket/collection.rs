//! Work for the optional Fetch recovery data job, read from the catalog alone: which
//! imported NZB generations still lack a verified index or [`MAX_RECOVERY_PACKETS`]
//! recovery packets per known set at one destination, and a dry run of what is left.
//!
//! A source is one NZB blob at its current generation with at least one live file item.
//! Queue jobs do not count. Sources are ordered by their newest file item's import time,
//! then blob ID. A [`Cursor`] splits that order at a mark: sources imported after the mark
//! are new and come first, oldest of them first; the older pass walks down from the mark
//! and resumes across runs. The caller stores the cursor as a short string and advances it
//! only after it finished a source.

use std::{fmt, str::FromStr};

use infinidysk_core::{BlobId, ItemId};
use uuid::Uuid;

use super::{MAX_RECOVERY_PACKETS, page_limit, unsigned};
use crate::{Db, Error, Pool, on, repair::Owner};

const _: () = assert!(
    MAX_RECOVERY_PACKETS == 16,
    "SQL below spells the target out"
);

/// Posted bytes of one recovery packet besides its slice: the 64-byte packet header and
/// the 4-byte exponent. The bucket envelope and yEnc framing come on top.
const PACKET_OVERHEAD: i64 = 68;

/// Where a source sits in the import order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    /// `created_at` of the source's newest live file item, Unix milliseconds.
    at: i64,
    nzb: Uuid,
}

/// How far the older pass got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Older {
    /// Starts at the mark, inclusive, or at the newest source without one.
    #[default]
    Start,
    /// Continues below this source.
    Below(Key),
}

/// A resumable position in the collection order. Stays valid when sources, items or
/// blobs disappear: it holds sort keys, not rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Sources above this key are new. Set by the first source the caller finishes.
    mark: Option<Key>,
    older: Older,
}

/// Which part of the order a [`Candidate`] came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Imported after the cursor's mark.
    New,
    /// At or below the mark, in the resumable older pass.
    Older,
}

/// One source that still needs collection at the destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// The source's newest live file item. Capture the source with
    /// [`Db::repair_source`]; it rechecks the generation.
    pub owner: Owner,
    pub nzb: BlobId,
    /// The blob's generation when the page was read.
    pub generation: i64,
    /// `created_at` of the owner, Unix milliseconds.
    pub imported_at: i64,
    pub phase: Phase,
}

impl Candidate {
    const fn key(&self) -> Key {
        Key {
            at: self.imported_at,
            nzb: self.nzb.0,
        }
    }
}

/// One page of [`Db::collection_page`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectionPage {
    /// New sources first, oldest first; then older ones, newest first.
    pub candidates: Vec<Candidate>,
    /// The older pass has nothing left past the older candidates of this page.
    pub older_end: bool,
}

impl Cursor {
    /// Moves past `candidate`, once the caller finished or gave up on it. Call in page
    /// order: moving past one candidate skips the unfinished earlier ones of its phase.
    pub fn advance(&mut self, candidate: &Candidate) {
        let key = candidate.key();
        match candidate.phase {
            Phase::New => self.mark = self.mark.max(Some(key)),
            Phase::Older => {
                self.older = Older::Below(key);
                self.mark.get_or_insert(key);
            }
        }
    }

    /// Starts a new older pass at the mark, so sources passed before get another visit.
    /// New sources stay first.
    pub const fn rewind(&mut self) {
        self.older = Older::Start;
    }
}

const VERSION: &str = "c1";

fn key_text(key: Key) -> String {
    format!("{}.{}", key.at, key.nzb.simple())
}

fn parse_key(text: &str) -> Option<Key> {
    let (at, nzb) = text.split_once('.')?;
    Some(Key {
        at: at.parse().ok()?,
        nzb: (nzb.len() == 32).then(|| Uuid::try_parse(nzb).ok())??,
    })
}

/// `c1:<mark>:<older>`: a key is `<ms>.<32 hex>`, `-` is no mark and `*` an older pass
/// at its start. Under 120 bytes.
impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mark = self.mark.map_or_else(|| "-".to_owned(), key_text);
        let older = match self.older {
            Older::Start => "*".to_owned(),
            Older::Below(key) => key_text(key),
        };
        write!(f, "{VERSION}:{mark}:{older}")
    }
}

/// Rejects other versions and malformed text. The caller may start over with
/// [`Cursor::default`].
impl FromStr for Cursor {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let corrupt = || Error::Corrupt("collection cursor");
        let mut parts = text.split(':');
        let (Some(VERSION), Some(mark), Some(older), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(corrupt());
        };
        let mark = match mark {
            "-" => None,
            key => Some(parse_key(key).ok_or_else(corrupt)?),
        };
        let older = match older {
            "*" => Older::Start,
            key => Older::Below(parse_key(key).ok_or_else(corrupt)?),
        };
        Ok(Self { mark, older })
    }
}

/// What a dry run of Fetch recovery data would still look for at one destination. Read
/// from the catalog only; no provider or bucket is asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectionEstimate {
    /// NZB generations with a live file item.
    pub sources: u64,
    /// Sources whose every known set has its index and [`MAX_RECOVERY_PACKETS`] packets here.
    pub covered_sources: u64,
    /// Sources with no recorded set inventory: a discovery pass must read the NZB first.
    /// Their sets and packets are in no count below.
    pub unknown_inventory_sources: u64,
    /// Known sets of the sources with an inventory.
    pub sets: u64,
    pub complete_sets: u64,
    /// Known sets without a verified index at this destination. Each needs one more
    /// index object besides its packets.
    pub unindexed_sets: u64,
    /// Packets still wanted for sets whose slice size an index anywhere records.
    pub packets: u64,
    /// Their posted packet bytes: slice plus packet header, without envelope or yEnc.
    pub packet_bytes: u64,
    /// Known sets never indexed, so their slice size is unknown.
    pub unsized_sets: u64,
    /// Packets wanted for those sets, of unknown size.
    pub unsized_packets: u64,
}

/// `b` is a live source: some file item uses it.
macro_rules! live_source {
    () => {
        "EXISTS (SELECT 1 FROM items i WHERE i.nzb_blob = b.id AND i.kind <> 1)"
    };
}

/// Source `b` has an inventory and every known set has an index and 16 packets at `$1`.
macro_rules! covered {
    () => {
        "(EXISTS (SELECT 1 FROM repair_bucket_inventory v \
            WHERE v.nzb_blob = b.id AND v.generation = b.generation) \
         AND NOT EXISTS (SELECT 1 FROM repair_bucket_inventory v \
            LEFT JOIN repair_bucket_sets s ON s.nzb_blob = v.nzb_blob AND s.generation = v.generation \
              AND s.set_id = v.set_id AND s.destination = $1 \
            WHERE v.nzb_blob = b.id AND v.generation = b.generation AND (s.id IS NULL \
              OR (SELECT COUNT(*) FROM repair_bucket_recovery r \
                  WHERE r.set_ref = s.id AND r.destination = $1) < 16)))"
    };
}

/// Uncovered sources at `$1` past position `($2, $3)`, at most `$4`.
macro_rules! collection_page {
    ($bound:literal, $order:literal) => {
        concat!(
            "SELECT b.id, b.generation, MAX(i.created_at) AS imported_at, \
             (SELECT o.id FROM items o WHERE o.nzb_blob = b.id AND o.kind <> 1 \
              ORDER BY o.created_at DESC, o.id DESC LIMIT 1) AS owner \
             FROM items i JOIN blobs b ON b.id = i.nzb_blob WHERE i.kind <> 1 \
             GROUP BY b.id, b.generation HAVING ",
            $bound,
            " AND NOT ",
            covered!(),
            " ORDER BY imported_at ",
            $order,
            ", b.id ",
            $order,
            " LIMIT $4"
        )
    };
}

// ponytail: each page groups every file item and checks coverage per source, with no
// index on `items.created_at`. Fine for a job that spends minutes per source on Usenet.
// Upgrade: an index on (nzb_blob, created_at) or a stored per-blob import time.
const NEW: &str = collection_page!(
    "(MAX(i.created_at) > $2 OR (MAX(i.created_at) = $2 AND b.id > $3))",
    "ASC"
);
const OLDER: &str = collection_page!(
    "(MAX(i.created_at) < $2 OR (MAX(i.created_at) = $2 AND b.id < $3))",
    "DESC"
);
const OLDER_FROM_MARK: &str = collection_page!(
    "(MAX(i.created_at) < $2 OR (MAX(i.created_at) = $2 AND b.id <= $3))",
    "DESC"
);

/// Each known set of a live source with its slice size, if any index records one, and
/// its packets at `$1`, or -1 without an index there.
const SETS: &str = concat!(
    "WITH live AS (SELECT b.id, b.generation FROM blobs b WHERE ",
    live_source!(),
    "), sets AS (SELECT v.nzb_blob, s.slice_size, \
       CASE WHEN s.destination = $1 THEN (SELECT COUNT(*) FROM repair_bucket_recovery r \
         WHERE r.set_ref = s.id AND r.destination = $1) ELSE -1 END AS kept \
     FROM live l JOIN repair_bucket_inventory v ON v.nzb_blob = l.id AND v.generation = l.generation \
     LEFT JOIN repair_bucket_sets s ON s.nzb_blob = v.nzb_blob AND s.generation = v.generation \
       AND s.set_id = v.set_id), \
     need AS (SELECT nzb_blob, slice_size, kept, \
       CASE WHEN kept >= 16 THEN 0 WHEN kept > 0 THEN 16 - kept ELSE 16 END AS missing FROM sets), \
     per AS (SELECT nzb_blob, SUM(missing) AS missing FROM need GROUP BY nzb_blob) \
     SELECT (SELECT COUNT(*) FROM live), (SELECT COUNT(*) FROM per), \
       (SELECT COUNT(*) FROM per WHERE missing = 0), \
       (SELECT COUNT(*) FROM need), (SELECT COUNT(*) FROM need WHERE missing = 0), \
       (SELECT COUNT(*) FROM need WHERE kept < 0), \
       CAST(COALESCE((SELECT SUM(missing) FROM need WHERE slice_size IS NOT NULL), 0) AS BIGINT), \
       CAST(COALESCE((SELECT SUM(missing * (slice_size + $2)) FROM need \
         WHERE slice_size IS NOT NULL), 0) AS BIGINT), \
       (SELECT COUNT(*) FROM need WHERE slice_size IS NULL)"
);

type PageRow = (Uuid, i64, i64, Uuid);

impl Db {
    /// Up to `limit` (at most [`MAX_PAGE`](super::MAX_PAGE)) sources after `cursor` that still need
    /// collection at `destination`: new ones first, then the older pass. Skips sources
    /// with an inventory whose every set is complete there. Reads only; the cursor moves
    /// when the caller calls [`Cursor::advance`].
    pub async fn collection_page(
        &self,
        destination: &[u8; 32],
        cursor: &Cursor,
        limit: usize,
    ) -> Result<CollectionPage, Error> {
        let limit = page_limit(limit);
        let older = match (cursor.older, cursor.mark) {
            (Older::Below(key), _) => (OLDER, key),
            (Older::Start, Some(key)) => (OLDER_FROM_MARK, key),
            (Older::Start, None) => (
                OLDER_FROM_MARK,
                Key {
                    at: i64::MAX,
                    nzb: Uuid::max(),
                },
            ),
        };
        let (new, old): (Vec<PageRow>, Vec<PageRow>) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let new: Vec<PageRow> = match cursor.mark {
                Some(mark) => sqlx::query_as(NEW).bind(&destination[..]).bind(mark.at)
                    .bind(mark.nzb).bind(limit).fetch_all(&mut *tx).await?,
                None => Vec::new(),
            };
            let left = limit - i64::try_from(new.len()).expect("at most MAX_PAGE rows");
            let old: Vec<PageRow> = if left > 0 {
                sqlx::query_as(older.0).bind(&destination[..]).bind(older.1.at)
                    .bind(older.1.nzb).bind(left).fetch_all(&mut *tx).await?
            } else {
                Vec::new()
            };
            tx.commit().await?;
            (new, old)
        });
        let older_end =
            i64::try_from(new.len() + old.len()).expect("at most MAX_PAGE rows") < limit;
        let tag = |phase| {
            move |(nzb, generation, imported_at, owner): PageRow| Candidate {
                owner: Owner::Item(ItemId(owner)),
                nzb: BlobId(nzb),
                generation,
                imported_at,
                phase,
            }
        };
        let mut candidates = Vec::with_capacity(new.len() + old.len());
        candidates.extend(new.into_iter().map(tag(Phase::New)));
        candidates.extend(old.into_iter().map(tag(Phase::Older)));
        Ok(CollectionPage {
            candidates,
            older_end,
        })
    }

    /// Dry run of Fetch recovery data at `destination`, from the catalog alone: a few
    /// aggregate queries, nothing proportional to the library in memory. A set is
    /// complete with its index and [`MAX_RECOVERY_PACKETS`] packets here. Packet bytes
    /// assume the target is reachable; a set posted with fewer recovery blocks needs
    /// less.
    pub async fn collection_estimate(
        &self,
        destination: &[u8; 32],
    ) -> Result<CollectionEstimate, Error> {
        type Row = (i64, i64, i64, i64, i64, i64, i64, i64, i64);
        let row: Row = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let row = sqlx::query_as(SETS).bind(&destination[..]).bind(PACKET_OVERHEAD)
                .fetch_one(&mut *tx).await?;
            tx.commit().await?;
            row
        });
        let (sources, inventoried, covered, sets, complete, unindexed, packets, bytes, no_index) =
            row;
        let sources = unsigned(sources)?;
        let inventoried = unsigned(inventoried)?;
        let unsized_sets = unsigned(no_index)?;
        Ok(CollectionEstimate {
            sources,
            covered_sources: unsigned(covered)?,
            unknown_inventory_sources: sources.saturating_sub(inventoried),
            sets: unsigned(sets)?,
            complete_sets: unsigned(complete)?,
            unindexed_sets: unsigned(unindexed)?,
            packets: unsigned(packets)?,
            packet_bytes: unsigned(bytes)?,
            unsized_sets,
            unsized_packets: unsized_sets
                .saturating_mul(u64::try_from(MAX_RECOVERY_PACKETS).expect("16 fits u64")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_text_round_trips_and_rejects_other_versions() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.to_string(), "c1:-:*");
        let candidate = Candidate {
            owner: Owner::Item(ItemId(Uuid::from_u128(7))),
            nzb: BlobId(Uuid::from_u128(0xabc)),
            generation: 2,
            imported_at: 1_700_000_000_000,
            phase: Phase::Older,
        };
        cursor.advance(&candidate);
        let text = cursor.to_string();
        assert!(text.len() < 120, "{text}");
        assert_eq!(text.parse::<Cursor>().expect("round trip"), cursor);
        for bad in [
            "",
            "c2:-:*",
            "c1:-",
            "c1:-:*:x",
            "c1:x.00:*",
            "c1:-:1.abc",
            "c1:1.0000000000000000000000000000000g:*",
        ] {
            assert!(bad.parse::<Cursor>().is_err(), "{bad}");
        }
    }
}
