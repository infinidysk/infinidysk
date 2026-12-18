//! `POST /api/v1/health/par2/bucket/check`.

use std::sync::{Arc, LazyLock};

use axum::Json;
use axum::extract::State;
use hmac::{Hmac, KeyInit as _, Mac as _};
use serde::Serialize;
use sha2::Sha256;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Bucket, EXPERIMENT, Probe, Problem, hex};
use crate::admin::{Admin, ApiError, Fail};
use crate::config::Par2Bucket;

#[derive(Debug, Serialize, ToSchema)]
pub struct BucketCheck {
    #[serde(flatten)]
    pub probe: Probe,
    /// The saved settings' revision when the test ran.
    pub revision: Uuid,
    /// Names the tested destination, addressing and keys in this server run, without
    /// revealing the keys. Equal settings give an equal value until a restart.
    pub fingerprint: String,
}

/// Tests an S3-compatible bucket with settings, saved or not, and changes no settings.
/// Masked keys are the saved ones, only for the saved endpoint, bucket, prefix, region and
/// addressing (and, for the secret, the saved access key ID). Writes two small objects
/// under `probe/` below the prefix and never deletes them. Needs the `par2-bucket`
/// experiment.
#[utoipa::path(post, path = "/api/v1/health/par2/bucket/check", tag = "health",
    request_body = Par2Bucket,
    responses((status = 200, body = BucketCheck), (status = 400, body = ApiError),
        (status = 409, body = ApiError)))]
pub async fn post_bucket_check(
    State(admin): State<Arc<Admin>>,
    Json(draft): Json<Par2Bucket>,
) -> Result<Json<BucketCheck>, Fail> {
    if !infinidysk_core::experiment(EXPERIMENT) {
        return Err(Fail::Conflict(
            "Enable S3-compatible storage for PAR2 repairs in Settings → Experiments and restart first."
                .into(),
        ));
    }
    let (saved, revision) = {
        let store = admin.config.read().await;
        (store.settings().par2_bucket.clone(), store.revision())
    };
    let check = check(draft, &saved, revision, Bucket::connect).await?;
    if let Some(write_mode) = check.probe.write_mode.filter(|_| check.probe.ok) {
        // Only a save of exactly these settings, while the settings revision is still
        // this one, may then turn the bucket on or reconnect it.
        admin
            .repairs
            .bucket()
            .record_test(revision, check.fingerprint.clone(), write_mode);
    }
    Ok(Json(check))
}

/// [`post_bucket_check`] after the experiment gate.
pub(super) async fn check(
    mut draft: Par2Bucket,
    saved: &Par2Bucket,
    revision: Uuid,
    connect: impl FnOnce(&Par2Bucket) -> Result<Bucket, Problem>,
) -> Result<BucketCheck, Fail> {
    draft.restore_keys(saved)?;
    let draft = super::checked(&draft)?;
    let bucket = connect(&draft).map_err(|problem| Fail::Bad(problem.to_string()))?;
    let probe = bucket.probe().await;
    if let Some(problem) = probe.problem {
        tracing::warn!(reason = %problem, "bucket connection test failed");
    }
    Ok(BucketCheck {
        probe,
        revision,
        fingerprint: fingerprint(&draft),
    })
}

/// A keyed hash of everything that decides where requests go and as whom, so a test
/// result can be matched to the settings later enabled. The key is random per process.
pub(crate) fn fingerprint(settings: &Par2Bucket) -> String {
    static KEY: LazyLock<[u8; 32]> = LazyLock::new(|| {
        let mut key = [0; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        key
    });
    connection_tag(settings, &KEY)
}

/// The public fingerprint uses a random, process-local key. The private write
/// mode record uses the random marker digest to bind the test to this installation.
pub(super) fn connection_tag(settings: &Par2Bucket, key: &[u8; 32]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of any length");
    let destination = settings.destination();
    for part in [
        destination.endpoint.as_str(),
        &destination.bucket,
        &destination.region,
        &destination.prefix,
        if destination.path_style {
            "path"
        } else {
            "virtual"
        },
        &settings.access_key_id.0,
        &settings.secret_access_key.0,
    ] {
        mac.update(part.as_bytes());
        mac.update(b"\0");
    }
    hex(&mac.finalize().into_bytes())
}
