//! A small client for both services, written from the documents like the services are.

use std::ops::Range;
use std::time::Duration;

use infinidysk_testkit::debrid::{FakeDebrid, Pack, Service};
use reqwest::header::{HeaderMap, RANGE};
use reqwest::{Method, Response};
use serde_json::{Value, json};
use tokio::time::sleep;

pub struct Client<'a> {
    pub service: &'a FakeDebrid,
    pub http: reqwest::Client,
}

/// A file host response with the bytes that arrived.
pub struct Read {
    pub status: u16,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
    /// Whether the body ended as announced.
    pub complete: bool,
}

impl Read {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }
}

impl<'a> Client<'a> {
    pub fn new(service: &'a FakeDebrid) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self { service, http }
    }

    pub fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.service.url()))
            .bearer_auth(self.service.token())
    }

    pub async fn get(&self, path: &str) -> (u16, Value) {
        reply(self.request(Method::GET, path).send().await.unwrap()).await
    }

    /// A `TorBox` POST with a JSON body.
    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let request = self.request(Method::POST, path).json(&body);
        reply(request.send().await.unwrap()).await
    }

    /// `TorBox` `createtorrent`. An error means that no reply arrived.
    pub async fn create(&self, fields: &[(&str, &[u8])]) -> reqwest::Result<(u16, Value)> {
        let mut body = Vec::new();
        for (name, value) in fields {
            let file = if *name == "file" {
                "; filename=\"a.torrent\""
            } else {
                ""
            };
            let head = format!(
                "--placeholder\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\n\r\n"
            );
            body.extend_from_slice(head.as_bytes());
            body.extend_from_slice(value);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--placeholder--\r\n");
        let response = self
            .request(Method::POST, "/v1/api/torrents/createtorrent")
            .header("content-type", "multipart/form-data; boundary=placeholder")
            .body(body)
            .send()
            .await?;
        Ok(reply(response).await)
    }

    /// A Real-Debrid POST with a form.
    pub async fn form(&self, path: &str, field: (&str, &str)) -> reqwest::Result<(u16, Value)> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(field.0, field.1)
            .finish();
        let response = self
            .request(Method::POST, path)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await?;
        Ok(reply(response).await)
    }

    /// Adds a pack the service has cached and returns the id of the complete item. At
    /// Real-Debrid it selects the videos, which are the first files.
    pub async fn add(&self, pack: &Pack) -> String {
        match self.service.service() {
            Service::TorBox => {
                let fields: [(&str, &[u8]); 2] =
                    [("file", pack.torrent()), ("add_only_if_cached", b"true")];
                let (status, body) = self.create(&fields).await.unwrap();
                assert_eq!(status, 200, "{body}");
                let id = body["data"]["torrent_id"].to_string();
                self.item(&id).await;
                id
            }
            Service::RealDebrid => {
                let response = self
                    .request(Method::PUT, "/rest/1.0/torrents/addTorrent")
                    .body(pack.torrent().to_vec())
                    .send()
                    .await
                    .unwrap();
                let (status, body) = reply(response).await;
                assert_eq!(status, 201, "{body}");
                let id = body["id"].as_str().unwrap().to_owned();
                let videos: Vec<String> = files(&self.item(&id).await)
                    .iter()
                    .filter(|file| file["path"].as_str().unwrap().contains(".mkv"))
                    .map(|file| file["id"].to_string())
                    .collect();
                let path = format!("/rest/1.0/torrents/selectFiles/{id}");
                let (status, body) = self
                    .form(&path, ("files", &videos.join(",")))
                    .await
                    .unwrap();
                assert_eq!(status, 204, "{body}");
                id
            }
        }
    }

    /// The item's own page, which does not know a new item at first.
    pub async fn item(&self, id: &str) -> Value {
        for _ in 0..40 {
            let item = match self.service.service() {
                Service::TorBox => {
                    let path = format!("/v1/api/torrents/myitem?bypass_cache=true&id={id}");
                    self.get(&path).await.1["data"].take()
                }
                Service::RealDebrid => self.get(&format!("/rest/1.0/torrents/info/{id}")).await.1,
            };
            if item["id"] != Value::Null {
                return item;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("item {id} never appeared");
    }

    /// A file link: of the file with this id at `TorBox`, of the link at this position at
    /// Real-Debrid.
    pub async fn link(&self, id: &str, file: usize) -> (u16, Value) {
        match self.service.service() {
            Service::TorBox => {
                let token = self.service.token();
                let path = format!(
                    "/v1/api/torrents/requestdl?token={token}&torrent_id={id}&file_id={file}"
                );
                self.get(&path).await
            }
            Service::RealDebrid => {
                let item = self.item(id).await;
                let link = item["links"][file].as_str().unwrap_or("missing");
                self.form("/rest/1.0/unrestrict/link", ("link", link))
                    .await
                    .unwrap()
            }
        }
    }

    pub async fn url(&self, id: &str, file: usize) -> String {
        let (status, body) = self.link(id, file).await;
        assert_eq!(status, 200, "{body}");
        let url = match self.service.service() {
            Service::TorBox => &body["data"],
            Service::RealDebrid => &body["download"],
        };
        url.as_str().unwrap().to_owned()
    }

    /// Reads a range without credentials, as far as it goes.
    pub async fn read(&self, url: &str, range: Range<u64>) -> Read {
        self.read_as(url, &format!("bytes={}-{}", range.start, range.end - 1))
            .await
            .unwrap()
    }

    /// Reads with this `Range` header. An error means that no response head arrived.
    pub async fn read_as(&self, url: &str, range: &str) -> reqwest::Result<Read> {
        let mut response = self.http.get(url).header(RANGE, range).send().await?;
        let mut read = Read {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            bytes: Vec::new(),
            complete: false,
        };
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => read.bytes.extend_from_slice(&chunk),
                Ok(None) => {
                    read.complete = true;
                    return Ok(read);
                }
                Err(_) => return Ok(read),
            }
        }
    }
}

/// The files of an item in the order of their ids.
pub fn files(item: &Value) -> Vec<Value> {
    let mut files = item["files"].as_array().unwrap().clone();
    files.sort_by_key(|file| file["id"].as_u64());
    files
}

pub async fn reply(response: Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
    (status, body)
}
