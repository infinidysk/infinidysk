//! A simulated Sonarr or Radarr for tests: its download clients, library, history, queue and
//! webhooks. A test of a download client really signs in at the address it names, as the
//! apps do.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use infinidysk_arr::{Arr, Profile};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::{ArrInstance, ArrProfile, Secret};

const MASK: &str = "********";

/// A library file of the Arr.
#[derive(Clone)]
pub(crate) struct Held {
    pub path: String,
    /// The episodes, or the movie, it serves.
    pub media: Vec<i64>,
}

#[derive(Default)]
pub(crate) struct Library {
    clients: Vec<Value>,
    passwords: BTreeMap<i64, String>,
    pub hooks: Vec<Value>,
    pub files: BTreeMap<i64, Held>,
    /// Media the Arr knows; what is not here does not exist.
    pub media: Vec<i64>,
    pub history: Vec<Value>,
    pub queue: Vec<Value>,
    /// Every request that changes something, as `METHOD path`.
    pub changes: Vec<String>,
    /// Requests to anything but `system/status`.
    pub calls: usize,
    /// Answers 503 while set.
    pub down: bool,
    /// Answers nothing until the sender goes.
    pub stuck: Option<tokio::sync::watch::Receiver<()>>,
}

#[derive(Clone)]
pub(crate) struct FakeArr {
    pub arr: Arr,
    state: Arc<Mutex<Library>>,
}

fn movies(profile: Profile) -> bool {
    profile == Profile::Radarr
}

impl FakeArr {
    pub(crate) async fn start(name: &str, profile: Profile) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Self {
            arr: Arr {
                id: Uuid::now_v7(),
                name: name.to_owned(),
                profile,
                url: format!("http://{}", listener.local_addr().unwrap()),
                api_key: "placeholder-arr".to_owned(),
            },
            state: Arc::default(),
        };
        let app = Router::new().fallback(answer).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        fake
    }

    /// It as an instance of the settings.
    pub(crate) fn instance(&self) -> ArrInstance {
        ArrInstance {
            id: self.arr.id,
            name: self.arr.name.clone(),
            profile: match self.arr.profile {
                Profile::Radarr => ArrProfile::Radarr,
                Profile::Lidarr => ArrProfile::Lidarr,
                _ => ArrProfile::Sonarr,
            },
            url: self.arr.url.clone(),
            api_key: Secret(self.arr.api_key.clone()),
            enabled: true,
        }
    }

    pub(crate) fn lib(&self) -> MutexGuard<'_, Library> {
        self.state.lock().unwrap()
    }

    fn client(&self, implementation: &str, base: &str, mut fields: Vec<(&str, Value)>) -> i64 {
        let url: reqwest::Url = base.parse().unwrap();
        fields.extend([
            ("host", json!(url.host_str())),
            ("port", json!(url.port())),
            ("useSsl", json!(false)),
            ("urlBase", json!(url.path().trim_end_matches('/'))),
        ]);
        let fields: Vec<Value> = fields
            .into_iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        let mut lib = self.lib();
        let id = i64::try_from(lib.clients.len()).unwrap() + 1;
        lib.clients.push(json!({
            "id": id, "name": implementation, "implementation": implementation, "enable": true,
            "fields": fields,
        }));
        drop(lib);
        id
    }

    fn category(&self) -> &'static str {
        if movies(self.arr.profile) {
            "movieCategory"
        } else {
            "tvCategory"
        }
    }

    /// Sets up a qBittorrent client at `base`, such as `http://127.0.0.1:1/qbittorrent`.
    pub(crate) fn add_qbit(&self, base: &str, username: &str, password: &str) -> i64 {
        let fields = vec![
            ("username", json!(username)),
            ("password", json!(MASK)),
            (self.category(), json!("tv")),
            ("initialState", json!(0)),
        ];
        let id = self.client("QBittorrent", base, fields);
        self.lib().passwords.insert(id, password.to_owned());
        id
    }

    pub(crate) fn add_sab(&self, base: &str, key: &str) -> i64 {
        let fields = vec![("apiKey", json!(key)), (self.category(), json!("tv"))];
        self.client("Sabnzbd", base, fields)
    }

    /// Changes the fields of download client `id`.
    pub(crate) fn edit(&self, id: i64, name: &str, value: Value) {
        let mut lib = self.lib();
        let client = lib.clients.iter_mut().find(|c| c["id"] == id).unwrap();
        if name == "enable" {
            client["enable"] = value;
            return;
        }
        let fields = client["fields"].as_array_mut().unwrap();
        fields.iter_mut().find(|f| f["name"] == name).unwrap()["value"] = value;
        drop(lib);
    }

    pub(crate) fn password(&self, id: i64, password: &str) {
        self.lib().passwords.insert(id, password.to_owned());
    }

    /// The Arr imports `dropped` of download `download` as library file `file` at `path`.
    pub(crate) fn import(
        &self,
        download: &str,
        dropped: &str,
        file: i64,
        path: &str,
        media: &[i64],
    ) {
        let mut lib = self.lib();
        for held in lib.files.values_mut() {
            held.media.retain(|id| !media.contains(id));
        }
        lib.media.extend(media);
        let held = Held {
            path: path.to_owned(),
            media: media.to_vec(),
        };
        lib.files.insert(file, held);
        let of = if movies(self.arr.profile) {
            "movieId"
        } else {
            "episodeId"
        };
        for id in media {
            let record = json!({
                "id": lib.history.len() + 1, "eventType": "3", "downloadId": download, of: id,
                "date": "2026-12-31T00:00:00Z",
                "data": { "droppedPath": dropped, "importedPath": path, "fileId": file.to_string() },
            });
            lib.history.push(record);
        }
    }

    /// The library file `file` is gone, with its record.
    pub(crate) fn remove(&self, file: i64) {
        self.lib().files.remove(&file);
    }
}

/// Signs in with a client the way the apps test one.
async fn test(client: &Value, password: &str) -> bool {
    let field = |name: &str| {
        client["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .map_or(Value::Null, |f| f["value"].clone())
    };
    // The apps take a URL base with or without slashes around it.
    let base = field("urlBase");
    let base = match base.as_str().unwrap().trim_matches('/') {
        "" => String::new(),
        base => format!("/{base}"),
    };
    let host = field("host");
    let base = format!("http://{}:{}{base}", host.as_str().unwrap(), field("port"));
    let http = reqwest::Client::new();
    if client["implementation"] == "Sabnzbd" {
        let key = field("apiKey");
        let url = format!(
            "{base}/api?mode=get_config&apikey={}",
            key.as_str().unwrap()
        );
        return http
            .get(url)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
    }
    let username = field("username");
    let form = [
        ("username", username.as_str().unwrap()),
        ("password", password),
    ];
    let login = http
        .post(format!("{base}/api/v2/auth/login"))
        .form(&form)
        .send()
        .await;
    match login {
        Ok(answer) => answer.text().await.is_ok_and(|body| body == "Ok."),
        Err(_) => false,
    }
}

async fn answer(State(fake): State<FakeArr>, method: Method, uri: Uri, body: Bytes) -> Response {
    let root = if fake.arr.profile == Profile::Lidarr {
        "/api/v1/"
    } else {
        "/api/v3/"
    };
    let Some(path) = uri.path().strip_prefix(root) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stuck = fake.lib().stuck.clone();
    if let Some(mut stuck) = stuck {
        while stuck.changed().await.is_ok() {}
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if method == Method::POST && path == "downloadclient/test" {
        fake.lib().changes.push(format!("{method} {path}"));
        let password = body["id"]
            .as_i64()
            .and_then(|id| fake.lib().passwords.get(&id).cloned())
            .unwrap_or_default();
        let fine = test(&body, &password).await;
        let status = if fine {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        return (status, Json(json!([]))).into_response();
    }
    let query: Vec<(String, String)> = uri
        .query()
        .map(|q| reqwest::Url::parse(&format!("http://x/?{q}")).unwrap())
        .map_or_else(Vec::new, |u| u.query_pairs().into_owned().collect());
    match respond(&fake, &method, path, &query, body) {
        Some(value) => Json(value).into_response(),
        None if fake.lib().down => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn respond(
    fake: &FakeArr,
    method: &Method,
    path: &str,
    query: &[(String, String)],
    body: Value,
) -> Option<Value> {
    let movies = movies(fake.arr.profile);
    let mut lib = fake.lib();
    if lib.down {
        return None;
    }
    if path != "system/status" {
        lib.calls += 1;
    }
    if method != Method::GET {
        lib.changes.push(format!("{method} {path}"));
    }
    let asked = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let numbers = |name: &str| -> Vec<i64> {
        let of = query.iter().filter(|(k, _)| k == name);
        of.filter_map(|(_, v)| v.parse().ok()).collect()
    };
    let (head, id) = path.split_once('/').unwrap_or((path, ""));
    let number: Option<i64> = id.parse().ok();
    let file = |id: i64, held: &Held| {
        let mut file = json!({ "id": id, "path": held.path, "dateAdded": "2026-12-31T00:00:00Z" });
        if movies {
            file["movieId"] = json!(held.media.first());
        }
        file
    };
    let holder = |lib: &Library, media: i64| {
        let mut held = lib.files.iter();
        held.find(|(_, f)| f.media.contains(&media))
            .map(|(id, _)| *id)
    };
    Some(match (method.as_str(), head) {
        ("GET", "system") => json!({
            "appName": format!("{:?}", fake.arr.profile), "version": "4.0.0",
        }),
        ("GET", "downloadclient") => match number {
            Some(id) => lib.clients.iter().find(|c| c["id"] == id)?.clone(),
            None => json!(lib.clients),
        },
        ("GET", "notification") => json!(lib.hooks),
        ("POST", "notification") => {
            let mut hook = body;
            hook["id"] = json!(lib.hooks.len() + 1);
            lib.hooks.push(hook.clone());
            hook
        }
        ("PUT", "notification") => {
            let hook = lib.hooks.iter_mut().find(|h| h["id"].as_i64() == number)?;
            *hook = body.clone();
            body
        }
        ("GET", "series") => json!([{ "id": 1 }]),
        ("GET", "movie") if number.is_none() => {
            json!(
                lib.media
                    .iter()
                    .map(|id| json!({ "id": id }))
                    .collect::<Vec<_>>()
            )
        }
        ("GET", "movie") => {
            let id = number.filter(|id| lib.media.contains(id))?;
            let held = holder(&lib, id);
            json!({ "id": id, "movieFile": held.map(|f| file(f, &lib.files[&f])) })
        }
        ("GET", "episode") if number.is_none() => {
            let of = asked("episodeFileId").and_then(|id| id.parse::<i64>().ok());
            let media: Vec<i64> = match of {
                Some(of) => lib
                    .files
                    .get(&of)
                    .map_or_else(Vec::new, |f| f.media.clone()),
                None => lib.media.clone(),
            };
            let episode = |id: &i64| {
                json!({ "id": id, "seriesId": 1, "seasonNumber": 1,
                    "episodeFileId": holder(&lib, *id).unwrap_or(0) })
            };
            json!(media.iter().map(episode).collect::<Vec<_>>())
        }
        ("GET", "episode") => {
            let id = number.filter(|id| lib.media.contains(id))?;
            json!({ "id": id, "seriesId": 1, "seasonNumber": 1,
                "episodeFileId": holder(&lib, id).unwrap_or(0) })
        }
        ("GET", "episodefile" | "moviefile") => {
            if let Some(id) = number {
                file(id, lib.files.get(&id)?)
            } else {
                let wanted = numbers("movieId");
                let found = lib.files.iter().filter(|(_, f)| {
                    wanted.is_empty() || f.media.iter().any(|id| wanted.contains(id))
                });
                json!(found.map(|(id, f)| file(*id, f)).collect::<Vec<_>>())
            }
        }
        ("DELETE", "episodefile" | "moviefile") => {
            lib.files.remove(&number?)?;
            json!({})
        }
        ("GET", "history") => {
            let of = |name: &str, key: &'static str| {
                let want = asked(name);
                move |r: &Value| {
                    want.as_ref().is_none_or(|want| match &r[key] {
                        Value::String(have) => have.eq_ignore_ascii_case(want),
                        have => want.parse().is_ok_and(|want: Value| *have == want),
                    })
                }
            };
            let filters = [
                of("downloadId", "downloadId"),
                of("eventType", "eventType"),
                of("episodeId", "episodeId"),
                of("movieIds", "movieId"),
            ];
            let mut records: Vec<Value> = lib.history.clone();
            records.retain(|r| filters.iter().all(|keep| keep(r)));
            records.reverse();
            json!({ "records": records })
        }
        ("GET", "queue") if id == "details" => json!(lib.queue),
        ("GET", "queue") => json!({ "records": lib.queue, "totalRecords": lib.queue.len() }),
        ("GET", "command") => json!([]),
        ("POST", "command" | "history") | ("DELETE", "queue") => json!({}),
        _ => return None,
    })
}
