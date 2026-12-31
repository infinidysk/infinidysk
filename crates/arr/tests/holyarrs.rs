//! `HolyArrs` compatibility API verification, SAB client parsing, webhook flags and
//! link-candidate inventory.

use std::sync::{Arc, Mutex};

use axum::http::Uri;
use axum::{Json, Router};
use infinidysk_arr::{Arr, Error, Profile, inventory, library, webhook};
use serde_json::{Value, json};
use uuid::Uuid;

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(infinidysk_arr::redirects())
        .http1_only()
        .build()
        .unwrap()
}

fn instance(profile: Profile, url: String) -> Arr {
    Arr {
        id: Uuid::now_v7(),
        name: "holy".into(),
        profile,
        url,
        api_key: "placeholder-key".into(),
    }
}

#[test]
fn holy_side_validates_compatibility_urls() {
    assert_eq!(
        infinidysk_arr::holy_side("http://holyarrs:6262/sonarr").unwrap(),
        Profile::Sonarr
    );
    assert_eq!(
        infinidysk_arr::holy_side("https://media.example/proxy/radarr/").unwrap(),
        Profile::Radarr
    );
    for bad in [
        "http://holyarrs:6262",
        "http://holyarrs:6262/lidarr",
        "http://holyarrs:6262/sonarr/api/v3",
        "http://holyarrs:6262/radarr?x=1",
        "http://holyarrs:6262/radarr#frag",
        "http://user:pass@holyarrs:6262/radarr",
        "http://holyarrs:6262/a/../radarr",
        "http://holyarrs:6262//radarr",
        "ftp://holyarrs:6262/radarr",
        "http:///radarr",
    ] {
        assert!(
            infinidysk_arr::holy_side(bad).is_err(),
            "accepted invalid URL {bad}"
        );
    }
}

#[tokio::test]
async fn version_verifies_markers_and_rejects_emulated_sonarr_or_radarr() {
    let api = Router::new().fallback(|uri: Uri| async move {
        let body = match uri.path() {
            "/holy/sonarr/api/v3/system/status" => json!({
                "appName": "Sonarr",
                "instanceName": "HolyArrs",
                "packageAuthor": "HolyArrs",
                "version": "4.0.0"
            }),
            "/holy/radarr/api/v3/system/status" => json!({
                "appName": "Radarr",
                "instanceName": "HolyArrs",
                "packageAuthor": "HolyArrs",
                "version": "5.0.0"
            }),
            "/wrong-side/sonarr/api/v3/system/status" => json!({
                "appName": "Radarr",
                "instanceName": "HolyArrs",
                "packageAuthor": "HolyArrs",
                "version": "5.0.0"
            }),
            "/real/sonarr/api/v3/system/status" => json!({
                "appName": "Sonarr",
                "version": "4.0.0"
            }),
            _ => panic!("unexpected path {}", uri.path()),
        };
        Json(body)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let http = client();

    for side in ["sonarr", "radarr"] {
        let arr = instance(Profile::HolyArrs, format!("http://{addr}/holy/{side}"));
        assert!(infinidysk_arr::version(&http, &arr).await.is_ok());
    }

    // Legacy Sonarr or Radarr pointing at HolyArrs fails with Emulated (non-transient).
    let legacy_sonarr = instance(Profile::Sonarr, format!("http://{addr}/holy/sonarr"));
    let err = infinidysk_arr::version(&http, &legacy_sonarr)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Emulated), "got {err:?}");
    assert!(!err.is_transient());

    let legacy_radarr = instance(Profile::Radarr, format!("http://{addr}/holy/radarr"));
    let err = infinidysk_arr::version(&http, &legacy_radarr)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Emulated), "got {err:?}");

    // A HolyArrs entry pointed at real Sonarr or the wrong side fails with WrongApp.
    let real = instance(Profile::HolyArrs, format!("http://{addr}/real/sonarr"));
    assert!(matches!(
        infinidysk_arr::version(&http, &real).await,
        Err(Error::WrongApp {
            expected: "HolyArrs",
            ..
        })
    ));
    let wrong_side = instance(
        Profile::HolyArrs,
        format!("http://{addr}/wrong-side/sonarr"),
    );
    assert!(matches!(
        infinidysk_arr::version(&http, &wrong_side).await,
        Err(Error::WrongApp {
            expected: "Sonarr",
            ..
        })
    ));
}

#[tokio::test]
async fn sab_clients_webhooks_roots_and_inventory_follow_holyarrs_compatibility_api() {
    let posted_hooks: Arc<Mutex<Vec<Value>>> = Arc::default();
    let hooks_log = Arc::clone(&posted_hooks);
    let api = Router::new().fallback(move |uri: Uri, body: Option<Json<Value>>| {
        let hooks_log = Arc::clone(&hooks_log);
        async move {
            let (side, endpoint) = uri
                .path()
                .strip_prefix('/')
                .unwrap()
                .split_once("/api/v3/")
                .unwrap();
            let shows = side == "sonarr";
            let res = match endpoint {
                "system/status" => json!({
                    "appName": if shows { "Sonarr" } else { "Radarr" },
                    "instanceName": "HolyArrs",
                    "packageAuthor": "HolyArrs",
                    "version": "4.0"
                }),
                "downloadclient" => json!([
                    {
                        "id": 1,
                        "name": "sab-main",
                        "implementation": "Sabnzbd",
                        "enable": true,
                        "fields": [
                            {"name": "host", "value": "infinidysk"},
                            {"name": "port", "value": 8080},
                            {"name": "useSsl", "value": false},
                            {"name": "urlBase", "value": ""},
                            {"name": "apiKey", "value": "placeholder-untrusted"},
                            {"name": if shows { "tvCategory" } else { "movieCategory" }, "value": if shows { "tv" } else { "movies" }}
                        ]
                    },
                    {
                        "id": 2,
                        "name": "sab-disabled",
                        "implementation": "Sabnzbd",
                        "enable": false,
                        "fields": [
                            {"name": "host", "value": ""},
                            {"name": "port", "value": 0},
                            {"name": if shows { "tvCategory" } else { "movieCategory" }, "value": ""}
                        ]
                    },
                    {
                        "id": 3,
                        "name": "other",
                        "implementation": "Nzbget",
                        "enable": true,
                        "fields": []
                    }
                ]),
                "rootfolder" => json!([
                    {"path": "/data/media/", "accessible": false}
                ]),
                "series" if shows => json!([{"id": 10}]),
                "episodefile" if shows => {
                    assert_eq!(uri.query(), Some("seriesId=10"));
                    // Multi-episode files appear twice with identical id and path.
                    json!([
                        {"id": 7, "path": "/data/media/s01e01e02.mkv"},
                        {"id": 7, "path": "/data/media/s01e01e02.mkv"}
                    ])
                }
                "movie" if !shows => json!([{"id": 1}, {"id": 2}]),
                "moviefile" if !shows => {
                    assert_eq!(uri.query(), Some("movieId=1&movieId=2"));
                    json!([{"id": 9, "path": "/data/media/a.mkv"}])
                }
                "notification" => {
                    if let Some(Json(payload)) = body {
                        hooks_log.lock().unwrap().push(payload);
                        json!({"id": 42})
                    } else {
                        json!([])
                    }
                }
                "notification/42" => {
                    if let Some(Json(payload)) = body {
                        hooks_log.lock().unwrap().push(payload);
                    }
                    json!({"id": 42})
                }
                _ => panic!("unexpected endpoint {endpoint}"),
            };
            Json(res)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let http = client();

    for (side, expected_cat, expected_path) in [
        ("sonarr", "tv", "/data/media/s01e01e02.mkv"),
        ("radarr", "movies", "/data/media/a.mkv"),
    ] {
        let arr = instance(Profile::HolyArrs, format!("http://{addr}/{side}"));
        // Full inventory stays disabled so absence never triggers deletion.
        assert_eq!(inventory::files(&http, &arr).await.unwrap(), None);
        // Refresh is a no-op because HolyArrs polls on its own.
        infinidysk_arr::refresh_downloads(&http, &arr)
            .await
            .unwrap();

        let clients = infinidysk_arr::sab_clients(&http, &arr).await.unwrap();
        assert_eq!(clients.len(), 2);
        assert!(clients[0].enabled);
        assert_eq!(clients[0].categories.len(), 1);
        assert_eq!(clients[0].categories[0].0, expected_cat);
        assert_eq!(
            clients[0].api_key, None,
            "HolyArrs SAB key must always be verified via probe"
        );
        assert!(!clients[1].enabled);

        let roots = library::root_folders(&http, &arr).await.unwrap();
        assert_eq!(roots, ["/data/media"]);

        let candidates = inventory::link_candidates(&http, &arr).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, expected_path);
    }

    let arr = instance(Profile::HolyArrs, format!("http://{addr}/radarr"));
    let hook = webhook::Hook {
        name: "infinidysk-test",
        url: "http://infinidysk:8080/api/v1/arr/test/webhook",
        username: "infinidysk",
        password: "placeholder-sab-key",
    };
    webhook::register(&http, &arr, &hook).await.unwrap();
    let hooks = posted_hooks.lock().unwrap();
    assert_eq!(hooks.len(), 2, "create disabled then enable");
    for (i, expected_on) in [(0, false), (1, true)] {
        let obj = hooks[i].as_object().unwrap();
        let on_keys: Vec<_> = obj.keys().filter(|k| k.starts_with("on")).collect();
        assert_eq!(on_keys.len(), 3, "unexpected event flags: {on_keys:?}");
        for key in ["onDownload", "onUpgrade", "onRename"] {
            assert_eq!(obj[key], json!(expected_on), "step {i} {key}");
        }
    }
}

#[tokio::test]
async fn link_candidates_rejects_conflicting_file_ids_or_paths() {
    let api = Router::new().fallback(|uri: Uri| async move {
        let (case, endpoint) = uri
            .path()
            .strip_prefix('/')
            .unwrap()
            .split_once("/radarr/api/v3/")
            .unwrap();
        let body = match endpoint {
            "system/status" => json!({
                "appName": "Radarr",
                "instanceName": "HolyArrs",
                "packageAuthor": "HolyArrs",
                "version": "5.0"
            }),
            "movie" => json!([{"id": 1}]),
            "moviefile" if case == "diff-path" => json!([
                {"id": 7, "path": "/data/a.mkv"},
                {"id": 7, "path": "/data/b.mkv"}
            ]),
            "moviefile" if case == "diff-id" => json!([
                {"id": 7, "path": "/data/a.mkv"},
                {"id": 8, "path": "/data/a.mkv"}
            ]),
            _ => panic!("unexpected endpoint {endpoint}"),
        };
        Json(body)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let http = client();

    for case in ["diff-path", "diff-id"] {
        let arr = instance(Profile::HolyArrs, format!("http://{addr}/{case}/radarr"));
        assert!(
            matches!(
                inventory::link_candidates(&http, &arr).await,
                Err(Error::Unexpected(_))
            ),
            "expected conflict rejection for {case}"
        );
    }
}
