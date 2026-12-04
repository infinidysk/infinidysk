//! The library conversion journal: one row per library pointer being converted to
//! another name.

use infinidysk_core::ItemId;
use uuid::Uuid;

use crate::{Db, Error, Pool, now_ms, on};

/// A library pointer being converted to another name, as journalled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversion {
    pub source: String,
    pub target: String,
    pub item: ItemId,
    /// Step reached, as the converter numbers them.
    pub state: i16,
    pub from_link: bool,
    pub to_link: bool,
    pub original: String,
    pub written: String,
    /// The converter's JSON.
    pub owners: String,
    pub reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ConversionRow {
    source: String,
    target: String,
    item_id: Uuid,
    state: i16,
    from_link: bool,
    to_link: bool,
    original: String,
    written: String,
    owners: String,
    reason: Option<String>,
}

impl From<ConversionRow> for Conversion {
    fn from(r: ConversionRow) -> Self {
        Self {
            source: r.source,
            target: r.target,
            item: ItemId(r.item_id),
            state: r.state,
            from_link: r.from_link,
            to_link: r.to_link,
            original: r.original,
            written: r.written,
            owners: r.owners,
            reason: r.reason,
        }
    }
}

impl Db {
    /// Records or updates a library conversion journal row.
    pub async fn put_conversion(&self, c: &Conversion) -> Result<(), Error> {
        let sql = "INSERT INTO library_files (source, target, item_id, state, from_link, \
                   to_link, original, written, owners, reason, updated_at) \
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
                   ON CONFLICT (source) DO UPDATE SET target = excluded.target, \
                   item_id = excluded.item_id, state = excluded.state, \
                   from_link = excluded.from_link, to_link = excluded.to_link, \
                   original = excluded.original, written = excluded.written, \
                   owners = excluded.owners, reason = excluded.reason, \
                   updated_at = excluded.updated_at";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(&c.source)
                .bind(&c.target)
                .bind(c.item.0)
                .bind(c.state)
                .bind(c.from_link)
                .bind(c.to_link)
                .bind(&c.original)
                .bind(&c.written)
                .bind(&c.owners)
                .bind(&c.reason)
                .bind(now_ms())
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Every library conversion journal row, oldest change first.
    pub async fn conversions(&self) -> Result<Vec<Conversion>, Error> {
        let sql = "SELECT source, target, item_id, state, from_link, to_link, original, \
                   written, owners, reason FROM library_files ORDER BY updated_at, source";
        let rows: Vec<ConversionRow> =
            on!(self, pool => sqlx::query_as(sql).fetch_all(pool).await?);
        Ok(rows.into_iter().map(Conversion::from).collect())
    }

    pub async fn forget_conversion(&self, source: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("DELETE FROM library_files WHERE source = $1")
                .bind(source)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Forgets the journal rows in `state`.
    pub async fn forget_conversions(&self, state: i16) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("DELETE FROM library_files WHERE state = $1")
                .bind(state)
                .execute(pool)
                .await?;
        });
        Ok(())
    }
}
