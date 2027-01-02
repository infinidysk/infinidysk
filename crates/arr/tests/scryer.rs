//! One Scryer entry against its GraphQL API and both of its compatibility sides.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::{Json, Router};
use infinidysk_arr::{Arr, Error, Profile, inventory, library, webhook};
use serde_json::{Value, json};
use uuid::Uuid;

fn instance(profile: Profile, url: String) -> Arr {
    Arr {
        id: Uuid::now_v7(),
        name: "scryer".into(),
        profile,
        url,
        api_key: "placeholder-key".into(),
    }
}

async fn serve(api: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    url
}

/// Download client `id` as a library's list shows it.
fn client(id: i64, enabled: bool, field: &str, category: &str) -> Value {
    json!({
        "id": id, "name": format!("client-{id}"), "implementation": "Sabnzbd", "enable": enabled,
        "fields": [
            {"name": "host", "value": "infinidysk"}, {"name": "port", "value": 3000},
            {"name": "useSsl", "value": false}, {"name": "urlBase", "value": null},
            {"name": field, "value": category},
        ],
    })
}

#[tokio::test]
async fn one_entry_covers_every_library_and_both_sides() {
    let tested: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let log = Arc::clone(&tested);
    let api = Router::new().fallback(
        move |uri: Uri, headers: HeaderMap, body: Option<Json<Value>>| {
            let log = Arc::clone(&log);
            async move {
                let path = uri.path().strip_prefix("/my%20proxy/").unwrap().to_owned();
                if path == "graphql" {
                    assert_eq!(headers["authorization"], "Bearer placeholder-key");
                    let libraries = json!([
                        {"id": "films", "facet": "MOVIE"}, {"id": "shows", "facet": "SERIES"},
                        {"id": "anime", "facet": "ANIME"},
                    ]);
                    return Json(json!({"data": {
                        "scryerVersion": "0.24.2", "visible": libraries, "managed": libraries,
                    }}));
                }
                assert_eq!(headers["x-api-key"], "placeholder-key");
                if path.ends_with("/downloadclient/test") {
                    log.lock().unwrap().push((path, body.unwrap().0));
                    return Json(json!({}));
                }
                Json(match path.as_str() {
                    "compat/sonarr/api" | "compat/sonarr/library/anime/api" => {
                        json!({"current": "v3", "deprecated": []})
                    }
                    "compat/radarr/library/films/api/v3/downloadclient" => json!([
                        client(1, true, "movieCategory", "movies"),
                        client(2, false, "movieCategory", "movies"),
                    ]),
                    "compat/sonarr/library/shows/api/v3/downloadclient" => json!([
                        client(1, true, "tvCategory", "tv"),
                        client(2, false, "tvCategory", "tv"),
                    ]),
                    "compat/sonarr/library/anime/api/v3/downloadclient" => json!([
                        client(1, true, "tvCategory", "TV"),
                        client(2, true, "tvCategory", "anime"),
                    ]),
                    "compat/sonarr/library/anime/api/v3/downloadclient/2" => {
                        client(2, true, "tvCategory", "anime")
                    }
                    "compat/radarr/api/v3/rootfolder" => {
                        json!([{"id": 1, "path": "/media/films/"}])
                    }
                    "compat/sonarr/api/v3/rootfolder" => json!([{"id": 2, "path": "/media/shows"}]),
                    "compat/radarr/api/v3/movie" => json!([{"id": 3}, {"id": 4}]),
                    "compat/radarr/api/v3/moviefile" => {
                        assert_eq!(uri.query(), Some("movieId=3&movieId=4"));
                        json!([{"id": 5, "path": "/media/films/a.mkv"}])
                    }
                    "compat/sonarr/api/v3/series" => json!([{"id": 6}]),
                    "compat/sonarr/api/v3/episodefile" => {
                        assert_eq!(uri.query(), Some("seriesId=6"));
                        json!([{"id": 7, "path": "/media/shows/b.strm"}])
                    }
                    // Includes the unscoped client lists, webhooks and refresh commands.
                    _ => panic!("unexpected call {path}"),
                })
            }
        },
    );
    let http = reqwest::Client::new();
    let arr = instance(Profile::Scryer, format!("{}/my%20proxy/", serve(api).await));

    assert_eq!(
        infinidysk_arr::version(&http, &arr).await.unwrap(),
        "0.24.2"
    );
    let clients: Vec<_> = infinidysk_arr::download_clients(&http, &arr)
        .await
        .unwrap()
        .sab
        .into_iter()
        .map(|c| {
            let categories: Vec<_> = c.categories.into_iter().map(|(name, _)| name).collect();
            (c.id, c.enabled, c.api_key, categories)
        })
        .collect();
    assert_eq!(
        clients,
        [
            (1, true, None, vec!["movies".to_owned(), "tv".to_owned()]),
            (2, true, None, vec!["anime".to_owned()]),
        ]
    );

    // The client is tested where a library uses it.
    infinidysk_arr::probe(&http, &arr, 2, "marker")
        .await
        .unwrap();
    let tested = tested.lock().unwrap().clone();
    assert_eq!(tested.len(), 1);
    assert_eq!(
        tested[0].0,
        "compat/sonarr/library/anime/api/v3/downloadclient/test"
    );
    assert_eq!(tested[0].1["fields"][3]["value"], "/marker");

    // A missing entry never proves a file was deleted.
    assert_eq!(inventory::files(&http, &arr).await.unwrap(), None);
    let files: Vec<_> = inventory::link_candidates(&http, &arr)
        .await
        .unwrap()
        .into_iter()
        .map(|f| (f.id, f.path))
        .collect();
    assert_eq!(
        files,
        [
            (5, "/media/films/a.mkv".to_owned()),
            (7, "/media/shows/b.strm".to_owned()),
        ]
    );
    assert_eq!(
        library::root_folders(&http, &arr).await.unwrap(),
        ["/media/films", "/media/shows"]
    );
    infinidysk_arr::refresh_downloads(&http, &arr)
        .await
        .unwrap();
    assert!(!webhook::has_altmount_webhook(&http, &arr).await.unwrap());
}

#[tokio::test]
async fn refuses_what_it_cannot_read_in_full() {
    let api = Router::new().fallback(|method: Method, uri: Uri| async move {
        let films = json!([{"id": "films", "facet": "MOVIE"}]);
        let about = |version: &str, visible: Value, managed: Value| {
            Json(json!({"data": {
                "scryerVersion": version, "visible": visible, "managed": managed,
            }}))
            .into_response()
        };
        let response: Response = match uri.path() {
            "/old/graphql" => about("0.24.0", films.clone(), films),
            "/new/graphql" => about("1.0.0-rc.1", films.clone(), films),
            "/partial/graphql" => about(
                "0.24.2",
                json!([{"id": "films", "facet": "MOVIE"}, {"id": "anime", "facet": "ANIME"}]),
                films,
            ),
            // Scryer leaves a library the key may not view out of both lists.
            "/hidden/graphql" | "/granted/graphql" => {
                let second = if uri.path() == "/hidden/graphql" {
                    json!([])
                } else {
                    json!(["VIEW", "MANAGE_TITLES"])
                };
                Json(json!({"data": {
                    "scryerVersion": "0.24.2", "visible": films, "managed": films,
                    "me": {"libraryPermissions": [
                        {"permissions": ["VIEW", "MANAGE_TITLES"]}, {"permissions": second},
                    ]},
                }}))
                .into_response()
            }
            "/none/graphql" => about("0.24.2", json!([]), json!([])),
            "/type/graphql" => {
                let music = json!([{"id": "music", "facet": "MUSIC"}]);
                about("0.24.2", music.clone(), music)
            }
            "/refused/graphql" => {
                Json(json!({"data": null, "errors": [{"message": "busy"}]})).into_response()
            }
            "/partly/graphql" => Json(json!({
                "data": {
                    "scryerVersion": "0.24.2", "me": null, "visible": films, "managed": films,
                },
                "errors": [{"message": "busy"}],
            }))
            .into_response(),
            "/page/graphql" => Html("<!doctype html>").into_response(),
            "/key/graphql" => StatusCode::UNAUTHORIZED.into_response(),
            "/missing/graphql" | "/compat/sonarr/api/v3/system/status" => {
                StatusCode::NOT_FOUND.into_response()
            }
            "/busy/graphql" => about("0.24.2", films.clone(), films),
            "/limited/graphql" | "/busy/compat/radarr/library/films/api/v3/downloadclient" => {
                StatusCode::TOO_MANY_REQUESTS.into_response()
            }
            path => panic!("unexpected call {method} {path}"),
        };
        response
    });
    let url = serve(api).await;
    let http = reqwest::Client::new();
    let scryer = |case: &str| instance(Profile::Scryer, format!("{url}/{case}"));

    assert!(matches!(
        infinidysk_arr::version(&http, &scryer("old")).await,
        Err(Error::Outdated { found, oldest: "0.24.2" }) if found == "0.24.0"
    ));
    for case in ["new", "granted"] {
        let version = infinidysk_arr::version(&http, &scryer(case)).await;
        assert!(version.is_ok(), "{case}: {version:?}");
    }
    for case in ["page", "missing"] {
        let error = infinidysk_arr::version(&http, &scryer(case))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                Error::WrongApp {
                    expected: "Scryer",
                    ..
                }
            ),
            "{case}: {error:?}"
        );
    }
    assert!(matches!(
        infinidysk_arr::version(&http, &scryer("key")).await,
        Err(Error::Rejected {
            status: StatusCode::UNAUTHORIZED,
            ..
        })
    ));
    for case in ["limited", "busy"] {
        let error = infinidysk_arr::download_clients(&http, &scryer(case))
            .await
            .unwrap_err();
        assert!(error.is_transient(), "{case}: {error:?}");
    }
    for case in ["refused", "partly"] {
        let error = infinidysk_arr::version(&http, &scryer(case))
            .await
            .unwrap_err();
        assert!(error.is_transient(), "{case}: {error:?}");
        assert_eq!(error.to_string(), "it answered with an error: busy");
    }
    for case in ["partial", "none", "hidden"] {
        let error = infinidysk_arr::version(&http, &scryer(case))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::MissingAccess), "{case}: {error:?}");
        assert!(!error.is_transient());
    }
    // Remove unlinked files must not take the folders such a key sees for all of them.
    assert!(matches!(
        library::root_folders(&http, &scryer("partial")).await,
        Err(Error::MissingAccess)
    ));
    assert!(matches!(
        infinidysk_arr::download_clients(&http, &scryer("type")).await,
        Err(Error::Unexpected(_))
    ));

    for other in [
        "http://compat/sonarr",
        "http://sonarr:8989/incompat/sonarr",
        "http://sonarr:8989/compat/sonarr/library/a/b",
    ] {
        assert!(!infinidysk_arr::is_scryer_side(other), "{other}");
    }
    assert!(infinidysk_arr::is_scryer_side(
        "http://proxy/compat/sonarr-proxy/compat/sonarr"
    ));
    // A Sonarr or Radarr entry at a compatibility URL would delete what the key cannot see.
    for (profile, side) in [(Profile::Sonarr, "sonarr"), (Profile::Radarr, "radarr")] {
        for scope in ["", "/", "/library/films"] {
            let arr = instance(profile, format!("{url}/compat/{side}{scope}"));
            assert!(matches!(
                inventory::files(&http, &arr).await,
                Err(Error::Emulated("Scryer"))
            ));
            // Remove unlinked files must not take its folders for the whole library either.
            assert!(matches!(
                library::root_folders(&http, &arr).await,
                Err(Error::Emulated("Scryer"))
            ));
            assert!(!library::converts(&arr));
            // Nor may a repair through it take another version of a movie for ours.
            assert!(matches!(
                infinidysk_arr::owner(&http, &arr, "job", &[], None).await,
                Err(Error::Emulated("Scryer"))
            ));
        }
    }
    // Any other Arr may sit behind such an address.
    let whisparr = instance(Profile::Whisparr, format!("{url}/compat/sonarr"));
    assert!(matches!(
        infinidysk_arr::owner(&http, &whisparr, "job", &[], None).await,
        Err(Error::Rejected { .. })
    ));
}
