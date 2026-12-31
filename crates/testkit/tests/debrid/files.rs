//! The file host, reached through both services where it matters.

use std::time::{Duration, Instant};

use infinidysk_testkit::debrid::{
    ETag, FakeDebrid, HostFault, Options, Pack, Service, Shape, Speed, Stage, Stall, Supply,
    Target, When,
};
use tokio::time::{sleep, timeout};

use crate::client::{Client, files};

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

/// Sets the speed of the file host, starting from no limits at all.
fn speed(service: &FakeDebrid, change: impl FnOnce(&mut Speed)) {
    let mut speed = Speed::default();
    change(&mut speed);
    service.host().set_speed(speed);
}

const fn status(code: u16) -> HostFault {
    let retry_after = None;
    HostFault::Status { code, retry_after }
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
        // At Real-Debrid only the three videos are selected.
        let videos = if service.service() == Service::TorBox {
            99
        } else {
            3
        };
        for (position, file) in pack.visible().take(videos).enumerate() {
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
    assert_eq!(shifted.bytes.len(), 300_000);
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

    // A fault waits for a response in which it can happen, and the log says where it did.
    // Of two that can, the older one comes first.
    host.fault(Target::default(), When::Once, HostFault::Truncate(9));
    host.fault(Target::default(), When::Once, status(503));
    assert_eq!(client.read(&url, asked.clone()).await.bytes.len(), 9);
    assert_eq!(client.read(&url, asked.clone()).await.status, 503);
    host.fault(Target::default(), When::Once, HostFault::Truncate(9));
    client.http.head(&url).send().await.unwrap();
    client.read_as(&url, "bytes=1000000-").await.unwrap();
    assert!(client.read(&url, 0..9).await.complete);
    assert!(!client.read(&url, 0..10).await.complete);
    let faults: Vec<_> = host.requests().into_iter().rev().map(|r| r.fault).collect();
    let cut = Some(HostFault::Truncate(9));
    assert_eq!(
        faults[..6],
        [cut.clone(), None, None, None, Some(status(503)), cut]
    );

    let good = client.read(&url, asked).await;
    assert_eq!((good.complete, good.bytes.len()), (true, 300_000));
    assert!(pack.matches(0, 1_000, &good.bytes));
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
    for cut in [held.saturating_sub(200_000).max(1), held + 100_000] {
        assert_eq!(late(Some(cut)).await.1, cut);
    }

    // The link is dead afterwards, but only when it expired.
    assert_eq!(client.read(&url, 0..5).await.status, 206);
    host.fault(Target::default(), When::Once, HostFault::ExpireAfter(500));
    assert_eq!(client.read(&url, 0..MB).await.bytes.len(), 500);
    assert_eq!(client.read(&url, 0..5).await.status, 400);

    // A response that ends before the cut takes the link along all the same.
    let url = client.url(&service.items()[0].id, 0).await;
    host.fault(Target::default(), When::Once, HostFault::ExpireAfter(500));
    assert!(client.read(&url, 0..5).await.complete);
    assert_eq!(client.read(&url, 0..5).await.status, 400);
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
    assert!(host.requests().last().unwrap().fault.is_some());

    // A client that leaves before the cut never met it, and the log does not say so.
    let cut = HostFault::Truncate(19 * MB);
    host.fault(Target::default(), When::Once, cut);
    drop(client.http.get(&url).send().await.unwrap());
    wait_for("the transfer ends", || host.open_transfers() == 0).await;
    assert_eq!(host.requests().last().unwrap().fault, None);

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
    let (service, pack, url) = one_file(5 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    let id = service.items()[0].id.clone();
    assert_eq!(client.url(&id, 0).await, url, "the same link for hours");

    // Documented: a started download goes on after its link has expired.
    speed(&service, |speed| speed.per_connection = Some(10 * MB));
    let during = async |change: &dyn Fn()| {
        wait_for("the read starts", || host.open_transfers() == 1).await;
        change();
    };
    let later = || service.advance(Duration::from_hours(24));
    let (read, ()) = tokio::join!(client.read(&url, 0..5 * MB), during(&later));
    assert_eq!((read.complete, read.bytes.len()), (true, 5_000_000));
    assert!(pack.matches(0, 0, &read.bytes));
    let ended = client.read(&url, 0..5).await;
    assert_eq!(
        (ended.status, ended.header("content-type")),
        (400, "text/html")
    );
    assert!(String::from_utf8_lossy(&ended.bytes).contains("Invalid Presigned Token"));

    host.refuse_new_links(1);
    let refused = client.url(&id, 0).await;
    assert_eq!(client.read(&refused, 0..5).await.status, 400);
    let renewed = client.url(&id, 0).await;
    assert_eq!(client.read(&renewed, 0..5).await.status, 206);
    let bare = renewed.split_once('?').unwrap().0;
    assert_eq!(
        client.read(bare, 0..5).await.status,
        400,
        "the token belongs to the link"
    );
    assert_eq!(host.links_made(), 3);

    // The stricter model: an expired link ends the responses that still run.
    host.configure(|options| options.cuts_expired = true);
    let end = || host.expire_links();
    let (read, ()) = tokio::join!(client.read(&renewed, 0..5 * MB), during(&end));
    assert!(!read.complete && !read.bytes.is_empty());
    assert!(pack.matches(0, 0, &read.bytes));

    // A new token comes with new links, even while the old ones still work.
    let old = client.url(&id, 0).await;
    service.log_in("placeholder-new-token", 1);
    let new = client.url(&id, 0).await;
    assert!(new != old && new.ends_with("placeholder-new-token"));
}

#[tokio::test]
async fn links_can_outlive_their_item_and_the_token() {
    for (service, ended) in [(Service::TorBox, 400), (Service::RealDebrid, 404)] {
        let service = FakeDebrid::start(Options::new(service)).await.unwrap();
        let pack = Pack::single("placeholder-file.mkv", 500);
        service.hold(&pack, Supply::Cached);
        let mut options = Options::new(service.service());
        options.host.links_outlive_item = false;
        options.host.links_outlive_token = false;
        let strict = FakeDebrid::start(options).await.unwrap();
        strict.hold(&pack, Supply::Cached);
        for (service, status) in [(&service, 206), (&strict, ended)] {
            let client = Client::new(service);
            let status_of = async |url: &str| client.read(url, 0..5).await.status;
            // Another item with the same hash keeps its links.
            let mine = service.users_item(&pack, Stage::Ready);
            let kept = client.url(&mine, 0).await;
            let id = service.users_item(&pack, Stage::Ready);
            let url = client.url(&id, 0).await;
            let item = client.item(&id).await;
            service.remove_item(&id);
            // Measured: a deleted item still gives links, by its old id or its old link.
            let again = match item["links"][0].as_str() {
                None => client.link(&id, 0).await,
                Some(link) => {
                    let path = "/rest/1.0/unrestrict/link";
                    client.form(path, ("link", link)).await.unwrap()
                }
            };
            assert_eq!(again.0 == 200, status == 206, "{}", again.1);
            assert_eq!(
                (status_of(&url).await, status_of(&kept).await),
                (status, 206)
            );
            service.expire_item(&mine);
            assert_eq!(status_of(&kept).await, status);
            let revoke = |service: &FakeDebrid| service.revoke_token();
            let renew = |service: &FakeDebrid| service.log_in("placeholder-new", 1);
            for change in [revoke, renew] {
                let url = client
                    .url(&service.users_item(&pack, Stage::Ready), 0)
                    .await;
                change(service);
                assert_eq!(status_of(&url).await, status);
                service.log_in("placeholder-next-token", 1);
            }
        }
    }
}

#[tokio::test]
async fn real_debrid_repeats_a_dead_link_for_a_while() {
    let service = FakeDebrid::real_debrid().await.unwrap();
    let client = Client::new(&service);
    let pack = Pack::single("placeholder-file.mkv", 500);
    let id = service.users_item(&pack, Stage::Ready);
    let url = client.url(&id, 0).await;
    service.host().expire_links();
    let ended = client.read(&url, 0..5).await;
    assert_eq!(
        (ended.status, ended.header("x-error")),
        (404, "invalid_download_code")
    );
    assert_eq!(client.url(&id, 0).await, url);
    service.advance(Duration::from_secs(80));
    let renewed = client.url(&id, 0).await;
    assert_ne!(renewed, url);
    // The next time it is the newer one that comes back.
    service.host().expire_links();
    assert_eq!(client.url(&id, 0).await, renewed);
    service.advance(Duration::from_secs(80));
    let renewed = client.url(&id, 0).await;

    service.set_quota_spent(true);
    let spent = client.read(&renewed, 0..5).await;
    assert_eq!(
        (spent.status, spent.header("x-error")),
        (503, "bytes_limit_reached")
    );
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
    let here = client.url(&id, 0).await;
    assert!(here.contains("127.0.0.1"));
    let there = here.replace("127.0.0.1", "localhost");
    let plain = client.read(&here, 0..9).await;
    assert_eq!(
        (plain.header("etag"), plain.header("last-modified")),
        ("", "")
    );
    host.configure(|options| (options.etag, options.last_modified) = (ETag::Strong, true));
    let etag = async |url: &str| client.read(url, 0..9).await.header("etag").to_owned();

    let first = etag(&here).await;
    assert!(first.starts_with('"'));
    assert_eq!(etag(&there).await, first, "another host");
    host.expire_links();
    let renewed = client.url(&id, 0).await;
    assert_ne!(renewed, here);
    assert_eq!(etag(&renewed).await, first, "another link");
    let (here, there) = (renewed.clone(), renewed.replace("localhost", "127.0.0.1"));
    assert_ne!(etag(&client.url(&id, 1).await).await, first, "another file");

    host.configure(|options| options.etag = ETag::PerHost);
    assert_ne!(etag(&here).await, etag(&there).await);
    host.configure(|options| options.etag = ETag::Weak);
    assert_eq!(etag(&here).await, format!("W/{first}"));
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
    let target = Target::file(&pack, 0).starting(1_000..2_000);
    service.host().fault(target, When::Always, status(503));
    let head = Target::file(&pack, 0).starting(0..1);
    service.host().fault(head, When::Always, status(503));
    assert_eq!(client.read(&second, 1_500..1_600).await.status, 206);
    assert_eq!(client.read(&first, 1..1_600).await.status, 206);
    assert_eq!(client.read(&first, 1_500..1_600).await.status, 503);
    // A range past the end starts nowhere.
    assert_eq!(client.read(&first, 9_000..9_001).await.status, 416);
    service.host().clear_faults();
    assert_eq!(client.read(&first, 1_500..1_600).await.status, 206);

    // One host is dead. The link works on another one.
    service
        .host()
        .fault(Target::host("127.0.0.1"), When::Always, HostFault::Drop);
    assert!(client.read_as(&first, "bytes=0-9").await.is_err());
    let elsewhere = first.replace("127.0.0.1", "localhost");
    assert_eq!(client.read(&elsewhere, 0..9).await.status, 206);
}

/// Only lower bounds and comparisons, because CI machines pause.
#[tokio::test]
async fn speed_is_real_time() {
    let (service, _, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    let timed = async |from: u64, len: u64| {
        let started = Instant::now();
        assert!(client.read(&url, from..from + len).await.complete);
        u64::try_from(started.elapsed().as_millis()).unwrap()
    };
    speed(&service, |speed| speed.first_byte_ms = 200);
    assert!(timed(0, 1).await >= 200);

    // The first MiB is slow, and the rest is not.
    speed(&service, |speed| speed.first_mib_ms = 200);
    let (first, all) = (timed(0, 1 << 20).await, timed(0, 8 << 20).await);
    assert!(first >= 190 && all < 4 * first, "{first} ms, {all} ms");

    // Two connections of 10 MB/s each, and then 10 MB/s for both together.
    speed(&service, |speed| speed.per_connection = Some(10 * MB));
    let (one, two) = tokio::join!(timed(0, 3 * MB), timed(0, 3 * MB));
    let apart = one.max(two);
    assert!(apart >= 280, "3 MB in {apart} ms");
    speed(&service, |speed| speed.total = Some(10 * MB));
    let (one, two) = tokio::join!(timed(0, 3 * MB), timed(0, 3 * MB));
    let shared = one.max(two);
    assert!(
        shared >= 560 && shared * 2 > apart * 3,
        "{shared} ms, {apart} ms apart"
    );
    assert_eq!(host.peak_transfers(), 2);

    // Three pauses lie in the first 4 MB, and small steps meet the same ones.
    let stall = Some(Stall {
        every_bytes: MB,
        millis: 100,
    });
    speed(&service, |speed| speed.stall = stall);
    assert!(timed(0, 4 * MB - 1).await >= 300);
    let started = Instant::now();
    for step in 0..7 {
        timed(step * MB / 2, MB / 2).await;
    }
    assert!(started.elapsed() >= Duration::from_millis(300));

    // Only the first request on a connection pays for it.
    speed(&service, |speed| speed.connect_ms = 300);
    let fresh = Client::new(&service);
    let mut times = [Duration::ZERO; 2];
    for time in &mut times {
        let started = Instant::now();
        fresh.read(&url, 0..5).await;
        *time = started.elapsed();
    }
    let [first, second] = times;
    assert!(
        first >= Duration::from_millis(300) && second * 2 < first,
        "{first:?}, {second:?}"
    );
}

#[tokio::test]
async fn a_cancelled_response_gives_its_time_back() {
    let (service, pack, url) = one_file(20 * MB).await;
    let client = Client::new(&service);
    let host = service.host();
    // 1,000 bytes a second in blocks of 1,024. Nobody waits for the ones that never went.
    speed(&service, |speed| speed.total = Some(1_000));
    for _ in 0..5 {
        let response = client.http.get(&url).send().await.unwrap();
        drop(response);
        wait_for("the body ends", || host.open_transfers() == 0).await;
    }
    assert_eq!(host.bytes_sent(&pack, 0), 0);
    let started = Instant::now();
    assert_eq!(client.read(&url, 0..100).await.bytes.len(), 100);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn the_host_notices_credentials_the_link_does_not_have() {
    let (service, _, url) = one_file(1_000).await;
    let client = Client::new(&service);
    let get = |url: &str| client.http.get(url).header("range", "bytes=0-4");
    assert!(url.contains(&service.token()));
    get(&url).send().await.unwrap();
    get(&url).bearer_auth("anything").send().await.unwrap();
    get(&url).header("referer", &url).send().await.unwrap();
    get(&url.replace("127.0.0.1", "localhost"))
        .send()
        .await
        .unwrap();
    let requests = service.host().requests();
    let leaks: Vec<bool> = requests.iter().map(|r| r.credentials).collect();
    assert_eq!(leaks, [false, true, true, true]);
}

#[tokio::test]
async fn each_host_name_has_its_own_limits() {
    let mut options = Options::torbox();
    options.host.max_transfers = Some(1);
    options.host.requests_per_minute = Some(5);
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let host = service.host();
    let pack = Pack::single("placeholder-file.mkv", 20 * MB);
    let url = client
        .url(&service.users_item(&pack, Stage::Ready), 0)
        .await;
    let other = url.replace("127.0.0.1", "localhost");
    speed(&service, |speed| speed.per_connection = Some(MB));
    let running = client.http.get(&url).send().await.unwrap();
    let busy = client.read(&url, 0..5).await;
    assert_eq!((busy.status, busy.header("retry-after")), (429, ""));
    assert_eq!(client.read(&other, 0..5).await.status, 206);
    host.drop_connections();
    assert!(running.bytes().await.is_err());
    wait_for("the first body ends", || host.open_transfers() == 0).await;

    // A request that hangs takes a place, and so does one that waits for its first byte.
    host.fault(Target::default(), When::Once, HostFault::Hang);
    let hanging = client.read_as(&other, "bytes=0-4");
    let second = async {
        wait_for("it hangs", || host.open_transfers() == 1).await;
        client.read(&other, 0..5).await.status
    };
    tokio::select! {
        _ = hanging => panic!("it answered"),
        status = second => assert_eq!(status, 429),
    }
    wait_for("the client leaves", || host.open_transfers() == 0).await;
    speed(&service, |speed| speed.first_byte_ms = 200);
    host.configure(|options| options.requests_per_minute = Some(7));
    let (one, two) = tokio::join!(client.read(&url, 0..5), client.read(&url, 0..5));
    assert_eq!(one.status.max(two.status), 429);
    assert_eq!(one.status.min(two.status), 206);
    speed(&service, |_| {});

    // The eighth request in a minute closes the name: silence, then no connection.
    for _ in 0..3 {
        assert_eq!(client.read(&url, 0..5).await.status, 206);
    }
    let silence = timeout(Duration::from_millis(200), client.read(&url, 0..5)).await;
    assert!(silence.is_err());
    service.advance(Duration::from_mins(1));
    assert!(client.read_as(&url, "bytes=0-4").await.is_err());
    assert_eq!(client.read(&other, 0..5).await.status, 206);
    service.advance(Duration::from_mins(58));
    assert!(client.read_as(&url, "bytes=0-4").await.is_err());
    service.advance(Duration::from_mins(1));
    assert_eq!(client.read(&url, 0..5).await.status, 206);
    assert!(host.peak_connections() >= 2);

    // Real-Debrid says nothing when there are too many connections.
    let mut options = Options::real_debrid();
    options.host.max_transfers = Some(0);
    let service = FakeDebrid::start(options).await.unwrap();
    let client = Client::new(&service);
    let url = client
        .url(&service.users_item(&pack, Stage::Ready), 0)
        .await;
    assert!(client.read_as(&url, "bytes=0-4").await.is_err());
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
            files(item)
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
