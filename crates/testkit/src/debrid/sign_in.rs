//! Signing in with a code, as both services offer it. A program shows the code, and the user
//! confirms it on the service's website.

use std::time::Duration;

use serde_json::{Value, json};

use super::Service;
use super::api::{Api, Ask, Reply};
use super::bencode::sha1_hex;

/// Measured: how long a code is good.
const fn life(service: Service) -> Duration {
    Duration::from_secs(match service {
        Service::TorBox => 600,
        Service::RealDebrid => 900,
    })
}

/// What the user allowed with codes.
#[derive(Default)]
pub(super) struct SignIns {
    made: u64,
    started: Vec<Started>,
    allowed: Vec<Allowed>,
    /// Real-Debrid's access tokens, and when they end.
    access: Vec<(String, Duration)>,
}

struct Started {
    device: String,
    code: String,
    end: Duration,
    confirmed: bool,
    redeemed: bool,
}

/// An app that Real-Debrid made for the user, and its refresh token.
struct Allowed {
    device: String,
    app: String,
    secret: String,
    refresh: String,
}

impl SignIns {
    /// Text that differs each time, in the letters of a hex number.
    fn text(&mut self, length: usize) -> String {
        self.made += 1;
        let digest = sha1_hex(format!("sign-in {}", self.made).as_bytes());
        digest.to_uppercase().chars().cycle().take(length).collect()
    }

    fn start(&mut self, service: Service, now: Duration) -> (String, String) {
        let device = self.text(52);
        let code = match service {
            Service::TorBox => (100_000 + self.made).to_string(),
            Service::RealDebrid => self.text(8),
        };
        self.started.push(Started {
            device: device.clone(),
            code: code.clone(),
            end: now + life(service),
            confirmed: false,
            redeemed: false,
        });
        (device, code)
    }

    fn running(&mut self, device: &str, now: Duration) -> Option<&mut Started> {
        let mut started = self.started.iter_mut();
        started.find(|s| s.device == device && now < s.end)
    }

    pub(super) fn confirm(&mut self, code: &str, now: Duration) -> bool {
        let mut started = self.started.iter_mut();
        let found = started.find(|s| s.code == code && now < s.end);
        found.map(|s| s.confirmed = true).is_some()
    }

    pub(super) fn withdraw(&mut self) {
        self.allowed.clear();
        self.access.clear();
    }

    pub(super) fn end_access(&mut self) {
        self.access.clear();
    }

    /// Whether `token` is an access token that works.
    pub(super) fn opens(&self, token: &str, now: Duration) -> bool {
        let mut access = self.access.iter();
        access.any(|(known, end)| known == token && now < *end)
    }
}

/// The calls below Real-Debrid's `/oauth/v2/`.
pub(super) fn real_debrid(
    api: &Api,
    sign_ins: &mut SignIns,
    ask: &Ask,
    path: &str,
    now: Duration,
) -> Reply {
    // Measured: so it says that nobody confirmed the code yet. Public clients report the same
    // status for a permission that was withdrawn. MODEL: with the same body.
    let no = || Reply::json(403, json!({ "error": null, "error_code": null }));
    match (ask.method.as_str(), path) {
        ("GET", "device/code") => {
            let Some(app) = ask.param("client_id") else {
                return no();
            };
            let (device, code) = sign_ins.start(Service::RealDebrid, now);
            let page = format!("https://real-debrid.com/authorize?client_id={app}");
            let body = json!({
                "device_code": device,
                "user_code": code,
                "interval": 5,
                "expires_in": life(Service::RealDebrid).as_secs(),
                "verification_url": "https://real-debrid.com/device",
                "direct_verification_url": format!("{page}&device_id={device}"),
            });
            Reply::json(200, body)
        }
        ("GET", "device/credentials") => {
            let device = ask.param("code").unwrap_or_default();
            if !sign_ins.running(device, now).is_some_and(|s| s.confirmed) {
                return no();
            }
            if !sign_ins.allowed.iter().any(|a| a.device == device) {
                let allowed = Allowed {
                    device: device.to_owned(),
                    app: sign_ins.text(13),
                    secret: sign_ins.text(40).to_lowercase(),
                    refresh: sign_ins.text(52),
                };
                sign_ins.allowed.push(allowed);
            }
            let allowed = sign_ins.allowed.iter().find(|a| a.device == device);
            allowed.map_or_else(no, |a| {
                let body = json!({ "client_id": a.app, "client_secret": a.secret });
                Reply::json(200, body)
            })
        }
        ("POST", "token") => {
            let field = |name| ask.field(name).unwrap_or_default();
            let (app, secret, code) = (field("client_id"), field("client_secret"), field("code"));
            let right = |a: &&Allowed| {
                a.app == app && a.secret == secret && (a.refresh == code || a.device == code)
            };
            let Some(allowed) = sign_ins.allowed.iter().find(right) else {
                return no();
            };
            // Documented and as public clients report: a refresh token stays the same.
            let refresh = allowed.refresh.clone();
            let life = api.options.timings.access;
            let access = sign_ins.text(52);
            sign_ins.access.push((access.clone(), now + life));
            let body = json!({
                "access_token": access,
                "expires_in": life.as_secs(),
                "token_type": "Bearer",
                "refresh_token": refresh,
            });
            Reply::json(200, body)
        }
        _ => no(),
    }
}

/// What a code of `TorBox` leads to: the data of a good answer, or the name of an error.
pub(super) fn torbox(
    api: &Api,
    sign_ins: &mut SignIns,
    token: &str,
    ask: &Ask,
    now: Duration,
) -> Result<Value, &'static str> {
    if ask.method == "GET" {
        let app = ask.param("app").unwrap_or("Third Party App");
        let page = format!("https://torbox.app/oauth/device?app={app}");
        let (device, code) = sign_ins.start(Service::TorBox, now);
        return Ok(json!({
            "device_code": device,
            "code": code,
            "interval": 5,
            "expires_in": life(Service::TorBox).as_secs(),
            "expires_at": api.clock.utc(now + life(Service::TorBox)),
            "verification_url": page,
            "verification_url_complete": format!("{page}&code={code}"),
            "friendly_verification_url": "https://tor.box/link",
        }));
    }
    let device = ask
        .json
        .as_ref()
        .and_then(|json| json["device_code"].as_str());
    let started = sign_ins.running(device.unwrap_or_default(), now);
    let started = started.ok_or("ITEM_NOT_FOUND")?;
    if started.redeemed {
        return Err("DEVICE_CODE_USED");
    }
    if !started.confirmed {
        return Err("DEVICE_CODE_NOT_USED");
    }
    started.redeemed = true;
    // Documented: it is the user's own API key.
    Ok(json!({ "access_token": token, "token_type": "Bearer" }))
}
