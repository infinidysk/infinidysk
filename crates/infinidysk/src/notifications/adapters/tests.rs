use super::*;

const DISCORD_URL: &str = "https://discord.com/api/webhooks/123456789012345678/abc-DEF_ghi";
const SLACK_URL: &str = "https://hooks.slack.com/services/T0000/B0000/XXXXXXXXXXXXXXXX";
const TELEGRAM_TOKEN: &str = "123456:ABCdefGHIjklMNOpqrSTUvwxYZ0123456789";
const PUSHOVER_TOKEN: &str = "azGDORePK8gMaC0QOYAMyEEuzJnyUi";
const PUSHOVER_USER: &str = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG";
const BODY: &[u8] = br#"{"event":"test","n":1}"#;

fn message(severity: Severity) -> Message<'static> {
    Message {
        title: "Repair <done> & \"ok\"",
        body: "Line one\nLine two",
        severity,
        id: "01J0000000000000000000TEST",
        timestamp: "2026-01-02T03:04:05Z",
        webhook_body: BODY,
    }
}

fn discord() -> Destination {
    Destination::Discord {
        url: DISCORD_URL.into(),
    }
}

fn telegram(topic_id: Option<i64>) -> Destination {
    Destination::Telegram {
        token: TELEGRAM_TOKEN.into(),
        chat_id: "-1001234567890".into(),
        topic_id,
    }
}

fn gotify() -> Destination {
    Destination::Gotify {
        url: "http://gotify.lan:8080/push".into(),
        token: "AbC.def-123".into(),
    }
}

fn pushover() -> Destination {
    Destination::Pushover {
        token: PUSHOVER_TOKEN.into(),
        user_key: PUSHOVER_USER.into(),
    }
}

fn webhook(secret: &str) -> Destination {
    Destination::Webhook {
        url: "http://192.0.2.10:8080/hook?source=infinidysk".into(),
        secret: secret.into(),
    }
}

fn prepared(destination: &Destination, severity: Severity) -> Request {
    destination
        .prepare(&message(severity))
        .expect("fixture destination is valid")
}

fn body_bytes(request: &Request) -> &[u8] {
    request
        .body()
        .and_then(Body::as_bytes)
        .expect("adapters always set a byte body")
}

fn body_json(request: &Request) -> Value {
    serde_json::from_slice(body_bytes(request)).expect("adapter body is JSON")
}

fn header_str<'a>(request: &'a Request, name: &str) -> &'a str {
    request.headers()[name].to_str().expect("header is ASCII")
}

fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(*name, HeaderValue::from_static(value));
    }
    map
}

#[test]
fn discord_posts_a_colored_embed_without_mentions() {
    let request = prepared(&discord(), Severity::Error);
    assert_eq!(request.method(), Method::POST);
    assert_eq!(
        request.url().as_str(),
        "https://discord.com/api/v10/webhooks/123456789012345678/abc-DEF_ghi?wait=true"
    );
    assert_eq!(header_str(&request, "content-type"), "application/json");
    assert_eq!(
        header_str(&request, "user-agent"),
        format!(
            "DiscordBot (https://github.com/infinidysk/infinidysk, {v}) infinidysk/{v}",
            v = crate::update::VERSION,
        )
    );
    assert_eq!(
        body_json(&request),
        json!({
            "embeds": [{
                "title": "Repair <done> & \"ok\"",
                "description": "Line one\nLine two",
                "color": 0xEF_4444,
                "timestamp": "2026-01-02T03:04:05.000Z",
            }],
            "allowed_mentions": { "parse": [] },
        })
    );

    // Sub-millisecond timestamps are truncated to milliseconds for Discord
    // embeds without changing the generic webhook timestamp.
    let mut nanos = message(Severity::Info);
    nanos.timestamp = "2026-01-02T03:04:05.123456789Z";
    let discord_req = discord()
        .prepare(&nanos)
        .expect("nanosecond timestamp is valid");
    assert_eq!(
        body_json(&discord_req)["embeds"][0]["timestamp"],
        "2026-01-02T03:04:05.123Z"
    );
    let webhook_req = webhook("")
        .prepare(&nanos)
        .expect("nanosecond timestamp is valid");
    assert_eq!(
        header_str(&webhook_req, WEBHOOK_TIMESTAMP_HEADER),
        "2026-01-02T03:04:05.123456789Z"
    );

    // Every accepted Discord host, version and trailing slash normalizes to
    // canonical API v10 on discord.com while preserving thread_id.
    for input in [
        "https://discord.com/api/webhooks/1/tok?thread_id=42",
        "https://ptb.discord.com/api/webhooks/1/tok?thread_id=42",
        "https://canary.discord.com/api/v9/webhooks/1/tok?thread_id=42",
        "https://discordapp.com/api/v10/webhooks/1/tok/?thread_id=42",
        "https://discord.com/api/v5/webhooks/1/tok/?thread_id=42",
    ] {
        let dest = Destination::Discord { url: input.into() };
        assert_eq!(
            prepared(&dest, Severity::Info).url().as_str(),
            "https://discord.com/api/v10/webhooks/1/tok?thread_id=42&wait=true",
            "{input}"
        );
    }
}

#[test]
fn slack_escapes_control_characters() {
    let request = prepared(
        &Destination::Slack {
            url: SLACK_URL.into(),
        },
        Severity::Warning,
    );
    assert_eq!(request.url().as_str(), SLACK_URL);
    assert_eq!(
        body_json(&request),
        json!({
            "text": ":warning: Repair &lt;done&gt; &amp; \"ok\"\nLine one\nLine two",
            "mrkdwn": false,
            "unfurl_links": false,
            "unfurl_media": false,
        })
    );
}

#[test]
fn telegram_sends_escaped_html_to_the_bot_endpoint() {
    let request = prepared(&telegram(Some(7)), Severity::Success);
    assert_eq!(
        request.url().as_str(),
        format!("https://api.telegram.org/bot{TELEGRAM_TOKEN}/sendMessage")
    );
    assert_eq!(
        body_json(&request),
        json!({
            "chat_id": "-1001234567890",
            "text": "✅ <b>Repair &lt;done&gt; &amp; &quot;ok&quot;</b>\nLine one\nLine two",
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
            "message_thread_id": 7,
        })
    );
    let no_topic = body_json(&prepared(&telegram(None), Severity::Info));
    assert!(no_topic.get("message_thread_id").is_none());
}

#[test]
fn gotify_posts_to_the_message_path_with_a_sensitive_key() {
    let request = prepared(&gotify(), Severity::Error);
    assert_eq!(
        request.url().as_str(),
        "http://gotify.lan:8080/push/message"
    );
    let key = &request.headers()["x-gotify-key"];
    assert_eq!(key, "AbC.def-123");
    assert!(key.is_sensitive());
    assert_eq!(
        body_json(&request),
        json!({
            "title": "Repair <done> & \"ok\"",
            "message": "Line one\nLine two",
            "priority": 8,
            "extras": { "client::display": { "contentType": "text/plain" } },
        })
    );

    // Gotify requires message text, so a notice without details sends its title.
    let mut no_details = message(Severity::Info);
    no_details.body = " \n";
    let request = gotify()
        .prepare(&no_details)
        .expect("fixture destination is valid");
    assert_eq!(
        body_json(&request),
        json!({
            "message": "Repair <done> & \"ok\"",
            "priority": 4,
            "extras": { "client::display": { "contentType": "text/plain" } },
        })
    );
}

#[test]
fn ntfy_publishes_json_to_the_base_url_with_the_topic_in_the_body() {
    let destination = Destination::Ntfy {
        url: "https://ntfy.example.com/sub".into(),
        topic: "private_topic-1".into(),
        token: "tk_secret".into(),
    };
    let request = prepared(&destination, Severity::Warning);
    assert_eq!(request.url().as_str(), "https://ntfy.example.com/sub/");
    let auth = &request.headers()["authorization"];
    assert_eq!(auth, "Bearer tk_secret");
    assert!(auth.is_sensitive());
    assert_eq!(
        body_json(&request),
        json!({
            "topic": "private_topic-1",
            "title": "Repair <done> & \"ok\"",
            "message": "Line one\nLine two",
            "priority": 4,
            "tags": ["warning"],
        })
    );

    let anonymous = Destination::Ntfy {
        url: "https://ntfy.sh".into(),
        topic: "t".into(),
        token: String::new(),
    };
    let request = prepared(&anonymous, Severity::Info);
    assert_eq!(request.url().as_str(), "https://ntfy.sh/");
    assert!(!request.headers().contains_key("authorization"));

    // Heavy JSON escaping (quotes or control characters) still fits within ntfy's
    // 8,192-byte JSON request limit and 4,096-byte message limit.
    let max_topic = Destination::Ntfy {
        url: "https://ntfy.sh".into(),
        topic: "a".repeat(64),
        token: String::new(),
    };
    let long_title = "t".repeat(250);
    // Each `"` escapes to 2 bytes and each U+0001 to 6, so the longest prefix
    // that fits the JSON limit keeps 3,898 and 1,299 of them.
    for (dense, kept) in [
        ("\"".repeat(4000), "\"".repeat(3898)),
        ("\x01".repeat(4000), "\x01".repeat(1299)),
    ] {
        let mut msg = message(Severity::Info);
        msg.title = &long_title;
        msg.body = &dense;
        let request = max_topic
            .prepare(&msg)
            .expect("fixture destination is valid");
        assert!(body_bytes(&request).len() <= NTFY_MAX_JSON_BYTES);
        let parsed = body_json(&request);
        let text = parsed["message"].as_str().expect("message is a string");
        assert!(text.len() <= NTFY_MAX_MESSAGE_BYTES);
        assert!(text.ends_with(ELLIPSIS));
        assert_eq!(text, format!("{kept}{ELLIPSIS}"));
    }

    // ntfy shows "triggered" for an empty message, so a notice without details
    // sends its title as the message.
    let mut no_details = message(Severity::Info);
    no_details.body = "";
    let parsed = body_json(
        &anonymous
            .prepare(&no_details)
            .expect("fixture destination is valid"),
    );
    assert_eq!(parsed["title"], "");
    assert_eq!(parsed["message"], "Repair <done> & \"ok\"");
}

#[test]
fn pushover_posts_a_form_with_error_priority() {
    let request = prepared(&pushover(), Severity::Error);
    assert_eq!(
        request.url().as_str(),
        "https://api.pushover.net/1/messages.json"
    );
    assert_eq!(
        header_str(&request, "content-type"),
        "application/x-www-form-urlencoded"
    );
    assert_eq!(
        std::str::from_utf8(body_bytes(&request)).expect("form is ASCII"),
        format!(
            "token={PUSHOVER_TOKEN}&user={PUSHOVER_USER}\
             &title=Repair%20%3Cdone%3E%20%26%20%22ok%22\
             &message=Line%20one%0ALine%20two&priority=1"
        )
    );
    let normal = prepared(&pushover(), Severity::Warning);
    assert!(body_bytes(&normal).ends_with(b"&priority=0"));

    // Non-ASCII UTF-8 and form-reserved characters (+, =, %, &) are percent-encoded,
    // and oversized fields are clipped on character boundaries.
    let mut special = message(Severity::Info);
    special.title = "Café + 100% = ok";
    special.body = "Done — ✅ & a+b=c%20";
    let encoded = pushover()
        .prepare(&special)
        .expect("fixture destination is valid");
    assert_eq!(
        std::str::from_utf8(body_bytes(&encoded)).expect("form is ASCII"),
        format!(
            "token={PUSHOVER_TOKEN}&user={PUSHOVER_USER}\
             &title=Caf%C3%A9%20%2B%20100%25%20%3D%20ok\
             &message=Done%20%E2%80%94%20%E2%9C%85%20%26%20a%2Bb%3Dc%2520&priority=0"
        )
    );

    let long_title = "é".repeat(300);
    let long_body = "é".repeat(1200);
    let mut long = message(Severity::Info);
    long.title = &long_title;
    long.body = &long_body;
    let clipped = pushover()
        .prepare(&long)
        .expect("fixture destination is valid");
    let form = std::str::from_utf8(body_bytes(&clipped)).expect("form is ASCII");
    let pairs: std::collections::HashMap<_, _> = form
        .split('&')
        .map(|pair| {
            let (key, value) = pair.split_once('=').expect("key=value pair");
            (
                key,
                percent_encoding::percent_decode_str(value)
                    .decode_utf8()
                    .expect("valid UTF-8")
                    .into_owned(),
            )
        })
        .collect();
    // 123 two-byte characters plus the three-byte ellipsis fill 249 of 250 bytes.
    assert_eq!(pairs["title"], format!("{}{ELLIPSIS}", "é".repeat(123)));
    assert_eq!(pairs["message"], format!("{}{ELLIPSIS}", "é".repeat(510)));

    // Pushover requires message text, so a notice without details sends its title.
    let mut no_details = message(Severity::Info);
    no_details.body = " \n";
    let request = pushover()
        .prepare(&no_details)
        .expect("fixture destination is valid");
    assert_eq!(
        std::str::from_utf8(body_bytes(&request)).expect("form is ASCII"),
        format!(
            "token={PUSHOVER_TOKEN}&user={PUSHOVER_USER}\
             &message=Repair%20%3Cdone%3E%20%26%20%22ok%22&priority=0"
        )
    );

    assert_eq!(pushover().min_retry(), Duration::from_secs(5));
    assert_eq!(discord().min_retry(), Duration::ZERO);
    assert_eq!(webhook("").min_retry(), Duration::ZERO);
}

#[test]
fn webhook_sends_exact_bytes_with_a_known_signature() {
    let request = prepared(&webhook("whsec-test-secret"), Severity::Info);
    assert_eq!(
        request.url().as_str(),
        "http://192.0.2.10:8080/hook?source=infinidysk"
    );
    assert_eq!(body_bytes(&request), BODY);
    assert_eq!(header_str(&request, "content-type"), "application/json");
    assert_eq!(
        header_str(&request, WEBHOOK_ID_HEADER),
        "01J0000000000000000000TEST"
    );
    assert_eq!(
        header_str(&request, WEBHOOK_TIMESTAMP_HEADER),
        "2026-01-02T03:04:05Z"
    );
    // Independent vector from `openssl dgst -sha256 -hmac whsec-test-secret`
    // over `2026-01-02T03:04:05Z.{"event":"test","n":1}`.
    assert_eq!(
        header_str(&request, WEBHOOK_SIGNATURE_HEADER),
        "sha256=cdbe3b080915a5dcc4eb05cc385b244e2f3e2fee0a6680d90a1596fd3b4c7509"
    );

    let unsigned = prepared(&webhook(""), Severity::Info);
    assert!(!unsigned.headers().contains_key(WEBHOOK_SIGNATURE_HEADER));
}

#[test]
fn long_text_is_clipped_on_a_character_boundary() {
    let long = "é".repeat(5000);
    let expected = format!("{}{ELLIPSIS}", "é".repeat(1998));
    assert_eq!(clip(&long, 4000), expected);
    assert_eq!(clip("short", 10), "short");

    let mut msg = message(Severity::Info);
    msg.body = &long;
    let body = body_json(
        &discord()
            .prepare(&msg)
            .expect("fixture destination is valid"),
    );
    let description = body["embeds"][0]["description"]
        .as_str()
        .expect("description is a string");
    assert_eq!(description, expected);
}

#[test]
fn debug_and_errors_never_show_secrets() {
    for destination in [
        discord(),
        telegram(Some(3)),
        pushover(),
        webhook("whsec-test-secret"),
    ] {
        let debug = format!("{destination:?}");
        assert!(debug.starts_with("Destination { kind: "), "{debug}");
        for secret in [
            "abc-DEF",
            "ABCdef",
            "-100123",
            PUSHOVER_TOKEN,
            "whsec",
            "192.0.2.10",
        ] {
            assert!(!debug.contains(secret), "{debug}");
        }
    }
    let error = Destination::Slack {
        url: "https://evil.example/services/T/B/secret-token".into(),
    }
    .validate()
    .expect_err("foreign host");
    assert_eq!(
        error.to_string(),
        "slack.url must be a webhook URL copied from the service"
    );
}

#[test]
fn serde_uses_a_snake_case_kind_tag_and_optional_secrets() {
    let ntfy: Destination =
        serde_json::from_value(json!({ "kind": "ntfy", "url": "https://ntfy.sh", "topic": "t" }))
            .expect("valid ntfy");
    assert_eq!(
        ntfy,
        Destination::Ntfy {
            url: "https://ntfy.sh".into(),
            topic: "t".into(),
            token: String::new(),
        }
    );
    let hook: Destination =
        serde_json::from_value(json!({ "kind": "webhook", "url": "https://x" }))
            .expect("valid hook");
    assert_eq!(
        serde_json::to_value(&hook).expect("serializes")["secret"],
        ""
    );
    let tg = serde_json::to_value(telegram(None)).expect("serializes");
    assert_eq!(tg["kind"], "telegram");
    assert_eq!(
        serde_json::to_value(Severity::Warning).expect("serializes"),
        "warning"
    );
}

#[test]
fn validation_rejects_unsafe_or_malformed_destinations() {
    let cases = [
        (
            Destination::Discord {
                url: DISCORD_URL.replace("https", "http"),
            },
            "discord.url",
        ),
        (
            Destination::Discord {
                url: DISCORD_URL.replace("discord.com", "discord.com.evil.example"),
            },
            "discord.url",
        ),
        (
            Destination::Discord {
                url: format!("{DISCORD_URL}?wait=false"),
            },
            "discord.url",
        ),
        (
            Destination::Discord {
                url: "https://discord.com:8443/api/webhooks/1/t".into(),
            },
            "discord.url",
        ),
        (
            Destination::Discord {
                url: "https://discord.com/api/channels/1/t".into(),
            },
            "discord.url",
        ),
        (
            Destination::Slack {
                url: SLACK_URL.replace("hooks.slack.com", "slack.example"),
            },
            "slack.url",
        ),
        (
            Destination::Slack {
                url: "https://hooks.slack.com/workflows/T/A/1/x".into(),
            },
            "slack.url",
        ),
        (
            Destination::Slack {
                url: "https://hooks.slack.com/triggers/T0000/123456/abcdef".into(),
            },
            "slack.url",
        ),
        (
            Destination::Telegram {
                token: "abc".into(),
                chat_id: "1".into(),
                topic_id: None,
            },
            "telegram.token",
        ),
        (
            Destination::Telegram {
                token: "1:abc/../x".into(),
                chat_id: "1".into(),
                topic_id: None,
            },
            "telegram.token",
        ),
        (
            Destination::Telegram {
                token: TELEGRAM_TOKEN.into(),
                chat_id: "chat".into(),
                topic_id: None,
            },
            "telegram.chat_id",
        ),
        (
            Destination::Telegram {
                token: TELEGRAM_TOKEN.into(),
                chat_id: "@abc".into(),
                topic_id: None,
            },
            "telegram.chat_id",
        ),
        (
            Destination::Telegram {
                token: TELEGRAM_TOKEN.into(),
                chat_id: "@channel_name".into(),
                topic_id: Some(0),
            },
            "telegram.topic_id",
        ),
        (telegram(Some(1)), "telegram.topic_id"),
        (telegram(Some(i64::from(i32::MAX) + 1)), "telegram.topic_id"),
        (
            Destination::Gotify {
                url: "ftp://gotify.lan".into(),
                token: "t".into(),
            },
            "gotify.url",
        ),
        (
            Destination::Gotify {
                url: "https://gotify.lan".into(),
                token: String::new(),
            },
            "gotify.token",
        ),
        (
            Destination::Gotify {
                url: "https://user:pw@gotify.lan".into(),
                token: "t".into(),
            },
            "gotify.url",
        ),
        (
            Destination::Gotify {
                url: "https://gotify.lan/message".into(),
                token: "t".into(),
            },
            "gotify.url",
        ),
        (
            Destination::Gotify {
                url: "https://gotify.lan/push/message/".into(),
                token: "t".into(),
            },
            "gotify.url",
        ),
        (
            Destination::Ntfy {
                url: "https://ntfy.sh/?x=1".into(),
                topic: "t".into(),
                token: String::new(),
            },
            "ntfy.url",
        ),
        (
            Destination::Ntfy {
                url: "https://ntfy.sh".into(),
                topic: "a/b".into(),
                token: String::new(),
            },
            "ntfy.topic",
        ),
        (
            Destination::Ntfy {
                url: "https://ntfy.sh".into(),
                topic: "app".into(),
                token: String::new(),
            },
            "ntfy.topic",
        ),
        (
            Destination::Ntfy {
                url: "https://ntfy.sh".into(),
                topic: "t".into(),
                token: "a b".into(),
            },
            "ntfy.token",
        ),
        (
            Destination::Pushover {
                token: "short".into(),
                user_key: PUSHOVER_USER.into(),
            },
            "pushover.token",
        ),
        (
            Destination::Pushover {
                token: PUSHOVER_TOKEN.into(),
                user_key: "u".into(),
            },
            "pushover.user_key",
        ),
        (
            Destination::Webhook {
                url: "https://x/#frag".into(),
                secret: String::new(),
            },
            "webhook.url",
        ),
        (
            Destination::Webhook {
                url: "not a url".into(),
                secret: String::new(),
            },
            "webhook.url",
        ),
    ];
    for (destination, field) in cases {
        let error = destination.validate().expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
    for reserved in NTFY_RESERVED_TOPICS {
        let error = Destination::Ntfy {
            url: "https://ntfy.sh".into(),
            topic: reserved.into(),
            token: String::new(),
        }
        .validate()
        .expect_err(reserved);
        assert_eq!(error.field, "ntfy.topic", "{error}");
        assert_eq!(error.problem, "is reserved by ntfy", "{error}");
    }

    assert_eq!(
        telegram(Some(1))
            .validate()
            .expect_err("General topic must be left empty")
            .to_string(),
        "telegram.topic_id must be left empty for the General topic"
    );

    for valid in [
        discord(),
        Destination::Discord {
            url: "https://ptb.discord.com/api/webhooks/1/t?thread_id=9".into(),
        },
        Destination::Slack {
            url: SLACK_URL.into(),
        },
        telegram(Some(2)),
        telegram(Some(i64::from(i32::MAX))),
        Destination::Telegram {
            token: TELEGRAM_TOKEN.into(),
            chat_id: "123456".into(),
            topic_id: None,
        },
        Destination::Telegram {
            token: TELEGRAM_TOKEN.into(),
            chat_id: "-123456".into(),
            topic_id: None,
        },
        Destination::Telegram {
            token: TELEGRAM_TOKEN.into(),
            chat_id: "@news".into(),
            topic_id: None,
        },
        Destination::Telegram {
            token: TELEGRAM_TOKEN.into(),
            chat_id: "@channel_name".into(),
            topic_id: None,
        },
        gotify(),
        Destination::Gotify {
            url: "https://gotify.lan/".into(),
            token: "gtfya.AbCdef123_456-789".into(),
        },
        pushover(),
        webhook("s"),
    ] {
        assert_eq!(valid.validate(), Ok(()), "{valid:?}");
    }
}

#[test]
fn prepare_rejects_messages_that_cannot_be_sent_safely() {
    let mut bad_id = message(Severity::Info);
    // Header-safe but not visible ASCII: only the message ID rule rejects it.
    bad_id.id = "two words";
    assert_eq!(
        webhook("").prepare(&bad_id).expect_err("bad id"),
        invalid("message.id", "must be 1 to 128 visible ASCII characters")
    );
    bad_id.id = "id\r\nX-Injected: 1";
    assert_eq!(
        webhook("")
            .prepare(&bad_id)
            .expect_err("header injection")
            .field,
        "message.id"
    );

    let mut blank = message(Severity::Info);
    blank.title = "  ";
    assert_eq!(
        discord().prepare(&blank).expect_err("blank title").field,
        "message.title"
    );

    let mut bad_time = message(Severity::Info);
    bad_time.timestamp = "2026-01-02T03:04:05+01:00";
    assert_eq!(
        discord().prepare(&bad_time).expect_err("offset").field,
        "message.timestamp"
    );
    bad_time.timestamp = "yesterday";
    assert_eq!(
        discord().prepare(&bad_time).expect_err("garbage").field,
        "message.timestamp"
    );
    // ISO 8601 forms the parser accepts but RFC 3339 does not.
    for not_rfc3339 in [
        "2026-01-02T03:04Z",
        "2026-01-02T03:04:05,5Z",
        "2026-01-02T03:04:05.Z",
        "+002026-01-02T03:04:05Z",
        "2026-01-02t03:04:05Z",
    ] {
        bad_time.timestamp = not_rfc3339;
        assert_eq!(
            webhook("").prepare(&bad_time).expect_err(not_rfc3339).field,
            "message.timestamp",
            "{not_rfc3339}"
        );
    }
    // Shape is right but the parser still checks ranges.
    bad_time.timestamp = "2026-13-02T03:04:05Z";
    assert_eq!(
        webhook("").prepare(&bad_time).expect_err("month 13").field,
        "message.timestamp"
    );
    bad_time.timestamp = "2026-01-02T03:04:05.123456789Z";
    assert!(webhook("").prepare(&bad_time).is_ok());
}

#[test]
fn discord_requires_a_created_message_receipt() {
    let none = HeaderMap::new();
    let accepted = discord().interpret(StatusCode::OK, &none, br#"{"id":"1"}"#);
    assert_eq!(accepted, Outcome::Accepted);
    // `wait=true` asks for the created message: only a 200 with a message object
    // is a receipt.
    for (status, body) in [
        (StatusCode::NO_CONTENT, b"".as_slice()),
        (StatusCode::ACCEPTED, b""),
        (StatusCode::ACCEPTED, br#"{"id":"1"}"#),
        (StatusCode::OK, b""),
        (StatusCode::OK, b"<html><body>Sign in</body></html>"),
        (StatusCode::OK, br#"{"id":""}"#),
        (StatusCode::OK, br#"{"id":1}"#),
        (StatusCode::OK, b"{}"),
    ] {
        assert_eq!(
            discord().interpret(status, &none, body),
            Outcome::Unconfirmed {
                after: None,
                reason: "discord did not confirm the message",
            },
            "{status} {}",
            String::from_utf8_lossy(body)
        );
    }
    assert_eq!(
        discord().interpret_unread(StatusCode::ACCEPTED, &none),
        Outcome::Unconfirmed {
            after: None,
            reason: "discord did not confirm the message",
        }
    );
}

#[test]
fn discord_paces_successes_even_without_a_valid_receipt() {
    let exhausted = headers(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-after", "1.5"),
    ]);
    for (status, body) in [
        (StatusCode::OK, b"".as_slice()),
        (StatusCode::OK, b"{"),
        (StatusCode::OK, b"{}"),
        (StatusCode::NO_CONTENT, b""),
    ] {
        assert_eq!(
            discord().interpret(status, &exhausted, body),
            Outcome::Unconfirmed {
                after: Some(Duration::from_millis(1500)),
                reason: "discord did not confirm the message",
            }
        );
    }
    assert_eq!(
        discord().interpret(StatusCode::OK, &exhausted, br#"{"id":"1"}"#),
        Outcome::AcceptedWait {
            after: Duration::from_millis(1500),
        }
    );
    let has_budget = headers(&[
        ("x-ratelimit-remaining", "1"),
        ("x-ratelimit-reset-after", "1.5"),
    ]);
    assert_eq!(
        discord().interpret(StatusCode::OK, &has_budget, br#"{"id":"1"}"#),
        Outcome::Accepted
    );
    let zero_reset = headers(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-after", "0"),
    ]);
    assert_eq!(
        discord().interpret(StatusCode::OK, &zero_reset, br#"{"id":"1"}"#),
        Outcome::Accepted
    );
}

#[test]
fn discord_rejections_distinguish_invalid_credentials_from_thread_errors() {
    let none = HeaderMap::new();
    // Discord 404/401 pause delivery until settings change; forum 220001 explains ?thread_id=.
    assert_eq!(
        discord().interpret(StatusCode::NOT_FOUND, &none, br#"{"code":10015}"#),
        Outcome::Paused {
            resume: Resume::OnChange,
            reason: "the destination does not exist",
        }
    );
    assert_eq!(
        discord().interpret(StatusCode::UNAUTHORIZED, &none, br#"{"code":50027}"#),
        Outcome::Paused {
            resume: Resume::OnChange,
            reason: "discord rejected the webhook token",
        }
    );
    assert_eq!(
        discord().interpret(StatusCode::BAD_REQUEST, &none, br#"{"code":220001}"#),
        Outcome::Rejected {
            reason: "discord forum channels need ?thread_id=<id> on the webhook URL",
        }
    );

    // Discord rate limit: the header wins, the body is the fallback.
    let limited = discord().interpret(
        StatusCode::TOO_MANY_REQUESTS,
        &none,
        br#"{"retry_after":1.5,"global":false}"#,
    );
    assert_eq!(
        limited,
        Outcome::Retry {
            after: Some(Duration::from_millis(1500)),
            reason: "the service is rate limiting notifications",
        }
    );
    let header = headers(&[("retry-after", "3")]);
    assert!(matches!(
        discord().interpret(StatusCode::TOO_MANY_REQUESTS, &header, br#"{"retry_after":1.5}"#),
        Outcome::Retry { after: Some(after), .. } if after == Duration::from_secs(3)
    ));
    assert!(matches!(
        webhook("").interpret(StatusCode::SERVICE_UNAVAILABLE, &header, b""),
        Outcome::Retry { after: Some(after), .. } if after == Duration::from_secs(3)
    ));
    assert!(matches!(
        webhook("").interpret(
            StatusCode::BAD_GATEWAY,
            &headers(&[("retry-after", "-1")]),
            b""
        ),
        Outcome::Retry { after: None, .. }
    ));

    // Telegram reports success and delays in the body, paces bursts, and flags migrated groups.
    assert_eq!(
        telegram(None).interpret(StatusCode::OK, &none, br#"{"ok":true,"result":{}}"#),
        Outcome::AcceptedWait {
            after: TELEGRAM_GROUP_PACE,
        }
    );
    let private_chat = Destination::Telegram {
        token: TELEGRAM_TOKEN.into(),
        chat_id: "123456".into(),
        topic_id: None,
    };
    assert_eq!(
        private_chat.interpret(StatusCode::OK, &none, br#"{"ok":true,"result":{}}"#),
        Outcome::AcceptedWait {
            after: TELEGRAM_CHAT_PACE,
        }
    );
    let public_channel = Destination::Telegram {
        token: TELEGRAM_TOKEN.into(),
        chat_id: "@channel_name".into(),
        topic_id: None,
    };
    assert_eq!(
        public_channel.interpret(StatusCode::OK, &none, br#"{"ok":true,"result":{}}"#),
        Outcome::AcceptedWait {
            after: TELEGRAM_GROUP_PACE,
        }
    );
    assert!(matches!(
        telegram(None).interpret(StatusCode::OK, &none, br#"{"ok":false}"#),
        Outcome::Rejected { .. }
    ));
    assert!(matches!(
        telegram(None).interpret(
            StatusCode::TOO_MANY_REQUESTS,
            &none,
            br#"{"ok":false,"error_code":429,"parameters":{"retry_after":12}}"#
        ),
        Outcome::Retry { after: Some(after), .. } if after == Duration::from_secs(12)
    ));
    assert_eq!(
        telegram(None).interpret(
            StatusCode::BAD_REQUEST,
            &none,
            br#"{"ok":false,"error_code":400,"parameters":{"migrate_to_chat_id":-1009876543210}}"#,
        ),
        Outcome::Rejected {
            reason: "the telegram group was upgraded to a supergroup; update the chat ID",
        }
    );
    assert_eq!(
        telegram(None).interpret(
            StatusCode::BAD_REQUEST,
            &none,
            br#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#,
        ),
        Outcome::Rejected {
            reason: "telegram rejected the chat ID, topic or message",
        }
    );
    assert_eq!(
        telegram(None).interpret(StatusCode::FORBIDDEN, &none, br#"{"ok":false}"#),
        Outcome::Rejected {
            reason: "the telegram bot cannot post to this chat"
        }
    );

    // ntfy distinguishes anonymous auth rejections and bad topics/messages.
    let ntfy_anon = Destination::Ntfy {
        url: "https://ntfy.sh".into(),
        topic: "private_topic-1".into(),
        token: String::new(),
    };
    let ntfy_auth = Destination::Ntfy {
        url: "https://ntfy.sh".into(),
        topic: "private_topic-1".into(),
        token: "tk_secret".into(),
    };
    assert_eq!(
        ntfy_anon.interpret(
            StatusCode::BAD_REQUEST,
            &none,
            br#"{"code":40010,"http":400,"error":"invalid request: topic name is not allowed"}"#
        ),
        Outcome::Rejected {
            reason: "ntfy rejected the topic or message",
        }
    );
    assert_eq!(
        ntfy_anon.interpret(
            StatusCode::FORBIDDEN,
            &none,
            br#"{"code":40301,"http":403}"#
        ),
        Outcome::Rejected {
            reason: "this ntfy topic needs an access token",
        }
    );
    assert_eq!(
        ntfy_anon.interpret(
            StatusCode::UNAUTHORIZED,
            &none,
            br#"{"code":40101,"http":401}"#
        ),
        Outcome::Rejected {
            reason: "this ntfy topic needs an access token",
        }
    );
    assert_eq!(
        ntfy_auth.interpret(
            StatusCode::FORBIDDEN,
            &none,
            br#"{"code":40301,"http":403}"#
        ),
        Outcome::Rejected {
            reason: "the service rejected the credentials",
        }
    );
    assert_eq!(
        ntfy_auth.interpret(
            StatusCode::UNAUTHORIZED,
            &none,
            br#"{"code":40101,"http":401}"#
        ),
        Outcome::Rejected {
            reason: "the service rejected the credentials",
        }
    );

    // Gotify returns 200 with the stored message, 400 when a v3 client token is used
    // without appid, 401/403 on bad credentials, and 5xx on server errors.
    assert_eq!(
        gotify().interpret(
            StatusCode::OK,
            &none,
            br#"{"id":1,"appid":1,"message":"m","title":"t","priority":4,"date":"2026-01-02T03:04:05Z"}"#,
        ),
        Outcome::Accepted
    );
    // Only the required fields of Gotify's `Message` schema are needed.
    assert_eq!(
        gotify().interpret(
            StatusCode::OK,
            &none,
            br#"{"id":25,"appid":5,"message":"m","date":"2018-02-27T19:36:10.5045044+01:00"}"#,
        ),
        Outcome::Accepted
    );
    assert_eq!(
        gotify().interpret(
            StatusCode::BAD_REQUEST,
            &none,
            br#"{"error":"Bad Request","errorCode":400,"errorDescription":"appid is required when not authenticating with an application token"}"#,
        ),
        Outcome::Rejected {
            reason: "gotify rejected the message; use an application token, not a client token",
        }
    );
    assert_eq!(
        gotify().interpret(StatusCode::UNAUTHORIZED, &none, br#"{"errorCode":401}"#),
        Outcome::Rejected {
            reason: "the service rejected the credentials",
        }
    );
    assert_eq!(
        gotify().interpret(StatusCode::FORBIDDEN, &none, br#"{"errorCode":403}"#),
        Outcome::Rejected {
            reason: "the service rejected the credentials",
        }
    );
    assert_eq!(
        gotify().interpret(StatusCode::INTERNAL_SERVER_ERROR, &none, b""),
        Outcome::Retry {
            after: None,
            reason: "the service is unavailable",
        }
    );

    // ntfy answers a publish with the stored message event for the topic.
    assert_eq!(
        ntfy_auth.interpret(
            StatusCode::OK,
            &none,
            br#"{"id":"hwQ2YpKdmg","time":1735689600,"expires":1735732800,"event":"message","topic":"private_topic-1","title":"t","message":"m","priority":5,"tags":["rotating_light"]}"#,
        ),
        Outcome::Accepted
    );
    assert_eq!(
        ntfy_anon.interpret(
            StatusCode::OK,
            &none,
            br#"{"id":"hwQ2YpKdmg","time":1735689600,"event":"message","topic":"private_topic-1"}"#,
        ),
        Outcome::Accepted
    );
    assert_eq!(
        webhook("").interpret(StatusCode::OK, &none, b"<html>sign in</html>"),
        Outcome::Accepted,
        "a generic webhook accepts any 2xx"
    );
}

/// A sign-in page, proxy or empty answer with a 2xx status is not the server taking
/// the message.
#[test]
fn gotify_and_ntfy_need_their_documented_acknowledgement() {
    let none = HeaderMap::new();
    let ntfy = Destination::Ntfy {
        url: "https://ntfy.sh".into(),
        topic: "private_topic-1".into(),
        token: String::new(),
    };
    let unconfirmed: [&[u8]; 6] = [
        b"",
        b"<!doctype html><html><body><form action=\"/login\">Sign in</form></body></html>",
        b"OK",
        b"{}",
        br#"{"status":"ok"}"#,
        br#"[{"id":1}]"#,
    ];
    for body in unconfirmed {
        for status in [StatusCode::OK, StatusCode::NO_CONTENT] {
            assert_eq!(
                gotify().interpret(status, &none, body),
                Outcome::Rejected {
                    reason: "gotify did not confirm the message",
                },
                "{status} {}",
                String::from_utf8_lossy(body)
            );
            assert_eq!(
                ntfy.interpret(status, &none, body),
                Outcome::Rejected {
                    reason: "ntfy did not confirm the message",
                },
                "{status} {}",
                String::from_utf8_lossy(body)
            );
        }
    }

    // Gotify: every required field, with its documented type.
    for partial in [
        br#"{"appid":1,"message":"m","date":"2026-01-02T03:04:05Z"}"#.as_slice(),
        br#"{"id":1,"message":"m","date":"2026-01-02T03:04:05Z"}"#,
        br#"{"id":1,"appid":1,"date":"2026-01-02T03:04:05Z"}"#,
        br#"{"id":1,"appid":1,"message":"m"}"#,
        br#"{"id":"1","appid":1,"message":"m","date":"2026-01-02T03:04:05Z"}"#,
        br#"{"id":1.5,"appid":1,"message":"m","date":"2026-01-02T03:04:05Z"}"#,
        br#"{"id":1,"appid":1,"message":"m","date":null}"#,
    ] {
        assert!(
            matches!(
                gotify().interpret(StatusCode::OK, &none, partial),
                Outcome::Rejected { .. }
            ),
            "{}",
            String::from_utf8_lossy(partial)
        );
    }

    // ntfy: a message event with an id, for the topic it was published to.
    for other in [
        br#"{"time":1735689600,"event":"message","topic":"private_topic-1"}"#.as_slice(),
        br#"{"id":"","time":1735689600,"event":"message","topic":"private_topic-1"}"#,
        br#"{"id":"x","time":1735689600,"topic":"private_topic-1"}"#,
        br#"{"id":"x","time":1735689600,"event":"keepalive","topic":"private_topic-1"}"#,
        br#"{"id":"x","time":1735689600,"event":"poll_request","topic":"private_topic-1"}"#,
        br#"{"id":"x","time":1735689600,"event":"message","topic":"another_topic"}"#,
        br#"{"id":"x","time":1735689600,"event":"message"}"#,
    ] {
        assert!(
            matches!(
                ntfy.interpret(StatusCode::OK, &none, other),
                Outcome::Rejected { .. }
            ),
            "{}",
            String::from_utf8_lossy(other)
        );
    }
}

#[test]
fn pushover_slack_and_redirect_answers_are_classified() {
    let none = HeaderMap::new();
    // Pushover reports success as status 1, never retries 4xx, and pauses on credential or quota errors.
    assert_eq!(
        pushover().interpret(StatusCode::OK, &none, br#"{"status":1,"request":"r"}"#),
        Outcome::Accepted
    );
    assert!(matches!(
        pushover().interpret(StatusCode::OK, &none, br#"{"status":0}"#),
        Outcome::Rejected { .. }
    ));
    assert_eq!(
        pushover().interpret(
            StatusCode::BAD_REQUEST,
            &none,
            br#"{"status":0,"errors":["user key is invalid"]}"#
        ),
        Outcome::Paused {
            resume: Resume::OnChange,
            reason: "pushover rejected the application token or user key",
        }
    );
    // The example error body from Pushover's API documentation.
    let credential = br#"{"user":"invalid","errors":["user identifier is invalid"],"status":0,"request":"5042853c-402d-4a18-abcb-168734a801de"}"#;
    let unreadable: &[u8] = b"";
    for body in [
        credential.as_slice(),
        unreadable,
        br#"{"status":0}"#,
        br#"{"status":0,"token":null,"user":"invalid","errors":["user identifier is invalid"]}"#,
    ] {
        assert_eq!(
            pushover().interpret(StatusCode::BAD_REQUEST, &none, body),
            Outcome::Paused {
                resume: Resume::OnChange,
                reason: "pushover rejected the application token or user key",
            },
            "{}",
            String::from_utf8_lossy(body)
        );
    }
    for body in [
        br#"{"token":"invalid","errors":["application token is invalid"],"status":0}"#.as_slice(),
        br#"{"status":0,"token":"invalid"}"#,
        br#"{"status":0,"errors":["application token is invalid"]}"#,
    ] {
        assert_eq!(
            pushover().interpret(StatusCode::BAD_REQUEST, &none, body),
            Outcome::Paused {
                resume: Resume::OnApplicationChange,
                reason: "pushover rejected the application token",
            }
        );
    }
    // A problem with this notice alone does not pause later notifications.
    assert_eq!(
        pushover().interpret(
            StatusCode::BAD_REQUEST,
            &none,
            br#"{"message":"cannot be blank","errors":["message cannot be blank"],"status":0}"#
        ),
        Outcome::Rejected {
            reason: "pushover rejected the notification",
        }
    );
    assert_eq!(
        pushover().interpret(StatusCode::UNAUTHORIZED, &none, br#"{"status":0}"#),
        Outcome::Paused {
            resume: Resume::OnChange,
            reason: "the service rejected the credentials",
        }
    );
    let quota_headers = headers(&[("retry-after", "30"), ("x-limit-app-reset", "1735689600")]);
    assert_eq!(
        pushover().interpret(
            StatusCode::TOO_MANY_REQUESTS,
            &quota_headers,
            br#"{"status":0,"errors":["application is over its monthly limit"]}"#
        ),
        Outcome::Paused {
            resume: Resume::At(jiff::Timestamp::from_second(1_735_689_600).expect("valid epoch")),
            reason: "pushover monthly message limit reached",
        }
    );
    assert_eq!(
        pushover().interpret(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "30")]),
            br#"{"status":0,"errors":["application is over its monthly limit"]}"#
        ),
        Outcome::Paused {
            resume: Resume::After(PUSHOVER_QUOTA_FALLBACK_PAUSE),
            reason: "pushover monthly message limit reached",
        }
    );
    assert_eq!(
        pushover().interpret(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("x-limit-app-reset", "not-a-timestamp")]),
            br#"{"status":0}"#
        ),
        Outcome::Paused {
            resume: Resume::After(PUSHOVER_QUOTA_FALLBACK_PAUSE),
            reason: "pushover monthly message limit reached",
        }
    );
    assert_eq!(
        pushover().interpret(StatusCode::REQUEST_TIMEOUT, &none, b""),
        Outcome::Rejected {
            reason: "the service rejected the notification",
        }
    );
    assert_eq!(
        pushover().interpret(StatusCode::TOO_EARLY, &none, b""),
        Outcome::Rejected {
            reason: "the service rejected the notification",
        }
    );
    assert_eq!(
        pushover().interpret(StatusCode::INTERNAL_SERVER_ERROR, &none, b""),
        Outcome::Retry {
            after: None,
            reason: "the service is unavailable",
        }
    );
    assert_eq!(
        pushover().interpret(
            StatusCode::SERVICE_UNAVAILABLE,
            &headers(&[("retry-after", "30")]),
            b""
        ),
        Outcome::Retry {
            after: Some(Duration::from_secs(30)),
            reason: "the service is unavailable",
        }
    );

    // Redirects are never followed; other client errors are permanent.
    let location = headers(&[("location", "https://elsewhere.example/")]);
    assert_eq!(
        webhook("").interpret(StatusCode::TEMPORARY_REDIRECT, &location, b""),
        Outcome::Rejected {
            reason: "the service answered with a redirect, which is not followed",
        }
    );
    let slack = Destination::Slack {
        url: SLACK_URL.into(),
    };
    assert_eq!(
        slack.interpret(StatusCode::NOT_FOUND, &none, b"no_service"),
        Outcome::Rejected {
            reason: "the destination does not exist"
        }
    );
    assert_eq!(
        slack.interpret(StatusCode::FORBIDDEN, &none, b"action_prohibited"),
        Outcome::Rejected {
            reason: "the Slack workspace does not allow this webhook to post"
        }
    );
    assert_eq!(
        slack.interpret(
            StatusCode::FORBIDDEN,
            &none,
            b"posting_to_general_channel_denied"
        ),
        Outcome::Rejected {
            reason: "the Slack workspace does not allow this webhook to post"
        }
    );
    assert_eq!(
        slack.interpret(StatusCode::FORBIDDEN, &none, b"invalid_token"),
        Outcome::Rejected {
            reason: "the service rejected the credentials"
        }
    );
    assert_eq!(
        slack.interpret(StatusCode::GONE, &none, b"channel_is_archived"),
        Outcome::Rejected {
            reason: "the Slack channel is archived"
        }
    );
    assert_eq!(
        slack.interpret(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "30")]),
            b""
        ),
        Outcome::Retry {
            after: Some(Duration::from_secs(30)),
            reason: "the service is rate limiting notifications",
        }
    );
    assert!(matches!(
        slack.interpret(StatusCode::OK, &none, b"invalid_payload"),
        Outcome::Rejected { .. }
    ));
    assert_eq!(
        slack.interpret(StatusCode::OK, &none, b"ok"),
        Outcome::AcceptedWait {
            after: Duration::from_secs(1),
        }
    );
    assert!(matches!(
        webhook("").interpret(StatusCode::REQUEST_TIMEOUT, &none, b""),
        Outcome::Retry { after: None, .. }
    ));
}

#[test]
fn an_unread_reply_is_classified_without_guessing() {
    let none = HeaderMap::new();
    let unconfirmed = |after| Outcome::Unconfirmed {
        after,
        reason: "the service accepted the request, but its reply could not be read; \
                 the notification may have been delivered",
    };
    // A success whose receipt is in the body may or may not have been delivered.
    let slack = Destination::Slack {
        url: SLACK_URL.into(),
    };
    let ntfy = Destination::Ntfy {
        url: "https://ntfy.sh".into(),
        topic: "t".into(),
        token: String::new(),
    };
    let telegram = telegram(None);
    let Destination::Telegram { chat_id, .. } = &telegram else {
        unreachable!()
    };
    let interval = telegram_pace(chat_id);
    for (destination, after) in [
        (discord(), None),
        (slack, Some(SLACK_MIN_INTERVAL)),
        (telegram, Some(interval)),
        (gotify(), None),
        (ntfy, None),
        (pushover(), None),
    ] {
        assert_eq!(
            destination.interpret_unread(StatusCode::OK, &none),
            unconfirmed(after),
            "{destination:?}"
        );
    }
    assert_eq!(
        discord().interpret_unread(
            StatusCode::OK,
            &headers(&[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset-after", "1.5"),
            ])
        ),
        unconfirmed(Some(Duration::from_millis(1500)))
    );
    // A webhook's status is its receipt.
    assert_eq!(
        webhook("").interpret_unread(StatusCode::OK, &none),
        Outcome::Accepted
    );
    // Failures keep what their status and headers say.
    assert_eq!(
        discord().interpret_unread(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "7")])
        ),
        Outcome::Retry {
            after: Some(Duration::from_secs(7)),
            reason: "the service is rate limiting notifications",
        }
    );
    assert_eq!(
        pushover().interpret_unread(StatusCode::BAD_REQUEST, &none),
        Outcome::Paused {
            resume: Resume::OnChange,
            reason: "pushover rejected the application token or user key",
        }
    );
}

#[test]
fn retry_after_accepts_an_http_date() {
    // RFC 9110 recipients accept all three HTTP-date formats.
    let formats = [
        "%a, %d %b %Y %H:%M:%S GMT", // IMF-fixdate
        "%A, %d-%b-%y %H:%M:%S GMT", // obsolete RFC 850
        "%a %b %e %H:%M:%S %Y",      // obsolete asctime
    ];
    let date = |format: &str, offset: jiff::SignedDuration| {
        let date = (jiff::Timestamp::now() + offset)
            .strftime(format)
            .to_string();
        let mut map = HeaderMap::new();
        map.insert(
            RETRY_AFTER,
            HeaderValue::from_str(&date).expect("an HTTP-date is a valid header"),
        );
        map
    };
    for format in formats {
        let in_an_hour = date(format, jiff::SignedDuration::from_hours(1));
        let Outcome::Retry {
            after: Some(after),
            reason,
        } = webhook("").interpret(StatusCode::SERVICE_UNAVAILABLE, &in_an_hour, b"")
        else {
            panic!("a 503 with an HTTP-date is a timed retry: {format}");
        };
        assert_eq!(reason, "the service is unavailable");
        // HTTP-dates have whole seconds, and the clock moved on since printing.
        assert!(
            (Duration::from_secs(3598)..=Duration::from_secs(3600)).contains(&after),
            "{format}: {after:?}"
        );
        // A date already past means retry now, not "no delay named".
        let an_hour_ago = date(format, jiff::SignedDuration::from_hours(-1));
        assert_eq!(
            discord().interpret(StatusCode::TOO_MANY_REQUESTS, &an_hour_ago, b""),
            Outcome::Retry {
                after: Some(Duration::ZERO),
                reason: "the service is rate limiting notifications",
            },
            "{format}"
        );
    }
}
