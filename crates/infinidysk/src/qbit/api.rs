//! The admin route that shows the torrent clients: which Arr uses each, when it last
//! called, and what keeps it from working.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use infinidysk_db::now_ms;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::Qbit;
use crate::admin::{Admin, Fail};
use crate::arr::TorrentUser;
use crate::config::TorrentClient;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Sonarr and Radarr call every minute.
const RECENT_MS: i64 = 60 * 60 * 1000;

/// A torrent client of the settings as it is used now. Its username, account and choice are
/// in the settings.
#[derive(Serialize, ToSchema)]
pub struct TorrentClientStatus {
    id: Uuid,
    name: String,
    /// The Arrs whose own test of their download client signed in with this login. More than
    /// one is a mistake, and the client then refuses every torrent.
    arrs: Vec<TorrentClientArr>,
    /// When an app last called with this login since infinidysk started.
    last_call_at: Option<i64>,
    /// Torrents refused when they were added, in the last 24 hours. Sonarr and Radarr show
    /// none of them. The finished torrent jobs keep each with its reason.
    refused_last_day: i64,
    last_refused_at: Option<i64>,
    /// What a person should change, each as one or two sentences.
    warnings: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct TorrentClientArr {
    /// The Arr instance of the settings.
    id: Uuid,
    name: String,
    /// The name of the download client in that Arr.
    download_client: String,
    categories: Vec<String>,
}

/// Each torrent client with the Arr that uses it, its last call and what is wrong with it.
#[utoipa::path(get, path = "/api/v1/torrents/clients", tag = "torrents",
    responses((status = 200, body = Vec<TorrentClientStatus>)))]
pub(crate) async fn get_torrent_clients(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<Vec<TorrentClientStatus>>, Fail> {
    Ok(Json(admin.qbit.view().await?))
}

impl Qbit {
    pub(crate) async fn view(&self) -> Result<Vec<TorrentClientStatus>, infinidysk_db::Error> {
        let clients = {
            let store = self.config.read().await;
            store.settings().torrents.clients.clone()
        };
        let now = now_ms();
        let refused = if clients.is_empty() {
            Vec::new()
        } else {
            self.db().refused_torrents(now - DAY_MS).await?
        };
        let looked = self.discovery.has_looked();
        Ok(clients
            .into_iter()
            .map(|client| {
                let users = self.discovery.torrent_users(client.id);
                let last_call_at = self.calls().get(&client.id).map(|calls| calls.last);
                let refused = refused.iter().find(|r| r.client == client.id);
                let lost = looked
                    && users.is_empty()
                    && last_call_at.is_some_and(|at| now - at < RECENT_MS);
                let mut warnings = warnings(&client, &users);
                warnings.extend(self.shared_by(&client));
                if lost {
                    warnings.push(
                        "An app uses this login, but none of the Arr instances in the settings \
                         does. Without that infinidysk cannot follow which files it imports."
                            .to_owned(),
                    );
                }
                TorrentClientStatus {
                    id: client.id,
                    name: client.name,
                    arrs: users.into_iter().map(TorrentClientArr::from).collect(),
                    last_call_at,
                    refused_last_day: refused.map_or(0, |r| r.count),
                    last_refused_at: refused.map(|r| r.last),
                    warnings,
                }
            })
            .collect())
    }
}

impl From<TorrentUser> for TorrentClientArr {
    fn from(user: TorrentUser) -> Self {
        Self {
            id: user.arr,
            name: user.name,
            download_client: user.client,
            categories: user.categories,
        }
    }
}

fn warnings(client: &TorrentClient, users: &[TorrentUser]) -> Vec<String> {
    let mut warnings = Vec::new();
    if client.account.is_none() {
        warnings.push(
            "No debrid account is chosen, so every torrent is refused. Choose one.".to_owned(),
        );
    } else if client.downloads.is_none() {
        warnings.push(
            "Every torrent is refused until you choose whether this client may start downloads \
             at the debrid service."
                .to_owned(),
        );
    }
    for user in users.iter().filter(|user| user.adds_stopped) {
        warnings.push(format!(
            "{} adds torrents stopped, so every torrent is refused. Set Initial State to Start \
             in its download client {}.",
            user.name, user.client
        ));
    }
    warnings
}
