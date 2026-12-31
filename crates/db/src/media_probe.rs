//! Media analysis of files: the pending request, the latest attempt and what it
//! found.

use infinidysk_core::ItemId;

use crate::{Change, Db, Error, Item, ItemRow, Pool, item_columns, on, probe_item_gone};

/// What the latest media analysis of a file found. Stored as `SMALLINT`; values must
/// never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum ProbeOutcome {
    /// Metadata was read.
    Discovered = 0,
    /// The container holds no audio or video stream.
    NoStreams = 1,
    /// The analyzer does not read this container.
    Unsupported = 2,
    /// The attempt proved nothing (provider failure, limit, timeout, unreadable output).
    Inconclusive = 3,
}

impl TryFrom<i16> for ProbeOutcome {
    type Error = Error;

    fn try_from(v: i16) -> Result<Self, Error> {
        [
            Self::Discovered,
            Self::NoStreams,
            Self::Unsupported,
            Self::Inconclusive,
        ]
        .into_iter()
        .find(|o| *o as i16 == v)
        .ok_or(Error::Corrupt("unknown probe outcome"))
    }
}

/// A container defect seen on verified bytes, awaiting or past its confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defect {
    /// Where the broken box header starts.
    pub offset: u64,
    /// The size the header claims.
    pub size: u64,
    /// Unix milliseconds of the first sighting.
    pub seen_at: i64,
    /// Identity of the article layout and classifier that saw it.
    pub source: i64,
}

/// A file's media analysis state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaProbe {
    /// Unix milliseconds of the pending request.
    pub requested_at: Option<i64>,
    pub attempted_at: Option<i64>,
    pub outcome: Option<ProbeOutcome>,
    pub reason: Option<String>,
    /// Metadata JSON of the last successful attempt; carries its own schema version.
    pub info: Option<String>,
    pub info_at: Option<i64>,
    pub defect: Option<Defect>,
    /// The file is `suspect` only because of `defect`.
    pub structural_hold: bool,
}

/// One finished analysis attempt.
#[derive(Clone, Copy, Debug)]
pub struct ProbeAttempt<'a> {
    pub at: i64,
    pub outcome: ProbeOutcome,
    pub reason: Option<&'a str>,
    /// Replaces the stored metadata when set.
    pub info: Option<&'a str>,
}

#[derive(sqlx::FromRow)]
struct MediaProbeRow {
    requested_at: Option<i64>,
    attempted_at: Option<i64>,
    outcome: Option<i16>,
    reason: Option<String>,
    info: Option<String>,
    info_at: Option<i64>,
    defect_offset: Option<i64>,
    defect_size: Option<i64>,
    defect_seen_at: Option<i64>,
    defect_source: Option<i64>,
    structural_hold: i16,
}

impl TryFrom<MediaProbeRow> for MediaProbe {
    type Error = Error;

    fn try_from(r: MediaProbeRow) -> Result<Self, Error> {
        let defect = match (
            r.defect_offset,
            r.defect_size,
            r.defect_seen_at,
            r.defect_source,
        ) {
            (Some(offset), Some(size), Some(seen_at), Some(source)) => Some(Defect {
                offset: offset.cast_unsigned(),
                size: size.cast_unsigned(),
                seen_at,
                source,
            }),
            _ => None,
        };
        Ok(Self {
            requested_at: r.requested_at,
            attempted_at: r.attempted_at,
            outcome: r.outcome.map(ProbeOutcome::try_from).transpose()?,
            reason: r.reason,
            info: r.info,
            info_at: r.info_at,
            defect,
            structural_hold: r.structural_hold != 0,
        })
    }
}

pub(crate) const REQUEST: &str = "INSERT INTO media_probes (item_id, requested_at) \
    SELECT $1, $2 WHERE EXISTS (SELECT 1 FROM items WHERE id = $1 AND kind <> 4) \
    ON CONFLICT (item_id) DO UPDATE \
    SET requested_at = COALESCE(media_probes.requested_at, excluded.requested_at)";

impl Db {
    /// `id`'s media analysis state; default when never analyzed.
    pub async fn media_probe(&self, id: ItemId) -> Result<MediaProbe, Error> {
        let sql = "SELECT requested_at, attempted_at, outcome, reason, info, info_at, \
                   defect_offset, defect_size, defect_seen_at, defect_source, structural_hold \
                   FROM media_probes WHERE item_id = $1";
        let row: Option<MediaProbeRow> =
            on!(self, pool => sqlx::query_as(sql).bind(id.0).fetch_optional(pool).await?);
        Ok(row
            .map(MediaProbe::try_from)
            .transpose()?
            .unwrap_or_default())
    }

    /// Asks for an analysis of `id`; a pending request keeps its place. `false` if the
    /// item is gone or hosted: the analysis reads articles.
    pub async fn request_media_probe(&self, id: ItemId, now: i64) -> Result<bool, Error> {
        let result = on!(self, pool => sqlx::query(REQUEST)
            .bind(id.0)
            .bind(now)
            .execute(pool)
            .await
            .map(|r| r.rows_affected()));
        let accepted = match result {
            Ok(rows) => rows > 0,
            Err(e) if probe_item_gone(&e) => false,
            Err(e) => return Err(e.into()),
        };
        if accepted {
            self.notify(Change::Health);
        }
        Ok(accepted)
    }

    /// The oldest eligible analysis and its request time. A playback report
    /// takes priority, including while a suspect file waits for confirmation.
    pub async fn next_media_probe(&self) -> Result<Option<(Item, i64)>, Error> {
        #[derive(sqlx::FromRow)]
        struct Row {
            #[sqlx(flatten)]
            item: ItemRow,
            requested_at: i64,
        }
        // Preserve coalesced user requests while suspect (3), repairing (4) or hidden (5).
        let sql = concat!(
            "SELECT ",
            item_columns!(),
            ", requested_at FROM items JOIN media_probes ON item_id = id \
             WHERE requested_at IS NOT NULL AND health_state NOT IN (3, 4, 5) AND recheck_requested <> 2 \
             ORDER BY requested_at LIMIT 1"
        );
        let row: Option<Row> = on!(self, pool => sqlx::query_as(sql).fetch_optional(pool).await?);
        row.map(|r| Ok((Item::try_from(r.item)?, r.requested_at)))
            .transpose()
    }

    /// Stores an attempt on `id`. The pending request is cleared only while it is still
    /// the `consumed` one, so a newer request survives.
    pub async fn finish_media_probe(
        &self,
        id: ItemId,
        consumed: i64,
        attempt: &ProbeAttempt<'_>,
    ) -> Result<(), Error> {
        let sql = "UPDATE media_probes SET attempted_at = $2, outcome = $3, reason = $4, \
                   info = COALESCE($5, info), \
                   info_at = CASE WHEN $5 IS NULL THEN info_at ELSE $2 END, \
                   requested_at = CASE WHEN requested_at = $6 THEN NULL ELSE requested_at END \
                   WHERE item_id = $1";
        on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(attempt.at)
            .bind(attempt.outcome as i16)
            .bind(attempt.reason)
            .bind(attempt.info)
            .bind(consumed)
            .execute(pool)
            .await?
            .rows_affected());
        self.notify(Change::Health);
        Ok(())
    }
}
