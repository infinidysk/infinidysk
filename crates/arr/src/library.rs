//! What a library conversion asks of Sonarr and Radarr
//! (`infinidysk-lab:docs/strm-support-proposal.md` §4.5): rescan one series or movie, then give
//! the files it re-imported back the details and monitoring the rescan reset. Removing a dead
//! library link (`infinidysk-lab:docs/maintenance-policy.md`) deletes the file record it was
//! and searches the media again.

use std::collections::BTreeMap;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{Arr, Error, Profile, Session, fetch, send};

/// File fields a rescan resets and the bulk editor takes back.
const DETAILS: [&str; 7] = [
    "quality",
    "languages",
    "releaseGroup",
    "sceneName",
    "indexerFlags",
    "releaseType",
    "edition",
];

/// A series or movie.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Media {
    Series(i64),
    Movie(i64),
}

/// A library file with what a rescan would reset.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaFile {
    pub id: i64,
    pub path: String,
    pub media: Media,
    pub details: Value,
}

/// Whether the instance takes part in conversions; others only get their paths updated. A
/// Scryer endpoint saved as Sonarr or Radarr has no rescan, so a conversion would never end.
#[must_use]
pub fn converts(arr: &Arr) -> bool {
    matches!(arr.profile, Profile::Sonarr | Profile::Radarr) && !crate::is_scryer_side(&arr.url)
}

/// Every library file of a Sonarr or Radarr instance.
pub async fn media_files(http: &reqwest::Client, arr: &Arr) -> Result<Vec<MediaFile>, Error> {
    let (list, kind): (&str, fn(i64) -> Media) = match arr.profile {
        Profile::Sonarr => ("series", Media::Series),
        Profile::Radarr => ("movie", Media::Movie),
        _ => return Ok(Vec::new()),
    };
    let s = Session::open(http, arr).await?;
    let mut files = Vec::new();
    for media in fetch::<Vec<Value>>(s.library_list(list)).await? {
        let id = media["id"]
            .as_i64()
            .ok_or(Error::Unexpected("library entry without id"))?;
        files.extend(files_in(&s, kind(id)).await?);
    }
    Ok(files)
}

/// The library files of one series or movie.
pub async fn files_of(
    http: &reqwest::Client,
    arr: &Arr,
    media: Media,
) -> Result<Vec<MediaFile>, Error> {
    files_in(&Session::open(http, arr).await?, media).await
}

/// The file an Arr holds for an episode or a movie now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    /// The Arr does not know this episode or movie.
    NoMedia,
    NoFile,
    File {
        id: i64,
        path: String,
    },
}

/// Who holds each of `ids`, episodes or movies by `kind` (`episode`, `movie`), read now.
/// Every read must succeed for the answer to count.
pub async fn holders(
    http: &reqwest::Client,
    arr: &Arr,
    kind: &str,
    ids: &[i64],
) -> Result<BTreeMap<i64, Holder>, Error> {
    let s = Session::open(http, arr).await?;
    let mut holders = BTreeMap::new();
    // An episode names its file by id only, and episodes can share one.
    let mut files: BTreeMap<i64, Holder> = BTreeMap::new();
    for &id in ids {
        let holder = match kind {
            "episode" => match found(s.call(Method::GET, &format!("episode/{id}"))).await? {
                None => Holder::NoMedia,
                Some(episode) => match episode["episodeFileId"].as_i64() {
                    None => return Err(Error::Unexpected("episode without episodeFileId")),
                    Some(0) => Holder::NoFile,
                    Some(file) => {
                        if let Some(known) = files.get(&file) {
                            known.clone()
                        } else {
                            // It can go between the two reads.
                            let path = path_of(&s, "episodefile", file).await?;
                            let holder =
                                path.map_or(Holder::NoFile, |path| Holder::File { id: file, path });
                            files.insert(file, holder.clone());
                            holder
                        }
                    }
                },
            },
            "movie" => match found(s.call(Method::GET, &format!("movie/{id}"))).await? {
                None => Holder::NoMedia,
                Some(movie) => {
                    let file = &movie["movieFile"];
                    match (file["id"].as_i64(), file["path"].as_str()) {
                        (Some(id), Some(path)) => Holder::File {
                            id,
                            path: path.to_owned(),
                        },
                        _ => Holder::NoFile,
                    }
                }
            },
            _ => return Err(Error::Unexpected("only episodes and movies have one file")),
        };
        holders.insert(id, holder);
    }
    Ok(holders)
}

/// The path of library file `id` for media of `kind`; `None` when the Arr has no such file.
pub async fn file_path(
    http: &reqwest::Client,
    arr: &Arr,
    kind: &str,
    id: i64,
) -> Result<Option<String>, Error> {
    let list = match kind {
        "episode" => "episodefile",
        "movie" => "moviefile",
        _ => return Err(Error::Unexpected("only episodes and movies have one file")),
    };
    path_of(&Session::open(http, arr).await?, list, id).await
}

async fn path_of(s: &Session<'_>, list: &str, id: i64) -> Result<Option<String>, Error> {
    match found(s.call(Method::GET, &format!("{list}/{id}"))).await? {
        None => Ok(None),
        Some(file) => Ok(Some(
            file["path"]
                .as_str()
                .ok_or(Error::Unexpected("library file without path"))?
                .to_owned(),
        )),
    }
}

/// `None` for 404.
async fn found(request: reqwest::RequestBuilder) -> Result<Option<Value>, Error> {
    match fetch(request).await {
        Ok(value) => Ok(Some(value)),
        Err(Error::Rejected {
            status: reqwest::StatusCode::NOT_FOUND,
            ..
        }) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn files_in(s: &Session<'_>, media: Media) -> Result<Vec<MediaFile>, Error> {
    let request = match media {
        Media::Series(id) => s
            .call(Method::GET, "episodefile")
            .query(&[("seriesId", id)]),
        Media::Movie(id) => s.call(Method::GET, "moviefile").query(&[("movieId", id)]),
    };
    fetch::<Vec<Value>>(request)
        .await?
        .iter()
        .map(|f| {
            Ok(MediaFile {
                id: f["id"]
                    .as_i64()
                    .ok_or(Error::Unexpected("library file without id"))?,
                path: f["path"]
                    .as_str()
                    .ok_or(Error::Unexpected("library file without path"))?
                    .to_owned(),
                media,
                details: Value::Object(
                    DETAILS
                        .iter()
                        .filter_map(|k| Some(((*k).to_owned(), f.get(*k)?.clone())))
                        .collect::<Map<_, _>>(),
                ),
            })
        })
        .collect()
}

/// Monitored episodes of a series, or the movie when monitored, as `(id, file id)`.
pub async fn monitored(
    http: &reqwest::Client,
    arr: &Arr,
    media: Media,
) -> Result<Vec<(i64, i64)>, Error> {
    let s = Session::open(http, arr).await?;
    let entries = match media {
        Media::Series(id) => {
            fetch::<Vec<Value>>(s.call(Method::GET, "episode").query(&[("seriesId", id)])).await?
        }
        Media::Movie(id) => {
            vec![fetch::<Value>(s.call(Method::GET, &format!("movie/{id}"))).await?]
        }
    };
    let file = match media {
        Media::Series(_) => "episodeFileId",
        Media::Movie(_) => "movieFileId",
    };
    Ok(entries
        .iter()
        .filter(|e| e["monitored"].as_bool() == Some(true))
        .filter_map(|e| Some((e["id"].as_i64()?, e[file].as_i64().filter(|f| *f > 0)?)))
        .collect())
}

/// Asks the Arr to rescan the files of `media`; returns the command id.
pub async fn rescan(http: &reqwest::Client, arr: &Arr, media: Media) -> Result<i64, Error> {
    let body = match media {
        Media::Series(id) => json!({ "name": "RescanSeries", "seriesId": id }),
        Media::Movie(id) => json!({ "name": "RescanMovie", "movieId": id }),
    };
    let s = Session::open(http, arr).await?;
    let command: Value = fetch(s.call(Method::POST, "command").json(&body)).await?;
    command["id"]
        .as_i64()
        .ok_or(Error::Unexpected("command without id"))
}

/// `None` while command `id` runs, then whether it completed.
pub async fn command_done(
    http: &reqwest::Client,
    arr: &Arr,
    id: i64,
) -> Result<Option<bool>, Error> {
    let s = Session::open(http, arr).await?;
    let command: Value = fetch(s.call(Method::GET, &format!("command/{id}"))).await?;
    Ok(match command["status"].as_str().unwrap_or_default() {
        "queued" | "started" => None,
        status => Some(status == "completed"),
    })
}

/// Gives file `id` of `media` back the details recorded from the file it replaced.
pub async fn restore(
    http: &reqwest::Client,
    arr: &Arr,
    media: Media,
    id: i64,
    details: &Value,
) -> Result<(), Error> {
    let mut file = details.as_object().cloned().unwrap_or_default();
    file.insert("id".to_owned(), id.into());
    let path = match media {
        Media::Series(_) => "episodefile/bulk",
        Media::Movie(_) => "moviefile/bulk",
    };
    send(
        Session::open(http, arr)
            .await?
            .call(Method::PUT, path)
            .json(&[file]),
    )
    .await
}

/// Monitors the episodes or movie `ids` of `media` again.
pub async fn monitor(
    http: &reqwest::Client,
    arr: &Arr,
    media: Media,
    ids: &[i64],
) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let s = Session::open(http, arr).await?;
    let request = match media {
        Media::Series(_) => s
            .call(Method::PUT, "episode/monitor")
            .json(&json!({ "episodeIds": ids, "monitored": true })),
        Media::Movie(_) => s
            .call(Method::PUT, "movie/editor")
            .json(&json!({ "movieIds": ids, "monitored": true })),
    };
    send(request).await
}

/// Deletes the record of `file` if the Arr still has it at the same path, then searches
/// the episodes or movie `ids`; whether it deleted it.
pub async fn replace_file(
    http: &reqwest::Client,
    arr: &Arr,
    file: &MediaFile,
    ids: &[i64],
) -> Result<bool, Error> {
    let (kind, search) = match file.media {
        Media::Series(_) => (
            "episodefile",
            json!({ "name": "EpisodeSearch", "episodeIds": ids }),
        ),
        Media::Movie(_) => (
            "moviefile",
            json!({ "name": "MoviesSearch", "movieIds": ids }),
        ),
    };
    let s = Session::open(http, arr).await?;
    let at = format!("{kind}/{}", file.id);
    let current: Value = match fetch(s.call(Method::GET, &at)).await {
        Err(Error::Rejected {
            status: reqwest::StatusCode::NOT_FOUND,
            ..
        }) => {
            return Ok(false);
        }
        other => other?,
    };
    if current["path"].as_str() != Some(file.path.as_str()) {
        return Ok(false);
    }
    send(s.call(Method::DELETE, &at)).await?;
    if !ids.is_empty() {
        send(s.call(Method::POST, "command").json(&search)).await?;
    }
    Ok(true)
}

/// The instance's root folders.
pub async fn root_folders(http: &reqwest::Client, arr: &Arr) -> Result<Vec<String>, Error> {
    // Scryer leaves out the libraries its key cannot see, so check the key first. The same check
    // refuses a Scryer endpoint saved as Sonarr or Radarr.
    if arr.profile == Profile::Scryer || crate::is_scryer_side(&arr.url) {
        crate::version(http, arr).await?;
    }
    let s = Session::open(http, arr).await?;
    if arr.profile == Profile::HolyArrs {
        #[derive(Deserialize)]
        struct Root {
            path: String,
            accessible: bool,
        }
        let roots: Vec<Root> = crate::inventory::listing(s.call(Method::GET, "rootfolder")).await?;
        let mut paths = std::collections::BTreeSet::new();
        for root in roots {
            let path = root.path.trim_end_matches('/');
            if !crate::inventory::valid_path(path) || !paths.insert(path.to_owned()) {
                return Err(Error::Unexpected("invalid HolyArrs root folder"));
            }
            if !root.accessible {
                tracing::warn!(
                    arr = %arr.name,
                    %path,
                    reason = "HolyArrs reported the folder unavailable or unable to hardlink",
                    "checking the local library folder"
                );
            }
        }
        if paths.is_empty() {
            return Err(Error::Unexpected("no HolyArrs root folders"));
        }
        return Ok(paths.into_iter().collect());
    }
    if arr.profile == Profile::Scryer {
        let mut paths = Vec::new();
        for side in crate::scryer::sides(arr) {
            paths.extend(folder_paths(&Session::open(http, &side).await?).await?);
        }
        return Ok(paths);
    }
    folder_paths(&s).await
}

async fn folder_paths(s: &Session<'_>) -> Result<Vec<String>, Error> {
    let roots: Vec<Value> = fetch(s.call(Method::GET, "rootfolder")).await?;
    Ok(roots
        .iter()
        .filter_map(|r| r["path"].as_str())
        .map(|p| p.trim_end_matches('/').to_owned())
        .collect())
}
