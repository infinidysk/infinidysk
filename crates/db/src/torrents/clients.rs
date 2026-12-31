//! What the apps that submit torrents need beside their jobs: refusals that never became a
//! job, and which jobs of an Arr a download id can mean.

use infinidysk_core::name::fold;
use uuid::Uuid;

use super::{NewTorrentJob, TorrentState, stored_selection};
use crate::{Change, Db, Error, Pool, on};

/// The longest a submission waits for the service's answer, with room for a slow write. A
/// job that failed this soon and is on no client's list was refused.
const REFUSED_WITHIN_MS: i64 = 30 * 1000;

/// The torrents a client was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct RefusedTorrents {
    #[sqlx(rename = "client_id")]
    pub client: Uuid,
    pub count: i64,
    /// When the last one was, in Unix milliseconds.
    #[sqlx(rename = "last_at")]
    pub last: i64,
}

impl Db {
    /// Keeps a torrent that was refused before it became a job, in the history with `reason`:
    /// the app that sent it shows none. No client sees it, and no worker takes it.
    pub async fn refuse_torrent(&self, new: &NewTorrentJob<'_>, reason: &str) -> Result<(), Error> {
        const INSERT: &str = "INSERT INTO torrent_jobs (id, created_at, updated_at, finished_at, \
             origin, client_id, arr_instance, info_hash, generation, account_id, downloads, \
             category, submitted_category, name, name_folded, selection, state, total_bytes, \
             last_error, client_visible, history_visible) \
             VALUES ($1, $2, $2, $2, $3, $4, $5, $6, $2, $7, $8, $9, $9, $10, $11, $12, $13, $14, \
             $15, FALSE, TRUE)";
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            sqlx::query(INSERT)
                .bind(new.id.0)
                .bind(new.created_at)
                .bind(new.origin as i16)
                .bind(new.client)
                .bind(new.arr_instance)
                .bind(new.info_hash.to_string())
                .bind(new.account)
                .bind(new.downloads)
                .bind(new.category)
                .bind(new.name)
                .bind(fold(new.name))
                .bind(new.selection.map(stored_selection))
                .bind(TorrentState::Failed as i16)
                .bind(new.total_bytes.cast_signed())
                .bind(reason)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO torrent_sources (job_id, data) VALUES ($1, $2)")
                .bind(new.id.0)
                .bind(new.source)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        });
        self.notify(Change::Torrents);
        Ok(())
    }

    /// How many torrents each client was refused since `since` (Unix milliseconds).
    // ponytail: a job that failed within half a minute after it was accepted, and that its
    // app removed since, counts too. Store the refusal itself if that ever misleads.
    pub async fn refused_torrents(&self, since: i64) -> Result<Vec<RefusedTorrents>, Error> {
        const REFUSED: &str = "SELECT client_id, COUNT(*) AS count, MAX(finished_at) AS last_at \
             FROM torrent_jobs WHERE history_visible AND finished_at >= $1 AND state = 7 \
             AND NOT client_visible AND client_id IS NOT NULL \
             AND finished_at - created_at <= $2 GROUP BY client_id";
        Ok(on!(self, pool => sqlx::query_as(REFUSED)
            .bind(since)
            .bind(REFUSED_WITHIN_MS)
            .fetch_all(pool)
            .await?))
    }
}
