//! The admin routes for signing in at a debrid service with a code.
//!
//! A started sign-in lives in memory until its code ends. Nothing asks the service in the
//! background: the page that shows the code does, and when it closes nothing goes on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::IntoResponse;
use infinidysk_debrid::{Error, Service, SignIn};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use utoipa::ToSchema;
use uuid::Uuid;

use super::unix_ms;
use crate::admin::{Admin, ApiError, Fail};
use crate::config::DebridService;

/// Sign-ins at once. A new one takes the place of the oldest.
const MOST: usize = 16;
/// The longest that one is kept, whatever the service says.
const LONGEST: Duration = Duration::from_hours(1);
const ENDED: &str = "This code has ended. Start the sign-in again.";
const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];

#[derive(Default)]
pub(super) struct SignIns(Mutex<HashMap<Uuid, Arc<Started>>>);

struct Started {
    sign_in: SignIn,
    ends: Instant,
    /// What it gave. `TorBox` tells that once, and an answer to the page can get lost. One
    /// question at a time.
    token: Arc<tokio::sync::Mutex<Option<String>>>,
}

impl SignIns {
    fn running(&self) -> MutexGuard<'_, HashMap<Uuid, Arc<Started>>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        all.retain(|_, started| now < started.ends);
        all
    }

    fn add(&self, started: Started) -> Uuid {
        let id = Uuid::new_v4();
        let mut running = self.running();
        let oldest = running
            .iter()
            .min_by_key(|(_, s)| s.ends)
            .map(|(id, _)| *id);
        if let Some(oldest) = oldest.filter(|_| running.len() >= MOST) {
            running.remove(&oldest);
        }
        running.insert(id, Arc::new(started));
        id
    }
}

#[derive(Deserialize, ToSchema)]
pub struct DebridSignInRequest {
    service: DebridService,
}

#[derive(Serialize, ToSchema)]
pub struct DebridSignIn {
    id: Uuid,
    /// What the person confirms at the service.
    code: String,
    /// The service's page for that, with the code filled in.
    page: String,
    /// When the code ends.
    ends_at: i64,
    /// Seconds to wait before each question whether it was confirmed.
    ask_every: u64,
}

#[derive(Serialize, ToSchema)]
pub struct DebridSignInResult {
    /// What to save as the `token` of the account. Absent until the person confirmed the code.
    token: Option<String>,
}

/// Starts a sign-in at a debrid service, which the person confirms there with a code.
#[utoipa::path(post, path = "/api/v1/debrid/sign-ins", tag = "debrid",
    request_body = DebridSignInRequest,
    responses(
        (status = 200, body = DebridSignIn),
        (status = 400, body = ApiError),
        (status = 503, body = ApiError, description = "The service gave no code"),
    ))]
pub async fn post_debrid_sign_in(
    State(admin): State<Arc<Admin>>,
    body: Result<Json<DebridSignInRequest>, JsonRejection>,
) -> Result<impl IntoResponse, Fail> {
    let Ok(Json(request)) = body else {
        let expected = "expected a JSON object with a service";
        return Err(Fail::Bad(expected.to_owned()));
    };
    let service: Service = request.service.into();
    let debrid = &admin.debrid;
    let sign_in = debrid.accounts.sign_in(service).await.map_err(|error| {
        tracing::warn!(
            target: "infinidysk::admin",
            service = service.title(),
            reason = %error,
            "could not start a debrid sign-in",
        );
        let service = service.title();
        Fail::Unavailable(format!("{service} gave no code to sign in with: {error}."))
    })?;
    let ends = Instant::now() + sign_in.lasts().min(LONGEST);
    let (code, page) = (sign_in.code().to_owned(), sign_in.page().to_string());
    let ask_every = sign_in.every().as_secs();
    let id = debrid.sign_ins.add(Started {
        sign_in,
        ends,
        token: Arc::default(),
    });
    Ok((
        NO_STORE,
        Json(DebridSignIn {
            id,
            code,
            page,
            ends_at: unix_ms(ends),
            ask_every,
        }),
    ))
}

/// Asks the service once whether the person confirmed the code. Gives the same answer again
/// until the code ends.
#[utoipa::path(post, path = "/api/v1/debrid/sign-ins/{id}", tag = "debrid",
    params(("id" = Uuid, Path)),
    responses(
        (status = 200, body = DebridSignInResult),
        (status = 409, body = ApiError, description = "The code has ended"),
    ))]
pub async fn post_debrid_signed_in(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, Fail> {
    let debrid = &admin.debrid;
    let started = debrid.sign_ins.running().get(&id).cloned();
    let started = started.ok_or_else(|| Fail::Conflict(ENDED.to_owned()))?;
    let mut kept = Arc::clone(&started.token).lock_owned().await;
    let asked = if kept.is_some() {
        Ok(kept.clone())
    } else if Instant::now() >= started.ends {
        return Err(Fail::Conflict(ENDED.to_owned()));
    } else {
        let accounts = Arc::clone(debrid.accounts());
        // It goes on when the page goes away, as `TorBox` gives the token only once.
        let asked = tokio::spawn(async move {
            *kept = accounts.signed_in(&started.sign_in).await?;
            Ok(kept.clone())
        });
        asked.await.map_err(|_| Fail::Internal)?
    };
    let token = match asked {
        Ok(token) => token,
        Err(Error::Refused(why)) => return Err(Fail::Conflict(why)),
        // The service is in trouble. The page asks again until the code ends.
        Err(error) => {
            tracing::debug!(reason = %error, "no answer about a debrid sign-in");
            None
        }
    };
    Ok((NO_STORE, Json(DebridSignInResult { token })))
}
