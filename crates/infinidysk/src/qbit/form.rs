//! The forms the apps post: a magnet link or a list of hashes URL-encoded, a torrent file
//! or a long link as `multipart/form-data`.

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{FromRequest as _, Multipart, Request};
use axum::http::header;
use axum::http::request::Parts;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum BadForm {
    #[error("the request is too large")]
    TooLarge,
    #[error("the request is not a form")]
    Malformed,
}

struct Field {
    name: String,
    file: bool,
    value: Bytes,
}

/// The fields of a request, in order. Their content is never logged: it holds passwords and
/// links.
pub(super) struct Form(Vec<Field>);

impl Form {
    /// Reads at most `limit` bytes.
    pub(super) async fn read(parts: Parts, body: Body, limit: usize) -> Result<Self, BadForm> {
        let kind = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let body = to_bytes(body, limit).await.map_err(|_| BadForm::TooLarge)?;
        if kind.starts_with("multipart/form-data") {
            let request = Request::from_parts(parts, Body::from(body));
            return Self::multipart(request).await.ok_or(BadForm::Malformed);
        }
        if body.is_empty() {
            return Ok(Self(Vec::new()));
        }
        if !kind.starts_with("application/x-www-form-urlencoded") {
            return Err(BadForm::Malformed);
        }
        let request = Request::from_parts(parts, Body::from(body));
        let axum::Form(pairs) = axum::Form::<Vec<(String, String)>>::from_request(request, &())
            .await
            .map_err(|_| BadForm::Malformed)?;
        let field = |(name, value): (String, String)| Field {
            name,
            file: false,
            value: value.into(),
        };
        Ok(Self(pairs.into_iter().map(field).collect()))
    }

    async fn multipart(request: Request) -> Option<Self> {
        let mut form = Multipart::from_request(request, &()).await.ok()?;
        let mut fields = Vec::new();
        while let Some(field) = form.next_field().await.ok()? {
            fields.push(Field {
                name: field.name()?.to_owned(),
                file: field.file_name().is_some(),
                value: field.bytes().await.ok()?,
            });
        }
        Some(Self(fields))
    }

    /// The first field `name` that is text.
    pub(super) fn text(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .find(|field| field.name == name && !field.file)
            .map(|field| String::from_utf8_lossy(&field.value).into_owned())
    }

    /// The content of every file sent as `name`.
    pub(super) fn files(&self, name: &str) -> impl Iterator<Item = &Bytes> {
        self.0
            .iter()
            .filter(move |field| field.name == name && field.file)
            .map(|field| &field.value)
    }
}
