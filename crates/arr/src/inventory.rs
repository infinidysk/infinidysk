//! An Arr's whole library, for reconciling the files we think it owns (import policy
//! §10.4). Every request must succeed for the result to count: a partial inventory would
//! make present files look deleted.

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::{Arr, Error, Profile, Session, fetch, version};

/// Media per `moviefile` request.
const BATCH: usize = 100;

/// A file in an Arr's library.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct LibraryFile {
    pub id: i64,
    pub path: String,
}

/// Every file in the Arr's library; `None` when absence cannot prove deletion.
pub async fn files(http: &reqwest::Client, arr: &Arr) -> Result<Option<Vec<LibraryFile>>, Error> {
    // Also proves the URL still answers as this profile.
    let version = version(http, arr).await?;
    let movies = match arr.profile {
        Profile::Radarr => true,
        Profile::Whisparr => crate::whisparr_has_movies(&version),
        Profile::Sonarr | Profile::Lidarr | Profile::Chaptarr => false,
        Profile::Sportarr | Profile::HolyArrs => return Ok(None),
    };
    let s = Session::open(http, arr).await?;
    let mut files = Vec::new();
    if movies {
        let ids = ids(&fetch::<Vec<Value>>(s.library_list("movie")).await?)?;
        for batch in ids.chunks(BATCH) {
            let query: Vec<(&str, i64)> = batch.iter().map(|id| ("movieId", *id)).collect();
            let found = fetch::<Vec<Value>>(s.call(Method::GET, "moviefile").query(&query));
            files.extend(parse(&found.await?)?);
        }
        return Ok(Some(files));
    }
    let (parents, param, endpoint) = match arr.profile {
        Profile::Lidarr => ("artist", "artistId", "trackfile"),
        Profile::Chaptarr => ("author", "authorId", "bookfile"),
        _ => ("series", "seriesId", "episodefile"),
    };
    for id in ids(&fetch::<Vec<Value>>(s.library_list(parents)).await?)? {
        let found = fetch::<Vec<Value>>(s.call(Method::GET, endpoint).query(&[(param, id)]));
        files.extend(parse(&found.await?)?);
    }
    Ok(Some(files))
}

fn ids(list: &[Value]) -> Result<Vec<i64>, Error> {
    list.iter()
        .map(|v| {
            v["id"]
                .as_i64()
                .ok_or(Error::Unexpected("library entry without id"))
        })
        .collect()
}

fn parse(list: &[Value]) -> Result<Vec<LibraryFile>, Error> {
    list.iter()
        .map(|f| {
            Ok(LibraryFile {
                id: f["id"]
                    .as_i64()
                    .ok_or(Error::Unexpected("library file without id"))?,
                path: f["path"]
                    .as_str()
                    .ok_or(Error::Unexpected("library file without path"))?
                    .to_owned(),
            })
        })
        .collect()
}

/// Bound both the response buffered for one page and the number of requests
/// accepted from a misconfigured server.
const MAX_PAGE_BYTES: usize = 32_000_000;
const MAX_PAGES: usize = 10_000;

pub(crate) async fn listing<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, Error> {
    let mut response = crate::accepted(request).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_PAGE_BYTES - bytes.len() {
            return Err(Error::Unexpected("Arr listing too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::Unexpected("invalid Arr listing"))
}

#[derive(Deserialize)]
struct League {
    id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventPage {
    page: usize,
    page_size: usize,
    total_records: usize,
    total_pages: usize,
    records: Vec<Event>,
}

#[derive(Deserialize)]
struct Event {
    files: Vec<EventFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventFile {
    id: i64,
    file_path: String,
}

/// Files to check for links. Keep this separate from [`files`]: a league walk
/// cannot prove a file is gone, since events can have no league.
pub async fn link_candidates(http: &reqwest::Client, arr: &Arr) -> Result<Vec<LibraryFile>, Error> {
    if !arr.profile.link_only() {
        return Err(Error::Unexpected("expected a link-only profile"));
    }
    version(http, arr).await?;
    let session = Session::open(http, arr).await?;
    if arr.profile == Profile::HolyArrs {
        return holy_files(&session).await;
    }
    let leagues: Vec<League> = listing(session.library_list("leagues")).await?;
    let mut files = Vec::new();
    let mut remaining = MAX_PAGES;
    for league in leagues {
        let path = format!("leagues/{}/events", league.id);
        let mut total = None;
        let mut seen = 0;
        for page in 1..=MAX_PAGES {
            remaining = remaining
                .checked_sub(1)
                .ok_or(Error::Unexpected("too many Sportarr pages"))?;
            let response: EventPage = listing(
                session
                    .library_list(&path)
                    .query(&[("showAll", true), ("includeMissing", true)])
                    .query(&[("page", page), ("pageSize", 1000)]),
            )
            .await?;
            let size = response.page_size;
            let count = response.total_records;
            if response.page != page
                || !(1..=1000).contains(&size)
                || response.total_pages != count.div_ceil(size)
                || response.total_pages > MAX_PAGES
                || total.get_or_insert((count, size)) != &(count, size)
                || response.records.len() != size.min(count - seen)
            {
                return Err(Error::Unexpected("incomplete Sportarr event listing"));
            }
            seen += response.records.len();
            for file in response.records.into_iter().flat_map(|event| event.files) {
                if file.file_path.is_empty() {
                    return Err(Error::Unexpected("Sportarr file without path"));
                }
                files.push(LibraryFile {
                    id: file.id,
                    path: file.file_path,
                });
            }
            if seen == count {
                break;
            }
        }
    }
    Ok(files)
}

fn holy_endpoints(arr: &Arr) -> Result<(&'static str, &'static str, &'static str, usize), Error> {
    if crate::holy_side(&arr.url)? == Profile::Radarr {
        Ok(("movie", "movieId", "moviefile", BATCH))
    } else {
        Ok(("series", "seriesId", "episodefile", 1))
    }
}

async fn holy_files(s: &Session<'_>) -> Result<Vec<LibraryFile>, Error> {
    use std::collections::HashMap;
    #[derive(Deserialize)]
    struct Parent {
        id: i64,
    }
    let (parents, key, endpoint, batch) = holy_endpoints(s.arr)?;
    let parents: Vec<Parent> = listing(s.library_list(parents)).await?;
    if parents.len().div_ceil(batch) > MAX_PAGES {
        return Err(Error::Unexpected("too many HolyArrs requests"));
    }
    let mut paths = HashMap::new();
    let mut files = Vec::new();
    let mut remaining = 128_000_000_usize;
    for group in parents.chunks(batch) {
        let query: Vec<_> = group.iter().map(|p| (key, p.id)).collect();
        let page: Vec<LibraryFile> = listing(s.library_list(endpoint).query(&query)).await?;
        for file in page {
            if file.id <= 0 || !valid_path(&file.path) {
                return Err(Error::Unexpected("invalid HolyArrs library file"));
            }
            if let Some(previous) = paths.get(&file.id) {
                if previous != &file.path {
                    return Err(Error::Unexpected("conflicting HolyArrs file paths"));
                }
                continue;
            }
            remaining = remaining
                .checked_sub(file.path.len() + 128)
                .ok_or(Error::Unexpected("HolyArrs inventory too large"))?;
            paths.insert(file.id, file.path.clone());
            files.push(file);
        }
    }
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    if files.windows(2).any(|w| w[0].path == w[1].path) {
        return Err(Error::Unexpected("conflicting HolyArrs file IDs"));
    }
    Ok(files)
}

pub(crate) fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\0')
        && path[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
}

/// Confirm the current file before changing a `HolyArrs` claim. A missing file
/// only invalidates this candidate. It never authorizes removal.
pub async fn holy_current(
    http: &reqwest::Client,
    arr: &Arr,
    id: i64,
    path: &str,
) -> Result<bool, Error> {
    let (_, _, endpoint, _) = holy_endpoints(arr)?;
    let session = Session::open(http, arr).await?;
    match listing::<LibraryFile>(session.call(Method::GET, &format!("{endpoint}/{id}"))).await {
        Ok(current) => Ok(current.id == id && current.path == path),
        Err(Error::Rejected {
            status: reqwest::StatusCode::NOT_FOUND,
            ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}
