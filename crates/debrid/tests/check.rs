//! `Account::check`: whether a file is still there, without a delivery link.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{ID, Rig};
use infinidysk_debrid::{
    Account, AccountConfig, Accounts, Endpoints, Error, FileRef, FileState, ReadLimits, ReadMode,
    Service,
};
use infinidysk_testkit::debrid::{ApiFault, Call, Pack, Shape, Stage, Supply, When};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn torbox_answers_from_the_item() {
    let rig = Rig::torbox().await;
    let pack = Pack::season("placeholder-pack", 3, 5_000);
    rig.fake.hold(&pack, Supply::Cached);
    let file = rig.file(&pack, 0).await;
    let health = rig.account.for_health();
    assert_eq!(health.check(&file).await, Ok(FileState::Present));
    for fault in [
        ApiFault::Status(404),
        ApiFault::error("DATABASE_ERROR"),
        ApiFault::NoWork,
    ] {
        rig.fake.fault(Call::Item, When::Once, fault);
        assert!(health.check(&file).await.is_err(), "a failure is no answer");
    }
    let expired = rig.fake.users_item(&pack, Stage::Ready);
    let expired_file = common::bind(&rig.item(&expired).await, &pack, 0).unwrap();
    rig.fake.expire_item(&expired);
    assert_eq!(health.check(&expired_file).await, Ok(FileState::Missing));

    rig.fake.shape(&pack, Shape::Resized);
    assert_eq!(health.check(&file).await, Err(Error::Changed));
    rig.fake.remove_item(file.remote.as_str());
    assert_eq!(health.check(&file).await, Ok(FileState::Missing));
    assert_eq!(rig.fake.calls(Call::Link), 0);
}

/// A Real-Debrid with one item. The simulation has no `unrestrict/check`.
#[derive(Clone, Default)]
struct Fake {
    /// What `unrestrict` answers for each link.
    links: Arc<Mutex<HashMap<String, (u16, String)>>>,
    /// The path of each request, with the link it was about.
    paths: Arc<Mutex<Vec<String>>>,
}

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

impl Fake {
    async fn start(&self) -> Account {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let fake = self.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let fake = fake.clone();
                tokio::spawn(async move {
                    let (mut request, mut buf) = (String::new(), [0; 4096]);
                    while !Self::is_whole(&request) {
                        let n = stream.read(&mut buf).await.unwrap();
                        request.push_str(std::str::from_utf8(&buf[..n]).unwrap());
                    }
                    let (status, body) = fake.answer(&request);
                    let head = format!(
                        "HTTP/1.1 {status} Placeholder\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                        body.len()
                    );
                    stream.write_all((head + &body).as_bytes()).await.unwrap();
                });
            }
        });
        let url = || base.parse().unwrap();
        let accounts =
            Accounts::new(ReadLimits::BALANCED, Endpoints::simulated(url(), url())).unwrap();
        accounts.apply(vec![AccountConfig {
            id: ID,
            service: Service::RealDebrid,
            token: "placeholder-token".into(),
            enabled: true,
        }]);
        accounts.get(ID).unwrap()
    }

    fn is_whole(request: &str) -> bool {
        request.split_once("\r\n\r\n").is_some_and(|(head, body)| {
            let length = head.lines().find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length: ")?
                    .parse()
                    .ok()
            });
            body.len() >= length.unwrap_or(0)
        })
    }

    fn answer(&self, request: &str) -> (u16, String) {
        let path = request.split(' ').nth(1).unwrap().to_owned();
        if path.starts_with("/unrestrict/") {
            let link = request.rsplit("%2F").next().unwrap();
            self.paths.lock().unwrap().push(format!("{path} {link}"));
            return self.links.lock().unwrap()[link].clone();
        }
        assert_eq!(path, "/torrents/info/ITEM");
        let files: Vec<String> = (1..=3)
            .map(|n| format!(r#"{{"id":{n},"path":"/{n}.mkv","bytes":{n}000,"selected":1}}"#))
            .collect();
        let links: Vec<String> = (1..=3)
            .map(|n| format!(r#""https://host.invalid/{n}""#))
            .collect();
        let body = format!(
            r#"{{"id":"ITEM","hash":"{HASH}","status":"downloaded","files":[{}],"links":[{}]}}"#,
            files.join(","),
            links.join(",")
        );
        (200, body)
    }

    /// Sets what the link at each place leads to: a file by its number, or an error.
    fn lead(&self, links: [Result<u32, (u16, &str)>; 3]) {
        let mut answers = self.links.lock().unwrap();
        for (place, link) in links.into_iter().enumerate() {
            let answer = match link {
                Ok(n) => (
                    200,
                    format!(
                        r#"{{"filename":"{n}.mkv","filesize":{n}000,"supported":1,"download":"https://10.0.0.1/"}}"#
                    ),
                ),
                Err((status, body)) => (status, body.to_owned()),
            };
            answers.insert((place + 1).to_string(), answer);
        }
    }
}

#[tokio::test]
async fn real_debrid_answers_from_the_link_of_the_file() {
    let fake = Fake::default();
    let account = fake.start().await;
    // The second file, whose link should be in the second place.
    let file = FileRef {
        hash: HASH.parse().unwrap(),
        remote: "ITEM".to_owned().into(),
        file: "2".to_owned().into(),
        path: vec!["2.mkv".into()],
        size: 2000,
    };
    let gone = Err((503, r#"{"error":"unavailable_file","error_code":24}"#));
    let aged = Err((503, r#"{"error":"hoster_unavailable","error_code":19}"#));
    let blocked = Err((451, r#"{"error":"infringing_file","error_code":35}"#));
    let no_code = Err((404, r#"{"error":"unknown_ressource"}"#));
    let page = Err((503, "<html></html>"));
    let (present, missing, unknown) = (FileState::Present, FileState::Missing, FileState::Unknown);
    let unavailable = FileState::Unavailable;
    for (links, state) in [
        ([Ok(1), Ok(2), Ok(3)], present),
        ([Ok(2), Ok(1), Ok(3)], present),
        ([Ok(1), gone, Ok(3)], missing),
        ([Ok(1), aged, Ok(3)], unavailable),
        ([Ok(1), blocked, Ok(3)], unavailable),
        ([Ok(1), no_code, Ok(3)], unknown),
        // Another place is dead, but the file was found.
        ([gone, Ok(2), Ok(3)], present),
        ([Ok(2), gone, Ok(3)], present),
        ([gone, Ok(3), Ok(1)], missing),
        // Any of the dead links may be this file's, so the weakest statement counts.
        ([aged, gone, Ok(3)], unavailable),
        ([page, gone, aged], unknown),
        ([Ok(1), page, Ok(3)], unknown),
        // Every link lives, and none is this file.
        ([Ok(1), Ok(1), Ok(3)], unknown),
    ] {
        fake.lead(links);
        assert_eq!(account.check(&file).await, Ok(state), "{links:?}");
        // The account may ask again.
        common::skip(Duration::from_secs(3)).await;
    }
    let limited = Err((429, r#"{"error":"too_many_requests","error_code":34}"#));
    fake.lead([Ok(1), limited, Ok(3)]);
    let error = account.check(&file).await.unwrap_err();
    assert!(matches!(error, Error::Throttled { .. }), "{error:?}");
    assert_eq!(account.suspension(), None);
    let paths = fake.paths.lock().unwrap().clone();
    assert!(paths.iter().all(|p| p.starts_with("/unrestrict/check ")));

    // A link is searched for in the same way: a dead one of another file ends nothing.
    fake.paths.lock().unwrap().clear();
    fake.lead([Ok(1), aged, Ok(2)]);
    let mut reader = account.open(file.clone(), ReadMode::Probe, None).unwrap();
    let error = reader.read_u8().await.unwrap_err();
    assert_eq!(
        *fake.paths.lock().unwrap(),
        [
            "/unrestrict/link 2",
            "/unrestrict/link 1",
            "/unrestrict/link 3"
        ]
    );
    // It leads to a local address, which nobody may fetch.
    let error = Error::of(&error).unwrap();
    assert!(matches!(error, Error::Malformed(_)), "{error:?}");
}
