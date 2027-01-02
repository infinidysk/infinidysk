//! Scryer answers as two Arrs: its movies as a Radarr under `/compat/radarr`, its series and
//! anime as a Sonarr under `/compat/sonarr`, each also for one library. Its compatibility ids
//! are unique across both, so one entry covers the whole instance. Only its GraphQL API says
//! which app and version it is and which libraries the key may use.

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Api, Arr, Error, Profile, SabClient, Session, inventory, sab_client};

const MOVIES: &str = "compat/radarr";
const SHOWS: &str = "compat/sonarr";
/// The first published version that lists the download clients and categories its grabs use.
const OLDEST: &str = "0.24.2";
const ABOUT: &str = "{scryerVersion me{libraryPermissions{permissions}} \
                     visible: libraries{id facet} \
                     managed: libraries(permission: MANAGE_TITLES){id facet}}";

/// Whether `url` is one of Scryer's compatibility endpoints, whole or for one library, rather
/// than Scryer itself.
#[must_use]
pub fn is_scryer_side(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let path: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    matches!(
        path.as_slice(),
        [.., "compat", "radarr" | "sonarr"] | [.., "compat", "radarr" | "sonarr", "library", _]
    )
}

#[derive(Deserialize)]
struct Reply {
    data: Option<About>,
    #[serde(default)]
    errors: Vec<Refusal>,
}

#[derive(Deserialize)]
struct Refusal {
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct About {
    scryer_version: String,
    me: Option<Caller>,
    /// The libraries the key may view.
    visible: Vec<Library>,
    /// Those whose download clients it may read.
    managed: Vec<Library>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Caller {
    /// One for each library the key or its owner has a grant of its own for, also where the
    /// key may not view it.
    library_permissions: Vec<Grant>,
}

#[derive(Deserialize)]
struct Grant {
    permissions: Vec<String>,
}

#[derive(Deserialize)]
struct Library {
    id: String,
    facet: String,
}

/// Scryer limits the calls of each address, so a refusal for that ends by itself.
async fn listing<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, Error> {
    inventory::listing(request)
        .await
        .map_err(|error| match error {
            Error::Rejected {
                status: StatusCode::TOO_MANY_REQUESTS,
                ..
            } => Error::Failed("too many requests".to_owned()),
            error => error,
        })
}

/// Its version and libraries. A library the key may not manage is an error: we could not tell
/// which downloads are its own.
// ponytail: nothing names a library that the key may not view and that no grant names, such as
// one added later. The setup guide warns about it; check it here once Scryer tells.
async fn about(http: &reqwest::Client, arr: &Arr) -> Result<About, Error> {
    let other_app = || Error::WrongApp {
        expected: "Scryer",
        found: "an unknown app".to_owned(),
    };
    let request = http
        .post(format!("{}/graphql", arr.url.trim_end_matches('/')))
        .bearer_auth(&arr.api_key)
        .json(&json!({ "query": ABOUT }));
    let about = match listing::<Reply>(request).await {
        Ok(Reply {
            data: Some(about),
            errors,
        }) if errors.is_empty() => about,
        // GraphQL reports its errors with a 200, also next to the fields it could read.
        Ok(Reply { errors, .. }) => {
            return Err(errors.first().map_or_else(other_app, |error| {
                Error::Failed(error.message.chars().take(300).collect())
            }));
        }
        // Another app answers this path with its web page, a 404 or a 405.
        Err(
            Error::Unexpected(_)
            | Error::Rejected {
                status: StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED,
                ..
            },
        ) => return Err(other_app()),
        Err(error) => return Err(error),
    };
    if release(&about.scryer_version) < release(OLDEST) {
        return Err(Error::Outdated {
            found: about.scryer_version,
            oldest: OLDEST,
        });
    }
    let mut grants = about.me.iter().flat_map(|me| &me.library_permissions);
    if about.managed.is_empty()
        || about.managed.len() < about.visible.len()
        || grants.any(|grant| !grant.permissions.iter().any(|p| p == "MANAGE_TITLES"))
    {
        return Err(Error::MissingAccess);
    }
    Ok(about)
}

/// Major, minor and patch of `version`; a part that is missing or no number counts as 0.
fn release(version: &str) -> [u64; 3] {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|part| part.parse().unwrap_or(0));
    [(); 3].map(|()| parts.next().unwrap_or(0))
}

/// Checks the instance is a Scryer we support with a key that can manage its libraries, and
/// returns its version.
pub(crate) async fn version(http: &reqwest::Client, arr: &Arr) -> Result<String, Error> {
    Ok(about(http, arr).await?.scryer_version)
}

/// `arr` as the Radarr or Sonarr it answers as at `path`.
fn at(arr: &Arr, profile: Profile, path: &str) -> Arr {
    Arr {
        profile,
        url: format!("{}/{path}", arr.url.trim_end_matches('/')),
        ..arr.clone()
    }
}

/// The whole instance: every movie, then every series and anime the key may view.
pub(crate) fn sides(arr: &Arr) -> [Arr; 2] {
    [
        at(arr, Profile::Radarr, MOVIES),
        at(arr, Profile::Sonarr, SHOWS),
    ]
}

/// Each library on its own. Only there does the client list follow the library's own routing,
/// and only there does an anime library name its own category.
async fn libraries(http: &reqwest::Client, arr: &Arr) -> Result<Vec<Arr>, Error> {
    about(http, arr)
        .await?
        .managed
        .iter()
        .map(|library| {
            let (profile, side) = match library.facet.as_str() {
                "MOVIE" => (Profile::Radarr, MOVIES),
                "SERIES" | "ANIME" => (Profile::Sonarr, SHOWS),
                _ => return Err(Error::Unexpected("unknown Scryer library type")),
            };
            Ok(at(arr, profile, &format!("{side}/library/{}", library.id)))
        })
        .collect()
}

/// The SABnzbd clients `library` sends its grabs to.
async fn routed(http: &reqwest::Client, library: &Arr) -> Result<Vec<SabClient>, Error> {
    let s = Session {
        http,
        arr: library,
        api: Api::Classic,
    };
    let clients: Vec<Value> = listing(s.call(Method::GET, "downloadclient")).await?;
    Ok(clients
        .iter()
        .filter_map(|client| sab_client(client, library.profile))
        .filter(|client| client.enabled)
        .collect())
}

/// Each client a library uses, once, with the categories of every library that uses it.
pub(crate) async fn sab_clients(
    http: &reqwest::Client,
    arr: &Arr,
) -> Result<Vec<SabClient>, Error> {
    let mut clients: Vec<SabClient> = Vec::new();
    for library in libraries(http, arr).await? {
        for client in routed(http, &library).await? {
            let Some(known) = clients.iter_mut().find(|c| c.id == client.id) else {
                clients.push(client);
                continue;
            };
            known.uncategorized |= client.uncategorized;
            for (name, media) in client.categories {
                if !known
                    .categories
                    .iter()
                    .any(|(c, _)| c.eq_ignore_ascii_case(&name))
                {
                    known.categories.push((name, media));
                }
            }
        }
    }
    Ok(clients)
}

/// A library that uses download client `id`, which is where the client can be tested.
pub(crate) async fn library_of_client(
    http: &reqwest::Client,
    arr: &Arr,
    id: i64,
) -> Result<Arr, Error> {
    for library in libraries(http, arr).await? {
        if routed(http, &library).await?.iter().any(|c| c.id == id) {
            return Ok(library);
        }
    }
    Err(Error::Unexpected("no library uses the download client"))
}
