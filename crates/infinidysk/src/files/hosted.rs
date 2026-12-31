//! What the file routes say about files that a debrid service holds.

use std::collections::HashMap;

use infinidysk_core::ItemId;
use infinidysk_debrid::Suspension;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{FileEntry, FileSource};
use crate::admin::{Admin, Fail};
use crate::config::DebridService;
use crate::debrid::HostedFileState;
use crate::debrid::api::DebridState;

/// The debrid side of a torrent file. `GET /api/v1/debrid/accounts` says more about its
/// account.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct HostedFile {
    /// The account that serves it.
    account: Uuid,
    /// The account's name in the settings; absent once it left them.
    account_name: Option<String>,
    service: DebridService,
    /// The file plays only while this is `ready`. A spent allowance is `ready` here,
    /// because files still play then.
    account_state: DebridState,
    /// How the file is doing, as `GET /api/v1/files/{id}/hosted` explains it.
    state: HostedFileState,
    /// The torrent job that published it.
    job: Uuid,
}

/// Fills in `hosted` for the torrent files among `entries`. Asks no service.
pub(super) async fn annotate(admin: &Admin, entries: &mut [FileEntry]) -> Result<(), Fail> {
    let ids: Vec<ItemId> = entries
        .iter()
        .filter(|e| e.source == Some(FileSource::Torrent))
        .filter_map(|e| e.item_id.map(ItemId))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let db = admin.vfs.db();
    let files: HashMap<Uuid, _> = db
        .torrent_files_of(&ids)
        .await?
        .into_iter()
        .map(|file| (file.item.0, file))
        .collect();
    // The rows also name accounts that left the settings while files still need them.
    let services: HashMap<Uuid, DebridService> = db
        .debrid_accounts()
        .await?
        .into_iter()
        .filter_map(|row| {
            let service: infinidysk_debrid::Service = row.service.parse().ok()?;
            Some((row.id, service.into()))
        })
        .collect();
    let accounts = admin.config.read().await.settings().debrid.accounts.clone();
    for entry in entries {
        entry.hosted = entry
            .item_id
            .and_then(|id| files.get(&id))
            .and_then(|file| {
                let runtime = admin.debrid.accounts().get(file.account);
                let account_state = runtime.map_or(DebridState::Removed, |account| {
                    account.suspension().map_or(DebridState::Ready, state)
                });
                Some(HostedFile {
                    account: file.account,
                    account_name: accounts
                        .iter()
                        .find(|a| a.id == file.account)
                        .map(|a| a.name.clone()),
                    service: *services.get(&file.account)?,
                    account_state,
                    state: if matches!(account_state, DebridState::Ready) {
                        file.state().into()
                    } else {
                        HostedFileState::AccountDown
                    },
                    job: file.job.0,
                })
            });
    }
    Ok(())
}

/// Why an account serves nothing, as the account routes name it.
const fn state(why: Suspension) -> DebridState {
    match why {
        Suspension::Disabled => DebridState::Disabled,
        Suspension::Unauthorized => DebridState::Unauthorized,
        Suspension::Plan => DebridState::Plan,
        // Held until the service confirms whose token it is.
        _ => DebridState::Checking,
    }
}
