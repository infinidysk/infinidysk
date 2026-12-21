//! Service adapters for outbound notifications.
//!
//! An adapter does no I/O. [`Destination::prepare`] turns a [`Message`] into a
//! ready `POST` [`reqwest::Request`], and [`Destination::interpret`] turns the
//! service's answer into an [`Outcome`]. The caller owns the HTTP client, the
//! address policy (which hosts may be reached), timeouts, retries and logging.
//!
//! Every URL, token, topic and chat ID in a [`Destination`] is a secret. Its
//! `Debug` output shows only the kind, and [`ValidationError`] names the field
//! but never the value. The prepared request carries the secrets (Telegram in
//! the URL path, Discord and Slack in the URL, others in headers), so callers
//! must never log a prepared request or its URL.
//!
//! The dispatch client must not follow redirects: a redirect would send the
//! credential-bearing request to a host the address policy has not checked.
//! [`Destination::interpret`] rejects any 3xx answer.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::time::{Duration, SystemTime};

use hmac::{Hmac, KeyInit as _, Mac as _};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{
    AUTHORIZATION, AsHeaderName, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER, USER_AGENT,
};
use reqwest::{Body, Method, Request, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use utoipa::ToSchema;

#[cfg(test)]
mod tests;

const PUSHOVER_ENDPOINT: &str = "https://api.pushover.net/1/messages.json";
const PUSHOVER_LIMIT_RESET_HEADER: &str = "x-limit-app-reset";
const PUSHOVER_MIN_RETRY: Duration = Duration::from_secs(5);
const PUSHOVER_QUOTA_FALLBACK_PAUSE: Duration = Duration::from_hours(1);
const TELEGRAM_API: &str = "https://api.telegram.org";
/// Telegram asks bots to stay under ~1 message/s in a chat and 20/min in a group.
const TELEGRAM_CHAT_PACE: Duration = Duration::from_secs(1);
const TELEGRAM_GROUP_PACE: Duration = Duration::from_secs(3);
const DISCORD_API_V10: &str = "https://discord.com/api/v10/webhooks";
const DISCORD_AGENT_URL: &str = "https://github.com/infinidysk/infinidysk";
const DISCORD_HOSTS: [&str; 4] = [
    "discord.com",
    "discordapp.com",
    "canary.discord.com",
    "ptb.discord.com",
];
const SLACK_HOST: &str = "hooks.slack.com";
const SLACK_MIN_INTERVAL: Duration = Duration::from_secs(1);
const NTFY_MAX_MESSAGE_BYTES: usize = 4000;
const NTFY_MAX_JSON_BYTES: usize = 8192;
const NTFY_RESERVED_TOPICS: [&str; 10] = [
    "docs", "static", "file", "app", "metrics", "account", "settings", "signup", "login", "v1",
];
const MAX_URL_BYTES: usize = 2048;
const MAX_TOKEN_BYTES: usize = 512;
const MAX_ID_BYTES: usize = 128;
const ELLIPSIS: &str = "…";

/// Header that carries [`Message::id`] on generic webhooks.
pub const WEBHOOK_ID_HEADER: &str = "x-notification-id";
/// Header that carries [`Message::timestamp`] on generic webhooks.
pub const WEBHOOK_TIMESTAMP_HEADER: &str = "x-notification-timestamp";
/// Header that carries `sha256=<hex>` on generic webhooks with a secret.
pub const WEBHOOK_SIGNATURE_HEADER: &str = "x-notification-signature";

/// Where one notification channel sends its messages.
///
/// Every field is a secret. `Debug` prints only the kind.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Destination {
    /// Discord channel webhook, `https://discord.com/api/webhooks/<id>/<token>`.
    Discord { url: String },
    /// Slack incoming webhook, `https://hooks.slack.com/services/<team>/<bot>/<token>`.
    Slack { url: String },
    /// Telegram bot message to a chat, optionally into a forum topic.
    Telegram {
        token: String,
        chat_id: String,
        topic_id: Option<i64>,
    },
    /// Gotify server base URL and application token.
    Gotify { url: String, token: String },
    /// ntfy server base URL, topic and optional access token.
    Ntfy {
        url: String,
        topic: String,
        #[serde(default)]
        token: String,
    },
    /// Pushover application token and user or group key.
    Pushover { token: String, user_key: String },
    /// Generic JSON webhook, optionally signed with HMAC-SHA256.
    Webhook {
        url: String,
        #[serde(default)]
        secret: String,
    },
}

impl fmt::Debug for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Destination")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

/// How urgent a notification is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Success,
    Warning,
    Error,
}

impl Severity {
    const fn discord_color(self) -> u32 {
        match self {
            Self::Info => 0x3B_82F6,
            Self::Success => 0x22_C55E,
            Self::Warning => 0xF5_9E0B,
            Self::Error => 0xEF_4444,
        }
    }

    const fn emoji(self) -> &'static str {
        match self {
            Self::Info => "ℹ️",
            Self::Success => "✅",
            Self::Warning => "⚠️",
            Self::Error => "❌",
        }
    }

    const fn slack_emoji(self) -> &'static str {
        match self {
            Self::Info => ":information_source:",
            Self::Success => ":white_check_mark:",
            Self::Warning => ":warning:",
            Self::Error => ":x:",
        }
    }

    const fn ntfy_tag(self) -> &'static str {
        match self {
            Self::Info => "information_source",
            Self::Success => "white_check_mark",
            Self::Warning => "warning",
            Self::Error => "rotating_light",
        }
    }

    const fn ntfy_priority(self) -> u8 {
        match self {
            Self::Info | Self::Success => 3,
            Self::Warning => 4,
            Self::Error => 5,
        }
    }

    const fn gotify_priority(self) -> u8 {
        match self {
            Self::Info | Self::Success => 4,
            Self::Warning => 6,
            Self::Error => 8,
        }
    }

    const fn pushover_priority(self) -> &'static str {
        match self {
            Self::Info | Self::Success | Self::Warning => "0",
            Self::Error => "1",
        }
    }
}

/// One notification, borrowed from the caller.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    /// Short headline, not blank. Clipped to each service's limit.
    pub title: &'a str,
    /// Plain-text details. Clipped to each service's limit.
    pub body: &'a str,
    pub severity: Severity,
    /// Stable delivery ID, the same on every retry. Visible ASCII, at most 128 bytes.
    pub id: &'a str,
    /// Notice creation time as an RFC 3339 UTC timestamp ending in `Z`.
    pub timestamp: &'a str,
    /// Exact JSON bytes a generic webhook receives. Other services ignore it.
    pub webhook_body: &'a [u8],
}

/// When a paused destination may try sending again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    /// Do not send again until the destination's settings change.
    OnChange,
    /// The application token itself was rejected, across all of its recipients.
    OnApplicationChange,
    /// Do not send again until this timestamp (or until settings change).
    At(jiff::Timestamp),
    /// Do not send again for this duration (or until settings change).
    After(Duration),
}

/// What the dispatcher should do after a service answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The service took the notification.
    Accepted,
    /// The service took the notification, and the next send should wait `after`
    /// to stay within the service's rate limit.
    AcceptedWait { after: Duration },
    /// A temporary failure. Try again, after `after` when the service named a delay.
    Retry {
        after: Option<Duration>,
        reason: &'static str,
    },
    /// A permanent failure for this notification. Retrying the same request will not help.
    Rejected { reason: &'static str },
    /// The service answered with success but supplied no usable receipt.
    /// Retrying could deliver the notification twice.
    Unconfirmed {
        after: Option<Duration>,
        reason: &'static str,
    },
    /// A permanent failure that also applies to further notifications for this destination.
    Paused {
        resume: Resume,
        reason: &'static str,
    },
}

/// A destination or message field that cannot be used. Never holds the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field} {problem}")]
pub struct ValidationError {
    pub field: &'static str,
    pub problem: &'static str,
}

const fn invalid(field: &'static str, problem: &'static str) -> ValidationError {
    ValidationError { field, problem }
}

impl Destination {
    /// The serde tag of this destination, safe to log.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Discord { .. } => "discord",
            Self::Slack { .. } => "slack",
            Self::Telegram { .. } => "telegram",
            Self::Gotify { .. } => "gotify",
            Self::Ntfy { .. } => "ntfy",
            Self::Pushover { .. } => "pushover",
            Self::Webhook { .. } => "webhook",
        }
    }

    /// Minimum delay before repeating a failed attempt, when the service requires one.
    pub const fn min_retry(&self) -> Duration {
        match self {
            Self::Pushover { .. } => PUSHOVER_MIN_RETRY,
            _ => Duration::ZERO,
        }
    }

    /// Checks every field without network access.
    ///
    /// Discord and Slack URLs must point at the service itself over HTTPS.
    /// Gotify, ntfy and webhook URLs may be any `http` or `https` host; which
    /// hosts are reachable is the caller's address policy.
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.endpoint().map(drop)
    }

    /// Builds the `POST` request for one message. Does no I/O.
    ///
    /// The request carries secrets. Never log it or its URL.
    pub fn prepare(&self, message: &Message<'_>) -> Result<Request, ValidationError> {
        let timestamp = check_message(message)?;
        let url = self.endpoint()?;
        let title = clip(message.title, 250);
        let severity = message.severity;
        let mut headers = HeaderMap::new();
        let body: Vec<u8> = match self {
            Self::Discord { .. } => {
                let version = crate::update::VERSION;
                headers.insert(
                    USER_AGENT,
                    header(
                        &format!(
                            "DiscordBot ({DISCORD_AGENT_URL}, {version}) infinidysk/{version}"
                        ),
                        "discord",
                    )?,
                );
                json!({
                    "embeds": [{
                        "title": title,
                        "description": clip(&escape_discord(message.body), 4000),
                        "color": severity.discord_color(),
                        "timestamp": format!("{timestamp:.3}"),
                    }],
                    "allowed_mentions": { "parse": [] },
                })
                .to_string()
                .into()
            }
            Self::Slack { .. } => json!({
                "text": format!(
                    "{} {}\n{}",
                    severity.slack_emoji(),
                    escape_slack(&title),
                    escape_slack(&clip(message.body, 3000)),
                ),
                "mrkdwn": false,
                "unfurl_links": false,
                "unfurl_media": false,
            })
            .to_string()
            .into(),
            Self::Telegram {
                chat_id, topic_id, ..
            } => {
                let mut payload = json!({
                    "chat_id": chat_id,
                    "text": format!(
                        "{} <b>{}</b>\n{}",
                        severity.emoji(),
                        escape_html(&title),
                        escape_html(&clip(message.body, 3500)),
                    ),
                    "parse_mode": "HTML",
                    "link_preview_options": { "is_disabled": true },
                });
                if let (Some(topic_id), Value::Object(fields)) = (topic_id, &mut payload) {
                    fields.insert("message_thread_id".to_owned(), (*topic_id).into());
                }
                payload.to_string().into()
            }
            Self::Gotify { token, .. } => {
                headers.insert("x-gotify-key", secret_header(token, "gotify.token")?);
                let extras = json!({ "client::display": { "contentType": "text/plain" } });
                // Gotify requires message text; a notice without details sends its
                // title as the message instead.
                if message.body.trim().is_empty() {
                    json!({
                        "message": title,
                        "priority": severity.gotify_priority(),
                        "extras": extras,
                    })
                } else {
                    json!({
                        "title": title,
                        "message": clip(message.body, 4000),
                        "priority": severity.gotify_priority(),
                        "extras": extras,
                    })
                }
                .to_string()
                .into()
            }
            Self::Ntfy { topic, token, .. } => {
                if !token.is_empty() {
                    headers.insert(
                        AUTHORIZATION,
                        secret_header(&format!("Bearer {token}"), "ntfy.token")?,
                    );
                }
                // ntfy shows "triggered" for an empty message; send the title instead.
                if message.body.trim().is_empty() {
                    ntfy_body(topic, "", &title, severity)
                } else {
                    ntfy_body(topic, &title, message.body, severity)
                }
            }
            Self::Pushover { token, user_key } => {
                headers.insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/x-www-form-urlencoded"),
                );
                // Pushover requires message text; a notice without details sends its
                // title as the message instead.
                if message.body.trim().is_empty() {
                    form(&[
                        ("token", token),
                        ("user", user_key),
                        ("message", &title),
                        ("priority", severity.pushover_priority()),
                    ])
                } else {
                    form(&[
                        ("token", token),
                        ("user", user_key),
                        ("title", &title),
                        ("message", &clip(message.body, 1024)),
                        ("priority", severity.pushover_priority()),
                    ])
                }
                .into()
            }
            Self::Webhook { secret, .. } => {
                headers.insert(WEBHOOK_ID_HEADER, header(message.id, "message.id")?);
                headers.insert(
                    WEBHOOK_TIMESTAMP_HEADER,
                    header(message.timestamp, "message.timestamp")?,
                );
                if !secret.is_empty() {
                    let signature = format!(
                        "sha256={}",
                        sign(secret, message.timestamp, message.webhook_body)
                    );
                    headers.insert(
                        WEBHOOK_SIGNATURE_HEADER,
                        header(&signature, "webhook.secret")?,
                    );
                }
                message.webhook_body.to_vec()
            }
        };
        headers
            .entry(CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));
        let mut request = Request::new(Method::POST, url);
        *request.headers_mut() = headers;
        *request.body_mut() = Some(Body::from(body));
        Ok(request)
    }

    /// Classifies the service's answer to a prepared request from its complete body.
    ///
    /// Bodies are read only for status flags and retry delays. No part of the answer
    /// is copied into the outcome. When the caller could not read the whole body
    /// (over its size limit, or cut off), use [`Self::interpret_unread`] instead.
    pub fn interpret(&self, status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Outcome {
        self.classify(status, headers, Some(body))
    }

    /// Classifies an answer whose body the caller discarded. A success that needs a
    /// receipt in the body becomes [`Outcome::Unconfirmed`]; a failure is classified
    /// from its status and headers alone.
    pub fn interpret_unread(&self, status: StatusCode, headers: &HeaderMap) -> Outcome {
        self.classify(status, headers, None)
    }

    fn classify(&self, status: StatusCode, headers: &HeaderMap, body: Option<&[u8]>) -> Outcome {
        if status.is_success() {
            // With `wait=true` only a 200 with the created message confirms delivery.
            // Even an invalid receipt can consume the last request in the bucket.
            if matches!(self, Self::Discord { .. })
                && (status != StatusCode::OK || body.is_some_and(|b| !discord_acknowledged(b)))
            {
                return Outcome::Unconfirmed {
                    after: discord_pace(headers),
                    reason: "discord did not confirm the message",
                };
            }
            // A generic webhook's status is its receipt. Every other service confirms
            // delivery in the body.
            let Some(body) = body.or_else(|| matches!(self, Self::Webhook { .. }).then_some(&[]))
            else {
                return Outcome::Unconfirmed {
                    after: match self {
                        Self::Discord { .. } => discord_pace(headers),
                        Self::Slack { .. } => Some(SLACK_MIN_INTERVAL),
                        Self::Telegram { chat_id, .. } => Some(telegram_pace(chat_id)),
                        _ => None,
                    },
                    reason: "the service accepted the request, but its reply could not be read; \
                             the notification may have been delivered",
                };
            };
            return match self {
                Self::Discord { .. } => match discord_pace(headers) {
                    Some(after) => Outcome::AcceptedWait { after },
                    None => Outcome::Accepted,
                },
                Self::Slack { .. } => {
                    if body.trim_ascii() == b"ok" {
                        Outcome::AcceptedWait {
                            after: SLACK_MIN_INTERVAL,
                        }
                    } else {
                        Outcome::Rejected {
                            reason: "Slack did not confirm the message",
                        }
                    }
                }
                Self::Telegram { chat_id, .. } => {
                    if json_field(body, &["ok"]).as_ref().and_then(Value::as_bool) == Some(true) {
                        Outcome::AcceptedWait {
                            after: telegram_pace(chat_id),
                        }
                    } else {
                        Outcome::Rejected {
                            reason: "telegram reported the message as not sent",
                        }
                    }
                }
                Self::Pushover { .. }
                    if json_field(body, &["status"])
                        .as_ref()
                        .and_then(Value::as_i64)
                        != Some(1) =>
                {
                    Outcome::Rejected {
                        reason: "pushover reported the message as not sent",
                    }
                }
                // A sign-in page or proxy answering 200 in front of the server is not
                // the server taking the message.
                Self::Gotify { .. } if !gotify_acknowledged(body) => Outcome::Rejected {
                    reason: "gotify did not confirm the message",
                },
                Self::Ntfy { topic, .. } if !ntfy_acknowledged(body, topic) => Outcome::Rejected {
                    reason: "ntfy did not confirm the message",
                },
                _ => Outcome::Accepted,
            };
        }
        if status.is_redirection() {
            return Outcome::Rejected {
                reason: "the service answered with a redirect, which is not followed",
            };
        }
        let body = body.unwrap_or_default();
        let code = status.as_u16();
        // Pushover forbids retrying any 4xx response and may temporarily block IPs that
        // repeat failing requests. HTTP 429 means the monthly message quota is exhausted.
        if matches!(self, Self::Pushover { .. }) && status.is_client_error() {
            return match code {
                429 => Outcome::Paused {
                    resume: unix_timestamp(headers, PUSHOVER_LIMIT_RESET_HEADER)
                        .map_or(Resume::After(PUSHOVER_QUOTA_FALLBACK_PAUSE), Resume::At),
                    reason: "pushover monthly message limit reached",
                },
                400 => pushover_bad_request(body),
                401 | 403 => Outcome::Paused {
                    resume: Resume::OnChange,
                    reason: "the service rejected the credentials",
                },
                404 | 410 => Outcome::Rejected {
                    reason: "the destination does not exist",
                },
                413 => Outcome::Rejected {
                    reason: "the notification is too large for the service",
                },
                _ => Outcome::Rejected {
                    reason: "the service rejected the notification",
                },
            };
        }
        if matches!(code, 408 | 425 | 429) || status.is_server_error() {
            let after = retry_after(headers).or_else(|| match self {
                Self::Discord { .. } => json_field(body, &["retry_after"])
                    .as_ref()
                    .and_then(seconds),
                Self::Telegram { .. } => json_field(body, &["parameters", "retry_after"])
                    .as_ref()
                    .and_then(seconds),
                _ => None,
            });
            let reason = match code {
                429 => "the service is rate limiting notifications",
                408 | 425 => "the service timed out",
                _ => "the service is unavailable",
            };
            return Outcome::Retry { after, reason };
        }
        // Discord asks clients not to keep sending to a deleted webhook (404) or
        // invalid token (401); repeated invalid requests risk a temporary IP ban.
        if matches!(self, Self::Discord { .. }) {
            match code {
                401 => {
                    return Outcome::Paused {
                        resume: Resume::OnChange,
                        reason: "discord rejected the webhook token",
                    };
                }
                404 | 410 => {
                    return Outcome::Paused {
                        resume: Resume::OnChange,
                        reason: "the destination does not exist",
                    };
                }
                _ => {}
            }
        }
        let reason = match (self, code) {
            (Self::Discord { .. }, 400)
                if json_field(body, &["code"]).as_ref().and_then(Value::as_i64)
                    == Some(220_001) =>
            {
                "discord forum channels need ?thread_id=<id> on the webhook URL"
            }
            (Self::Slack { .. }, 403) if body.trim_ascii() != b"invalid_token" => {
                "the Slack workspace does not allow this webhook to post"
            }
            (Self::Slack { .. }, 410) => "the Slack channel is archived",
            (Self::Gotify { .. }, 400) => {
                "gotify rejected the message; use an application token, not a client token"
            }
            (Self::Telegram { .. }, 400)
                if json_field(body, &["parameters", "migrate_to_chat_id"])
                    .as_ref()
                    .and_then(Value::as_i64)
                    .is_some() =>
            {
                "the telegram group was upgraded to a supergroup; update the chat ID"
            }
            (Self::Telegram { .. }, 400) => "telegram rejected the chat ID, topic or message",
            (Self::Telegram { .. }, 401 | 404) => "telegram rejected the bot token",
            (Self::Telegram { .. }, 403) => "the telegram bot cannot post to this chat",
            (Self::Ntfy { .. }, 400) => "ntfy rejected the topic or message",
            (Self::Ntfy { token, .. }, 401 | 403) if token.is_empty() => {
                "this ntfy topic needs an access token"
            }
            (_, 401 | 403) => "the service rejected the credentials",
            (_, 404 | 410) => "the destination does not exist",
            (_, 413) => "the notification is too large for the service",
            (_, 400..=499) => "the service rejected the notification",
            _ => "the service gave an unexpected answer",
        };
        Outcome::Rejected { reason }
    }

    /// Validates every field and returns the URL the request goes to.
    pub(super) fn endpoint(&self) -> Result<Url, ValidationError> {
        match self {
            Self::Discord { url } => discord_url(url),
            Self::Slack { url } => slack_url(url),
            Self::Telegram {
                token,
                chat_id,
                topic_id,
            } => {
                let (bot, key) = token
                    .split_once(':')
                    .ok_or(invalid("telegram.token", "must look like <bot id>:<key>"))?;
                if !is_digits(bot, 20) || !is_url_safe(key, 20, 128) {
                    return Err(invalid("telegram.token", "must look like <bot id>:<key>"));
                }
                let numeric = chat_id.strip_prefix('-').unwrap_or(chat_id);
                let username = chat_id.strip_prefix('@').unwrap_or_default();
                let username_ok = (4..=32).contains(&username.len())
                    && username.starts_with(|c: char| c.is_ascii_alphabetic())
                    && username
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !is_digits(numeric, 20) && !username_ok {
                    return Err(invalid(
                        "telegram.chat_id",
                        "must be a numeric chat ID or an @username",
                    ));
                }
                if let Some(id) = *topic_id {
                    if id == 1 {
                        return Err(invalid(
                            "telegram.topic_id",
                            "must be left empty for the General topic",
                        ));
                    }
                    if id <= 0 {
                        return Err(invalid("telegram.topic_id", "must be a positive number"));
                    }
                    if i32::try_from(id).is_err() {
                        return Err(invalid("telegram.topic_id", "is out of range"));
                    }
                }
                Url::parse(&format!("{TELEGRAM_API}/bot{token}/sendMessage"))
                    .map_err(|_| invalid("telegram.token", "must look like <bot id>:<key>"))
            }
            Self::Gotify { url, token } => {
                let url = base_url(url, "gotify.url")?;
                if url
                    .path_segments()
                    .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
                    == Some("message")
                {
                    return Err(invalid("gotify.url", "must not end with /message"));
                }
                header_token(token, "gotify.token", true)?;
                Ok(join(url, "message"))
            }
            Self::Ntfy { url, topic, token } => {
                let url = base_url(url, "ntfy.url")?;
                if !is_url_safe(topic, 1, 64) {
                    return Err(invalid(
                        "ntfy.topic",
                        "must be 1 to 64 letters, digits, '-' or '_'",
                    ));
                }
                if NTFY_RESERVED_TOPICS.contains(&topic.as_str()) {
                    return Err(invalid("ntfy.topic", "is reserved by ntfy"));
                }
                header_token(token, "ntfy.token", false)?;
                Ok(join(url, ""))
            }
            Self::Pushover { token, user_key } => {
                if !is_alphanumeric(token, 30) {
                    return Err(invalid("pushover.token", "must be 30 letters and digits"));
                }
                if !is_alphanumeric(user_key, 30) {
                    return Err(invalid(
                        "pushover.user_key",
                        "must be 30 letters and digits",
                    ));
                }
                Url::parse(PUSHOVER_ENDPOINT)
                    .map_err(|_| invalid("pushover", "has a broken endpoint"))
            }
            Self::Webhook { url, secret } => {
                let url = http_url(url, "webhook.url")?;
                if secret.len() > MAX_TOKEN_BYTES {
                    return Err(invalid("webhook.secret", "is too long"));
                }
                Ok(url)
            }
        }
    }
}

/// Signs a webhook delivery: lowercase hex HMAC-SHA256 of `timestamp.body`.
pub fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        // Writing to a String never fails.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn check_message(message: &Message<'_>) -> Result<jiff::Timestamp, ValidationError> {
    if message.title.trim().is_empty() {
        return Err(invalid("message.title", "is required"));
    }
    if message.id.is_empty()
        || message.id.len() > MAX_ID_BYTES
        || !message.id.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(invalid(
            "message.id",
            "must be 1 to 128 visible ASCII characters",
        ));
    }
    if !is_rfc3339_utc(message.timestamp) {
        return Err(invalid(
            "message.timestamp",
            "must be an RFC 3339 UTC timestamp",
        ));
    }
    message
        .timestamp
        .parse::<jiff::Timestamp>()
        .map_err(|_| invalid("message.timestamp", "must be an RFC 3339 UTC timestamp"))
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction]Z`, the RFC 3339 form with seconds that
/// receivers expect. The parser checks the ranges; this checks the shape, since
/// the parser also accepts ISO 8601 forms RFC 3339 does not (no seconds, `,`).
fn is_rfc3339_utc(value: &str) -> bool {
    let Some((head, tail)) = value.as_bytes().split_first_chunk::<19>() else {
        return false;
    };
    let head_ok = head.iter().zip(b"0000-00-00T00:00:00").all(|(&c, &shape)| {
        if shape == b'0' {
            c.is_ascii_digit()
        } else {
            c == shape
        }
    });
    head_ok
        && match tail {
            [b'Z'] => true,
            [b'.', fraction @ .., b'Z'] => {
                !fraction.is_empty() && fraction.iter().all(u8::is_ascii_digit)
            }
            _ => false,
        }
}

/// Parses a URL with no credentials, no fragment and a bounded length.
fn parse_url(raw: &str, field: &'static str) -> Result<Url, ValidationError> {
    if raw.len() > MAX_URL_BYTES {
        return Err(invalid(field, "is too long"));
    }
    let url = Url::parse(raw.trim()).map_err(|_| invalid(field, "is not a valid URL"))?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(invalid(field, "must have a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(field, "must not contain a username or password"));
    }
    if url.fragment().is_some() {
        return Err(invalid(field, "must not contain a '#' fragment"));
    }
    Ok(url)
}

/// A credential-bearing service URL: HTTPS on the default port of a known host.
fn service_url(raw: &str, field: &'static str, hosts: &[&str]) -> Result<Url, ValidationError> {
    let url = parse_url(raw, field)?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.host_str().is_some_and(|host| hosts.contains(&host))
    {
        return Err(invalid(
            field,
            "must be a webhook URL copied from the service",
        ));
    }
    Ok(url)
}

/// A self-hosted URL: `http` or `https` on any host.
fn http_url(raw: &str, field: &'static str) -> Result<Url, ValidationError> {
    let url = parse_url(raw, field)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid(field, "must start with http:// or https://"));
    }
    Ok(url)
}

/// A self-hosted server base URL, which takes no query.
fn base_url(raw: &str, field: &'static str) -> Result<Url, ValidationError> {
    let url = http_url(raw, field)?;
    if url.query().is_some() {
        return Err(invalid(field, "must not contain a '?' query"));
    }
    Ok(url)
}

/// Appends one path segment (or a trailing `/` when `segment` is empty).
fn join(mut url: Url, segment: &str) -> Url {
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.pop_if_empty().push(segment);
    }
    url
}

fn discord_url(raw: &str) -> Result<Url, ValidationError> {
    const FIELD: &str = "discord.url";
    let url = service_url(raw, FIELD, &DISCORD_HOSTS)?;
    let mut segments: Vec<&str> = url.path_segments().into_iter().flatten().collect();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let Some((id, token)) = (match segments.as_slice() {
        ["api", "webhooks", id, token] if is_digits(id, 24) && is_url_safe(token, 1, 128) => {
            Some((*id, *token))
        }
        ["api", version, "webhooks", id, token]
            if version.strip_prefix('v').is_some_and(|v| is_digits(v, 3))
                && is_digits(id, 24)
                && is_url_safe(token, 1, 128) =>
        {
            Some((*id, *token))
        }
        _ => None,
    }) else {
        return Err(invalid(
            FIELD,
            "must be a webhook URL copied from the service",
        ));
    };
    let mut thread_id = None;
    for (key, value) in url.query_pairs() {
        if key != "thread_id" || !is_digits(&value, 24) || thread_id.is_some() {
            return Err(invalid(FIELD, "may only carry a thread_id query"));
        }
        thread_id = Some(value.into_owned());
    }
    let mut endpoint = Url::parse(&format!("{DISCORD_API_V10}/{id}/{token}"))
        .map_err(|_| invalid(FIELD, "must be a webhook URL copied from the service"))?;
    {
        let mut query = endpoint.query_pairs_mut();
        if let Some(thread_id) = thread_id {
            query.append_pair("thread_id", &thread_id);
        }
        query.append_pair("wait", "true");
    }
    Ok(endpoint)
}

fn slack_url(raw: &str) -> Result<Url, ValidationError> {
    const FIELD: &str = "slack.url";
    let url = service_url(raw, FIELD, &[SLACK_HOST])?;
    let shape_ok = matches!(
        url.path_segments().into_iter().flatten().collect::<Vec<_>>().as_slice(),
        ["services", team, bot, token]
            if [team, bot, token].iter().all(|part| is_alphanumeric_any(part, 1, 64))
    );
    if !shape_ok || url.query().is_some() {
        return Err(invalid(
            FIELD,
            "must be a webhook URL copied from the service",
        ));
    }
    Ok(url)
}

fn header_token(token: &str, field: &'static str, required: bool) -> Result<(), ValidationError> {
    if token.is_empty() {
        return if required {
            Err(invalid(field, "is required"))
        } else {
            Ok(())
        };
    }
    if token.len() > MAX_TOKEN_BYTES || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid(field, "must be visible ASCII without spaces"));
    }
    Ok(())
}

fn header(value: &str, field: &'static str) -> Result<HeaderValue, ValidationError> {
    HeaderValue::from_str(value).map_err(|_| invalid(field, "cannot be sent as an HTTP header"))
}

fn secret_header(value: &str, field: &'static str) -> Result<HeaderValue, ValidationError> {
    let mut value = header(value, field)?;
    value.set_sensitive(true);
    Ok(value)
}

fn is_digits(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

fn is_alphanumeric(value: &str, len: usize) -> bool {
    is_alphanumeric_any(value, len, len)
}

fn is_alphanumeric_any(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Letters, digits, `-` and `_`: safe in a URL path without encoding.
fn is_url_safe(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Cuts `text` to at most `max_bytes` UTF-8 bytes on a character boundary,
/// ending in `…` when cut. A byte limit is never looser than a service's
/// character or UTF-16 limit of the same number.
pub(super) fn clip(text: &str, max_bytes: usize) -> Cow<'_, str> {
    if text.len() <= max_bytes {
        return Cow::Borrowed(text);
    }
    let end = text.floor_char_boundary(max_bytes.saturating_sub(ELLIPSIS.len()));
    Cow::Owned(format!("{}{ELLIPSIS}", &text[..end]))
}

/// Encodes an ntfy JSON publish body within both ntfy's 4,096-byte message limit
/// (so it never converts to an attachment) and its 8,192-byte JSON body limit
/// after escaping.
fn ntfy_body(topic: &str, title: &str, body: &str, severity: Severity) -> Vec<u8> {
    let encode = |text: &str| {
        json!({
            "topic": topic,
            "title": title,
            "message": text,
            "priority": severity.ntfy_priority(),
            "tags": [severity.ntfy_tag()],
        })
        .to_string()
        .into_bytes()
    };
    let full = encode(&clip(body, NTFY_MAX_MESSAGE_BYTES));
    if full.len() <= NTFY_MAX_JSON_BYTES {
        return full;
    }
    let mut lo = 0;
    let mut hi = body.len().min(NTFY_MAX_MESSAGE_BYTES).saturating_sub(1);
    let mut best = encode(&clip(body, 0));
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate = encode(&clip(body, mid));
        if candidate.len() <= NTFY_MAX_JSON_BYTES {
            best = candidate;
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    best
}

/// Keep punctuation in user-supplied names literal in embed descriptions.
fn escape_discord(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']' | '#' | '>' | '<'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Slack's control characters. Markdown marks like `*` stay as typed.
fn escape_slack(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The four entities Telegram's HTML parse mode understands.
fn escape_html(text: &str) -> String {
    escape_slack(text).replace('"', "&quot;")
}

/// `application/x-www-form-urlencoded` with every non-alphanumeric byte encoded.
fn form(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (key, value) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        // Writing to a String never fails.
        let _ = write!(
            out,
            "{key}={}",
            utf8_percent_encode(value, NON_ALPHANUMERIC)
        );
    }
    out
}

fn json_field(body: &[u8], path: &[&str]) -> Option<Value> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    for key in path {
        value = value.get_mut(*key)?.take();
    }
    Some(value)
}

/// Discord answers an execute-webhook call made with `wait=true` with the
/// created message object, whose `id` is a snowflake string.
fn discord_acknowledged(body: &[u8]) -> bool {
    json_field(body, &["id"])
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

/// Pushover names invalid parameters in its 400 response. Only an explicit
/// application token rejection should stop sends to other users of the app.
fn pushover_bad_request(body: &[u8]) -> Outcome {
    let local = Outcome::Paused {
        resume: Resume::OnChange,
        reason: "pushover rejected the application token or user key",
    };
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return local;
    };
    let errors = fields.get("errors").and_then(Value::as_array);
    if fields
        .get("token")
        .and_then(Value::as_str)
        .is_some_and(|value| value.eq_ignore_ascii_case("invalid"))
        || errors.is_some_and(|errors| {
            errors.iter().filter_map(Value::as_str).any(|error| {
                let text = error.to_ascii_lowercase();
                text.contains("application token is invalid")
                    || text.starts_with("token is invalid")
            })
        })
    {
        return Outcome::Paused {
            resume: Resume::OnApplicationChange,
            reason: "pushover rejected the application token",
        };
    }
    // An unreadable or ambiguous refusal stays local to the token/user pair.
    let Some(errors) = errors else { return local };
    if fields.contains_key("user")
        || fields.contains_key("token")
        || errors.is_empty()
        || errors.iter().any(|e| {
            e.as_str().is_none_or(|text| {
                let text = text.to_ascii_lowercase();
                text.contains("token") || text.contains("user")
            })
        })
    {
        return local;
    }
    Outcome::Rejected {
        reason: "pushover rejected the notification",
    }
}

/// Gotify answers `POST /message` with the stored message. Its API spec
/// (`docs/spec.json`, `Message`) requires `id`, `appid`, `message` and `date`;
/// `title`, `priority` and `extras` are optional.
fn gotify_acknowledged(body: &[u8]) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let integer = |key: &str| fields.get(key).is_some_and(|v| v.is_i64() || v.is_u64());
    let string = |key: &str| fields.get(key).is_some_and(Value::is_string);
    integer("id") && integer("appid") && string("message") && string("date")
}

/// ntfy answers a publish with the stored message (`Message.ForJSON` in its server):
/// a non-empty `id`, `event` `"message"` and the `topic` it was published to.
/// `poll_request` events only answer `UnifiedPush` poll publishes, which are never sent.
fn ntfy_acknowledged(body: &[u8], topic: &str) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let text = |key: &str| fields.get(key).and_then(Value::as_str);
    text("id").is_some_and(|id| !id.is_empty())
        && text("event") == Some("message")
        && text("topic") == Some(topic)
}

fn seconds(value: &Value) -> Option<Duration> {
    Duration::try_from_secs_f64(value.as_f64()?).ok()
}

/// `Retry-After` in either form RFC 9110 allows: delta-seconds, or an HTTP-date in
/// any of its three formats (IMF-fixdate, RFC 850, asctime), measured from the
/// current time. A date in the past means retry now.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    header_seconds(headers, RETRY_AFTER).or_else(|| {
        let date = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
        let at = httpdate::parse_http_date(date).ok()?;
        Some(at.duration_since(SystemTime::now()).unwrap_or_default())
    })
}

/// Pacing delay between messages to one Telegram chat: 1 s for a private chat,
/// 3 s for a group or channel (20 messages per minute).
fn telegram_pace(chat_id: &str) -> Duration {
    if chat_id.starts_with('-') || chat_id.starts_with('@') {
        TELEGRAM_GROUP_PACE
    } else {
        TELEGRAM_CHAT_PACE
    }
}

/// Pacing delay from Discord's rate-limit headers when the bucket is empty.
fn discord_pace(headers: &HeaderMap) -> Option<Duration> {
    let remaining = headers
        .get("x-ratelimit-remaining")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    if remaining != 0 {
        return None;
    }
    header_seconds(headers, "x-ratelimit-reset-after").filter(|delay| !delay.is_zero())
}

fn header_seconds(headers: &HeaderMap, name: impl AsHeaderName) -> Option<Duration> {
    let value = headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()?;
    Duration::try_from_secs_f64(value).ok()
}

fn unix_timestamp(headers: &HeaderMap, name: &str) -> Option<jiff::Timestamp> {
    let secs = headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()?;
    (secs > 0)
        .then(|| jiff::Timestamp::from_second(secs).ok())
        .flatten()
}
