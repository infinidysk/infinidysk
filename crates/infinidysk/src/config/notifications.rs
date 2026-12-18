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

/// The error of destination `index` in the saved list. A field error goes to
/// `notification_destinations.<index>.<field>`, with the field named as in the API
/// document; any other error, or one from a draft test (no index), goes to the list.
fn invalid_at(index: Option<usize>, field: Option<&str>, message: String) -> Error {
    match (index, field) {
        (Some(index), Some(field)) => invalid(format!("{LIST}.{index}.{field}"), message),
        _ => invalid(LIST, message),
    }
}

impl NotificationDestination {
    // One list for masking, restoring, and removing values from support bundles. Each value
    // comes with its path under the destination, as in the API document.
    fn fields(&mut self) -> Vec<(&'static str, &mut String)> {
        match &mut self.service {
            Destination::Discord { url } | Destination::Slack { url } => vec![("service.url", url)],
            Destination::Telegram { token, chat_id, .. } => {
                vec![("service.chat_id", chat_id), ("service.token", token)]
            }
            Destination::Gotify { url, token } => {
                vec![("service.url", url), ("service.token", token)]
            }
            Destination::Ntfy { url, topic, token } => vec![
                ("service.url", url),
                ("service.topic", topic),
                ("service.token", token),
            ],
            Destination::Pushover { token, user_key } => {
                vec![("service.user_key", user_key), ("service.token", token)]
            }
            Destination::Webhook { url, secret } => {
                vec![("service.url", url), ("service.secret", secret)]
            }
        }
    }

    pub(crate) fn secrets(&self) -> Vec<String> {
        self.clone()
            .fields()
            .into_iter()
            .map(|(_, value)| std::mem::take(value))
            .collect()
    }

    pub(crate) fn mask(&mut self) {
        for (_, field) in self.fields() {
            if !field.is_empty() {
                MASK.clone_into(field);
            }
        }
    }

    /// The path of the first value still masked, if any.
    fn masked_field(&mut self) -> Option<&'static str> {
        self.fields()
            .into_iter()
            .find_map(|(name, value)| (value == MASK).then_some(name))
    }

    /// Apply the same rules to draft tests, full saves and revision-checked edits.
    /// A saved credential cannot follow a URL to a different destination.
    pub(crate) fn restore(&mut self, current: &Settings) -> Result<(), Error> {
        self.restore_at(current, None)
    }

    /// [`Self::restore`] of destination `index` in the saved list, for error paths.
    pub(super) fn restore_at(
        &mut self,
        current: &Settings,
        index: Option<usize>,
    ) -> Result<(), Error> {
        let Some(masked) = self.masked_field() else {
            return Ok(());
        };
        let Some(mut old) = current
            .notification_destinations
            .iter()
            .find(|d| d.id == self.id && d.service.kind() == self.service.kind())
            .cloned()
        else {
            return Err(invalid_at(
                index,
                Some(masked),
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
        for ((name, field), (_, saved)) in self.fields().into_iter().zip(old.fields()) {
            if field == MASK {
                if moved {
                    return Err(invalid_at(
                        index,
                        Some(name),
                        "The destination changed. Re-enter its credentials.".into(),
                    ));
                }
                field.clone_from(saved);
            }
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        self.validate_at(None)
    }

    /// [`Self::validate`] of destination `index` in the saved list, for error paths.
    pub(super) fn validate_at(&self, index: Option<usize>) -> Result<(), Error> {
        let fail = |field: Option<&str>, message: String| Err(invalid_at(index, field, message));
        if self.name.trim().is_empty() {
            return fail(Some("name"), "Enter a destination name".into());
        }
        if self
            .events
            .iter()
            .enumerate()
            .any(|(i, e)| self.events[..i].contains(e))
        {
            return fail(
                Some("events"),
                "Select each notification event only once".into(),
            );
        }
        if let Some(masked) = self.clone().masked_field() {
            return fail(Some(masked), "Enter the destination credentials".into());
        }
        if let Err(e) = self.service.validate() {
            // `kind.field`, or the kind alone when no one field is wrong.
            let field = e.field.split_once('.').map(|(_, f)| format!("service.{f}"));
            return fail(field.as_deref(), e.to_string());
        }
        match &self.service {
            Destination::Webhook { url, .. }
            | Destination::Gotify { url, .. }
            | Destination::Ntfy { url, .. } => {
                let Ok(parsed) = reqwest::Url::parse(url) else {
                    return fail(Some("service.url"), "Enter a valid URL".into());
                };
                if let Err(e) = transport::validate_url(&parsed, self.allow_private) {
                    return fail(Some("service.url"), e.into());
                }
            }
            _ if self.allow_private => {
                return fail(
                    Some("allow_private"),
                    "Only self-hosted services can use private addresses".into(),
                );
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
    fn destination_errors_name_the_index_and_field() {
        let webhook = |url: &str| NotificationDestination {
            id: Uuid::new_v4(),
            name: "alert".into(),
            enabled: true,
            events: vec![NotificationEvent::ImportFailed],
            allow_private: false,
            service: Destination::Webhook {
                url: url.into(),
                secret: String::new(),
            },
        };
        let path_of = |second: NotificationDestination| {
            let mut settings = Settings {
                notification_destinations: vec![webhook("https://example.org/a"), second],
                ..Settings::default()
            };
            settings.validate().unwrap_err().path().map(str::to_owned)
        };
        let path = |p: &str| Some(p.to_owned());

        let mut unnamed = webhook("https://example.org/b");
        unnamed.name = " ".into();
        assert_eq!(path_of(unnamed), path("notification_destinations.1.name"));
        let mut twice = webhook("https://example.org/b");
        twice.events.push(NotificationEvent::ImportFailed);
        assert_eq!(path_of(twice), path("notification_destinations.1.events"));
        assert_eq!(
            path_of(webhook("not a url")),
            path("notification_destinations.1.service.url")
        );
        let mut topic = webhook("https://example.org/b");
        topic.service = Destination::Ntfy {
            url: "https://ntfy.example.org".into(),
            topic: "no spaces".into(),
            token: String::new(),
        };
        assert_eq!(
            path_of(topic),
            path("notification_destinations.1.service.topic")
        );
        let mut chat = webhook("https://example.org/b");
        chat.service = Destination::Telegram {
            token: "123456:abcdefghijklmnopqrstuvwxyz".into(),
            chat_id: "x".into(),
            topic_id: None,
        };
        assert_eq!(
            path_of(chat.clone()),
            path("notification_destinations.1.service.chat_id")
        );
        chat.service = Destination::Discord {
            url: "https://discord.com/api/webhooks/1/abc".into(),
        };
        chat.allow_private = true;
        assert_eq!(
            path_of(chat),
            path("notification_destinations.1.allow_private")
        );
        let mut masked = webhook("https://example.org/b");
        masked.service = Destination::Webhook {
            url: "https://example.org/b".into(),
            secret: MASK.into(),
        };
        assert_eq!(
            path_of(masked.clone()),
            path("notification_destinations.1.service.secret")
        );

        // Not about one field, or a draft outside the list: the list itself.
        let mut copy = webhook("https://example.org/b");
        copy.id = Uuid::nil();
        let mut first = copy.clone();
        first.service = Destination::Webhook {
            url: "https://example.org/a".into(),
            secret: String::new(),
        };
        let mut settings = Settings {
            notification_destinations: vec![first, copy],
            ..Settings::default()
        };
        assert_eq!(
            settings.validate().unwrap_err().path(),
            Some("notification_destinations")
        );
        assert_eq!(
            masked.validate().unwrap_err().path(),
            Some("notification_destinations")
        );

        // Restoring a masked credential names the field it cannot restore.
        let saved = Settings::default();
        assert_eq!(
            masked
                .clone()
                .restore_at(&saved, Some(1))
                .unwrap_err()
                .path(),
            Some("notification_destinations.1.service.secret")
        );
        assert_eq!(
            masked.restore(&saved).unwrap_err().path(),
            Some("notification_destinations")
        );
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
