//! Which API we talk to a Sonarr through, and the calls that differ between v3 and v5.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use infinidysk_arr::queue::{self, Completeness, Entry};
use infinidysk_arr::webhook::{self, Hook};
use infinidysk_arr::{Arr, Error, Profile, refresh_downloads};
use serde_json::{Value, json};
use tokio::net::TcpListener;

type Log = Arc<Mutex<Vec<String>>>;

/// Answers `GET /api` with `info` (`None`: not found) and every other call with
/// `answer(path, query)`; logs each call with its query. Rejects the API key `bad`.
async fn sonarr(
    info: Option<Value>,
    answer: impl Fn(&str, &str) -> Value + Clone + Send + Sync + 'static,
) -> (Arr, Log) {
    let log: Log = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sonarr", listener.local_addr().unwrap());
    let handler = {
        let log = Arc::clone(&log);
        move |req: Request| {
            let log = Arc::clone(&log);
            let info = info.clone();
            let answer = answer.clone();
            async move {
                assert_eq!(req.headers()["X-Sonarr-Client"], "infinidysk");
                log.lock()
                    .unwrap()
                    .push(format!("{} {}", req.method(), req.uri()));
                let path = req.uri().path().trim_start_matches("/sonarr");
                let response: Response = match (path, &info) {
                    _ if req.headers()["X-Api-Key"] == "bad" => {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                    ("/api", Some(info)) => Json(info.clone()).into_response(),
                    ("/api", None) => StatusCode::NOT_FOUND.into_response(),
                    (path, _) => {
                        Json(answer(path, req.uri().query().unwrap_or_default())).into_response()
                    }
                };
                response
            }
        }
    };
    let app = axum::Router::new().fallback(handler);
    tokio::spawn(async move { axum::serve(listener, app).await });
    let arr = Arr {
        id: uuid::Uuid::nil(),
        name: "sonarr".to_owned(),
        profile: Profile::Sonarr,
        url,
        api_key: "k".to_owned(),
    };
    (arr, log)
}

/// What `GET /api` says on Sonarr v4.
fn v4() -> Value {
    json!({ "current": "v3", "deprecated": [] })
}

/// What `GET /api` says on Sonarr v5.
fn v5() -> Value {
    json!({ "current": "v5", "deprecated": ["v3"] })
}

fn calls(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

fn queue_page(path: &str, _query: &str) -> Value {
    match path {
        "/api/v5/queue" => json!({ "records": [{
            "id": 7, "title": "pack", "downloadId": "job", "downloadClient": "sab",
            "status": "completed", "trackedDownloadState": "importBlocked",
            "episodeIds": [11, 12, 21], "statusMessages": [],
        }]}),
        "/api/v3/notification" | "/api/v5/connection" => json!([{ "id": 4, "name": "Infinidysk" }]),
        _ => json!({}),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sonarr_v5_is_spoken_to_through_its_v5_api() {
    let http = reqwest::Client::new();
    let (arr, log) = sonarr(Some(v5()), queue_page).await;

    let read = queue::queue(&http, &arr).await.unwrap();
    assert_eq!(read.completeness, Completeness::Complete);
    assert_eq!(
        read.entries,
        [Entry {
            id: 7,
            title: "pack".to_owned(),
            download_id: "job".to_owned(),
            client: "sab".to_owned(),
            status: "completed".to_owned(),
            state: "importBlocked".to_owned(),
            messages: Vec::new(),
            media: vec![("episode", 11), ("episode", 12), ("episode", 21)],
        }]
    );
    let sample = Some("Import blocked: sample");
    assert!(
        queue::remove(&http, &arr, 7, sample, async { true })
            .await
            .unwrap()
    );
    assert!(
        !queue::remove(&http, &arr, 7, sample, async { false })
            .await
            .unwrap()
    );
    assert!(
        !queue::remove(&http, &arr, 7, None, async { true })
            .await
            .unwrap()
    );
    refresh_downloads(&http, &arr).await.unwrap();
    let hook = Hook {
        name: "infinidysk",
        url: "http://x/hook",
        username: "u",
        password: "p",
    };
    webhook::register(&http, &arr, &hook).await.unwrap();

    let calls = calls(&log);
    let page = "page=1&pageSize=200&sortKey=timeleft&sortDirection=ascending\
                &includeUnknownSeriesItems=true\
                &includeUnknownMovieItems=true&includeUnknownArtistItems=true\
                &includeUnknownAuthorItems=true";
    assert_eq!(
        calls,
        [
            "GET /sonarr/api".to_owned(),
            format!("GET /sonarr/api/v5/queue?{page}"),
            "GET /sonarr/api".to_owned(),
            "DELETE /sonarr/api/v5/queue/7?removalMethod=removeFromClient\
             &blocklistMethod=blocklistAndSearch&message=Import+blocked%3A+sample"
                .to_owned(),
            "GET /sonarr/api".to_owned(),
            "DELETE /sonarr/api/v5/queue/7?removalMethod=removeFromClient\
             &blocklistMethod=blocklistOnly&message=Import+blocked%3A+sample"
                .to_owned(),
            "GET /sonarr/api".to_owned(),
            "DELETE /sonarr/api/v5/queue/7?removalMethod=removeFromClient\
             &blocklistMethod=doNotBlocklist"
                .to_owned(),
            "GET /sonarr/api".to_owned(),
            "POST /sonarr/api/v5/command".to_owned(),
            "GET /sonarr/api".to_owned(),
            "GET /sonarr/api/v5/connection".to_owned(),
            "PUT /sonarr/api/v5/connection/4?skipTesting=true&skipValidation=warnings".to_owned(),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sonarr_v4_and_older_keep_the_v3_api() {
    let http = reqwest::Client::new();
    for info in [Some(v4()), None, Some(json!({}))] {
        let (arr, log) = sonarr(info, queue_page).await;
        queue::remove(&http, &arr, 7, Some("Import blocked: sample"), async {
            true
        })
        .await
        .unwrap();
        let hook = Hook {
            name: "infinidysk",
            url: "http://x/hook",
            username: "u",
            password: "p",
        };
        webhook::register(&http, &arr, &hook).await.unwrap();
        assert_eq!(
            calls(&log),
            [
                "GET /sonarr/api",
                "DELETE /sonarr/api/v3/queue/7?removeFromClient=true&blocklist=true\
                 &skipRedownload=false",
                "GET /sonarr/api",
                "GET /sonarr/api/v3/notification",
                "PUT /sonarr/api/v3/notification/4?forceSave=true",
            ]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sonarr_without_an_api_we_speak_is_left_alone() {
    let http = reqwest::Client::new();
    let (arr, log) = sonarr(
        Some(json!({ "current": "v6", "deprecated": [] })),
        queue_page,
    )
    .await;
    let error = queue::queue(&http, &arr).await.unwrap_err();
    assert!(
        matches!(&error, Error::Unsupported(v) if v == "v6"),
        "{error}"
    );
    assert_eq!(calls(&log), ["GET /sonarr/api"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_api_key_is_not_taken_for_an_older_sonarr() {
    let http = reqwest::Client::new();
    let (mut arr, log) = sonarr(Some(v5()), queue_page).await;
    arr.api_key = "bad".to_owned();
    let reserved = AtomicBool::new(false);
    let reserve = async {
        reserved.store(true, Ordering::Relaxed);
        true
    };
    let error = queue::remove(&http, &arr, 7, Some("Import blocked: sample"), reserve)
        .await
        .unwrap_err();
    assert!(
        !reserved.load(Ordering::Relaxed),
        "no search is reserved for a removal that never reached the Arr"
    );
    assert!(
        matches!(
            &error,
            Error::Rejected {
                status: reqwest::StatusCode::UNAUTHORIZED,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(calls(&log), ["GET /sonarr/api"]);
}

/// A queue of `len` records served by page, those that are `bare` without a download id
/// (so they never become entries), and the total each page reports.
fn long_queue(
    len: usize,
    bare: fn(usize) -> bool,
    total: impl Fn(usize) -> Option<usize> + Clone + Send + Sync + 'static,
) -> impl Fn(&str, &str) -> Value + Clone + Send + Sync + 'static {
    move |path, query| {
        assert!(path.ends_with("/queue"), "{path}");
        let param = |key: &str| -> usize {
            query
                .split('&')
                .find_map(|p| p.strip_prefix(key))
                .unwrap()
                .parse()
                .unwrap()
        };
        let (page, size) = (param("page="), param("pageSize="));
        let records: Vec<Value> = ((page - 1) * size..(page * size).min(len))
            .map(|n| {
                if bare(n) {
                    json!({ "id": n })
                } else {
                    json!({ "id": n, "downloadId": format!("d{n}") })
                }
            })
            .collect();
        let mut body = json!({ "records": records });
        if let Some(total) = total(page) {
            body["totalRecords"] = json!(total);
        }
        body
    }
}

const fn every_third(n: usize) -> bool {
    n % 3 == 2
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_past_the_request_budget_says_it_was_read_in_part() {
    let http = reqwest::Client::new();
    let read = |len: usize, total: fn(usize, usize) -> Option<usize>| {
        let http = http.clone();
        async move {
            let (arr, log) = sonarr(
                Some(v4()),
                long_queue(len, every_third, move |page| total(len, page)),
            )
            .await;
            let read = queue::queue(&http, &arr).await.unwrap();
            let pages = calls(&log).len() - 1;
            (read, pages)
        }
    };
    let reported = |len, _| Some(len);

    let (full, pages) = read(10_000, reported).await;
    assert_eq!(
        full.completeness,
        Completeness::Complete,
        "exactly the budget"
    );
    assert_eq!(pages, 50);
    assert_eq!(
        full.entries.len(),
        6_667,
        "raw records are counted, not entries"
    );

    let (over, pages) = read(10_001, reported).await;
    assert_eq!(
        over.completeness,
        Completeness::Incomplete {
            total: 10_001,
            read: 10_000
        }
    );
    assert_eq!(pages, 50, "the budget holds");

    assert_eq!(
        read(10_001, |_, _| None).await.0.completeness,
        Completeness::PossiblyIncomplete { read: 10_000 },
        "a full last page without a total"
    );
    assert_eq!(
        read(10_050, |len, page| Some(if page == 1 {
            9_000
        } else {
            len
        }))
        .await
        .0
        .completeness,
        Completeness::Incomplete {
            total: 10_050,
            read: 10_000
        },
        "the queue grew while it was read"
    );
    assert_eq!(
        read(10_001, |_, page| (page == 1).then_some(10_000))
            .await
            .0
            .completeness,
        Completeness::PossiblyIncomplete { read: 10_000 },
        "the queue grew past a total only the first page gave"
    );
    assert_eq!(
        read(10_000, |_, page| (page == 1).then_some(10_500))
            .await
            .0
            .completeness,
        Completeness::PossiblyIncomplete { read: 10_000 },
        "the queue shrank below a total only the first page gave"
    );
    let (shrunk, pages) = read(9_950, |_, page| (page == 1).then_some(10_500)).await;
    assert_eq!(
        shrunk.completeness,
        Completeness::Complete,
        "a short last page is the end, whatever the first page said"
    );
    assert_eq!(pages, 50);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_download_that_can_continue_past_a_partly_read_queue_is_cut() {
    let http = reqwest::Client::new();
    let cut = |info: Value, len: usize, bare: fn(usize) -> bool| {
        let http = http.clone();
        async move {
            let (arr, _log) = sonarr(Some(info), long_queue(len, bare, move |_| Some(len))).await;
            queue::queue(&http, &arr).await.unwrap().cut
        }
    };
    let none = |_| false;

    assert_eq!(
        cut(v4(), 10_001, none).await.as_deref(),
        Some("d9999"),
        "Sonarr's v3 API lists one record per episode"
    );
    assert_eq!(cut(v4(), 10_000, none).await, None, "a whole queue");
    assert_eq!(
        cut(v4(), 10_001, |n| n == 9_999).await,
        None,
        "a last record without a download id ends no download"
    );
    assert_eq!(
        cut(v5(), 10_001, none).await,
        None,
        "Sonarr's v5 API lists one record per download"
    );
}
