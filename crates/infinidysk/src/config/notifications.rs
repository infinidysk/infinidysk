//! Outbound destinations. Only their settings persist, never pending notifications.
use super::{Error, MASK, Settings, invalid};
use crate::notifications::{adapters::Destination, transport};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

const LIST: &str = "notification_destinations";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum NotificationEvent {
    #[serde(rename = "queue.import.failed")]
    ImportFailed,
    #[serde(rename = "queue.import.completed")]
    ImportCompleted,
    #[serde(rename = "health.action_needed")]
    ActionNeeded,
    #[serde(rename = "health.recovered")]
    HealthRecovered,
    #[serde(rename = "provider.unavailable")]
    ProviderUnavailable,
    #[serde(rename = "provider.recovered")]
    ProviderRecovered,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NotificationDestination {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    /// Allow a self-hosted destination on the LAN or loopback, including plain HTTP. Plain HTTP sends tokens unencrypted; use HTTPS on any network you do not fully trust.
    pub allow_private: bool,
    /// An empty list subscribes to nothing.
    pub events: Vec<NotificationEvent>,
    pub service: Destination,
}

impl NotificationDestination {
    // One list for masking, restoring, and removing values from support bundles.
    fn fields(&mut self) -> Vec<&mut String> {
        match &mut self.service {
            Destination::Discord { url } | Destination::Slack { url } => vec![url],
            Destination::Telegram { token, chat_id, .. } => vec![chat_id, token],
            Destination::Gotify { url, token } => vec![url, token],
            Destination::Ntfy { url, topic, token } => vec![url, topic, token],
            Destination::Pushover { token, user_key } => vec![user_key, token],
            Destination::Webhook { url, secret } => vec![url, secret],
        }
    }

    pub(crate) fn secrets(&self) -> Vec<String> {
        self.clone()
            .fields()
            .into_iter()
            .map(std::mem::take)
            .collect()
    }

    pub(crate) fn mask(&mut self) {
        for field in self.fields() {
            if !field.is_empty() {
                MASK.clone_into(field);
            }
        }
    }

    /// Apply the same rules to draft tests, full saves and revision-checked edits.
    /// A saved credential cannot follow a URL to a different destination.
    pub(crate) fn restore(&mut self, current: &Settings) -> Result<(), Error> {
        if !self.fields().iter().any(|s| s.as_str() == MASK) {
            return Ok(());
        }
        let Some(mut old) = current
            .notification_destinations
            .iter()
            .find(|d| d.id == self.id && d.service.kind() == self.service.kind())
            .cloned()
        else {
            return Err(invalid(
                LIST,
                "Enter credentials for the new destination".into(),
            ));
        };
        // Only these services pair a user-supplied server with a separate credential.
        let moved = match (&self.service, &old.service) {
            (Destination::Gotify { url, .. }, Destination::Gotify { url: saved, .. })
            | (Destination::Ntfy { url, .. }, Destination::Ntfy { url: saved, .. })
            | (Destination::Webhook { url, .. }, Destination::Webhook { url: saved, .. }) => {
                url != MASK && url != saved
            }
            _ => false,
        };
        for (field, saved) in self.fields().into_iter().zip(old.fields()) {
            if field == MASK {
                if moved {
                    return Err(invalid(
                        LIST,
                        "The destination changed. Re-enter its credentials.".into(),
                    ));
                }
                field.clone_from(saved);
            }
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.name.trim().is_empty() {
            return Err(invalid(LIST, "Enter a destination name".into()));
        }
        if self
            .events
            .iter()
            .enumerate()
            .any(|(i, e)| self.events[..i].contains(e))
        {
            return Err(invalid(
                LIST,
                "Select each notification event only once".into(),
            ));
        }
        if self.secrets().iter().any(|s| s == MASK) {
            return Err(invalid(LIST, "Enter the destination credentials".into()));
        }
        self.service
            .validate()
            .map_err(|e| invalid(LIST, e.to_string()))?;
        match &self.service {
            Destination::Webhook { url, .. }
            | Destination::Gotify { url, .. }
            | Destination::Ntfy { url, .. } => {
                let parsed = reqwest::Url::parse(url)
                    .map_err(|_| invalid(LIST, "Enter a valid URL".into()))?;
                transport::validate_url(&parsed, self.allow_private)
                    .map_err(|e| invalid(LIST, e.into()))?;
            }
            _ if self.allow_private => {
                return Err(invalid(
                    LIST,
                    "Only self-hosted services can use private addresses".into(),
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_destinations_bound_worker_count_and_inline_filtering() {
        let destination = || NotificationDestination {
            id: Uuid::new_v4(),
            name: "alert".into(),
            enabled: true,
            events: vec![NotificationEvent::ImportFailed],
            allow_private: false,
            service: Destination::Webhook {
                url: "https://example.org/hook".into(),
                secret: String::new(),
            },
        };
        let mut settings = Settings {
            notification_destinations: (0..32).map(|_| destination()).collect(),
            ..Settings::default()
        };
        settings.validate().unwrap();
        settings.notification_destinations.push(destination());
        assert!(settings.validate().unwrap_err().to_string().contains("32"));
        let mut d = destination();
        d.events.push(NotificationEvent::ImportFailed);
        assert!(d.validate().unwrap_err().to_string().contains("only once"));
    }

    #[test]
    fn notification_masks_follow_the_id_and_original_server_only() {
        let mut settings = Settings::default();
        settings
            .notification_destinations
            .push(NotificationDestination {
                id: Uuid::new_v4(),
                name: "Office".into(),
                enabled: true,
                events: vec![NotificationEvent::ActionNeeded],
                allow_private: false,
                service: Destination::Ntfy {
                    url: "https://example.org".into(),
                    topic: "private-topic".into(),
                    token: "private-token".into(),
                },
            });
        let masked = settings.masked();
        let mut draft = masked.notification_destinations[0].clone();
        assert_eq!(draft.secrets(), [MASK, MASK, MASK]);
        draft.restore(&settings).unwrap();
        assert_eq!(draft, settings.notification_destinations[0]);
        let mut changed = masked.notification_destinations[0].clone();
        if let Destination::Ntfy { url, .. } = &mut changed.service {
            *url = "https://other.example.org".into();
        }
        assert!(changed.restore(&settings).is_err());
        let mut added = masked.notification_destinations[0].clone();
        added.id = Uuid::new_v4();
        assert!(added.restore(&settings).is_err());
        added.service = Destination::Webhook {
            url: "https://example.org".into(),
            secret: MASK.into(),
        };
        added.id = draft.id;
        assert!(added.restore(&settings).is_err());
    }

    #[tokio::test]
    async fn notification_overrides_are_stable_masked_and_never_saved() {
        use crate::config::ConfigStore;
        let db = infinidysk_db::Db::connect("sqlite::memory:").await.unwrap();
        let vars = [("INFINIDYSK__NOTIFICATION_DESTINATIONS".into(), serde_json::json!([{
            "name":"primary", "enabled":true, "allow_private":false, "events":["queue.import.failed"],
            "service":{"kind":"webhook","url":"https://example.org/private-endpoint","secret":"signing-secret"}
        }]).to_string())];
        let mut store = ConfigStore::load(db.clone(), vars.clone()).await.unwrap();
        let id = store.settings().notification_destinations[0].id;
        let masked = store.settings().masked();
        let safe = serde_json::to_string(&masked).unwrap();
        assert!(!safe.contains("private-endpoint"));
        assert!(!safe.contains("signing-secret"));
        store.save(masked).await.unwrap();
        let mut changed = store.settings().masked();
        changed.notification_destinations[0].enabled = false;
        assert!(matches!(store.save(changed).await, Err(Error::Locked(_))));
        let next = ConfigStore::load(db.clone(), vars).await.unwrap();
        assert_eq!(next.settings().notification_destinations[0].id, id);
        let bare = ConfigStore::load(db, []).await.unwrap();
        assert_eq!(bare.settings().notification_destinations.len(), 0);
    }
}
