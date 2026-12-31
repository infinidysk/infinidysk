//! Webhook credentials of the Arrs that have a torrent client.
//!
//! A webhook signs in with our SAB API key, which an Arr with a SAB client holds anyway. An
//! Arr with a torrent client gets a secret of its own instead. Its webhook changes over
//! without a gap: the key counts for that Arr until a delivery with the secret arrived. An
//! Arr keeps its secret when its clients change. One that never had a torrent client has none.

use std::collections::BTreeMap;

use infinidysk_db::Db;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Config key of the secrets, as `{"<instance>": {"secret": "…", "previous": true}}`.
const KEY: &str = "arr.webhook_secrets";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HookSecret {
    pub secret: String,
    /// Whether the SAB API key is still accepted.
    pub previous: bool,
}

/// The stored secrets, read once.
#[derive(Default)]
pub(super) struct HookSecrets(Mutex<Option<BTreeMap<Uuid, HookSecret>>>);

impl HookSecrets {
    pub(super) async fn get(
        &self,
        db: &Db,
        arr: Uuid,
    ) -> Result<Option<HookSecret>, infinidysk_db::Error> {
        let mut read = self.0.lock().await;
        Ok(load(db, &mut read).await?.get(&arr).cloned())
    }

    /// The secret of `arr`, made on first use and stored before anyone gets it.
    pub(super) async fn ensure(&self, db: &Db, arr: Uuid) -> Result<String, infinidysk_db::Error> {
        let mut read = self.0.lock().await;
        let secrets = load(db, &mut read).await?;
        if let Some(known) = secrets.get(&arr) {
            return Ok(known.secret.clone());
        }
        let new = HookSecret {
            secret: Uuid::new_v4().simple().to_string(),
            previous: true,
        };
        let mut next = secrets.clone();
        next.insert(arr, new.clone());
        store(db, &next).await?;
        *secrets = next;
        drop(read);
        Ok(new.secret)
    }

    /// The SAB API key no longer signs in for `arr`.
    pub(super) async fn end_previous(
        &self,
        db: &Db,
        arr: Uuid,
    ) -> Result<(), infinidysk_db::Error> {
        let mut read = self.0.lock().await;
        let secrets = load(db, &mut read).await?;
        if !secrets.get(&arr).is_some_and(|known| known.previous) {
            return Ok(());
        }
        let mut next = secrets.clone();
        if let Some(known) = next.get_mut(&arr) {
            known.previous = false;
        }
        store(db, &next).await?;
        *secrets = next;
        drop(read);
        Ok(())
    }
}

async fn load<'a>(
    db: &Db,
    read: &'a mut Option<BTreeMap<Uuid, HookSecret>>,
) -> Result<&'a mut BTreeMap<Uuid, HookSecret>, infinidysk_db::Error> {
    if read.is_none() {
        let config = db.config().await?;
        let stored = config.into_iter().find(|(key, _)| key == KEY);
        let secrets = match stored {
            Some((_, value)) => serde_json::from_str(&value)
                .map_err(|_| infinidysk_db::Error::Corrupt("invalid webhook secrets"))?,
            None => BTreeMap::new(),
        };
        *read = Some(secrets);
    }
    Ok(read.get_or_insert_default())
}

async fn store(db: &Db, secrets: &BTreeMap<Uuid, HookSecret>) -> Result<(), infinidysk_db::Error> {
    let value = serde_json::to_string(secrets)
        .map_err(|_| infinidysk_db::Error::Corrupt("invalid webhook secrets"))?;
    db.write_config(&[(KEY, &value)], &[]).await
}
