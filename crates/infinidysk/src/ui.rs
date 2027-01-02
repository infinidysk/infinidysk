//! The embedded web UI. Browsers `GET` it from any path the APIs and `WebDAV` do not own;
//! unknown paths get `index.html` so client-side routes survive a reload.

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::write::GzEncoder;
use rust_embed::RustEmbed;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{LazyLock, Mutex, PoisonError};

#[derive(RustEmbed)]
#[folder = "../../ui/dist"]
struct Assets;

/// Paths served by the SAB, qBittorrent and admin APIs, `WebDAV` and the container health
/// check.
const BACKEND: [&str; 11] = [
    "/api",
    "/sabnzbd/api",
    crate::qbit::BASE,
    "/auth/oidc",
    "/metrics",
    "/view",
    "/.ids",
    "/nzbs",
    "/content",
    "/completed-symlinks",
    crate::healthcheck::PATH,
];
pub(crate) const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
                   frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

/// The fingerprinted entry script `index.html` loads; it changes with every UI build.
pub fn entry() -> Option<&'static str> {
    static ENTRY: LazyLock<Option<String>> = LazyLock::new(|| {
        let index = Assets::get("index.html")?;
        let html = std::str::from_utf8(&index.data).ok()?;
        // The module script is the only element with a `src`.
        let start = html.find("src=\"")? + 5;
        let len = html[start..].find('"')?;
        Some(html[start..start + len].to_owned())
    });
    ENTRY.as_deref()
}

fn backend(path: &str) -> bool {
    BACKEND.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// True for a `WebDAV` `GET`/`HEAD` (HTTP Basic auth, not a browser asking for HTML), so
/// imported `legacy_paths` outside native roots reach `WebDAV` instead of `index.html`.
fn webdav_client(headers: &HeaderMap) -> bool {
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"));
    if !basic {
        return false;
    }
    let wants_html = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("text/html"));
    !wants_html
}

/// Answers UI requests; passes everything else on.
pub async fn serve(request: Request, next: Next) -> Response {
    let method = request.method();
    let path = request.uri().path();
    if (method != Method::GET && method != Method::HEAD)
        || backend(path)
        || path.contains("/stream/")
    {
        return next.run(request).await;
    }
    let name = path.trim_start_matches('/');
    let (file, cache) = match Assets::get(name).filter(|_| !name.is_empty()) {
        // Vite fingerprints everything under `assets/`.
        Some(file) if name.starts_with("assets/") => (file, "public, max-age=31536000, immutable"),
        Some(file) => (file, "no-cache"),
        None if name.starts_with("assets/") => return StatusCode::NOT_FOUND.into_response(),
        None if path != "/" && webdav_client(request.headers()) => {
            return next.run(request).await;
        }
        None => match Assets::get("index.html") {
            Some(file) => (file, "no-cache"),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    let mime = file.metadata.mimetype().to_owned();
    let hash = file.metadata.sha256_hash();
    asset(file.data, hash, &mime, cache, request.headers()).await
}

/// One embedded file. Text assets go out gzipped when the browser accepts gzip; only this
/// middleware's own files do, so `WebDAV`, streams and SSE stay uncompressed.
async fn asset(
    data: Cow<'static, [u8]>,
    hash: [u8; 32],
    mime: &str,
    cache: &'static str,
    request: &HeaderMap,
) -> Response {
    let compressible = compressible(mime);
    let gzipped = if compressible && accepts_gzip(request) {
        gzipped(&data, hash).await
    } else {
        None
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, cache),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        match &gzipped {
            Some(body) => axum::body::Body::from(body.clone()),
            None => axum::body::Body::from(data),
        },
    )
        .into_response();
    if compressible {
        let headers = response.headers_mut();
        headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        if gzipped.is_some() {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
    }
    if mime.starts_with("text/html") {
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        );
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    }
    response
}

/// Text the UI build emits. Fonts and images are compressed formats already.
fn compressible(mime: &str) -> bool {
    let essence = mime.split(';').next().unwrap_or(mime).trim();
    essence.starts_with("text/")
        || matches!(
            essence,
            "application/javascript"
                | "application/json"
                | "application/manifest+json"
                | "application/wasm"
                | "image/svg+xml"
        )
}

/// `Accept-Encoding` names `gzip` (or `*`) with a nonzero `q`.
fn accepts_gzip(request: &HeaderMap) -> bool {
    let mut star = false;
    for coding in request
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
    {
        let mut parts = coding.split(';');
        let name = parts.next().unwrap_or_default().trim();
        let allowed = parts
            .filter_map(|p| {
                let p = p.trim();
                // Parameter names are case-insensitive: `Q=0` refuses gzip too.
                (p.len() >= 2 && p[..2].eq_ignore_ascii_case("q=")).then(|| &p[2..])
            })
            .all(|q| q.trim().parse::<f32>().is_ok_and(|q| q > 0.0));
        if name.eq_ignore_ascii_case("gzip") || name.eq_ignore_ascii_case("x-gzip") {
            return allowed;
        }
        if name == "*" {
            star = allowed;
        }
    }
    star
}

/// The gzipped copy of an embedded file, made once per file content and kept for the life
/// of the process. The map holds one entry per UI file, so it stays small.
// ponytail: gzip only, since `flate2` is already here and every browser takes it. Brotli or
// zstd would save another ~15% on the entry script; add one with a precompressed build step.
async fn gzipped(data: &[u8], hash: [u8; 32]) -> Option<Bytes> {
    static CACHE: LazyLock<Mutex<HashMap<[u8; 32], Option<Bytes>>>> = LazyLock::new(Mutex::default);
    let cached = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&hash)
        .cloned();
    if let Some(body) = cached {
        return body;
    }
    // One copy per file content, on the first request only.
    let data = data.to_vec();
    // The task stores its result itself, so the work is kept when this request goes away
    // while it runs. A task that panics stores nothing: the next request tries again.
    tokio::task::spawn_blocking(move || {
        let body = gzip(&data);
        CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(hash, body.clone());
        body
    })
    .await
    .ok()?
}

/// `None` when gzip does not make the file smaller.
fn gzip(data: &[u8]) -> Option<Bytes> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(data.len() / 3), Compression::best());
    encoder.write_all(data).ok()?;
    let body = encoder.finish().ok()?;
    (body.len() < data.len()).then(|| Bytes::from(body))
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    fn accept(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
        headers
    }

    #[tokio::test]
    async fn script_is_gzipped_only_when_the_browser_asks() {
        let script: Vec<u8> = (0..4_000)
            .flat_map(|i| format!("export const v{i} = {i};\n").into_bytes())
            .collect();
        let response = |headers: HeaderMap| {
            let script = script.clone();
            async move {
                let response = super::asset(
                    script.into(),
                    [7; 32],
                    "text/javascript",
                    "public, max-age=31536000, immutable",
                    &headers,
                )
                .await;
                let headers = response.headers().clone();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (headers, body)
            }
        };

        let (headers, body) = response(accept("gzip, deflate, br, zstd")).await;
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(headers[header::VARY], "accept-encoding");
        assert!(body.len() < script.len() / 4);
        let mut inflated = Vec::new();
        GzDecoder::new(&body[..])
            .read_to_end(&mut inflated)
            .unwrap();
        assert_eq!(inflated, script);

        for refused in ["identity", "br, gzip;q=0", "gzip;q=0.0, *"] {
            let (headers, body) = response(accept(refused)).await;
            assert!(headers.get(header::CONTENT_ENCODING).is_none(), "{refused}");
            assert_eq!(headers[header::VARY], "accept-encoding");
            assert_eq!(body, script);
        }
        let (headers, body) = response(HeaderMap::new()).await;
        assert!(headers.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(body, script);
        let (headers, _) = response(accept("br;q=1, *;q=0.5")).await;
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
    }

    #[tokio::test]
    async fn fonts_and_images_go_out_as_they_are() {
        let font = vec![0_u8; 8_000];
        let response = super::asset(
            font.clone().into(),
            [8; 32],
            "font/woff2",
            "no-cache",
            &accept("gzip"),
        )
        .await;
        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(response.headers().get(header::VARY).is_none());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, font);
    }

    #[test]
    fn backend_prefixes_match_whole_segments() {
        assert!(super::backend("/api"));
        assert!(super::backend("/sabnzbd/api"));
        assert!(super::backend("/qbittorrent/api/v2/app/version"));
        assert!(super::backend("/content/tv/x.mkv"));
        assert!(super::backend("/auth/oidc/callback"));
        assert!(!super::backend("/apifoo"));
        assert!(!super::backend("/"));
        assert!(!super::backend("/queue"));
    }

    #[test]
    fn webdav_client_distinguishes_dav_basic_from_browsers() {
        let mut h = super::HeaderMap::new();
        assert!(!super::webdav_client(&h));
        h.insert(
            super::header::AUTHORIZATION,
            super::HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        assert!(super::webdav_client(&h));
        h.insert(
            super::header::ACCEPT,
            super::HeaderValue::from_static("*/*"),
        );
        assert!(super::webdav_client(&h));
        h.insert(
            super::header::ACCEPT,
            super::HeaderValue::from_static("text/html,application/xhtml+xml"),
        );
        assert!(!super::webdav_client(&h));
    }
}
