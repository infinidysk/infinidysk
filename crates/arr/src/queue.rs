//! An Arr's download queue: reading it, judging its import messages, and removing
//! entries (`infinidysk-lab:docs/import-policy.md` §10.3).

use reqwest::{Method, RequestBuilder};
use serde_json::Value;

use crate::{Api, Arr, Error, Profile, Session, fetch, request, send};

const PAGE: usize = 200;
/// The request budget: one read asks for at most `PAGE * MAX_PAGES` (10,000) records and
/// says so in its [`Completeness`] when the queue is longer.
const MAX_PAGES: usize = 50;
/// The header over per-file rejections when only part of a release imported; the
/// rejections follow as their own entries.
const PARTIAL: &str = "expected in this release were not imported or missing";

/// One queue entry. On Sonarr's v3 API a multi-episode download lists one entry per
/// episode; on v5 one entry lists them all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub title: String,
    pub download_id: String,
    /// Name of the download client holding it.
    pub client: String,
    /// The client's status, e.g. `completed`.
    pub status: String,
    /// The Arr's tracking state, e.g. `importBlocked`.
    pub state: String,
    pub messages: Vec<String>,
    /// The media it stands for, as the search limit counts it.
    pub media: Vec<(&'static str, i64)>,
}

/// A queue as one read saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queue {
    /// In the Arr's order.
    pub entries: Vec<Entry>,
    pub completeness: Completeness,
    /// The download that may have entries past the end of a partly read queue; every
    /// other download in `entries` is whole. Only APIs that list one download as several
    /// records (Sonarr's v3 API and the Arrs built like it) cut one.
    pub cut: Option<String>,
}

/// How much of the queue one read saw. Counts are raw records, including those without
/// a download id that never become an [`Entry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completeness {
    /// The read reached the end of the queue.
    Complete,
    /// The read stopped at its budget of `read` records while the Arr lists `total`.
    Incomplete { total: usize, read: usize },
    /// The read stopped at its budget of `read` records on a full page, and the Arr did
    /// not say how many it lists.
    PossiblyIncomplete { read: usize },
}

impl Completeness {
    #[must_use]
    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// What to do with an entry whose import is stuck; the stronger one wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    /// Remove it from the queue.
    Remove,
    /// Remove it, blocklist the release with this reason and search for another.
    Replace(&'static str),
}

const REMOVE: &[&str] = &[
    "already imported at",
    "has already been imported",
    "not an upgrade for existing",
    "not a custom format upgrade",
    "not a quality revision upgrade",
];
/// Each with the reason the Arr's blocklist shows; it carries no paths or names.
const REPLACE: &[(&str, &str)] = &[
    (
        "unable to determine if file is a sample",
        "Import blocked: could not check for a sample",
    ),
    (
        "no files found are eligible for import in",
        "Import blocked: no eligible files",
    ),
    (
        "unsupported extension",
        "Import blocked: unsupported file type",
    ),
    (
        "no audio tracks detected",
        "Import blocked: no audio tracks",
    ),
    (
        "found archive file, might need to be extracted",
        "Import blocked: archive not extracted",
    ),
    (
        "unable to parse file",
        "Import blocked: file name not recognized",
    ),
];

/// The action every message agrees on, or `None` when any message has no rule (or there
/// are none), which leaves the entry to the user.
#[must_use]
pub fn action(messages: &[String]) -> Option<Action> {
    let rule = |message: &String| {
        let lower = message.to_lowercase();
        if lower.trim() == "sample" {
            Some(Action::Replace("Import blocked: sample"))
        } else if let Some((_, reason)) = REPLACE.iter().find(|(p, _)| lower.contains(p)) {
            Some(Action::Replace(reason))
        } else if REMOVE.iter().any(|p| lower.contains(p)) {
            Some(Action::Remove)
        } else {
            None
        }
    };
    messages
        .iter()
        .map(rule)
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max()
}

/// The entries in the queue, unknown media included, up to the request budget.
pub async fn queue(http: &reqwest::Client, arr: &Arr) -> Result<Queue, Error> {
    let s = Session::open(http, arr).await?;
    let mut entries = Vec::new();
    let (mut read, mut total, mut fresh, mut end) = (0, None, false, false);
    let mut last = None;
    for page in 1..=MAX_PAGES {
        let body: Value = fetch(call(&s, Method::GET, "queue").query(&[
            ("page", page.to_string().as_str()),
            ("pageSize", PAGE.to_string().as_str()),
            // `cut` relies on this order; it is the Arr's default, asked for so an
            // implementation with another default still keeps a download together.
            ("sortKey", "timeleft"),
            ("sortDirection", "ascending"),
            ("includeUnknownSeriesItems", "true"),
            ("includeUnknownMovieItems", "true"),
            ("includeUnknownArtistItems", "true"),
            ("includeUnknownAuthorItems", "true"),
        ]))
        .await?;
        let records = body["records"]
            .as_array()
            .ok_or(Error::Unexpected("queue without records"))?;
        // The first page's total tells early how long the queue is; a later page's
        // replaces it, since the queue can change while it is read. `fresh` keeps whether
        // the page just read gave it.
        let reported = body["totalRecords"]
            .as_u64()
            .and_then(|t| usize::try_from(t).ok());
        fresh = reported.is_some();
        total = reported.or(total);
        read += records.len();
        if let Some(record) = records.last() {
            last = record["downloadId"].as_str().map(str::to_owned);
        }
        entries.extend(records.iter().filter_map(entry));
        if records.len() < PAGE {
            end = true;
            break;
        }
    }
    // The pages read are the final evidence: a short page is the end, whatever the total.
    // After a full last page, only that page's total can say whether the read reached the
    // end, and how long the queue is; an earlier page's total is stale if the queue changed
    // since.
    let completeness = match total {
        _ if end => Completeness::Complete,
        Some(total) if fresh && total > read => Completeness::Incomplete { total, read },
        Some(_) if fresh => Completeness::Complete,
        _ => Completeness::PossiblyIncomplete { read },
    };
    Ok(Queue {
        entries,
        completeness,
        cut: cut(s.api, s.arr.profile, completeness, last),
    })
}

/// The download of the last record read (`last`), when the read stopped short and the
/// API can list one download as several records. The queue is read sorted by time left,
/// which every record of a download shares (as it does the progress the Arr sorts on
/// next), and the sort is stable, so a download's records sit next to each other and
/// only that download can continue past the read. A last record without a
/// download id ends no download we track. Radarr and Sonarr's v5 API list one record per
/// download, so nothing is cut there.
fn cut(
    api: Api,
    profile: Profile,
    completeness: Completeness,
    last: Option<String>,
) -> Option<String> {
    let splits = api == Api::Classic && profile != Profile::Radarr;
    (splits && !completeness.is_complete())
        .then_some(last)
        .flatten()
}

/// Removes entry `id` and the download from our client (which keeps its content). With a
/// `blocklist` reason it blocklists the release and, if `search` yields `true`, lets the
/// Arr search for another. `search` runs only once the Arr is reached and with a reason,
/// so a failed lookup spends no search budget. Returns whether it asked for a search.
pub async fn remove(
    http: &reqwest::Client,
    arr: &Arr,
    id: i64,
    blocklist: Option<&str>,
    search: impl Future<Output = bool>,
) -> Result<bool, Error> {
    let s = Session::open(http, arr).await?;
    let search = blocklist.is_some() && search.await;
    let request = call(&s, Method::DELETE, &format!("queue/{id}"));
    let request = match (s.api, blocklist) {
        (Api::Classic, _) => request.query(&[
            ("removeFromClient", "true"),
            (
                "blocklist",
                if blocklist.is_some() { "true" } else { "false" },
            ),
            ("skipRedownload", if search { "false" } else { "true" }),
        ]),
        (Api::V5, None) => request.query(&[
            ("removalMethod", "removeFromClient"),
            ("blocklistMethod", "doNotBlocklist"),
        ]),
        (Api::V5, Some(reason)) => request.query(&[
            ("removalMethod", "removeFromClient"),
            (
                "blocklistMethod",
                if search {
                    "blocklistAndSearch"
                } else {
                    "blocklistOnly"
                },
            ),
            ("message", reason),
        ]),
    };
    send(request).await?;
    Ok(search)
}

/// Sportarr's queue lives in its Sonarr-compatible API, not its native one.
fn call(s: &Session<'_>, method: Method, path: &str) -> RequestBuilder {
    match s.arr.profile {
        Profile::Sportarr => request(s.http, s.arr, method, &format!("api/v3/{path}")),
        _ => s.call(method, path),
    }
}

fn entry(record: &Value) -> Option<Entry> {
    let text = |key: &str| record[key].as_str().unwrap_or_default().to_owned();
    let messages = record["statusMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|status| {
            let title = status["title"].as_str().unwrap_or_default();
            let messages: Vec<String> = status["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().map(str::to_owned))
                .collect();
            if !messages.is_empty() {
                messages
            } else if title.is_empty() || title.to_lowercase().contains(PARTIAL) {
                Vec::new()
            } else {
                vec![title.to_owned()]
            }
        })
        .collect();
    let id = |key: &str| record[key].as_i64().filter(|&id| id > 0);
    let media = match record["episodeIds"].as_array() {
        Some(ids) => ids
            .iter()
            .filter_map(|id| id.as_i64().filter(|&id| id > 0))
            .map(|id| ("episode", id))
            .collect(),
        None => [
            ("episodeId", "episode"),
            ("movieId", "movie"),
            ("albumId", "album"),
            ("bookId", "book"),
        ]
        .into_iter()
        .find_map(|(key, kind)| Some((kind, id(key)?)))
        .into_iter()
        .collect(),
    };
    Some(Entry {
        id: record["id"].as_i64()?,
        title: text("title"),
        download_id: record["downloadId"].as_str()?.to_owned(),
        client: text("downloadClient"),
        status: text("status"),
        state: text("trackedDownloadState"),
        messages,
        media,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn cuts_only_where_one_download_can_take_several_records() {
        let short = Completeness::Incomplete {
            total: 10_001,
            read: 10_000,
        };
        let cut = |api, profile, completeness| cut(api, profile, completeness, Some("d".into()));
        for profile in [
            Profile::Sonarr,
            Profile::Lidarr,
            Profile::Chaptarr,
            Profile::Whisparr,
            Profile::Sportarr,
        ] {
            assert_eq!(
                cut(Api::Classic, profile, short).as_deref(),
                Some("d"),
                "{profile:?}"
            );
        }
        assert_eq!(cut(Api::Classic, Profile::Radarr, short), None);
        assert_eq!(cut(Api::V5, Profile::Sonarr, short), None);
        assert_eq!(
            cut(Api::Classic, Profile::Sonarr, Completeness::Complete),
            None
        );
    }

    #[test]
    fn judges_messages() {
        let judge =
            |messages: &[&str]| action(&messages.iter().map(|&m| m.to_owned()).collect::<Vec<_>>());
        assert_eq!(
            judge(&["Sample"]),
            Some(Action::Replace("Import blocked: sample"))
        );
        assert_eq!(judge(&["Sample rate too low"]), None);
        assert_eq!(
            judge(&["Not an upgrade for existing episode file(s)"]),
            Some(Action::Remove)
        );
        assert_eq!(
            judge(&["Has already been imported", "Unable to parse file"]),
            Some(Action::Replace("Import blocked: file name not recognized"))
        );
        assert_eq!(
            judge(&["Has already been imported", "Unknown Series"]),
            None
        );
        assert_eq!(judge(&[]), None);

        let record = json!({
            "id": 7, "downloadId": "abc", "downloadClient": "sab", "status": "completed",
            "trackedDownloadState": "importBlocked", "episodeId": 3,
            "statusMessages": [
                { "title": "One or more episodes expected in this release were not imported or missing from the release", "messages": [] },
                { "title": "file.mkv", "messages": ["Sample"] },
                { "title": "No files found are eligible for import in /x", "messages": [] },
            ],
        });
        let entry = entry(&record).unwrap();
        assert_eq!(
            entry.messages,
            ["Sample", "No files found are eligible for import in /x"]
        );
        assert_eq!(entry.media, [("episode", 3)]);

        let pack = json!({ "id": 8, "downloadId": "abc", "episodeIds": [3, 4, 0] });
        assert_eq!(
            super::entry(&pack).unwrap().media,
            [("episode", 3), ("episode", 4)]
        );
    }
}
