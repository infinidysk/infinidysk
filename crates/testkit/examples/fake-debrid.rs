//! Serves a simulated `TorBox` and Real-Debrid, so a real application can use them.
//!
//! ```text
//! cargo run -p infinidysk-testkit --example fake-debrid -- [options]
//!
//! --listen ADDRESS                 loopback or private address to listen on (127.0.0.1)
//! --control-port PORT              control API, always plain HTTP (4100)
//! --torbox-port PORT               TorBox API (4101)
//! --torbox-files-port PORT         file host of TorBox links (4111)
//! --real-debrid-port PORT          Real-Debrid API (4102)
//! --real-debrid-files-port PORT    file host of Real-Debrid links (4112)
//! --name HOST                      host name or address in file links, may repeat and is
//!                                  then used in turn (the listen address)
//! --torbox-token TOKEN             (placeholder-torbox-token)
//! --real-debrid-token TOKEN        (placeholder-real-debrid-token)
//! --unknown cached|never|fails|RATE
//!                                  what a torrent file nobody registered does: complete
//!                                  at once, never, fail after ten seconds, or complete
//!                                  after a download at RATE bytes per second (cached). An
//!                                  unknown magnet never resolves
//! --start TEXT=FILE                files whose name contains TEXT start with the bytes of
//!                                  FILE, may repeat. With a video, players and other apps
//!                                  can open them
//! --appear MILLIS                  how long the API does not know a new item, as clients
//!                                  report it (1000)
//! --tls DIRECTORY                  serve the APIs and files over HTTPS and write the
//!                                  certificate for clients to trust to DIRECTORY/cert.pem
//! ```
//!
//! In a container, pass its own address: `--listen "$(hostname -i)"`. A public address or
//! `0.0.0.0` is refused, because the control API has no login.
//!
//! The control API takes and returns JSON:
//!
//! | Request | Does |
//! |---|---|
//! | `POST /packs` | Makes a torrent that both services have cached. Takes `name` and either `files` as a list of `path` and `size`, or `episodes` and `size` for a season pack. Optional: `seed`, `padded`, `private`. Returns `hash`, `magnet` and `files` |
//! | `GET /packs/{hash}.torrent` | The torrent file |
//! | `GET /packs/{hash}/{index}?offset=N&length=N` | The true bytes of a file, up to 64 MB |
//! | `POST /torbox`, `POST /real-debrid` | Runs one command from the list below |
//! | `GET /torbox/state`, `GET /real-debrid/state` | Items, changes and counters |
//! | `GET /torbox/log`, `GET /real-debrid/log` | Every API and file request, without secrets |
//!
//! Commands, by example. The names of calls, faults, shapes and stages are those of
//! `infinidysk_testkit::debrid` in snake case.
//!
//! ```text
//! {"hold": {"hash": "…", "supply": "cached"}}
//! {"hold": {"hash": "…", "supply": {"download": {"rate": 5000000}}}}
//! {"claim_cached": {"hash": "…", "cached": true}}
//! {"shape": {"hash": "…", "shape": "zipped"}}
//! {"fault": {"call": "add", "when": "once", "fault": "lost_reply"}}
//! {"fault": {"call": "list", "when": {"times": 3}, "fault": {"status": 502}}}
//! {"fault": {"call": "link", "when": {"millis": 60000}, "fault": {"error": "UNKNOWN_ERROR"}}}
//! {"file_fault": {"when": "once", "fault": {"truncate": 1000000}}}
//! {"file_fault": {"when": "always", "fault": {"status": {"code": 503}}, "hash": "…", "index": 0, "from": 0, "to": 9}}
//! "clear_faults"
//! "measured_speed"
//! {"speed": {"connect_ms": 60, "first_byte_ms": 150, "first_mib_ms": 200, "jitter_ms": 50, "per_connection": 20000000, "total": 50000000, "stall": {"every_bytes": 10000000, "millis": 500}}}
//! {"users_item": {"hash": "…", "stage": "waiting_for_selection"}}
//! {"remove_item": "1"}    {"hide_from_list": "1"}    {"expire_item": "1"}
//! {"subscribed": false}    {"quota_spent": true}    "revoke_token"
//! {"log_in": {"token": "placeholder-token", "user_id": 2}}
//! {"confirm_code": "…"}    "withdraw_sign_ins"    "end_access_tokens"
//! "expire_links"    {"refuse_new_links": 1}    "drop_connections"
//! {"change_bytes": {"hash": "…", "index": 0, "new_etag": true}}
//! {"advance": 3600}
//! ```

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path as FilePath;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{fs, io};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use infinidysk_testkit::debrid::{
    ApiFault, Call, FakeDebrid, HostFault, Options, Pack, Service, Shape, Speed, Stage, Supply,
    Target, When, start_files_with,
};
use serde::Deserialize;
use serde_json::{Value, json};

type Answer = Result<Bytes, (StatusCode, String)>;

/// The most bytes of a file the control API returns at once.
const MOST_BYTES: u64 = 64_000_000;

struct Control {
    torbox: FakeDebrid,
    real_debrid: FakeDebrid,
    packs: Mutex<HashMap<String, Pack>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPack {
    name: String,
    files: Option<Vec<NewFile>>,
    episodes: Option<u32>,
    size: Option<u64>,
    seed: Option<u64>,
    #[serde(default)]
    padded: bool,
    #[serde(default)]
    private: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewFile {
    path: String,
    size: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Hold {
        hash: String,
        supply: Supply,
    },
    ClaimCached {
        hash: String,
        cached: bool,
    },
    Shape {
        hash: String,
        shape: Shape,
    },
    Fault {
        call: Call,
        when: When,
        fault: ApiFault,
    },
    FileFault {
        when: When,
        fault: HostFault,
        hash: Option<String>,
        #[serde(default)]
        index: u32,
        from: Option<u64>,
        to: Option<u64>,
    },
    ClearFaults,
    MeasuredSpeed,
    Speed(Speed),
    UsersItem {
        hash: String,
        stage: Stage,
    },
    RemoveItem(String),
    HideFromList(String),
    ExpireItem(String),
    Subscribed(bool),
    QuotaSpent(bool),
    RevokeToken,
    LogIn {
        token: String,
        user_id: u64,
    },
    ConfirmCode(String),
    WithdrawSignIns,
    EndAccessTokens,
    ExpireLinks,
    RefuseNewLinks(usize),
    DropConnections,
    ChangeBytes {
        hash: String,
        index: u32,
        new_etag: bool,
    },
    Advance(u64),
}

impl Control {
    fn service(&self, name: &str) -> Result<&FakeDebrid, (StatusCode, String)> {
        match name {
            "torbox" => Ok(&self.torbox),
            "real-debrid" => Ok(&self.real_debrid),
            _ => Err(missing("service")),
        }
    }

    fn pack(&self, hash: &str) -> Result<Pack, (StatusCode, String)> {
        self.packs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(hash)
            .cloned()
            .ok_or_else(|| missing("pack"))
    }

    fn file(&self, hash: &str, index: u32) -> Result<Pack, (StatusCode, String)> {
        let pack = self.pack(hash)?;
        if (index as usize) < pack.files().len() {
            return Ok(pack);
        }
        Err(missing("file"))
    }

    fn run(&self, service: &FakeDebrid, command: Command) -> Result<Value, (StatusCode, String)> {
        let item = |id: &str| {
            let known = service.items().iter().any(|item| item.id == id);
            known.then_some(()).ok_or_else(|| missing("item"))
        };
        match command {
            Command::Hold { hash, supply } => service.hold(&self.pack(&hash)?, supply),
            Command::ClaimCached { hash, cached } => {
                service.claim_cached(&self.pack(&hash)?, cached);
            }
            Command::Shape { hash, shape } => service.shape(&self.pack(&hash)?, shape),
            Command::Fault { call, when, fault } => service.fault(call, when, fault),
            Command::FileFault {
                when,
                fault,
                hash,
                index,
                from,
                to,
            } => {
                let mut target = match hash {
                    Some(hash) => Target::file(&self.file(&hash, index)?, index),
                    None => Target::default(),
                };
                if from.is_some() || to.is_some() {
                    let end = to.map_or(u64::MAX, |to| to.saturating_add(1));
                    target = target.starting(from.unwrap_or(0)..end);
                }
                service.host().fault(target, when, fault);
            }
            Command::ClearFaults => {
                service.clear_faults();
                service.host().clear_faults();
            }
            Command::MeasuredSpeed => {
                let speed = Speed::measured(service.service());
                service.host().set_speed(speed);
            }
            Command::Speed(speed) => service.host().set_speed(speed),
            Command::UsersItem { hash, stage } => {
                let id = service.users_item(&self.pack(&hash)?, stage);
                return Ok(json!({ "id": id }));
            }
            Command::RemoveItem(id) => {
                item(&id)?;
                service.remove_item(&id);
            }
            Command::HideFromList(id) => {
                item(&id)?;
                service.hide_from_list(&id, true);
            }
            Command::ExpireItem(id) => {
                item(&id)?;
                service.expire_item(&id);
            }
            Command::Subscribed(subscribed) => service.set_subscribed(subscribed),
            Command::QuotaSpent(spent) => service.set_quota_spent(spent),
            Command::RevokeToken => service.revoke_token(),
            Command::LogIn { token, user_id } => service.log_in(&token, user_id),
            Command::ConfirmCode(code) => service.confirm_code(&code),
            Command::WithdrawSignIns => service.withdraw_sign_ins(),
            Command::EndAccessTokens => service.end_access_tokens(),
            Command::ExpireLinks => service.host().expire_links(),
            Command::RefuseNewLinks(count) => service.host().refuse_new_links(count),
            Command::DropConnections => service.host().drop_connections(),
            Command::ChangeBytes {
                hash,
                index,
                new_etag,
            } => {
                let pack = self.file(&hash, index)?;
                service.host().change_bytes(&pack, index, new_etag);
            }
            Command::Advance(seconds) => service.advance(Duration::from_secs(seconds)),
        }
        Ok(json!({}))
    }
}

fn missing(what: &str) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, format!("no such {what}\n"))
}

fn wrong(why: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, format!("{why}\n"))
}

fn body(value: &Value) -> Bytes {
    format!("{value:#}\n").into()
}

async fn new_pack(State(control): State<Arc<Control>>, request: Bytes) -> Answer {
    let new: NewPack = serde_json::from_slice(&request).map_err(wrong)?;
    let pack = match (new.files, new.episodes, new.size) {
        (Some(files), None, None) if !files.is_empty() => {
            let mut builder = Pack::builder(&new.name).seed(new.seed.unwrap_or(1025));
            for file in files {
                builder = builder.file(&file.path, file.size);
            }
            if new.padded {
                builder = builder.padded();
            }
            if new.private {
                builder = builder.private();
            }
            builder.build()
        }
        (None, Some(episodes), Some(size)) if new.seed.is_none() && !new.private => {
            Pack::season(&new.name, episodes, size)
        }
        _ => return Err(wrong("give either files, or episodes and size alone")),
    };
    control.torbox.hold(&pack, Supply::Cached);
    control.real_debrid.hold(&pack, Supply::Cached);
    let files: Vec<Value> = pack
        .files()
        .iter()
        .map(|file| {
            json!({
                "index": file.index,
                "path": file.joined(),
                "size": file.size,
                "padding": file.padding,
            })
        })
        .collect();
    let reply = json!({ "hash": pack.hash(), "magnet": pack.magnet(), "files": files });
    control
        .packs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(pack.hash().to_owned(), pack);
    Ok(body(&reply))
}

async fn torrent(State(control): State<Arc<Control>>, Path(file): Path<String>) -> Answer {
    let hash = file
        .strip_suffix(".torrent")
        .ok_or_else(|| missing("page"))?;
    Ok(control.pack(hash)?.torrent().to_vec().into())
}

async fn bytes(
    State(control): State<Arc<Control>>,
    Path((hash, index)): Path<(String, u32)>,
    RawQuery(query): RawQuery,
) -> Answer {
    let pack = control.file(&hash, index)?;
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let number = |name: &str| {
        let value = query.get(name).ok_or_else(|| wrong(format!("no {name}")))?;
        value.parse::<u64>().map_err(wrong)
    };
    let (offset, length) = (number("offset")?, number("length")?.min(MOST_BYTES));
    let end = offset.saturating_add(length);
    if end > pack.files()[index as usize].size {
        return Err(wrong("the range ends after the file"));
    }
    Ok(pack.bytes(index, offset..end).into())
}

async fn command(
    State(control): State<Arc<Control>>,
    Path(name): Path<String>,
    request: Bytes,
) -> Answer {
    let service = control.service(&name)?;
    let command: Command = serde_json::from_slice(&request).map_err(wrong)?;
    control.run(service, command).map(|reply| body(&reply))
}

async fn evidence(
    State(control): State<Arc<Control>>,
    Path((name, page)): Path<(String, String)>,
) -> Answer {
    let service = control.service(&name)?;
    let host = service.host();
    let requests = host.requests();
    match page.as_str() {
        "log" => Ok(body(&json!({ "api": service.log(), "files": requests }))),
        "state" => {
            let mut sent = BTreeMap::<String, u64>::new();
            for request in &requests {
                let file = request.file.as_ref().map_or_else(
                    || "other".to_owned(),
                    |(hash, index)| format!("{hash}/{index}"),
                );
                *sent.entry(file).or_default() += request.sent;
            }
            Ok(body(&json!({
                "items": service.items(),
                "created": service.created(),
                "deleted": service.deleted(),
                "touched": service.touched(),
                "downloads_started": service.downloads_started(),
                "peak_calls": service.peak_calls(),
                "links_made": host.links_made(),
                "bytes_sent": sent,
                "credentials_sent_to_files": requests.iter().any(|r| r.credentials),
                "open_connections": host.open_connections(),
                "peak_connections": host.peak_connections(),
                "open_transfers": host.open_transfers(),
                "peak_transfers": host.peak_transfers(),
            })))
        }
        _ => Err(missing("page")),
    }
}

struct Arguments {
    listen: IpAddr,
    ports: BTreeMap<String, u16>,
    names: Vec<String>,
    torbox_token: Option<String>,
    real_debrid_token: Option<String>,
    unknown: Supply,
    starts: Vec<(String, Vec<u8>)>,
    tls: Option<String>,
    appear: Duration,
}

impl Arguments {
    fn read(mut words: impl Iterator<Item = String>) -> Result<Self, String> {
        let ports = [
            ("--control-port", 4100),
            ("--torbox-port", 4101),
            ("--torbox-files-port", 4111),
            ("--real-debrid-port", 4102),
            ("--real-debrid-files-port", 4112),
        ];
        let mut arguments = Self {
            listen: Ipv4Addr::LOCALHOST.into(),
            ports: ports.map(|(name, port)| (name.to_owned(), port)).into(),
            names: Vec::new(),
            torbox_token: None,
            real_debrid_token: None,
            unknown: Supply::Cached,
            starts: Vec::new(),
            tls: None,
            appear: Duration::from_secs(1),
        };
        while let Some(option) = words.next() {
            let value = words
                .next()
                .ok_or_else(|| format!("{option} needs a value"))?;
            let bad = || format!("{option} cannot be {value}");
            match option.as_str() {
                "--listen" => arguments.listen = value.parse().map_err(|_| bad())?,
                "--name" => arguments.names.push(value),
                "--torbox-token" => arguments.torbox_token = Some(value),
                "--real-debrid-token" => arguments.real_debrid_token = Some(value),
                "--tls" => arguments.tls = Some(value),
                "--appear" => {
                    let millis = value.parse().map_err(|_| bad())?;
                    arguments.appear = Duration::from_millis(millis);
                }
                "--start" => {
                    let (text, file) = value.split_once('=').ok_or_else(bad)?;
                    let bytes = fs::read(file).map_err(|error| format!("{file}: {error}"))?;
                    arguments.starts.push((text.to_owned(), bytes));
                }
                "--unknown" => {
                    arguments.unknown = match value.as_str() {
                        "cached" => Supply::Cached,
                        "never" => Supply::NoMetadata,
                        "fails" => Supply::Fails {
                            rate: 1_000_000,
                            at: 10_000_000,
                            state: "error".to_owned(),
                        },
                        rate => Supply::Download {
                            rate: rate.parse().map_err(|_| bad())?,
                        },
                    }
                }
                _ => match arguments.ports.get_mut(&option) {
                    Some(port) => *port = value.parse().map_err(|_| bad())?,
                    None => return Err(format!("unknown option {option}")),
                },
            }
        }
        let private = match arguments.listen {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        };
        if !private {
            let listen = arguments.listen;
            return Err(format!("{listen} is not a loopback or private address"));
        }
        if arguments.names.is_empty() {
            arguments.names.push(match arguments.listen {
                IpAddr::V4(ip) => ip.to_string(),
                IpAddr::V6(ip) => format!("[{ip}]"),
            });
        }
        Ok(arguments)
    }

    fn address(&self, port: &str) -> SocketAddr {
        SocketAddr::new(self.listen, self.ports[port])
    }

    fn options(&self, service: Service) -> Options {
        let mut options = Options::new(service);
        let (name, token) = match service {
            Service::TorBox => ("torbox", &self.torbox_token),
            Service::RealDebrid => ("real-debrid", &self.real_debrid_token),
        };
        options.api = self.address(&format!("--{name}-port"));
        options.files = self.address(&format!("--{name}-files-port"));
        options.host.names.clone_from(&self.names);
        options.unknown = self.unknown.clone();
        options.timings.appear = self.appear;
        if let Some(token) = token {
            options.token.clone_from(token);
        }
        options
    }
}

/// Writes a certificate for the listen address and all names, and returns its config.
fn certificate(arguments: &Arguments, directory: &str) -> io::Result<Arc<rustls::ServerConfig>> {
    let mut names = vec![arguments.listen.to_string()];
    names.extend(arguments.names.iter().cloned());
    let (certificate, config) =
        infinidysk_testkit::self_signed_config(names, rustls::DEFAULT_VERSIONS)?;
    let mut pem = "-----BEGIN CERTIFICATE-----\n".to_owned();
    let encoded = BASE64_STANDARD.encode(&certificate);
    for (position, digit) in encoded.chars().enumerate() {
        if position > 0 && position % 64 == 0 {
            pem.push('\n');
        }
        pem.push(digit);
    }
    pem.push_str("\n-----END CERTIFICATE-----\n");
    fs::create_dir_all(directory)?;
    fs::write(FilePath::new(directory).join("cert.pem"), pem)?;
    Ok(config)
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut arguments = match Arguments::read(std::env::args().skip(1)) {
        Ok(arguments) => arguments,
        Err(why) => {
            eprintln!("{why}\nThe options are described at the top of examples/fake-debrid.rs.");
            std::process::exit(2);
        }
    };
    start_files_with(std::mem::take(&mut arguments.starts));
    let mut torbox = arguments.options(Service::TorBox);
    let mut real_debrid = arguments.options(Service::RealDebrid);
    if let Some(directory) = &arguments.tls {
        let config = certificate(&arguments, directory)?;
        torbox.tls = Some(Arc::clone(&config));
        real_debrid.tls = Some(config);
    }
    let control = Control {
        torbox: FakeDebrid::start(torbox).await?,
        real_debrid: FakeDebrid::start(real_debrid).await?,
        packs: Mutex::default(),
    };
    let address = arguments.address("--control-port");
    println!("control      http://{address}");
    for (name, service) in [
        ("TorBox", &control.torbox),
        ("Real-Debrid", &control.real_debrid),
    ] {
        let files = service.host().addr();
        println!("{name:<12} {}  files on {files}", service.url());
    }
    let app = Router::new()
        .route("/packs", post(new_pack))
        .route("/packs/{file}", get(torrent))
        .route("/packs/{hash}/{index}", get(bytes))
        .route("/{service}", post(command))
        .route("/{service}/{page}", get(evidence))
        .with_state(Arc::new(control));
    axum::serve(tokio::net::TcpListener::bind(address).await?, app).await
}
