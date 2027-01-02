//! Files a debrid account serves, over `WebDAV`, `/view` and STRM links.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Responses stay open on purpose.

#[path = "../../vfs/tests/common/hosted.rs"]
mod common;

use std::io::Write;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use common::{Library, MB};
use http_body_util::BodyExt;
use infinidysk_debrid::Suspension;
use infinidysk_nntp::Client;
use infinidysk_queue::Queue;
use infinidysk_testkit::debrid::{HostFault, Speed, Target, When};
use infinidysk_webdav::{Access, Auth, WebDav, router, sign_view, strm_key};
use tower::ServiceExt;

const FILE: &str = "/content/tv/pack/0.mkv";

fn app(library: &Library) -> Router {
    let queue = Queue::new(library.db.clone(), Arc::new(Client::new([])));
    router(Arc::new(WebDav {
        vfs: Arc::new(library.vfs("/mnt")),
        queue: Arc::new(queue),
        access: RwLock::new(Access {
            auth: Auth::Disabled,
            download_key: None,
            link_key: Some("link".into()),
            strm_key: Some("strm".into()),
            previous_strm: Vec::new(),
            legacy_strm: None,
            altmount_strm: None,
            trusted_proxies: Vec::new(),
        }),
    }))
}

async fn send(app: &Router, method: &str, uri: &str, range: &str) -> Response {
    let mut request = Request::builder().method(method).uri(uri);
    if !range.is_empty() {
        request = request.header(header::RANGE, range);
    }
    let request = request.body(Body::empty()).unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn body(response: Response) -> Vec<u8> {
    let body = response.into_body().collect().await.unwrap();
    body.to_bytes().to_vec()
}

fn retry_after(response: &Response) -> Option<u64> {
    let value = response.headers().get(header::RETRY_AFTER)?;
    Some(value.to_str().unwrap().parse().unwrap())
}

#[tokio::test]
async fn every_link_and_range_serves_the_generated_bytes() {
    let size = 5 * MB + 77;
    for library in Library::both(&[size]).await {
        let app = app(&library);
        let ids = library.files[0].id.ids_path();
        let uris = [
            FILE.to_owned(),
            format!("/{ids}"),
            format!("/view{FILE}?token={}", sign_view("link", FILE, u64::MAX)),
            format!("/view/{ids}?downloadKey={}", strm_key("strm", &ids)),
        ];
        for uri in &uris {
            let asked = library.fake.host().requests().len();
            let head = send(&app, "HEAD", uri, "").await;
            assert_eq!(head.status(), StatusCode::OK);
            assert_eq!(head.headers()[header::CONTENT_LENGTH], size.to_string());
            let requests = library.fake.host().requests().len();
            assert_eq!(requests, asked, "HEAD reads nothing");

            for (range, start, end) in [
                ("", 0, size),
                ("bytes=0-0", 0, 1),
                ("bytes=1234567-3456789", 1_234_567, 3_456_790),
                ("bytes=4999999-", 4_999_999, size),
                ("bytes=-1", size - 1, size),
                ("bytes=-100001", size - 100_001, size),
            ] {
                let response = send(&app, "GET", uri, range).await;
                let status = if range.is_empty() { 200 } else { 206 };
                assert_eq!(response.status(), status, "{range}");
                let got = body(response).await;
                assert_eq!(got.len() as u64, end - start, "{range}");
                assert!(library.is_right(0, start, &got), "{range}");
            }
        }
        let past = send(&app, "GET", FILE, &format!("bytes={size}-")).await;
        assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }
}

#[tokio::test]
async fn a_bounded_range_is_all_that_the_service_is_asked_for() {
    let library = Library::torbox(&[20 * MB]).await;
    let app = app(&library);
    let range = format!("bytes={}-{}", 3 * MB, 5 * MB - 1);
    let response = send(&app, "GET", FILE, &range).await;
    assert_eq!(body(response).await.len() as u64, 2 * MB);
    let asked = library.fake.host().ranges(&library.pack, 0);
    assert_eq!(asked.first().unwrap().start, 3 * MB);
    assert_eq!(asked.last().unwrap().end, 5 * MB, "{asked:?}");
}

#[tokio::test]
async fn an_account_that_cannot_serve_answers_503_and_the_file_stays() {
    let library = Library::torbox(&[MB]).await;
    let app = app(&library);
    library.account().suspend(Suspension::Plan);
    let response = send(&app, "GET", FILE, "").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry_after(&response), None, "waiting alone does not help");
    let why = body(response).await;
    assert_eq!(why, b"the debrid account's plan does not allow access");
    assert_eq!(send(&app, "HEAD", FILE, "").await.status(), StatusCode::OK);
    let listed = send(&app, "PROPFIND", FILE, "").await;
    assert_eq!(listed.status(), StatusCode::MULTI_STATUS);

    library.account().resume();
    let response = send(&app, "GET", FILE, "").await;
    assert!(library.is_right(0, 0, &body(response).await));

    // The file host asks for a pause that no read can wait for.
    let busy = HostFault::Status {
        code: 429,
        retry_after: Some(90),
    };
    let host = library.fake.host();
    host.fault(Target::default(), When::Always, busy);
    let response = send(&app, "GET", FILE, "").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let wait = retry_after(&response).unwrap();
    assert!((85..=90).contains(&wait), "{wait}");
}

#[tokio::test]
async fn a_revoked_account_cuts_a_running_response() {
    let library = Library::torbox(&[40 * MB]).await;
    library.fake.host().set_speed(Speed {
        per_connection: Some(20 * MB),
        ..Speed::default()
    });
    let app = app(&library);
    let response = send(&app, "GET", FILE, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    let mut got = Vec::new();
    while (got.len() as u64) < 3 * MB {
        let frame = stream.frame().await.unwrap().unwrap();
        got.extend_from_slice(frame.data_ref().unwrap());
    }
    // Let it read ahead, so there is something to throw away.
    tokio::time::sleep(Duration::from_millis(100)).await;
    library.account().suspend(Suspension::Disabled);
    let next = stream.frame().await.unwrap();
    assert!(next.is_err(), "no byte after the revocation");
    assert!(stream.frame().await.is_none());
    assert!(library.is_right(0, 0, &got));
    assert_eq!(library.account().usage().open_reads, 0);
}

/// Collects log lines.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_read_logs_one_readable_warning_and_a_suspended_account_none() {
    let library = Library::torbox(&[20 * MB]).await;
    let app = app(&library);
    let lines = Lines::default();
    let log = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(move || log.clone())
        .finish();
    // With only one subscriber, a log line that another test reaches first on its own thread
    // would stay off for everyone.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let _logging = tracing::subscriber::set_default(subscriber);
    let playing = send(&app, "GET", FILE, "").await;
    library.account().suspend(Suspension::Plan);
    assert!(playing.into_body().collect().await.is_err());
    send(&app, "GET", FILE, "").await;
    assert!(library.account().resume());
    let host = library.fake.host();
    // An address that the client refuses before it connects. A refused link would make it
    // wait half a minute for a better one.
    let elsewhere = HostFault::Redirect("https://169.254.1.1/a".into());
    host.fault(Target::default(), When::Always, elsewhere);
    send(&app, "GET", FILE, "").await;
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let reason = "the debrid service sent an unexpected answer";
    assert!(lines[0].contains(reason), "{text}");
}
