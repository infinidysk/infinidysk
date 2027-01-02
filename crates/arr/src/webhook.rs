//! Webhooks (import policy §10.4): registering ours on an Arr, and the few fields of a
//! delivery we act on. Deliveries are read by field name, the same way for every profile.

use reqwest::Method;
use serde_json::{Value, json};

use crate::{Api, Arr, Error, Profile, Session, fetch, library, send};

/// A library file an Arr reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    /// Absent where the Arr sends none (Sportarr).
    pub id: Option<i64>,
    pub path: String,
    /// Where it was imported from, when the Arr says.
    pub source: Option<String>,
}

/// The media an import covers, as a repair names it: `kind` is `episode`, `movie`,
/// `album` or `book`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Media {
    pub kind: &'static str,
    pub ids: Vec<i64>,
}

/// Why an Arr deleted a library file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteReason {
    /// Somebody asked for it, a person or our own repair.
    Manual,
    /// A better release replaces it. The Arr sends this just before the import.
    Upgrade,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Test,
    /// `files` were imported from download `download_id` for `media`, replacing
    /// `replaced`.
    Imported {
        download_id: Option<String>,
        files: Vec<File>,
        replaced: Vec<File>,
        media: Option<Media>,
    },
    /// Library files were deleted; `media` is what they covered, where the delivery says.
    Deleted {
        files: Vec<File>,
        reason: DeleteReason,
        media: Option<Media>,
    },
    /// Library files stayed on disk while the Arr replaced their file records in place
    /// (`manualOverride`), giving them new file ids without sending an import webhook.
    Reassigned {
        files: Vec<File>,
        /// The series or movie whose files hold the new ids, where the delivery names one.
        within: Option<library::Media>,
    },
    /// A series/movie/artist/author folder was deleted with its files.
    FolderDeleted(String),
    /// Files were deleted without their paths (Lidarr's album delete); only a
    /// reconciliation with the library can tell which.
    Reconcile,
    /// Files moved: each at its new path, with its previous one.
    Renamed(Vec<(File, String)>),
    /// Nothing we act on.
    Ignored,
}

/// The first of the episodes, movie, album or book a delivery names by id.
fn media(v: &Value) -> Option<Media> {
    let ids = |of: &Value| -> Vec<i64> {
        match of {
            Value::Array(list) => list.iter().filter_map(|e| e["id"].as_i64()).collect(),
            one => one["id"].as_i64().into_iter().collect(),
        }
    };
    [
        ("episode", &v["episodes"]),
        ("movie", &v["movie"]),
        ("album", &v["album"]),
        ("book", &v["book"]),
    ]
    .into_iter()
    .map(|(kind, of)| Media { kind, ids: ids(of) })
    .find(|m| !m.ids.is_empty())
}

/// Reads a delivery.
pub fn parse(body: &[u8]) -> Result<Event, serde_json::Error> {
    let v: Value = serde_json::from_slice(body)?;
    let files = |keys: &[&str]| -> Vec<File> {
        keys.iter()
            .flat_map(|k| match &v[*k] {
                Value::Array(list) => list.iter().filter_map(file).collect::<Vec<_>>(),
                one => file(one).into_iter().collect(),
            })
            .collect()
    };
    Ok(match v["eventType"].as_str().unwrap_or_default() {
        "Test" => Event::Test,
        "Download" => Event::Imported {
            download_id: v["downloadId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            files: files(&[
                "episodeFile",
                "episodeFiles",
                "movieFile",
                "trackFiles",
                "bookFiles",
            ]),
            replaced: files(&["deletedFiles"]),
            media: media(&v),
        },
        // Only `manual` and `upgrade` mean the Arr deleted the file from disk.
        // `manualOverride` replaces the Arr's record at the same path without removing the
        // file or sending a new import webhook; `missingFromDisk`, `noLinkedEpisodes` and
        // absent reasons (Chaptarr, Sportarr) leave the file to daily reconciliation.
        kind if kind.ends_with("FileDelete") => {
            let delete_files = || files(&["episodeFile", "movieFile", "bookFile", "trackFile"]);
            let deleted = |reason| Event::Deleted {
                files: delete_files(),
                reason,
                media: media(&v),
            };
            match v["deleteReason"].as_str() {
                Some(r) if r.eq_ignore_ascii_case("manual") => deleted(DeleteReason::Manual),
                Some(r) if r.eq_ignore_ascii_case("upgrade") => deleted(DeleteReason::Upgrade),
                Some(r) if r.eq_ignore_ascii_case("manualOverride") => Event::Reassigned {
                    files: delete_files(),
                    within: v["series"]["id"]
                        .as_i64()
                        .map(library::Media::Series)
                        .or_else(|| v["movie"]["id"].as_i64().map(library::Media::Movie)),
                },
                _ => Event::Ignored,
            }
        }
        "SeriesDelete" | "MovieDelete" | "ArtistDelete" | "AuthorDelete"
            if v["deletedFiles"] == true =>
        {
            [
                &v["series"]["path"],
                &v["movie"]["folderPath"],
                &v["artist"]["path"],
                &v["author"]["path"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .filter(|p| !p.is_empty())
            .map_or(Event::Ignored, |p| Event::FolderDeleted(p.to_owned()))
        }
        // The album shares its artist's folder, and the delivery lists no files.
        "AlbumDelete" if v["deletedFiles"] == true => Event::Reconcile,
        "Rename" => Event::Renamed(
            [
                "renamedEpisodeFiles",
                "renamedMovieFiles",
                "renamedTrackFiles",
                "renamedBookFiles",
            ]
            .iter()
            .filter_map(|k| v[*k].as_array())
            .flatten()
            .filter_map(|f| Some((file(f)?, f["previousPath"].as_str()?.to_owned())))
            .collect(),
        ),
        _ => Event::Ignored,
    })
}

fn file(v: &Value) -> Option<File> {
    Some(File {
        id: v["id"].as_i64(),
        path: v["path"].as_str().filter(|p| !p.is_empty())?.to_owned(),
        source: v["sourcePath"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(str::to_owned),
    })
}

/// Where our webhook sends, and how it signs in.
pub struct Hook<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub username: &'a str,
    pub password: &'a str,
}

/// What [`register`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registered {
    New,
    Updated,
}

/// Creates or updates the webhook named `hook.name`; saved even when the Arr cannot reach
/// it yet.
pub async fn register(
    http: &reqwest::Client,
    arr: &Arr,
    hook: &Hook<'_>,
) -> Result<Registered, Error> {
    let s = Session::open(http, arr).await?;
    let list = match s.api {
        Api::Classic => "notification",
        Api::V5 => "connection",
    };
    let existing: Vec<Value> = fetch(s.call(Method::GET, list)).await?;
    let id = existing
        .iter()
        // Arrs require names unique ignoring case.
        .find(|n| {
            n["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(hook.name))
        })
        .and_then(|n| n["id"].as_i64());
    let registered = if id.is_some() {
        Registered::Updated
    } else {
        Registered::New
    };
    let mut body = if arr.profile == Profile::Sportarr {
        let config = json!({
            "webhook": hook.url, "method": "POST", "username": hook.username,
            "password": hook.password, "onDownload": true, "onUpgrade": true,
            "onRename": true, "onEventDelete": true, "onEventFileDelete": true,
            "onEventFileDeleteForUpgrade": true,
        });
        json!({
            "id": id.unwrap_or(0), "name": hook.name, "implementation": "Webhook",
            "enabled": true, "configJson": config.to_string(), "tags": [],
        })
    } else {
        // Flags a profile lacks are ignored by it.
        json!({
            "id": id.unwrap_or(0), "name": hook.name, "implementation": "Webhook",
            "configContract": "WebhookSettings", "tags": [],
            "fields": [
                { "name": "url", "value": hook.url },
                { "name": "method", "value": 1 },
                { "name": "username", "value": hook.username },
                { "name": "password", "value": hook.password },
            ],
            "onDownload": true, "onReleaseImport": true, "onUpgrade": true, "onRename": true,
            "onSeriesDelete": true, "onEpisodeFileDelete": true,
            "onEpisodeFileDeleteForUpgrade": true, "onMovieDelete": true,
            "onMovieFileDelete": true, "onMovieFileDeleteForUpgrade": true,
            "onArtistDelete": true, "onAlbumDelete": true, "onAuthorDelete": true,
            "onBookFileDelete": true, "onBookFileDeleteForUpgrade": true,
        })
    };
    if arr.profile == Profile::HolyArrs
        && let Some(fields) = body.as_object_mut()
    {
        fields.retain(|key, _| {
            !key.starts_with("on")
                || matches!(key.as_str(), "onDownload" | "onUpgrade" | "onRename")
        });
    }
    // forceSave still tests a new enabled webhook, so one the Arr cannot reach would not
    // save: create it with every event off (disabled, untested), then turn them on.
    let id = match (id, arr.profile, s.api) {
        (None, profile, Api::Classic) if profile != Profile::Sportarr => {
            let mut off = body.clone();
            if let Some(fields) = off.as_object_mut() {
                for (key, value) in fields.iter_mut() {
                    if key.starts_with("on") {
                        *value = Value::Bool(false);
                    }
                }
            }
            let created: Value = fetch(
                s.call(Method::POST, list)
                    .query(&[("forceSave", "true")])
                    .json(&off),
            )
            .await?;
            let id = created["id"]
                .as_i64()
                .ok_or(Error::Unexpected("the created webhook has no id"))?;
            body["id"] = id.into();
            Some(id)
        }
        (id, ..) => id,
    };
    let request = match id {
        Some(id) => s.call(Method::PUT, &format!("{list}/{id}")),
        None => s.call(Method::POST, list),
    };
    // On update, skips the test and warnings, but not errors.
    let request = match (arr.profile, s.api) {
        (Profile::Sportarr, _) => request,
        (_, Api::Classic) => request.query(&[("forceSave", "true")]),
        (_, Api::V5) => request.query(&[("skipTesting", "true"), ("skipValidation", "warnings")]),
    };
    send(request.json(&body)).await?;
    Ok(registered)
}

/// Whether `arr` still holds an enabled webhook pointing at altmount's `/api/arrs/webhook`.
pub async fn has_altmount_webhook(http: &reqwest::Client, arr: &Arr) -> Result<bool, Error> {
    // Scryer has no webhooks and answers the listing with its web page.
    if arr.profile == Profile::Scryer {
        return Ok(false);
    }
    let s = Session::open(http, arr).await?;
    let list = match s.api {
        Api::Classic => "notification",
        Api::V5 => "connection",
    };
    let existing: Vec<Value> = fetch(s.call(Method::GET, list)).await?;
    Ok(existing
        .iter()
        .any(|n| is_enabled_altmount_webhook(n, arr.profile)))
}

fn is_enabled_altmount_webhook(n: &Value, profile: Profile) -> bool {
    let is_webhook = n["implementation"]
        .as_str()
        .is_some_and(|i| i.eq_ignore_ascii_case("webhook"));
    if !is_webhook {
        return false;
    }
    if profile == Profile::Sportarr {
        if n["enabled"].as_bool() != Some(true) {
            return false;
        }
        let Some(cfg) = n["configJson"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            return false;
        };
        let has_on_flags = cfg.as_object().is_some_and(|obj| {
            obj.iter()
                .any(|(k, v)| k.starts_with("on") && v.is_boolean())
        });
        let any_on = cfg.as_object().is_some_and(|obj| {
            obj.iter()
                .any(|(k, v)| k.starts_with("on") && v.as_bool() == Some(true))
        });
        if has_on_flags && !any_on {
            return false;
        }
        let url = cfg["webhook"].as_str().or_else(|| cfg["url"].as_str());
        return url.is_some_and(is_altmount_webhook_url);
    }
    if n["enable"].as_bool() == Some(false) || n["enabled"].as_bool() == Some(false) {
        return false;
    }
    let Some(obj) = n.as_object() else {
        return false;
    };
    let has_on_flags = obj
        .iter()
        .any(|(k, v)| k.starts_with("on") && v.is_boolean());
    let enabled = if has_on_flags {
        obj.iter()
            .any(|(k, v)| k.starts_with("on") && v.as_bool() == Some(true))
    } else {
        n["enable"].as_bool() == Some(true) || n["enabled"].as_bool() == Some(true)
    };
    if !enabled {
        return false;
    }
    let url = n["fields"].as_array().and_then(|fields| {
        fields
            .iter()
            .find(|f| {
                f["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("url"))
            })
            .and_then(|f| f["value"].as_str())
    });
    url.is_some_and(is_altmount_webhook_url)
}

fn is_altmount_webhook_url(url: &str) -> bool {
    let clean = url
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    clean.to_ascii_lowercase().ends_with("/api/arrs/webhook")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_deliveries_of_every_shape() {
        let read = |v: Value| parse(v.to_string().as_bytes()).unwrap();
        let f = |id: Option<i64>, path: &str, source: Option<&str>| File {
            id,
            path: path.to_owned(),
            source: source.map(str::to_owned),
        };
        assert_eq!(
            read(json!({
                "eventType": "Download", "downloadId": "abc",
                "episodes": [{ "id": 5 }, { "id": 6 }],
                "episodeFile": { "id": 7, "path": "/tv/a.mkv", "sourcePath": "/dl/tv/j/a.mkv" },
                "deletedFiles": [{ "path": "/tv/old.mkv" }],
            })),
            Event::Imported {
                download_id: Some("abc".to_owned()),
                files: vec![f(Some(7), "/tv/a.mkv", Some("/dl/tv/j/a.mkv"))],
                replaced: vec![f(None, "/tv/old.mkv", None)],
                media: Some(Media {
                    kind: "episode",
                    ids: vec![5, 6],
                }),
            }
        );
        assert_eq!(
            read(
                json!({ "eventType": "Download", "album": { "id": 4 }, "trackFiles": [{ "id": 1, "path": "/m/1.flac" }] })
            ),
            Event::Imported {
                download_id: None,
                files: vec![f(Some(1), "/m/1.flac", None)],
                replaced: vec![],
                media: Some(Media {
                    kind: "album",
                    ids: vec![4],
                }),
            }
        );
        assert_eq!(
            read(json!({
                "eventType": "MovieFileDelete", "deleteReason": "manual",
                "movieFile": { "id": 3, "path": "/mv/a.mkv" },
            })),
            Event::Deleted {
                files: vec![f(Some(3), "/mv/a.mkv", None)],
                reason: DeleteReason::Manual,
                media: None,
            }
        );
        assert_eq!(
            read(json!({
                "eventType": "EpisodeFileDelete", "deleteReason": "Upgrade",
                "episodes": [{ "id": 5 }, { "id": 6 }],
                "episodeFile": { "id": 3, "path": "/tv/a.mkv" },
            })),
            Event::Deleted {
                files: vec![f(Some(3), "/tv/a.mkv", None)],
                reason: DeleteReason::Upgrade,
                media: Some(Media {
                    kind: "episode",
                    ids: vec![5, 6],
                }),
            }
        );
        assert_eq!(
            read(json!({
                "eventType": "EpisodeFileDelete", "deleteReason": "manualOverride",
                "series": { "id": 5 }, "episodeFile": { "id": 3, "path": "/tv/a.mkv" },
            })),
            Event::Reassigned {
                files: vec![f(Some(3), "/tv/a.mkv", None)],
                within: Some(library::Media::Series(5)),
            }
        );
        assert_eq!(
            read(json!({
                "eventType": "MovieFileDelete", "deleteReason": "manualOverride",
                "movie": { "id": 6 }, "movieFile": { "id": 4, "path": "/mv/a.mkv" },
            })),
            Event::Reassigned {
                files: vec![f(Some(4), "/mv/a.mkv", None)],
                within: Some(library::Media::Movie(6)),
            }
        );
        assert_eq!(
            read(json!({
                "eventType": "EpisodeFileDelete", "deleteReason": "MissingFromDisk",
                "episodeFile": { "id": 3, "path": "/tv/a.mkv" },
            })),
            Event::Ignored
        );
        assert_eq!(
            read(json!({
                "eventType": "EpisodeFileDelete", "deleteReason": "noLinkedEpisodes",
                "episodeFile": { "id": 3, "path": "/tv/a.mkv" },
            })),
            Event::Ignored
        );
        assert_eq!(
            read(json!({
                "eventType": "BookFileDelete", "bookFile": { "id": 3, "path": "/b/a.mp3" },
            })),
            Event::Ignored
        );
        assert_eq!(
            read(
                json!({ "eventType": "MovieDelete", "deletedFiles": true, "movie": { "folderPath": "/mv/A" } })
            ),
            Event::FolderDeleted("/mv/A".to_owned())
        );
        assert_eq!(
            read(
                json!({ "eventType": "SeriesDelete", "deletedFiles": false, "series": { "path": "/tv/A" } })
            ),
            Event::Ignored
        );
        assert_eq!(
            read(json!({
                "eventType": "AlbumDelete", "deletedFiles": true,
                "artist": { "id": 1, "path": "/music/A" }, "album": { "id": 2 },
            })),
            Event::Reconcile
        );
        assert_eq!(
            read(json!({
                "eventType": "AlbumDelete", "deletedFiles": false,
                "artist": { "id": 1, "path": "/music/A" }, "album": { "id": 2 },
            })),
            Event::Ignored
        );
        assert_eq!(
            read(json!({
                "eventType": "Rename",
                "renamedEpisodeFiles": [{ "id": 7, "path": "/tv/b.mkv", "previousPath": "/tv/a.mkv" }],
            })),
            Event::Renamed(vec![(
                f(Some(7), "/tv/b.mkv", None),
                "/tv/a.mkv".to_owned()
            )])
        );
        assert_eq!(read(json!({ "eventType": "Test" })), Event::Test);
        assert_eq!(read(json!({ "eventType": "Grab" })), Event::Ignored);
    }

    /// Sportarr sends no file ids, and the same `EpisodeFileDelete` for a removal and
    /// for an upgrade's replaced file, often at the new file's path. A delete
    /// alone cannot prove which item it refers to.
    #[test]
    fn sportarr_deliveries_release_nothing_by_themselves() {
        let read = |v: Value| parse(v.to_string().as_bytes()).unwrap();
        let f = |path: &str| File {
            id: None,
            path: path.to_owned(),
            source: None,
        };
        assert_eq!(
            read(json!({
                "eventType": "Download", "downloadId": "abc", "isUpgrade": true,
                "episodeFile": { "relativePath": "a.mkv", "path": "/sports/L/a.mkv" },
                "deletedFiles": [{ "relativePath": "a.mkv", "path": "/sports/L/a.mkv" }],
            })),
            Event::Imported {
                download_id: Some("abc".to_owned()),
                files: vec![f("/sports/L/a.mkv")],
                replaced: vec![f("/sports/L/a.mkv")],
                media: None,
            }
        );
        assert_eq!(
            read(json!({
                "eventType": "EpisodeFileDelete",
                "deletedFiles": [{ "relativePath": "a.mkv", "path": "/sports/L/a.mkv" }],
            })),
            Event::Ignored
        );
        assert_eq!(
            read(json!({
                "eventType": "SeriesDelete", "series": { "path": "/sports/L" },
                "deletedFiles": [{ "relativePath": "a.mkv", "path": "/sports/L/a.mkv" }],
            })),
            Event::Ignored
        );
    }

    #[test]
    fn detects_enabled_altmount_webhooks_and_ignores_disabled_or_other_urls() {
        let servarr = |url: &str, on_download: bool| {
            json!({
                "id": 1,
                "name": "AltMount",
                "implementation": "Webhook",
                "onDownload": on_download,
                "onUpgrade": false,
                "fields": [
                    { "name": "url", "value": url },
                    { "name": "method", "value": 1 },
                ],
            })
        };
        assert!(is_enabled_altmount_webhook(
            &servarr("http://altmount:8080/api/arrs/webhook", true),
            Profile::Sonarr
        ));
        assert!(is_enabled_altmount_webhook(
            &servarr("https://host/prefix/api/arrs/webhook/?x=1", true),
            Profile::Radarr
        ));
        assert!(!is_enabled_altmount_webhook(
            &servarr("http://altmount:8080/api/arrs/webhook", false),
            Profile::Sonarr
        ));
        assert!(!is_enabled_altmount_webhook(
            &servarr("http://infinidysk:3000/api/v1/arr/1/webhook", true),
            Profile::Sonarr
        ));
        let non_webhook = json!({
            "implementation": "Discord",
            "onDownload": true,
            "fields": [{ "name": "url", "value": "http://altmount:8080/api/arrs/webhook" }],
        });
        assert!(!is_enabled_altmount_webhook(&non_webhook, Profile::Sonarr));

        let sportarr = |enabled: bool, on_download: bool, url: &str| {
            json!({
                "id": 2,
                "name": "AltMount",
                "implementation": "Webhook",
                "enabled": enabled,
                "configJson": json!({ "webhook": url, "onDownload": on_download }).to_string(),
            })
        };
        assert!(is_enabled_altmount_webhook(
            &sportarr(true, true, "http://altmount:8080/api/arrs/webhook"),
            Profile::Sportarr
        ));
        assert!(!is_enabled_altmount_webhook(
            &sportarr(false, true, "http://altmount:8080/api/arrs/webhook"),
            Profile::Sportarr
        ));
        assert!(!is_enabled_altmount_webhook(
            &sportarr(true, false, "http://altmount:8080/api/arrs/webhook"),
            Profile::Sportarr
        ));
    }
}
