//! The file host, reached through both services where it matters.

use std::time::{Duration, Instant};

use infinidysk_testkit::debrid::{
    ETag, FakeDebrid, HostFault, Options, Pack, Service, Shape, Speed, Stall, Supply, Target, When,
};
use tokio::time::{sleep, timeout};

use crate::client::Client;

const MB: u64 = 1_000_000;

/// A service with one cached file of `size` bytes, and a link to it.
async fn one_file(size: u64) -> (FakeDebrid, Pack, String) {
    let service = FakeDebrid::torbox().await.unwrap();
    let pack = Pack::single("placeholder-file.mkv", size);
    service.hold(&pack, Supply::Cached);
    let client = Client::new(&service);
    let id = client.add(&pack).await;
    let url = client.url(&id, 0).await;
    (service, pack, url)
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !done() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

#[tokio::test]
async fn every_file_of_a_pack_delivers_its_own_bytes() {
    for service in [Service::TorBox, Service::RealDebrid] {
        let service = FakeDebrid::start(Options::new(service)).await.unwrap();
        let pack = Pack::season("placeholder-pack", 3, 300_000);
        service.hold(&pack, Supply::Cached);
        let client = Client::new(&service);
        let id = client.add(&pack).await;
        for (position, file) in pack.visible().enumerate() {
            let url = client.url(&id, position).await;
            let read = client.read(&url, 100..file.size).await;
            assert_eq!(read.status, 206);
            assert!(read.complete);
            assert_eq!(read.bytes.len() as u64, file.size - 100);
            assert!(
                pack.matches(file.index, 100, &read.bytes),
                "{}",
                file.joined()
            );
            assert_eq!(
                service.host().bytes_sent(&pack, file.index),
                file.size - 100
            );
            let ranges = service.host().ranges(&pack, file.index);
            assert_eq!((ranges.len(), &ranges[0]), (1, &(100..file.size)));
        }
        assert_eq!(service.downloads_started(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn ranges_follow_the_http_rules_on_a_huge_file() {
    const SIZE: u64 = 20_000_000_000;
    let (service, pack, url) = one_file(SIZE).await;
    let client = Client::new(&service);
    for (asked, start, len) in [
        ("bytes=0-0", 0, 1),
        ("bytes=9999999999-10000000008", 9_999_999_999, 10),
        ("bytes=19999999990-", SIZE - 10, 10),
        ("bytes=19999999990-99999999999", SIZE - 10, 10),
        ("bytes=-3", SIZE - 3, 3),
    ] {
        let read = client.read_as(&url, asked).await.unwrap();
        assert_eq!(read.status, 206, "{asked}");
        let claim = format!("bytes {start}-{}/{SIZE}", start + len - 1);
        assert_eq!(read.header("content-range"), claim);
        assert_eq!(read.header("content-length"), len.to_string());
        assert!(pack.matches(0, start, &read.bytes), "{asked}");
        assert_eq!(read.bytes.len() as u64, len);
    }
    let past = client.read_as(&url, "bytes=20000000000-").await.unwrap();
    assert_eq!(past.status, 416);
    assert_eq!(past.header("content-range"), "bytes */20000000000");
    // A range that ends before it starts is no range (RFC 9110, 14.1.1).
    let backwards = client
        .http
        .get(&url)
        .header("range", "bytes=5-2")
        .send()
        .await;
    assert_eq!(backwards.unwrap().status(), 200);
    wait_for("the body ends", || service.host().open_transfers() == 0).await;

    let head = client.http.head(&url).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], "20000000000");
    assert_eq!(service.host().open_transfers(), 0);
}

#[tokio::test]
async fn each_fault_breaks_what_it_says() {
    let (service, pack, url) = one_file(MB).await;
    let client = Client::new(&service);
    let host = service.host();
    let asked = 1_000..301_000;
    let read_with = async |fault: HostFault| {
        host.fault(Target::default(), When::Once, fault);
        client.read(&url, 1_000..301_000).await
    };

    let whole = read_with(HostFault::IgnoreRange).await;
    assert_eq!((whole.status, whole.bytes.len()), (200, 1_000_000));
    assert_eq!(whole.header("content-range"), "");

    let shifted = read_with(HostFault::ShiftedRange(5)).await;
    assert_eq!(shifted.header("content-range"), "bytes 1005-301004/1000000");
    assert!(pack.matches(0, 1_005, &shifted.bytes));

    let wrong = read_with(HostFault::WrongBytes(5)).await;
    assert_eq!(wrong.header("content-range"), "bytes 1000-300999/1000000");
    assert!(!pack.matches(0, 1_000, &wrong.bytes));

    let total = read_with(HostFault::WrongTotal(7)).await;
    assert_eq!(total.header("content-range"), "bytes 1000-300999/7");

    let short = read_with(HostFault::ShortBody(50)).await;
    assert_eq!(short.header("content-range"), "bytes 1000-300999/1000000");
    assert_eq!((short.bytes.len(), short.complete), (299_950, true));

    let encoded = read_with(HostFault::Encoded).await;
    assert_eq!(encoded.header("content-encoding"), "gzip");

    let page = read_with(HostFault::Page).await;
    assert_eq!(
        (page.status, page.header("content-type")),
        (200, "text/html")
    );

    let busy = HostFault::Status {
        code: 429,
        retry_after: Some(7),
    };
    let busy = read_with(busy).await;
    assert_eq!((busy.status, busy.header("retry-after")), (429, "7"));

    let sent_away = read_with(HostFault::Redirect("http://10.0.0.1/".to_owned())).await;
    assert_eq!(sent_away.status, 302);
    assert_eq!(sent_away.header("location"), "http://10.0.0.1/");

    host.fault(Target::default(), When::Once, HostFault::Drop);
    assert!(client.read_as(&url, "bytes=0-9").await.is_err());
    assert_eq!(host.requests().last().unwrap().status, None);

    // Nothing is left over.
    let good = client.read(&url, asked).await;
    assert!(good.complete && pack.matches(0, 1_000, &good.bytes));
}

#[tokio::test]
async fn a_cut_body_delivers_exactly_the_bytes_before_the_cut() {
    let (service, pack, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    for after in [1, 65_536, 1_234_567] {
        host.fault(Target::default(), When::Once, HostFault::Truncate(after));
        let sent = host.bytes_sent(&pack, 0);
        let read = client.read(&url, 10..20 * MB).await;
        assert!(!read.complete);
        assert_eq!(read.header("content-length"), "19999990");
        assert_eq!(read.bytes.len() as u64, after);
        assert!(pack.matches(0, 10, &read.bytes));
        assert_eq!(host.bytes_sent(&pack, 0) - sent, after);
    }

    // A client that reads late still gets every byte before the cut. The worst place for a
    // cut is near the end of what waits for the client, so find out how much that is.
    let late = async |cut: Option<u64>| {
        if let Some(cut) = cut {
            host.fault(Target::default(), When::Once, HostFault::Truncate(cut));
        }
        let sent = host.bytes_sent(&pack, 0);
        let mut response = client.http.get(&url).send().await.unwrap();
        sleep(Duration::from_millis(100)).await;
        let held = host.bytes_sent(&pack, 0) - sent;
        let mut got = 0;
        while let (Some(_), Ok(Some(chunk))) = (cut, response.chunk().await) {
            got += chunk.len() as u64;
        }
        (held, got)
    };
    let (held, _) = late(None).await;
    assert!(held < 20 * MB, "the count runs ahead of the client");
    for cut in [held - 200_000, held + 100_000] {
        assert_eq!(late(Some(cut)).await.1, cut);
    }

    // The link is dead afterwards, but only when it expired.
    assert_eq!(client.read(&url, 0..5).await.status, 206);
    host.fault(Target::default(), When::Once, HostFault::ExpireAfter(500));
    assert_eq!(client.read(&url, 0..MB).await.bytes.len(), 500);
    assert_eq!(client.read(&url, 0..5).await.status, 403);
}

#[tokio::test]
async fn a_stalled_body_ends_when_the_client_leaves() {
    let (service, _, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    let stall = HostFault::Stall {
        after: 100_000,
        millis: None,
    };
    host.fault(Target::default(), When::Once, stall);
    let mut response = client.http.get(&url).send().await.unwrap();
    let mut got = 0;
    while got < 100_000 {
        got += response.chunk().await.unwrap().unwrap().len();
    }
    let more = timeout(Duration::from_millis(200), response.chunk()).await;
    assert!(more.is_err(), "the body went on after {got} bytes");
    assert_eq!((host.open_transfers(), got), (1, 100_000));
    drop(response);
    wait_for("the transfer ends", || host.open_transfers() == 0).await;

    let pause = HostFault::Stall {
        after: 100_000,
        millis: Some(300),
    };
    host.fault(Target::default(), When::Once, pause);
    let started = Instant::now();
    let read = client.read(&url, 0..MB).await;
    assert!(read.complete);
    assert!(started.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn links_expire_and_renewed_links_can_be_refused() {
    let (service, pack, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let id = service.items()[0].id.clone();

    // Documented: a started download goes on after its link has expired.
    let slow = Speed {
        per_connection: Some(40 * MB),
        ..Speed::default()
    };
    service.host().set_speed(slow);
    let running = client.read(&url, 0..20 * MB);
    let expiry = async {
        wait_for("the read starts", || service.host().open_transfers() == 1).await;
        service.advance(Duration::from_hours(3));
    };
    let (read, ()) = tokio::join!(running, expiry);
    assert!(read.complete && pack.matches(0, 0, &read.bytes));
    service.host().set_speed(Speed::default());
    assert_eq!(client.read(&url, 0..5).await.status, 403);

    service.host().refuse_new_links(1);
    let refused = client.url(&id, 0).await;
    assert_eq!(client.read(&refused, 0..5).await.status, 403);
    let renewed = client.url(&id, 0).await;
    assert_eq!(client.read(&renewed, 0..5).await.status, 206);
    service.host().expire_links();
    assert_eq!(client.read(&renewed, 0..5).await.status, 403);
    assert_eq!(service.host().links_made(), 3);

    // The stricter model: an expired link ends the responses that still run.
    let url = client.url(&id, 0).await;
    service.host().set_speed(slow);
    service
        .host()
        .configure(|options| options.cuts_expired = true);
    let running = client.read(&url, 0..20 * MB);
    let expiry = async {
        wait_for("the read starts", || service.host().open_transfers() == 1).await;
        service.host().expire_links();
    };
    let (read, ()) = tokio::join!(running, expiry);
    assert!(!read.complete && pack.matches(0, 0, &read.bytes));
}

#[tokio::test]
async fn validators_follow_the_bytes_unless_told_otherwise() {
    let mut options = Options::torbox();
    options.host.names = vec!["127.0.0.1".to_owned(), "localhost".to_owned()];
    let service = FakeDebrid::start(options).await.unwrap();
    let pack = Pack::season("placeholder-pack", 2, 5_000);
    service.hold(&pack, Supply::Cached);
    let client = Client::new(&service);
    let host = service.host();
    let id = client.add(&pack).await;
    let (here, there) = (client.url(&id, 0).await, client.url(&id, 0).await);
    assert!(here.contains("127.0.0.1") && there.contains("localhost"));
    let etag = async |url: &str| client.read(url, 0..9).await.header("etag").to_owned();

    let first = etag(&here).await;
    assert!(first.starts_with('"'));
    assert_eq!(etag(&there).await, first, "another host and another link");
    assert_ne!(etag(&client.url(&id, 1).await).await, first, "another file");

    host.configure(|options| options.etag = ETag::PerHost);
    assert_ne!(etag(&here).await, etag(&there).await);
    host.configure(|options| options.etag = ETag::Weak);
    assert_eq!(etag(&here).await, format!("W/{first}"));
    host.configure(|options| options.etag = ETag::Missing);
    assert_eq!(etag(&here).await, "");
    host.configure(|options| options.etag = ETag::Strong);

    host.change_etag(&pack, 0);
    let second = client.read(&here, 0..9).await;
    assert_ne!(second.header("etag"), first);
    assert!(pack.matches(0, 0, &second.bytes));

    host.change_bytes(&pack, 0, false);
    let silent = client.read(&here, 0..9).await;
    assert_eq!(silent.header("etag"), second.header("etag"));
    assert!(!pack.matches(0, 0, &silent.bytes));

    host.change_bytes(&pack, 0, true);
    let loud = client.read(&here, 0..9).await;
    assert_ne!(loud.header("etag"), silent.header("etag"));
    assert_ne!(loud.header("last-modified"), silent.header("last-modified"));
    assert_ne!(loud.bytes, silent.bytes);

    // An If-Range with an old validator gets the whole file.
    let request = client.http.get(&here).header("range", "bytes=0-8");
    let whole = request.header("if-range", first).send().await.unwrap();
    assert_eq!(whole.status(), 200);
}

#[tokio::test]
async fn faults_can_wait_for_one_file_and_one_place() {
    let service = FakeDebrid::torbox().await.unwrap();
    let pack = Pack::season("placeholder-pack", 2, 5_000);
    service.hold(&pack, Supply::Cached);
    let client = Client::new(&service);
    let id = client.add(&pack).await;
    let (first, second) = (client.url(&id, 0).await, client.url(&id, 1).await);
    let gone = HostFault::Status {
        code: 503,
        retry_after: None,
    };
    let target = Target::file(&pack, 0).starting(1_000..2_000);
    service.host().fault(target, When::Always, gone);
    assert_eq!(client.read(&second, 1_500..1_600).await.status, 206);
    assert_eq!(client.read(&first, 0..1_600).await.status, 206);
    assert_eq!(client.read(&first, 1_500..1_600).await.status, 503);
    service.host().clear_faults();
    assert_eq!(client.read(&first, 1_500..1_600).await.status, 206);
}

/// Generous limits, because CI machines pause. Half the rate or twice the rate still fails.
#[tokio::test]
async fn speed_is_real_time() {
    let (service, _, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    let timed = async |len: u64| {
        let started = Instant::now();
        assert!(client.read(&url, 0..len).await.complete);
        started.elapsed().as_millis()
    };

    host.set_speed(Speed {
        first_byte_ms: 200,
        ..Speed::default()
    });
    let millis = timed(1).await;
    assert!((200..600).contains(&millis), "first byte after {millis} ms");

    host.set_speed(Speed {
        per_connection: Some(10 * MB),
        ..Speed::default()
    });
    let millis = timed(5 * MB).await;
    assert!((450..950).contains(&millis), "5 MB in {millis} ms");
    let started = Instant::now();
    tokio::join!(timed(5 * MB), timed(5 * MB));
    let millis = started.elapsed().as_millis();
    assert!((450..950).contains(&millis), "2 x 5 MB in {millis} ms");
    assert_eq!(host.peak_transfers(), 2);

    host.set_speed(Speed {
        total: Some(10 * MB),
        ..Speed::default()
    });
    let started = Instant::now();
    tokio::join!(timed(5 * MB / 2), timed(5 * MB / 2));
    let millis = started.elapsed().as_millis();
    assert!((450..950).contains(&millis), "shared 5 MB in {millis} ms");

    host.set_speed(Speed {
        stall: Some(Stall {
            every_bytes: MB,
            millis: 100,
        }),
        ..Speed::default()
    });
    let millis = timed(4 * MB - 1).await;
    assert!((300..900).contains(&millis), "3 pauses in {millis} ms");
}

#[tokio::test]
async fn the_host_notices_credentials_and_too_many_connections() {
    let (service, _, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    client.read(&url, 0..5).await;
    let request = client.http.get(&url).bearer_auth("anything");
    request.send().await.unwrap();
    let request = client.http.get(&url).header("referer", service.token());
    request.send().await.unwrap();
    let leaks: Vec<bool> = host.requests().iter().map(|r| r.credentials).collect();
    assert_eq!(leaks, [false, true, true]);
    wait_for("abandoned bodies end", || host.open_transfers() == 0).await;

    host.configure(|options| options.max_transfers = Some(1));
    host.set_speed(Speed {
        per_connection: Some(MB),
        ..Speed::default()
    });
    let running = client.http.get(&url).send().await.unwrap();
    assert_eq!(client.read(&url, 0..5).await.status, 429);
    drop(running);
    wait_for("the first body ends", || host.open_transfers() == 0).await;
    assert_eq!(client.read(&url, 0..5).await.status, 206);
    assert!(host.peak_connections() >= 2);

    let running = client.http.get(&url).send().await.unwrap();
    host.drop_connections();
    assert!(running.bytes().await.is_err());
}

#[tokio::test]
async fn redirects_lead_to_the_file_over_other_hosts() {
    let mut options = Options::real_debrid();
    options.host.redirects = 2;
    options.host.names = vec!["127.0.0.1".to_owned(), "localhost".to_owned()];
    let service = FakeDebrid::start(options).await.unwrap();
    let pack = Pack::single("placeholder-file.mkv", 500);
    service.hold(&pack, Supply::Cached);
    let client = Client::new(&service);
    let id = client.add(&pack).await;
    let mut url = client.url(&id, 0).await;
    for _ in 0..2 {
        let hop = client.read(&url, 0..5).await;
        assert_eq!(hop.status, 302);
        let next = hop.header("location").to_owned();
        assert_ne!(next.contains("localhost"), url.contains("localhost"));
        url = next;
    }
    let read = client.read(&url, 0..5).await;
    assert_eq!(read.status, 206);
    assert!(pack.matches(0, 0, &read.bytes));
}

#[tokio::test]
async fn both_servers_can_speak_tls() {
    let names = vec!["127.0.0.1".to_owned()];
    let (certificate, config) =
        infinidysk_testkit::self_signed_config(names, rustls::DEFAULT_VERSIONS).unwrap();
    let mut options = Options::real_debrid();
    options.tls = Some(config);
    let service = FakeDebrid::start(options).await.unwrap();
    let pack = Pack::single("placeholder-file.mkv", 500);
    service.hold(&pack, Supply::Cached);
    let mut client = Client::new(&service);
    assert!(client.http.get(service.url()).send().await.is_err());
    let trusted = reqwest::Certificate::from_der(&certificate).unwrap();
    client.http = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([trusted])
        .build()
        .unwrap();
    let id = client.add(&pack).await;
    let url = client.url(&id, 0).await;
    assert!(url.starts_with("https://"));
    assert!(pack.matches(0, 0, &client.read(&url, 0..500).await.bytes));
}

/// Swapped bytes are the one lie that nothing in the API gives away.
#[tokio::test]
async fn swapped_bytes_look_right_until_somebody_checks_them() {
    for service in [Service::TorBox, Service::RealDebrid] {
        let service = FakeDebrid::start(Options::new(service)).await.unwrap();
        let pack = Pack::season("placeholder-pack", 2, 5_000);
        service.hold(&pack, Supply::Cached);
        let client = Client::new(&service);
        let id = client.add(&pack).await;
        let before = client.item(&id).await;
        service.shape(&pack, Shape::BytesSwapped);
        let after = client.item(&id).await;
        let shown = |item: &serde_json::Value| -> Vec<serde_json::Value> {
            let files = item["files"].as_array().unwrap();
            files
                .iter()
                .map(|file| serde_json::json!([file["name"], file["path"], file["size"]]))
                .collect()
        };
        assert_eq!(shown(&before), shown(&after));
        // The item from before the change and one from after it.
        for id in [id, client.add(&pack).await] {
            let read = client.read(&client.url(&id, 0).await, 0..5_000).await;
            let other = pack.visible().nth(1).unwrap().index;
            assert!(pack.matches(other, 0, &read.bytes));
        }
    }
}
