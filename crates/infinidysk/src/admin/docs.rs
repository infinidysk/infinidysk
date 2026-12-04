//! The optional API browser: Scalar at `/api/v1/docs`, served only with
//! `INFINIDYSK_API_DOCS=true`. The files live in `assets/api-docs`; its README says how to
//! update Scalar.

use std::sync::Arc;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Redirect};
use axum::routing::get;

use crate::auth::{self, Auth};

const PAGE: &str = include_str!("../../assets/api-docs/index.html");
const BOOT: &str = include_str!("../../assets/api-docs/boot.js");
/// Scalar's standalone bundle, gzipped.
const SCALAR: &[u8] = include_bytes!("../../assets/api-docs/scalar.js.gz");
/// The SABnzbd API at `/api`, written by hand: its handlers build JSON without types and
/// every mode shares one path.
const SAB: &str = include_str!("../../assets/api-docs/sab.json");
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";

/// The page and its scripts, all behind the admin sign-in. A browser without a session is
/// sent from the page to the sign-in form. Every path under `/api/v1/docs` answers here, on
/// or off, instead of falling through to `WebDAV`, whose 401 would make a browser ask for a
/// password. A `{*file}` route does not match the bare trailing slash, so it has its own.
pub(super) fn router<S: Clone + Send + Sync + 'static>(auth: &Arc<Auth>, on: bool) -> Router<S> {
    if !on {
        return Router::new()
            .route("/api/v1/docs", get(off))
            .route("/api/v1/docs/", get(off))
            .route("/api/v1/docs/{*file}", get(off));
    }
    let scripts = Router::new()
        .route("/api/v1/docs/scalar.js", get(scalar))
        .route("/api/v1/docs/boot.js", get(boot))
        .route("/api/v1/docs/sab.json", get(sab))
        .route("/api/v1/docs/{*file}", get(StatusCode::NOT_FOUND))
        .route_layer(from_fn_with_state(Arc::clone(auth), auth::require));
    Router::new()
        .route("/api/v1/docs", get(page))
        .route_layer(from_fn_with_state(Arc::clone(auth), auth::require_page))
        .route(
            "/api/v1/docs/",
            get(|| async { Redirect::permanent("/api/v1/docs") }),
        )
        .merge(scripts)
}

async fn off() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        "The API browser is off. Start infinidysk with INFINIDYSK_API_DOCS=true to serve it.",
    )
}

async fn page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, crate::ui::CSP),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        PAGE,
    )
}

async fn sab() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        SAB,
    )
}

async fn boot() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, JAVASCRIPT),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        BOOT,
    )
}

/// The page asks for `scalar.js?v=<version>`, so a new version is a new URL. `private`
/// because the file sits behind the sign-in: a shared cache must not hand it out.
// ponytail: always gzipped, since every browser accepts gzip. Inflate with `flate2` when
// `Accept-Encoding` lacks it, if a client without gzip ever matters.
async fn scalar() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, JAVASCRIPT),
            (header::CONTENT_ENCODING, "gzip"),
            (
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        SCALAR,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[test]
    fn the_sab_document_covers_every_mode() {
        let spec: serde_json::Value = serde_json::from_str(super::SAB).unwrap();
        let documented: BTreeSet<&str> = spec["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|item| item.as_object().unwrap().values())
            .filter_map(|operation| {
                let mut params = operation["parameters"].as_array()?.iter();
                params.find(|p| p["name"] == "mode")?["schema"]["enum"][0].as_str()
            })
            .collect();
        let answered: BTreeSet<&str> = crate::sab::MODES
            .into_iter()
            .chain(std::iter::once("config"))
            .collect();
        assert_eq!(documented, answered);
    }

    #[test]
    fn the_sab_document_states_our_version_and_its_refs_resolve() {
        let spec: serde_json::Value = serde_json::from_str(super::SAB).unwrap();
        assert_eq!(spec["info"]["version"], crate::sab::VERSION);
        let mut refs = Vec::new();
        collect_refs(&spec, &mut refs);
        assert_ne!(refs.len(), 0);
        for target in refs {
            let pointer = target
                .strip_prefix('#')
                .unwrap_or_else(|| panic!("{target}"));
            assert!(spec.pointer(pointer).is_some(), "{target} does not resolve");
        }
    }

    fn collect_refs<'a>(value: &'a serde_json::Value, refs: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(target) = map.get("$ref").and_then(serde_json::Value::as_str) {
                    refs.push(target);
                }
                map.values().for_each(|v| collect_refs(v, refs));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| collect_refs(v, refs)),
            _ => {}
        }
    }
}
