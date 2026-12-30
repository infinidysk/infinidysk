//! The `WebDAV` login and file manager permissions.

use super::Secret;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// `WebDAV` login, separate from the UI login, and file manager permissions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct WebDav {
    pub user: String,
    pub password: Secret,
    /// `downloadKey` that `/view` links must carry.
    pub download_key: Secret,
    /// Allow permanent deletes over `WebDAV` and FUSE in categories no Arr uses. Requires a restart.
    pub client_delete: bool,
}

impl Default for WebDav {
    fn default() -> Self {
        Self {
            user: "admin".to_owned(),
            password: Secret::default(),
            download_key: Secret::default(),
            client_delete: false,
        }
    }
}
