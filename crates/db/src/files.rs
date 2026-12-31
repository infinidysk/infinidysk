//! Browsing the files under `/content`: one filtered page, the size of a subtree,
//! and the library totals.

use infinidysk_core::{ItemId, ItemKind, name::fold};

use crate::{
    Db, Error, HealthCheck, HealthResult, HealthState, Item, ItemRow, Pool, Repair, health_result,
    like_escape, on, repair_action,
};

/// The newest health check of item `$id`.
macro_rules! latest_check {
    ($id:literal) => {
        concat!(
            "(SELECT x.id FROM health_checks x WHERE x.item_id = ",
            $id,
            " ORDER BY x.created_at DESC, x.id DESC LIMIT 1)"
        )
    };
}
pub(crate) use latest_check;

/// `FROM … WHERE …` of [`Db::files`]; `bind_file_filter!` binds `$1`-`$13`.
// `kind = 1` is `ItemKind::Directory`. The latest check is only looked up when `$11` or
// `$12` filters on it, and then from the matching checks: most files are healthy, so the
// filter is usually far more selective than the rest. A filter on health leaves hosted files
// (kind 4) out: no article check describes them.
macro_rules! file_filter {
    () => {
        concat!(
            "FROM items i WHERE i.path LIKE '/content/%' \
             AND ($1 IS NULL OR i.parent_id = $1) \
             AND (NOT $2 OR i.kind <> 1) \
             AND ($3 IS NULL OR i.kind = $3) \
             AND ($4 IS NULL OR i.path_folded LIKE $4 ESCAPE '\\') \
             AND ($5 IS NULL OR i.path LIKE $5 ESCAPE '\\') \
             AND ($6 IS NULL OR i.size >= $6) AND ($7 IS NULL OR i.size <= $7) \
             AND ($8 IS NULL OR i.created_at >= $8) AND ($9 IS NULL OR i.created_at < $9) \
             AND (($10 IS NULL AND i.health_state <> 5) OR i.health_state = $10) \
             AND (i.kind <> 4 OR ($10 IS NULL AND $11 IS NULL AND $12 IS NULL)) \
             AND ($13 IS NULL OR i.encrypted = $13) \
             AND (($11 IS NULL AND $12 IS NULL) OR i.id IN (SELECT h.item_id \
             FROM health_checks h WHERE ($11 IS NULL OR h.result = $11) \
             AND ($12 IS NULL OR h.repair = $12) AND h.id = ",
            latest_check!("h.item_id"),
            "))"
        )
    };
}

macro_rules! bind_file_filter {
    ($query:expr, $q:expr, $search:expr, $category:expr) => {
        $query
            .bind($q.parent.map(|p| p.0))
            .bind($q.files_only)
            .bind($q.kind.map(|k| k as i16))
            .bind($search.as_deref())
            .bind($category.as_deref())
            .bind($q.min_size.map(u64::cast_signed))
            .bind($q.max_size.map(u64::cast_signed))
            .bind($q.added_after)
            .bind($q.added_before)
            .bind($q.state.map(|s| s as i16))
            .bind($q.result.map(|r| r as i16))
            .bind($q.repair.map(|r| r as i16))
            .bind($q.encrypted.map(i16::from))
    };
}

impl Db {
    /// One page of items under `/content` matching `q`, directories first, and how many
    /// match in total.
    pub async fn files(&self, q: &FileQuery<'_>) -> Result<(Vec<FileRow>, u64), Error> {
        // The page is chosen first, so only its rows look up their latest check.
        macro_rules! sql {
            ($order:literal) => {
                concat!(
                    "SELECT i.*, h.created_at AS h_created_at, h.result AS h_result, \
                     h.repair AS h_repair, h.message AS h_message FROM (\
                     SELECT i.id, i.parent_id, i.name, i.path, i.kind, i.size, i.meta_blob, \
                     i.nzb_blob, i.created_at, i.release_date, i.health_state, i.encrypted, \
                     i.last_health_check, i.next_health_check, i.name_folded ",
                    file_filter!(),
                    " ORDER BY CASE WHEN i.kind = 1 THEN 0 ELSE 1 END, ",
                    $order,
                    " LIMIT $14 OFFSET $15) i LEFT JOIN health_checks h ON h.id = ",
                    latest_check!("i.id"),
                    " ORDER BY CASE WHEN i.kind = 1 THEN 0 ELSE 1 END, ",
                    $order
                )
            };
        }
        let sql = match (q.sort, q.descending) {
            (FileSort::Name, false) => sql!("i.name_folded, i.id"),
            (FileSort::Name, true) => sql!("i.name_folded DESC, i.id DESC"),
            (FileSort::Size, false) => sql!("COALESCE(i.size, 0), i.id"),
            (FileSort::Size, true) => sql!("COALESCE(i.size, 0) DESC, i.id DESC"),
            (FileSort::Added, false) => sql!("i.created_at, i.id"),
            (FileSort::Added, true) => sql!("i.created_at DESC, i.id DESC"),
        };
        let search = q.search.map(|s| format!("%{}%", like_escape(&fold(s))));
        let category = q.category.map(|c| format!("/content/{}/%", like_escape(c)));
        let count_sql = concat!("SELECT COUNT(*) ", file_filter!());
        let (rows, total): (Vec<FileRowRaw>, i64) = on!(self, pool => {
            let rows = bind_file_filter!(sqlx::query_as(sql), q, search, category)
                .bind(q.limit)
                .bind(q.offset)
                .fetch_all(pool)
                .await?;
            let total = bind_file_filter!(sqlx::query_scalar(count_sql), q, search, category)
                .fetch_one(pool)
                .await?;
            (rows, total)
        });
        let rows = rows
            .into_iter()
            .map(FileRow::try_from)
            .collect::<Result<_, _>>()?;
        Ok((rows, total.cast_unsigned()))
    }

    /// What deleting `id` removes: its subtree's files, directories and file bytes.
    pub async fn subtree_stats(&self, id: ItemId) -> Result<SubtreeStats, Error> {
        let sql = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CAST(COALESCE(SUM(CASE WHEN kind = $2 THEN 0 ELSE 1 END), 0) AS BIGINT), \
                CAST(COALESCE(SUM(CASE WHEN kind = $2 THEN 1 ELSE 0 END), 0) AS BIGINT), \
                CAST(COALESCE(SUM(size), 0) AS BIGINT) \
            FROM items WHERE id IN (SELECT id FROM sub)";
        let (files, directories, bytes): (i64, i64, i64) = on!(self, pool => sqlx::query_as(sql)
            .bind(id.0)
            .bind(ItemKind::Directory as i16)
            .fetch_one(pool)
            .await?);
        Ok(SubtreeStats {
            files: files.cast_unsigned(),
            directories: directories.cast_unsigned(),
            bytes: bytes.cast_unsigned(),
        })
    }

    /// Files in the library: count, total and largest size, and how many were added since
    /// `added_since` (Unix milliseconds).
    pub async fn catalogue(&self, added_since: i64) -> Result<Catalogue, Error> {
        let sql = "SELECT CAST(COUNT(*) AS BIGINT), CAST(COALESCE(SUM(size), 0) AS BIGINT), \
                CAST(COALESCE(MAX(size), 0) AS BIGINT), \
                CAST(COALESCE(SUM(CASE WHEN created_at >= $2 THEN 1 ELSE 0 END), 0) AS BIGINT) \
            FROM items WHERE kind <> $1";
        let (files, bytes, largest, added): (i64, i64, i64, i64) = on!(self, pool => sqlx::query_as(sql)
            .bind(ItemKind::Directory as i16)
            .bind(added_since)
            .fetch_one(pool)
            .await?);
        Ok(Catalogue {
            files: files.cast_unsigned(),
            bytes: bytes.cast_unsigned(),
            largest: largest.cast_unsigned(),
            added: added.cast_unsigned(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileSort {
    #[default]
    Name,
    Size,
    Added,
}

/// Filters, order and page for [`Db::files`]; `None` matches anything.
#[derive(Clone, Debug, Default)]
pub struct FileQuery<'a> {
    pub parent: Option<ItemId>,
    pub files_only: bool,
    pub kind: Option<ItemKind>,
    /// Case-insensitive substring of the path.
    pub search: Option<&'a str>,
    pub category: Option<&'a str>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Unix milliseconds, inclusive.
    pub added_after: Option<i64>,
    /// Unix milliseconds, exclusive.
    pub added_before: Option<i64>,
    /// Hidden items only match when asked for by state. Like the two below, a filter on
    /// article health: hosted files match none.
    pub state: Option<HealthState>,
    /// Matches the latest check.
    pub result: Option<HealthResult>,
    /// Matches the latest check.
    pub repair: Option<Repair>,
    pub encrypted: Option<bool>,
    pub sort: FileSort,
    pub descending: bool,
    pub limit: i64,
    pub offset: i64,
}

/// An item with its health schedule and latest check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub item: Item,
    pub last_health_check: Option<i64>,
    pub next_health_check: Option<i64>,
    pub health: Option<HealthCheck>,
}

#[derive(sqlx::FromRow)]
struct FileRowRaw {
    #[sqlx(flatten)]
    item: ItemRow,
    last_health_check: Option<i64>,
    next_health_check: Option<i64>,
    h_created_at: Option<i64>,
    h_result: Option<i16>,
    h_repair: Option<i16>,
    h_message: Option<String>,
}

impl TryFrom<FileRowRaw> for FileRow {
    type Error = Error;

    fn try_from(r: FileRowRaw) -> Result<Self, Error> {
        let item = Item::try_from(r.item)?;
        let health = match (r.h_created_at, r.h_result, r.h_repair) {
            (Some(created_at), Some(result), Some(repair)) => Some(HealthCheck {
                created_at,
                item_id: item.id,
                path: item.path.clone(),
                result: health_result(result)?,
                repair: repair_action(repair)?,
                message: r.h_message,
            }),
            _ => None,
        };
        Ok(Self {
            item,
            last_health_check: r.last_health_check,
            next_health_check: r.next_health_check,
            health,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubtreeStats {
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Catalogue {
    pub files: u64,
    pub bytes: u64,
    pub largest: u64,
    pub added: u64,
}
