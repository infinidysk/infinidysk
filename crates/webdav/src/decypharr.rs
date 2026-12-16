//! One-way per-item verifiers for a migrated Decypharr STRM library.
use std::collections::HashMap;

use axum::http::Uri;
use infinidysk_core::ItemId;

#[derive(Debug)]
pub struct DecypharrStreams {
    prefix: String,
    route: Option<String>,
    entries: HashMap<String, (String, ItemId)>,
}

impl DecypharrStreams {
    pub async fn load(
        db: &infinidysk_db::Db,
        base: &str,
        route: Option<&str>,
    ) -> Result<Self, infinidysk_db::Error> {
        let entries = db
            .decypharr_streams()
            .await?
            .into_iter()
            .map(|(identity, verifier, item)| (identity, (verifier, item)))
            .collect();
        Ok(Self {
            prefix: format!("{base}/stream/"),
            route: route.filter(|r| *r != base).map(|r| format!("{r}/stream/")),
            entries,
        })
    }

    #[must_use]
    pub fn match_url(&self, text: &str) -> Option<ItemId> {
        let uri = text.trim().parse::<Uri>().ok()?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            return None;
        }
        self.resolve(&uri)
    }

    pub(super) fn resolve(&self, uri: &Uri) -> Option<ItemId> {
        let (identity, name) = uri
            .path()
            .strip_prefix(&self.prefix)
            .or_else(|| uri.path().strip_prefix(self.route.as_ref()?))?
            .rsplit_once('/')?;
        let sig = uri.query()?.strip_prefix("s=")?;
        if name.is_empty() || sig.len() != 64 {
            return None;
        }
        let (verifier, item) = self.entries.get(identity)?;
        let hash = super::altmount_download_key_verifier(sig);
        super::same(hash.as_bytes(), verifier.as_bytes()).then_some(*item)
    }
}
