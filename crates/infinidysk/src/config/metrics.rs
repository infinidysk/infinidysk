//! Metrics export.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Metrics {
    /// Serve Prometheus metrics at `/metrics`, behind the admin API key
    /// (`Authorization: Bearer <key>`).
    pub prometheus: bool,
}
