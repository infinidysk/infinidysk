//! The `object_store` S3 client on our own reqwest client: one direct HTTPS connection
//! pool, a fast store for playback reads and a patient one for everything else.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt as _;
use http_body_util::{BodyExt as _, Limited};
use object_store::aws::{AmazonS3, AmazonS3Builder, AwsCredential, S3ConditionalPut};
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse,
    HttpResponseBody, HttpService,
};
use object_store::path::Path;
use object_store::{
    BackoffConfig, ClientOptions, GetOptions, ObjectStore, PutMode, PutOptions, RetryConfig,
    RetryError, StaticCredentialProvider,
};
use sha2::{Digest as _, Sha256};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::{Key, Lane, Marker, OBJECT_MAX, Problem, Stored, WriteMode};
use crate::config::{Destination, Par2Bucket};

const CONNECT: Duration = Duration::from_secs(5);
/// Per read of the body, so a large object may take longer in total.
const READ: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(60);
const MARKER_MAX: u64 = 256;

/// A bucket client. Cheap to clone; clones share the connection pool.
#[derive(Clone, Debug)]
pub(crate) struct Bucket(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    destination: Destination,
    transfers: Mutex<Transfers>,
    playback: AmazonS3,
    background: AmazonS3,
    writer: AmazonS3,
}

/// Complete object bodies on this connection, including verification and marker reads.
/// A lost PUT reply cannot confirm an upload. These counts exclude partial transfers,
/// service errors and HTTP overhead, and never enter provider statistics.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, utoipa::ToSchema)]
pub struct Transfers {
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    /// Unix milliseconds of the last complete GET or acknowledged PUT.
    pub last_success_at: Option<i64>,
}

/// Hands our reqwest client to `object_store`, which then ignores its own
/// [`ClientOptions`]: TLS, proxy and timeouts are what [`Bucket::connect`] sets.
#[derive(Clone, Debug)]
struct Direct(reqwest::Client);

impl HttpConnector for Direct {
    fn connect(&self, _: &ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(self.clone()))
    }
}

#[async_trait::async_trait]
impl HttpService for Direct {
    async fn call(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let response = self.0.call(req).await?;
        if response.status().is_success() {
            return Ok(response);
        }
        // object_store collects service errors as text before returning to us.
        // Bound both the size hint and the stream, including chunked errors.
        Ok(response.map(|body| {
            let limited = Limited::new(body, 64 * 1024)
                .map_err(|error| HttpError::new_boxed(HttpErrorKind::Decode, error));
            HttpResponseBody::new(limited)
        }))
    }
}

/// What a single `PUT` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Put {
    Written,
    /// A create-only `PUT` found an object at the key.
    Exists,
}

impl Bucket {
    /// A client for checked settings ([`super::checked`]); builds no connection yet.
    pub(crate) fn connect(settings: &Par2Bucket) -> Result<Self, Problem> {
        Self::connect_with(settings, |builder| builder)
    }

    /// [`Self::connect`] with test-only TLS roots and name resolution.
    pub(super) fn connect_with(
        settings: &Par2Bucket,
        tune: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Self, Problem> {
        let settings = super::checked(settings).map_err(|_| Problem::Settings)?;
        let destination = settings.destination();
        let http = tune(
            reqwest::Client::builder()
                .user_agent(format!("infinidysk/{}", crate::update::VERSION))
                .https_only(true)
                // Never the provider proxy, a system proxy or `HTTPS_PROXY`.
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .http1_only()
                .connect_timeout(CONNECT)
                .read_timeout(READ)
                .pool_idle_timeout(IDLE),
        )
        .build()
        .map_err(|_| Problem::Settings)?;
        let endpoint = if destination.path_style {
            destination.endpoint.clone()
        } else {
            // `object_store` takes a virtual-hosted endpoint with the bucket in it.
            destination.endpoint.replacen(
                "https://",
                &format!("https://{}.", destination.bucket),
                1,
            )
        };
        // Explicit keys only: without them the builder would look for cloud credentials.
        let credentials = Arc::new(StaticCredentialProvider::new(AwsCredential {
            key_id: settings.access_key_id.0,
            secret_key: settings.secret_access_key.0,
            token: None,
        }));
        let store = |retry: RetryConfig| {
            AmazonS3Builder::new()
                .with_endpoint(&endpoint)
                .with_bucket_name(&destination.bucket)
                .with_region(&destination.region)
                .with_virtual_hosted_style_request(!destination.path_style)
                .with_credentials(Arc::clone(&credentials) as _)
                .with_conditional_put(S3ConditionalPut::ETagMatch)
                .with_http_connector(Direct(http.clone()))
                .with_retry(retry)
                .build()
                .map_err(|_| Problem::Settings)
        };
        Ok(Self(Arc::new(Inner {
            transfers: Mutex::default(),
            playback: store(RetryConfig {
                backoff: BackoffConfig {
                    init_backoff: Duration::from_millis(50),
                    max_backoff: Duration::from_millis(250),
                    base: 2.0,
                },
                max_retries: 1,
                retry_timeout: Lane::Playback.first_byte(),
            })?,
            background: store(RetryConfig {
                backoff: BackoffConfig::default(),
                max_retries: 3,
                retry_timeout: Duration::from_secs(60),
            })?,
            // Settle an uncertain PUT by GET before a caller can try another write.
            writer: store(RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            })?,
            destination,
        })))
    }

    /// Endpoint, bucket, region, prefix and addressing; no keys.
    #[cfg(test)]
    pub(crate) fn destination(&self) -> &Destination {
        &self.0.destination
    }

    pub(crate) fn transfers(&self) -> Transfers {
        *self
            .0
            .transfers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn transferred(&self, downloaded: usize, uploaded: usize) {
        let mut totals = self
            .0
            .transfers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        totals.downloaded_bytes = totals.downloaded_bytes.saturating_add(downloaded as u64);
        totals.uploaded_bytes = totals.uploaded_bytes.saturating_add(uploaded as u64);
        totals.last_success_at = Some(infinidysk_db::now_ms());
    }

    fn path(&self, key: &Key) -> Result<Path, Problem> {
        Path::parse(format!("{}{}", self.0.destination.prefix, key.as_str()))
            .map_err(|_| Problem::Settings)
    }

    /// Reads the whole object at `key`: `Ok(None)` only on an S3 `NoSuchKey` answer. At
    /// most `limit` bytes (and [`OBJECT_MAX`]), checked before and while reading; the
    /// time limits of `lane`, cut to `deadline` when one is given.
    pub(crate) async fn get(
        &self,
        lane: Lane,
        key: &Key,
        limit: u64,
        deadline: Option<Instant>,
    ) -> Result<Option<Bytes>, Problem> {
        let start = Instant::now();
        let end = deadline.map_or_else(|| start + lane.total(), |d| d.min(start + lane.total()));
        self.get_before(lane, key, limit, end.min(start + lane.first_byte()), end)
            .await
    }

    /// Playback also charges the time spent waiting for admission to its first byte.
    pub(super) async fn get_before(
        &self,
        lane: Lane,
        key: &Key,
        limit: u64,
        first_by: Instant,
        end: Instant,
    ) -> Result<Option<Bytes>, Problem> {
        if Instant::now() >= first_by {
            return Err(Problem::Timeout);
        }
        let store = match lane {
            Lane::Playback => &self.0.playback,
            Lane::Background => &self.0.background,
        };
        let path = self.path(key)?;
        let result = match timeout_at(first_by, store.get_opts(&path, GetOptions::default())).await
        {
            Err(_) => return Err(Problem::Timeout),
            Ok(Err(error)) => {
                return match classify(&error) {
                    Problem::Missing => Ok(None),
                    problem => Err(problem),
                };
            }
            Ok(Ok(result)) => result,
        };
        let size = result.meta.size;
        if size > limit.min(OBJECT_MAX) {
            return Err(Problem::TooLarge);
        }
        let size = usize::try_from(size).map_err(|_| Problem::TooLarge)?;
        let mut body = BytesMut::with_capacity(size);
        let mut stream = result.into_stream();
        loop {
            let by = if body.is_empty() { first_by } else { end };
            let Some(chunk) = timeout_at(by, stream.next())
                .await
                .map_err(|_| Problem::Timeout)?
            else {
                break;
            };
            let chunk = chunk.map_err(|error| classify(&error))?;
            if chunk.len() > size - body.len() {
                return Err(Problem::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() != size {
            return Err(Problem::Network);
        }
        self.transferred(size, 0);
        Ok(Some(body.freeze()))
    }

    /// One background `PUT`.
    pub(super) async fn put(&self, key: &Key, body: Bytes, mode: PutMode) -> Result<Put, Problem> {
        let size = body.len();
        let create = matches!(mode, PutMode::Create);
        let path = self.path(key)?;
        let options = PutOptions {
            mode,
            ..PutOptions::default()
        };
        match timeout(
            Lane::Background.total(),
            self.0.writer.put_opts(&path, body.into(), options),
        )
        .await
        {
            Err(_) => Err(Problem::Timeout),
            Ok(Ok(_)) => {
                self.transferred(0, size);
                Ok(Put::Written)
            }
            Ok(Err(object_store::Error::AlreadyExists { .. })) if create => Ok(Put::Exists),
            Ok(Err(error)) => Err(classify(&error)),
        }
    }

    /// Writes `body` at `key` without replacing another object, then reads the whole
    /// object back and compares. An error leaves nothing for the caller to rely on;
    /// [`Problem::Mismatch`] means another object holds the key and needs attention.
    pub(crate) async fn store(
        &self,
        mode: WriteMode,
        key: &Key,
        body: Bytes,
    ) -> Result<Stored, Problem> {
        let length = body.len() as u64;
        // Never upload an object we cannot read back, even when its payload fits
        // the format limit and only the envelope puts it over the transport limit.
        if length > OBJECT_MAX {
            return Err(Problem::TooLarge);
        }
        let expected: [u8; 32] = Sha256::digest(&body).into();
        let put = match mode {
            WriteMode::Conditional => PutMode::Create,
            WriteMode::CheckThenWrite => {
                match self.get(Lane::Background, key, length, None).await {
                    Ok(Some(found)) => {
                        return same(&found, &expected).map(|()| Stored::AlreadyPresent);
                    }
                    Ok(None) => {}
                    Err(Problem::TooLarge) => return Err(Problem::Mismatch),
                    Err(problem) => return Err(problem),
                }
                PutMode::Overwrite
            }
        };
        let stored = match self.put(key, body, put).await {
            Ok(Put::Written) => Stored::Created,
            Ok(Put::Exists) => Stored::AlreadyPresent,
            Err(problem) if lost_reply(problem) => {
                return match self.read_back(key, length).await {
                    Ok(found) => same(&found, &expected).map(|()| Stored::AlreadyPresent),
                    Err(Problem::Mismatch) => Err(Problem::Mismatch),
                    Err(_) => Err(problem),
                };
            }
            Err(problem) => return Err(problem),
        };
        same(&self.read_back(key, length).await?, &expected)?;
        Ok(stored)
    }

    /// The whole object after a write: it must exist and be `length` bytes at most.
    async fn read_back(&self, key: &Key, length: u64) -> Result<Bytes, Problem> {
        match self.get(Lane::Background, key, length, None).await {
            Ok(Some(found)) => Ok(found),
            Ok(None) => Err(Problem::Ambiguous),
            Err(Problem::TooLarge) => Err(Problem::Mismatch),
            Err(problem) => Err(problem),
        }
    }

    /// Writes and verifies a new random marker outside `probe/`. The caller saves it.
    pub(crate) async fn write_marker(&self, mode: WriteMode) -> Result<Marker, Problem> {
        let key =
            Key::new(format!("marker/{}", Uuid::new_v4().simple())).ok_or(Problem::Settings)?;
        let body = Bytes::from(format!(
            "infinidysk bucket marker\n{}\n",
            Uuid::new_v4().simple()
        ));
        let sha256 = Sha256::digest(&body).into();
        self.store(mode, &key, body).await?;
        Ok(Marker { key, sha256 })
    }

    /// Reads `marker` and compares it with its saved digest.
    pub(crate) async fn check_marker(&self, lane: Lane, marker: &Marker) -> Result<(), Problem> {
        let start = Instant::now();
        self.check_marker_before(
            lane,
            marker,
            start + lane.first_byte(),
            start + lane.total(),
        )
        .await
    }

    pub(super) async fn check_marker_before(
        &self,
        lane: Lane,
        marker: &Marker,
        first_by: Instant,
        end: Instant,
    ) -> Result<(), Problem> {
        let found = self
            .get_before(lane, &marker.key, MARKER_MAX, first_by, end)
            .await?
            .ok_or(Problem::Missing)?;
        same(&found, &marker.sha256)
    }
}

fn same(found: &[u8], expected: &[u8; 32]) -> Result<(), Problem> {
    if Sha256::digest(found).as_slice() == expected {
        Ok(())
    } else {
        Err(Problem::Mismatch)
    }
}

/// Failures after which a write may still have been stored.
const fn lost_reply(problem: Problem) -> bool {
    matches!(
        problem,
        Problem::Timeout
            | Problem::Network
            | Problem::Server
            | Problem::Throttled
            | Problem::Ambiguous
    )
}

/// The [`Problem`] behind an `object_store` error, from the S3 error code, the HTTP
/// status or the transport error. Never reads more than the code from the body.
pub(super) fn classify(error: &object_store::Error) -> Problem {
    let retry = find::<RetryError>(error);
    let status = retry.and_then(RetryError::status).map(|s| s.as_u16());
    if let Some(problem) = retry
        .and_then(RetryError::body)
        .and_then(s3_code)
        .and_then(by_code)
        && (problem != Problem::Missing || status == Some(404))
        && (problem != Problem::Unsupported || matches!(status, Some(400 | 501)))
    {
        return problem;
    }
    match error {
        object_store::Error::NotImplemented { .. } | object_store::Error::NotSupported { .. } => {
            return Problem::Unsupported;
        }
        // A 404 without `NoSuchKey`, such as a proxy's page, is not a missing object.
        object_store::Error::NotFound { .. }
        | object_store::Error::AlreadyExists { .. }
        | object_store::Error::Precondition { .. }
        | object_store::Error::NotModified { .. } => return Problem::Ambiguous,
        _ => {}
    }
    match status {
        Some(301..=308) => Problem::Redirect,
        Some(401) => Problem::Credentials,
        Some(403) => Problem::Permission,
        Some(408) => Problem::Timeout,
        Some(409) => Problem::Ambiguous,
        Some(429) => Problem::Throttled,
        Some(501) => Problem::Unsupported,
        Some(507) => Problem::Capacity,
        Some(500..=599) => Problem::Server,
        Some(400..=499) => Problem::Rejected,
        Some(_) => Problem::Ambiguous,
        None => transport(error),
    }
}

/// The `<Code>` of an S3 error document, when it is a plain identifier.
fn s3_code(body: &str) -> Option<&str> {
    let start = body.find("<Code>")? + "<Code>".len();
    let code = body[start..].split_once("</Code>")?.0.trim();
    (!code.is_empty() && code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(code)
}

fn by_code(code: &str) -> Option<Problem> {
    Some(match code {
        "NoSuchKey" => Problem::Missing,
        "NoSuchBucket" => Problem::NoBucket,
        "AccessDenied" | "AllAccessDisabled" | "AccountProblem" => Problem::Permission,
        "InvalidAccessKeyId"
        | "SignatureDoesNotMatch"
        | "InvalidToken"
        | "ExpiredToken"
        | "InvalidSecurity" => Problem::Credentials,
        "RequestTimeTooSkewed" => Problem::Clock,
        "AuthorizationHeaderMalformed" | "IllegalLocationConstraintException" | "InvalidRegion" => {
            Problem::Region
        }
        "PermanentRedirect" | "TemporaryRedirect" | "Redirect" => Problem::Redirect,
        "SlowDown" | "TooManyRequests" | "RequestLimitExceeded" => Problem::Throttled,
        "QuotaExceeded" | "StorageQuotaExceeded" | "InsufficientStorage" | "XMinioStorageFull" => {
            Problem::Capacity
        }
        "NotImplemented" => Problem::Unsupported,
        "InternalError" | "ServiceUnavailable" => Problem::Server,
        "RequestTimeout" => Problem::Timeout,
        _ => return None,
    })
}

/// A failure without an HTTP response: TLS first, then the connection.
fn transport(error: &object_store::Error) -> Problem {
    if let Some(tls) = find::<rustls::Error>(error) {
        use rustls::CertificateError as C;
        return match tls {
            rustls::Error::InvalidCertificate(cert) => match cert {
                C::UnknownIssuer | C::BadSignature => Problem::TlsUntrusted,
                C::NotValidForName | C::NotValidForNameContext { .. } => Problem::TlsName,
                C::Expired
                | C::ExpiredContext { .. }
                | C::NotValidYet
                | C::NotValidYetContext { .. } => Problem::TlsExpired,
                _ => Problem::Tls,
            },
            _ => Problem::Tls,
        };
    }
    match find::<HttpError>(error).map(HttpError::kind) {
        Some(HttpErrorKind::Connect) => Problem::Unreachable,
        Some(HttpErrorKind::Timeout) => Problem::Timeout,
        Some(HttpErrorKind::Request | HttpErrorKind::Interrupted | HttpErrorKind::Decode) => {
            Problem::Network
        }
        Some(HttpErrorKind::InvalidRequest) => Problem::Settings,
        // A redirect without a location is the usual sign of a wrong region.
        _ if find::<RetryError>(error).is_some() => Problem::Redirect,
        _ => Problem::Ambiguous,
    }
}

/// The first `T` in the source chain. An `io::Error` is looked into: its own `source`
/// skips the error it wraps.
fn find<'a, T: std::error::Error + 'static>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a T> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(found) = error.downcast_ref::<T>() {
            return Some(found);
        }
        current = match error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
        {
            Some(inner) => Some(inner),
            None => error.source(),
        };
    }
    None
}
