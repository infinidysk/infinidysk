//! The debrid accounts of this installation while it runs.
//!
//! [`Debrid`] is built once, before the queue, the file system and the mount, and gives
//! each of them the two things they need:
//!
//! - [`Debrid::accounts`]: the one [`Accounts`] everything opens files and adds torrents
//!   through.
//! - [`Debrid::standing`]: which accounts serve and why the others do not. It is a state,
//!   not a list of events, so whoever looks late or starts late misses nothing.

use std::collections::BTreeMap;
use std::sync::Arc;

use infinidysk_debrid::{Accounts, Endpoints, Error, ReadLimits, Suspension};
use tokio::sync::watch;
use uuid::Uuid;

use crate::config::Preset;

/// Every account in the settings and, while it serves nothing, why. An account that is
/// absent has been removed: [`Accounts::get`] does not know it either.
pub type Standing = BTreeMap<Uuid, Option<Suspension>>;

/// See the [module](self).
pub struct Debrid {
    accounts: Arc<Accounts>,
    standing: watch::Sender<Arc<Standing>>,
}

impl Debrid {
    /// Starts without accounts, connections or tasks.
    pub fn new(preset: Preset, endpoints: Endpoints) -> Result<Self, Error> {
        Ok(Self {
            accounts: Arc::new(Accounts::new(read_limits(preset), endpoints)?),
            standing: watch::Sender::default(),
        })
    }

    /// The accounts everything shares. Holds on to them, never to one [`Account`] longer
    /// than a piece of work: a changed token replaces it.
    ///
    /// [`Account`]: infinidysk_debrid::Account
    pub const fn accounts(&self) -> &Arc<Accounts> {
        &self.accounts
    }

    /// Follows which accounts serve. When an account turns up suspended here, its readers
    /// have already ended and new ones are refused: drop what is cached of its files. When
    /// it serves again, the same provider user was confirmed: wake its work.
    pub fn standing(&self) -> watch::Receiver<Arc<Standing>> {
        self.standing.subscribe()
    }
}

/// How far hosted files are read ahead under `preset`.
pub(crate) const fn read_limits(preset: Preset) -> ReadLimits {
    match preset {
        Preset::Balanced => ReadLimits::BALANCED,
        Preset::MaxPlayback => ReadLimits::MAX_PLAYBACK,
        Preset::LowResources => ReadLimits::LOW_RESOURCES,
    }
}
