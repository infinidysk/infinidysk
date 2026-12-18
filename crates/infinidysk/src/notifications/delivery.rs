//! Each destination worker makes one attempt at a time, so the destination limit bounds
//! concurrent requests. A stalled endpoint never blocks another destination.
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::json;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;
use uuid::Uuid;

use super::adapters::{Destination, Message, Outcome, Severity};
use super::transport::Transport;
use crate::config::{NotificationDestination, NotificationEvent};

/// Pushover asks clients for at most two concurrent HTTP requests.
const PUSHOVER_MAX_CONCURRENT: usize = 2;

pub(super) struct Delivery {
    transport: OnceLock<Result<Transport, reqwest::Error>>,
    last_test: Mutex<Option<Instant>>,
    pushover_slots: Semaphore,
}

impl Default for Delivery {
    fn default() -> Self {
        Self {
            transport: OnceLock::new(),
            last_test: Mutex::new(None),
            pushover_slots: Semaphore::new(PUSHOVER_MAX_CONCURRENT),
        }
    }
}

impl Delivery {
    pub(super) async fn test(
        &self,
        destination: &NotificationDestination,
    ) -> Result<Outcome, &'static str> {
        {
            let mut last = self
                .last_test
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                return Err("Wait three seconds between test notifications.");
            }
            *last = Some(Instant::now());
        }
        let _permit = if matches!(destination.service, Destination::Pushover { .. }) {
            Some(
                self.pushover_slots
                    .try_acquire()
                    .map_err(|_| "Pushover is busy. Try again in a moment.")?,
            )
        } else {
            None
        };
        Ok(self.attempt(destination, &Notice::new(None, 1)).await)
    }

    pub(super) async fn acquire_slot(&self, service: &Destination) -> Option<SemaphorePermit<'_>> {
        if matches!(service, Destination::Pushover { .. }) {
            Some(
                self.pushover_slots
                    .acquire()
                    .await
                    .expect("pushover concurrency semaphore is never closed"),
            )
        } else {
            None
        }
    }

    /// Send once while the caller holds the service slot.
    pub(super) async fn attempt(
        &self,
        destination: &NotificationDestination,
        notice: &Notice,
    ) -> Outcome {
        let Ok(transport) = self.transport.get_or_init(Transport::new) else {
            return Outcome::Rejected {
                reason: "Could not start the notification HTTP client.",
            };
        };
        let service = &destination.service;
        let Ok(request) = service.prepare(&notice.message()) else {
            return Outcome::Rejected {
                reason: "Could not prepare the notification.",
            };
        };
        match transport.send(request, destination.allow_private).await {
            Ok((status, headers, body)) => outcome(service, status, &headers, body),
            Err(e) if e.retry => Outcome::Retry {
                after: None,
                reason: e.reason,
            },
            Err(e) => Outcome::Rejected { reason: e.reason },
        }
    }
}

/// Classifies a response; `body` is `None` when the transport discarded it.
pub(super) fn outcome(
    service: &Destination,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: Option<Vec<u8>>,
) -> Outcome {
    match body {
        Some(body) => service.interpret(status, headers, &body),
        None => service.interpret_unread(status, headers),
    }
}

/// A retry keeps the same id, signed timestamp and bytes. No paths, names or diagnostic
/// strings cross this boundary, even in the machine-readable webhook.
pub(super) struct Notice {
    title: &'static str,
    body: String,
    severity: Severity,
    id: String,
    timestamp: String,
    json: Vec<u8>,
}

impl Notice {
    pub(super) fn new(event: Option<NotificationEvent>, count: usize) -> Self {
        use NotificationEvent as E;
        let (title, body, severity) = match event {
            Some(E::ImportFailed) => (
                "Import failed",
                if count == 1 {
                    "An import failed. Open History for details.".into()
                } else {
                    format!("{count} imports failed. Open History for details.")
                },
                Severity::Error,
            ),
            Some(E::ImportCompleted) => (
                "Import completed",
                if count == 1 {
                    "An import finished. Open History for details.".into()
                } else {
                    format!("{count} imports finished. Open History for details.")
                },
                Severity::Success,
            ),
            Some(E::ActionNeeded) => (
                "Manual intervention required",
                if count == 1 {
                    "A file needs attention. Open Health for details.".into()
                } else {
                    format!("{count} files need attention. Open Health for details.")
                },
                Severity::Warning,
            ),
            Some(E::HealthRecovered) => (
                "File recovered",
                if count == 1 {
                    "A file that needed attention passed its health check.".into()
                } else {
                    format!("{count} files that needed attention passed their health checks.")
                },
                Severity::Success,
            ),
            Some(E::ProviderUnavailable) => (
                "Provider unavailable",
                "A provider has been unavailable for five minutes. Open Providers for details."
                    .into(),
                Severity::Error,
            ),
            Some(E::ProviderRecovered) => (
                "Provider recovered",
                "A provider is available again.".into(),
                Severity::Success,
            ),
            None => (
                "Test notification",
                "This is a test from infinidysk.".into(),
                Severity::Info,
            ),
        };
        let id = Uuid::now_v7().to_string();
        let timestamp = jiff::Timestamp::now().to_string();
        let name = event.map_or_else(|| json!("notification.test"), |kind| json!(kind));
        let json = json!({
            "version": 1, "id": id, "timestamp": timestamp, "event": name,
            "title": title, "message": body, "severity": severity, "data": {"count": count}
        })
        .to_string()
        .into_bytes();
        Self {
            title,
            body,
            severity,
            id,
            timestamp,
            json,
        }
    }

    fn message(&self) -> Message<'_> {
        Message {
            title: self.title,
            body: &self.body,
            severity: self.severity,
            id: &self.id,
            timestamp: &self.timestamp,
            webhook_body: &self.json,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::time::timeout;

    use super::*;

    fn pushover() -> Destination {
        Destination::Pushover {
            token: "a".repeat(30),
            user_key: "u".repeat(30),
        }
    }

    #[tokio::test]
    async fn pushover_requests_are_capped_at_two_concurrent_slots() {
        let delivery = Arc::new(Delivery::default());
        let first = delivery.acquire_slot(&pushover()).await;
        let second = delivery.acquire_slot(&pushover()).await;
        assert!(first.is_some());
        assert!(second.is_some());
        let draft = NotificationDestination {
            id: Uuid::new_v4(),
            name: "test".into(),
            enabled: false,
            allow_private: false,
            events: vec![],
            service: pushover(),
        };
        assert_eq!(
            timeout(Duration::from_secs(1), delivery.test(&draft))
                .await
                .unwrap(),
            Err("Pushover is busy. Try again in a moment.")
        );
        assert!(delivery.transport.get().is_none());

        // Non-Pushover destinations do not wait on the Pushover limiter.
        let webhook = Destination::Webhook {
            url: "https://example.com/hook".into(),
            secret: String::new(),
        };
        assert!(
            timeout(Duration::from_millis(50), delivery.acquire_slot(&webhook))
                .await
                .expect("webhook does not wait")
                .is_none()
        );

        let third_delivery = Arc::clone(&delivery);
        let third = tokio::spawn(async move {
            let _permit = third_delivery.acquire_slot(&pushover()).await;
        });
        tokio::task::yield_now().await;
        assert!(
            !third.is_finished(),
            "third concurrent Pushover send must wait"
        );

        drop(first);
        timeout(Duration::from_millis(200), third)
            .await
            .expect("third send proceeds once a slot frees")
            .expect("task succeeded");
        drop(second);
    }

    #[tokio::test]
    async fn webhook_accepts_2xx_with_response_body_over_64_kb() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("bound listener has address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf).await;
            let len: usize = 64_001;
            let mut reply =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\n\r\n").into_bytes();
            reply.resize(reply.len() + len, b'x');
            let _ = stream.write_all(&reply).await;
        });

        let destination = NotificationDestination {
            id: Uuid::new_v4(),
            name: "large-reply".into(),
            enabled: true,
            allow_private: true,
            events: vec![NotificationEvent::ImportFailed],
            service: Destination::Webhook {
                url: format!("http://{addr}/hook"),
                secret: String::new(),
            },
        };
        let delivery = Delivery::default();
        assert_eq!(delivery.test(&destination).await, Ok(Outcome::Accepted));
        server.await.expect("server task");
    }
}
