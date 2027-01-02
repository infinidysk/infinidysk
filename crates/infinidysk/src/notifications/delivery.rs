//! Each destination worker makes one attempt at a time, so the destination limit bounds
//! concurrent requests. A stalled endpoint never blocks another destination.
use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use infinidysk_core::format_decimal_bytes;
use infinidysk_queue::{names, service::ImportReport};
use serde::Serialize;
use serde_json::json;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;
use uuid::Uuid;

use super::adapters::{Destination, Message, Outcome, Severity, clip};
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
        Ok(self
            .attempt(destination, &Notice::new(None, &Summary::new(1)))
            .await)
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

// Leave space for the count and overflow line on Pushover (1024 bytes).
const SHOWN: usize = 3;
const LINE_BYTES: usize = 300;

#[derive(Clone)]
pub(super) enum Detail {
    Import(Import),
    File(String),
    Provider(String),
    /// A file, or several files of one torrent, that a debrid account serves.
    Hosted(Hosted),
    /// A debrid account, by its name in the settings.
    Account(String),
}

#[derive(Clone, Serialize)]
pub(super) struct Hosted {
    name: String,
    /// How many files it stands for, `name` included.
    files: u64,
    service: &'static str,
}

impl Hosted {
    fn line(&self, needed: bool) -> String {
        let Self {
            name,
            files,
            service,
        } = self;
        let (what, them) = match files {
            0 | 1 => (name.clone(), "it"),
            2 => (format!("{name} and 1 more file"), "them"),
            _ => (format!("{name} and {} more files", files - 1), "them"),
        };
        if needed {
            format!("{what}: {service} no longer serves {them}.")
        } else {
            format!("{what}: {service} has {them} again.")
        }
    }
}

impl Detail {
    pub(super) fn hosted(name: &str, files: u64, service: &'static str) -> Self {
        Self::Hosted(Hosted {
            name: file_name(name),
            files,
            service,
        })
    }

    pub(super) fn account(name: &str) -> Self {
        Self::Account(display_name(name).unwrap_or_else(|| "A debrid account".into()))
    }

    pub(super) fn file(name: &str) -> Self {
        Self::File(file_name(name))
    }

    pub(super) fn provider(name: &str) -> Self {
        Self::Provider(display_name(name).unwrap_or_else(|| "A provider".into()))
    }
}

/// A stored POSIX basename. Duplicate suffixes can extend a queue name, and migrated files
/// can have literal backslashes.
fn file_name(name: &str) -> String {
    if name.is_empty()
        || name.len() > 255
        || name.contains('/')
        || name.starts_with('\\')
        || name.contains(":\\")
        || names::has_password_marker(name)
    {
        "Unnamed file".into()
    } else {
        name.replace(char::is_control, " ")
    }
}

/// Display names can contain punctuation such as "Primary / EU". Don't forward a connection
/// URL or pasted user:password@host.
fn display_name(name: &str) -> Option<String> {
    let unsafe_name = name.len() > 255
        || name.trim().is_empty()
        || name.trim_start().starts_with(['/', '\\'])
        || name.contains("://")
        || (name.contains(':') && name.contains('@'))
        || names::has_password_marker(name);
    (!unsafe_name).then(|| name.trim().replace(char::is_control, " "))
}

/// Only these fields may leave the server. Keep raw NZB names and errors in History.
#[derive(Clone, Serialize)]
pub(super) struct Import {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    total_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

/// Skip unexpected legacy paths and names that still carry a password marker.
fn label(value: &str) -> Option<String> {
    if value.len() > names::MAX_NAME
        || value.contains(['/', '\\'])
        || names::has_password_marker(value)
    {
        return None;
    }
    names::sanitize(value)
}

impl From<ImportReport<'_>> for Import {
    fn from(job: ImportReport<'_>) -> Self {
        Self {
            name: label(job.name).unwrap_or_else(|| "Unnamed import".into()),
            category: label(job.category),
            total_bytes: job.total_bytes,
            files: job.result.ok(),
            reason: job.result.err(),
        }
    }
}

impl Import {
    fn details(&self, budget: usize) -> String {
        let mut details = Vec::new();
        if self.total_bytes > 0 {
            details.push(format_decimal_bytes(self.total_bytes));
        }
        if let Some(files) = self.files {
            details.push(file_count(files));
        }
        if let Some(reason) = self.reason {
            details.push(reason.to_owned());
        }
        if let Some(category) = &self.category {
            // Keep the start of the category visible even with a long failure reason.
            let reserved = details.iter().map(|s| s.len() + " · ".len()).sum();
            details.insert(
                0,
                clip(category, budget.saturating_sub(reserved).max(24)).into_owned(),
            );
        }
        details.join(" · ")
    }

    fn line(&self) -> String {
        let budget = LINE_BYTES - " — ".len();
        let detail = self.details(budget.saturating_sub(self.name.len()));
        let name = clip(&self.name, budget.saturating_sub(detail.len()));
        format!("{name} — {detail}")
    }
}

fn file_count(files: usize) -> String {
    let unit = if files == 1 { "file" } else { "files" };
    format!("{files} {unit}")
}

#[derive(Default, Serialize)]
pub(super) struct Summary {
    pub count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    imports: Vec<Import>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    /// Torrent files a debrid account serves.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    torrents: Vec<Hosted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    debrid_account: Option<String>,
}

impl Summary {
    pub(super) fn new(count: usize) -> Self {
        Self {
            count,
            ..Self::default()
        }
    }

    pub(super) fn add(&mut self, detail: Detail) {
        self.count += 1;
        match detail {
            Detail::Import(import) => self.imports.push(import),
            Detail::File(name) => self.files.push(name),
            Detail::Provider(name) => self.provider = Some(name),
            Detail::Hosted(hosted) => self.torrents.push(hosted),
            Detail::Account(name) => self.debrid_account = Some(name),
        }
    }

    fn listed(&self, mut body: String, lines: impl Iterator<Item = impl AsRef<str>>) -> String {
        for line in lines.take(SHOWN) {
            let _ = write!(body, "\n• {}", clip(line.as_ref(), LINE_BYTES));
        }
        if self.count > SHOWN {
            let _ = write!(body, "\n… and {} more", self.count - SHOWN);
        }
        body
    }

    fn health_body(&self, needed: bool) -> String {
        if !self.torrents.is_empty() {
            return self.hosted_body(needed);
        }
        if let [name] = self.files.as_slice() {
            return if needed {
                format!("{name}\nOpen Health for details.")
            } else {
                format!("{name}\nThis file passed its health check.")
            };
        }
        let heading = if needed {
            format!(
                "{} files need attention. Open Health for details.",
                self.count
            )
        } else {
            format!("{} files passed their health checks.", self.count)
        };
        self.listed(heading, self.files.iter())
    }

    /// [`Self::health_body`] with torrent files, which can come beside Usenet files.
    fn hosted_body(&self, needed: bool) -> String {
        let lines = self.torrents.iter().map(|t| t.line(needed));
        if let ([only], []) = (self.torrents.as_slice(), self.files.as_slice()) {
            let end = if needed {
                "\nOpen Health for details."
            } else {
                ""
            };
            return format!("{}{end}", only.line(needed));
        }
        let hosted: u64 = self.torrents.iter().map(|t| t.files.max(1)).sum();
        let files = hosted + self.files.len() as u64;
        let heading = if needed {
            format!("{files} files need attention. Open Health for details.")
        } else {
            format!("{files} files work again.")
        };
        self.listed(heading, lines.chain(self.files.iter().cloned()))
    }

    /// `None` when this is about a Usenet provider.
    fn account_body(&self, needed: bool) -> Option<String> {
        let name = self.debrid_account.as_ref()?;
        Some(if needed {
            format!(
                "{name} cannot be used, so its torrent files cannot be played. Open the \
                 debrid settings for details."
            )
        } else {
            format!("{name} works again.")
        })
    }

    fn import_body(&self, completed: bool) -> String {
        if self.imports.is_empty() {
            return "Open History for details.".into();
        }
        if let [job] = self.imports.as_slice() {
            let mut body = job.name.clone();
            let details = job.details(LINE_BYTES);
            if !details.is_empty() {
                let _ = write!(body, "\n{details}");
            }
            return body;
        }
        let body = if completed {
            let files = self.imports.iter().filter_map(|job| job.files).sum();
            format!(
                "{} imported from {} downloads.",
                file_count(files),
                self.count
            )
        } else {
            format!("{} imports failed.", self.count)
        };
        self.listed(body, self.imports.iter().map(Import::line))
    }
}

/// A retry keeps the same id, signed timestamp and bytes. Paths and diagnostic
/// strings never cross this boundary, even in the machine-readable webhook.
pub(super) struct Notice {
    title: &'static str,
    body: String,
    severity: Severity,
    id: String,
    timestamp: String,
    json: Vec<u8>,
}

impl Notice {
    pub(super) fn new(event: Option<NotificationEvent>, summary: &Summary) -> Self {
        use NotificationEvent as E;
        let provider = summary.provider.as_deref().unwrap_or("A provider");
        let (title, body, severity) = match event {
            Some(E::ImportFailed) => ("Import failed", summary.import_body(false), Severity::Error),
            Some(E::ImportCompleted) => (
                "Import completed",
                summary.import_body(true),
                Severity::Success,
            ),
            Some(E::ActionNeeded) => (
                "Manual intervention required",
                summary.health_body(true),
                Severity::Warning,
            ),
            Some(E::HealthRecovered) => (
                "File recovered",
                summary.health_body(false),
                Severity::Success,
            ),
            Some(E::ProviderUnavailable) if summary.debrid_account.is_some() => (
                "Debrid account unavailable",
                summary.account_body(true).unwrap_or_default(),
                Severity::Error,
            ),
            Some(E::ProviderRecovered) if summary.debrid_account.is_some() => (
                "Debrid account recovered",
                summary.account_body(false).unwrap_or_default(),
                Severity::Success,
            ),
            Some(E::ProviderUnavailable) => (
                "Provider unavailable",
                format!(
                    "{provider} has been unavailable for five minutes. Open the Usenet settings \
                     for details."
                ),
                Severity::Error,
            ),
            Some(E::ProviderRecovered) => (
                "Provider recovered",
                format!("{provider} is available again."),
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
            "title": title, "message": body, "severity": severity, "data": summary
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

    #[test]
    fn grouped_imports_keep_the_size_and_count_when_the_category_is_long() {
        let name = "a".repeat(names::MAX_NAME);
        let category = "é".repeat(names::MAX_NAME / 2);
        let job = Import::from(ImportReport {
            id: infinidysk_core::JobId::new(),
            name: &name,
            category: &category,
            total_bytes: 1_200_000_000,
            result: Ok(12),
        });
        let line = job.line();
        assert!(line.len() <= LINE_BYTES);
        assert!(line.starts_with(&name));
        assert!(line.ends_with("… · 1.2 GB · 12 files"));
        assert_eq!(job.category.as_ref(), Some(&category));
    }

    #[test]
    fn file_paths_and_provider_credentials_stay_out_of_chat_and_webhooks() {
        assert!(label("placeholder-password}}").is_none());
        let mut files = Summary::default();
        files.add(Detail::file("/folder/file.mkv"));
        let file = Notice::new(Some(NotificationEvent::ActionNeeded), &files);
        assert_eq!(file.body, "Unnamed file\nOpen Health for details.");
        assert_eq!(json!(files)["files"], json!(["Unnamed file"]));

        for name in [
            "placeholder-user:placeholder-password@example.com",
            "Primary PASSWORD=placeholder-password",
        ] {
            let mut providers = Summary::default();
            providers.add(Detail::provider(name));
            let provider = Notice::new(Some(NotificationEvent::ProviderRecovered), &providers);
            assert_eq!(provider.body, "A provider is available again.");
            assert_eq!(json!(providers)["provider"], "A provider");
        }
    }

    #[test]
    fn discord_shows_literal_import_names_and_file_counts() {
        let discord = Destination::Discord {
            url: "https://discord.com/api/webhooks/1/placeholder-token".into(),
        };
        let mut summary = Summary::default();
        summary.add(Detail::Import(Import::from(ImportReport {
            id: infinidysk_core::JobId::new(),
            name: "job__01__ @everyone",
            category: "tv",
            total_bytes: 1_200_000_000,
            result: Ok(1),
        })));
        let notice = Notice::new(Some(NotificationEvent::ImportCompleted), &summary);
        let request = discord.prepare(&notice.message()).unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body["embeds"][0]["title"], "Import completed");
        assert_eq!(
            body["embeds"][0]["description"],
            "job\\_\\_01\\_\\_ @everyone\ntv · 1.2 GB · 1 file"
        );
        assert_eq!(json!(summary)["imports"][0]["name"], "job__01__ @everyone");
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
