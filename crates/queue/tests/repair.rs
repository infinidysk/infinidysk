use std::fmt::Write as _;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode, Usage};
use infinidysk_par2::Reader;
use infinidysk_queue::{
    nzb,
    repair::{Damage, Error, Limits, Loss, Pass, Phase, PhaseProgress, resolve},
};
use infinidysk_testkit::{Article, LoopbackServer, post};
use tokio_util::sync::CancellationToken;

const INDEX: &[u8] = include_bytes!("../../par2/tests/fixtures/set.par2");

fn data(length: usize) -> Vec<u8> {
    (0..length)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect()
}

fn document(files: &[(&str, &[Article])]) -> nzb::Nzb {
    nzb::parse(document_xml(files).as_bytes()).expect("valid synthetic NZB")
}

fn document_xml(files: &[(&str, &[Article])]) -> String {
    let mut xml = String::from("<nzb>");
    for (name, articles) in files {
        write!(xml, "<file subject=\"{name}\"><segments>").expect("String writes cannot fail");
        for (i, article) in articles.iter().enumerate() {
            write!(
                xml,
                "<segment bytes=\"1\" number=\"{}\">{}</segment>",
                i + 1,
                article.message_id
            )
            .expect("String writes cannot fail");
        }
        xml.push_str("</segments></file>");
    }
    xml.push_str("</nzb>");
    xml
}

/// A context that records the phases of one execution, which has at most five.
fn recorded() -> (
    infinidysk_queue::repair::Context,
    mpsc::Receiver<Arc<PhaseProgress>>,
) {
    let (sender, phases) = mpsc::sync_channel(5);
    let progress = infinidysk_queue::repair::Progress::with_observer(move |step| {
        assert_eq!(step.completed(), 0, "a phase starts with nothing completed");
        sender.try_send(step).expect("each phase starts once");
    });
    let context = infinidysk_queue::repair::Context {
        progress: Some(Arc::new(progress)),
        ..infinidysk_queue::repair::Context::default()
    };
    (context, phases)
}

/// Each entered phase in order, with its final completed count and total.
fn counts(phases: &mpsc::Receiver<Arc<PhaseProgress>>) -> Vec<(Phase, usize, usize)> {
    phases
        .try_iter()
        .map(|step| (step.phase(), step.completed(), step.total()))
        .collect()
}

struct Cleanup(std::path::PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn client(server: &LoopbackServer) -> Arc<Client> {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .expect("valid loopback endpoint");
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(3),
            min_connections: 0,
        },
        Downloads::new(32),
    )
    .expect("valid pool");
    Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]))
}

fn two_providers(first: &LoopbackServer, second: &LoopbackServer) -> Arc<Client> {
    tiers([endpoint(first), endpoint(second)], None)
}

fn endpoint(server: &LoopbackServer) -> Endpoint {
    Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(3),
    )
    .expect("loopback endpoint")
}

/// A provider that may hold any article, but whose spent quota forbids asking.
fn over_quota(server: &LoopbackServer) -> Endpoint {
    let spent = Usage::default();
    spent.set_cap(Some(1));
    spent.set_used(1);
    endpoint(server).with_usage(Arc::new(spent))
}

/// One provider per priority level, all on `backbone`.
fn tiers(endpoints: impl IntoIterator<Item = Endpoint>, backbone: Option<&str>) -> Arc<Client> {
    let config = || PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(3),
        min_connections: 0,
    };
    Arc::new(Client::new(endpoints.into_iter().zip(0..).map(
        |(endpoint, priority)| Provider {
            pool: Pool::new(endpoint, config(), Downloads::new(32)).expect("loopback pool"),
            key: format!("p{priority}"),
            name: String::new(),
            priority,
            backbone: backbone.map(str::to_owned),
        },
    )))
}

fn limits() -> Limits {
    Limits {
        requests: 100,
        decoded_bytes: 512_000_000,
        memory_bytes: 64_000_000,
        comparisons: 1_000_000,
        retained_bytes: 1_000_000,
    }
}

#[tokio::test]
async fn healthy_verification_reads_each_posted_article_once() {
    let a = post("single-pass-a", "a.bin", &data(100_000), 7000);
    let b = post("single-pass-b", "b.bin", &data(8192), 3000);
    let expected = a.len() + b.len();
    let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let reader = metadata();
    let (context, phases) = recorded();
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        nzb,
        Arc::new(reader),
        infinidysk_par2::read(INDEX).set_id.unwrap(),
        limits(),
        true,
        context,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.verified_bytes, 108_192);
    let retained: usize = result
        .sources
        .iter()
        .map(|source| {
            size_of_val(&source.proof.slice_md5[..]) + size_of_val(&source.proof.slice_crc32[..])
        })
        .sum();
    assert!(result.remaining.memory_bytes + retained < limits().memory_bytes);
    assert_eq!(
        server.body_commands(),
        expected,
        "layout discovery, slice checks and file hashing must share the same bytes"
    );
    assert_eq!(counts(&phases), [(Phase::Sources, 2, 2)]);
}

#[tokio::test]
async fn single_pass_verification_still_requires_the_whole_file_hash() {
    let a = post("file-hash-a", "a.bin", &data(100_000), 7000);
    let b = post("file-hash-b", "b.bin", &data(8192), 3000);
    let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let mut index = INDEX.to_vec();
    let mut at = 0;
    while at < index.len() {
        let length = usize::try_from(u64::from_le_bytes(
            index[at + 8..at + 16].try_into().unwrap(),
        ))
        .unwrap();
        if &index[at + 48..at + 64] == b"PAR 2.0\0FileDesc" {
            index[at + 80] ^= 1;
            let hash = infinidysk_par2::hash_16k(&index[at + 32..at + length]);
            index[at + 16..at + 32].copy_from_slice(&hash);
            break;
        }
        at += length;
    }
    let mut reader = Reader::default();
    reader.push(&index);
    assert!(matches!(
        infinidysk_queue::repair::execute(
            &client(&server),
            nzb,
            Arc::new(reader),
            infinidysk_par2::read(INDEX).set_id.unwrap(),
            limits(),
            true,
            infinidysk_queue::repair::Context::default(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Content(infinidysk_par2::Error::FileChecksum))
    ));
}

#[tokio::test]
async fn source_reads_overlap_a_stalled_first_article_and_cancel_cleanly() {
    let a = post("parallel-a", "a.bin", &data(100_000), 7000);
    let b = post("parallel-b", "b.bin", &data(8192), 3000);
    let nzb = document(&[("one", &a), ("two", &b)]);
    let server = LoopbackServer::start_stalling(a.into_iter().chain(b), 0, Duration::from_secs(3))
        .await
        .unwrap();
    let client = client(&server);
    let parent = CancellationToken::new();
    let running = tokio::spawn({
        let client = Arc::clone(&client);
        let cancel = parent.clone();
        async move {
            let reader = metadata();
            let set = reader
                .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
                .unwrap();
            resolve(
                &client,
                &nzb,
                &set,
                Limits {
                    memory_bytes: 256_000_000,
                    ..limits()
                },
                &cancel,
            )
            .await
        }
    });
    // Another resolution may hold the shared permit first; only the overlap is timed.
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.body_commands() < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let overlap = tokio::time::timeout(Duration::from_millis(500), async {
        while server.body_commands() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    parent.cancel();
    assert!(matches!(running.await.unwrap(), Err(Error::Cancelled)));
    assert!(
        overlap.is_ok(),
        "another connection should fetch while the first article waits"
    );
    tokio::time::timeout(Duration::from_secs(4), async {
        while client.free_permits() != Some(16) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn resolves_obfuscated_whole_sources_without_using_subject_names() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let nzb = document(&[("b.bin", &a), ("a.bin", &b)]);
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let mut reader = Reader::default();
    reader.push(INDEX);
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    let cancel = CancellationToken::new();
    let resolved = resolve(&client(&server), &nzb, &set, limits(), &cancel)
        .await
        .unwrap();
    assert_eq!(resolved.len(), 2);
    for layout in &resolved {
        let expected = &set.sources()[layout.source()].file;
        assert_eq!(layout.set_id(), set.id());
        assert_eq!(layout.file_id(), expected.id);
        let articles = layout.articles();
        assert_eq!(articles.first().unwrap().range.start, 0);
        assert_eq!(articles.last().unwrap().range.end, expected.length);
        assert_eq!(nzb.files[layout.file()].segments.len(), articles.len());
        assert!(
            articles
                .iter()
                .all(|article| article.id.is_some() && article.damage.is_none())
        );
    }
    assert!(!cancel.is_cancelled());
}

fn metadata() -> Reader {
    let mut reader = Reader::default();
    reader.push(INDEX);
    reader.push(include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"));
    reader
}

#[tokio::test]
async fn discovery_survives_an_unavailable_first_obfuscated_article() {
    for oversized in [false, true] {
        let mut articles = post("discovery", "obfuscated", INDEX, INDEX.len());
        let mut bad = articles[0].clone();
        bad.message_id = "damaged-first@loopback".into();
        if oversized {
            let bytes = vec![0; infinidysk_nntp::MAX_DECODED_LEN + 1];
            bad.wire = post("oversized", "obfuscated", &bytes, bytes.len())
                .remove(0)
                .wire;
        }
        articles.insert(0, bad);
        let nzb = document(&[("obfuscated", &articles)]);
        let available = articles.into_iter().skip(usize::from(!oversized));
        let server = LoopbackServer::start(available).await.unwrap();
        let (reader, _, _) = infinidysk_queue::repair::discover(
            &client(&server),
            &nzb,
            limits(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|error| {
            panic!("surviving metadata remains discoverable (oversized={oversized}): {error:?}")
        });
        assert_eq!(reader.sets().len(), 1);
        assert_eq!(server.body_commands(), 2);
    }
}

#[tokio::test]
async fn reconstruction_replaces_crc_valid_corruption_beside_a_missing_article() {
    let original = data(100_000);
    let a = post("mixed-a", "a.bin", &original, 1024);
    let mut corrupt = original.clone();
    corrupt[2048] ^= 1;
    let altered = post("mixed-a", "a.bin", &corrupt, 1024);
    let b = post("mixed-b", "b.bin", &data(8192), 3000);
    let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
    let server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter_map(|(i, article)| match i {
                1 => None,
                2 => Some(altered[i].clone()),
                _ => Some(article.clone()),
            })
            .chain(b),
    )
    .await
    .unwrap();
    let reader = metadata();
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        nzb,
        Arc::new(reader),
        infinidysk_par2::read(INDEX).set_id.unwrap(),
        Limits {
            requests: 1000,
            ..limits()
        },
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .expect("both damaged articles in one slice are reconstructed");
    for index in [1, 2] {
        let (_, bytes) = result
            .patches
            .iter()
            .find(|(patch, _)| {
                patch.source.message_id.as_deref() == Some(a[index].message_id.as_str())
            })
            .expect("every damaged article is published");
        assert_eq!(bytes, &original[index * 1024..(index + 1) * 1024]);
    }
}

/// Import accepts an article without `size=`, but repair cannot place one: PAR2 rebuilds it.
#[tokio::test]
async fn an_article_without_a_posted_size_is_rebuilt() {
    let original = data(100_000);
    let mut a = post("sizeless-a", "a.bin", &original, 1024);
    let b = post("sizeless-b", "b.bin", &data(8192), 3000);
    replace_wire(&mut a[1], b" size=100000 name=", b" name=");
    let rebuilt = a[1].message_id.clone();
    let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
    let server = LoopbackServer::start(a.into_iter().chain(b))
        .await
        .expect("loopback server");
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        nzb,
        Arc::new(metadata()),
        infinidysk_par2::read(INDEX).set_id.expect("set ID"),
        Limits {
            requests: 1000,
            ..limits()
        },
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .expect("one damaged article is reconstructed");
    let (_, bytes) = result
        .patches
        .iter()
        .find(|(patch, _)| patch.source.message_id.as_deref() == Some(rebuilt.as_str()))
        .expect("the article without a size is published");
    assert_eq!(bytes, &original[1024..2048]);
}

#[tokio::test]
async fn recovery_rows_read_during_discovery_repair_after_the_volume_disappears() {
    let original = data(100_000);
    let a = post("gone-a", "a.bin", &original, 1024);
    let b = post("gone-b", "b.bin", &data(8192), 3000);
    let index = post("gone-index", "set.par2", INDEX, 7000);
    let volume = post(
        "gone-volume",
        "set.vol0+3.par2",
        include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"),
        7000,
    );
    let nzb = Arc::new(document(&[
        ("one", &a),
        ("two", &b),
        ("set.par2", &index),
        ("set.vol0+3.par2", &volume),
    ]));
    // Discovery probes the volume's first article; it keeps the recovery row it holds.
    let parity = LoopbackServer::start(index.iter().chain(&volume).cloned())
        .await
        .unwrap();
    let limits = Limits {
        requests: 1000,
        ..limits()
    };
    let (reader, remaining, _) = infinidysk_queue::repair::discover(
        &client(&parity),
        &nzb,
        limits,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let set = infinidysk_par2::read(INDEX).set_id.unwrap();
    let rows = reader.repair_set(set).unwrap().recovery().len();
    assert!(rows > 0, "the probed article's recovery row is kept");
    // Later reads find no PAR2 article and one source article missing.
    let sources = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter(|&(i, _)| i != 1)
            .map(|(_, article)| article.clone())
            .chain(b),
    )
    .await
    .unwrap();
    let (context, phases) = recorded();
    let result = infinidysk_queue::repair::execute(
        &client(&sources),
        nzb,
        Arc::new(reader),
        set,
        remaining,
        false,
        context,
        &CancellationToken::new(),
    )
    .await
    .unwrap_or_else(|error| panic!("{rows} buffered rows repair the slice: {error:?}"));
    let (_, bytes) = result
        .patches
        .iter()
        .find(|(patch, _)| patch.source.message_id.as_deref() == Some(a[1].message_id.as_str()))
        .expect("the missing article is rebuilt");
    assert_eq!(bytes, &original[1024..2048]);
    assert_eq!(
        counts(&phases),
        [
            (Phase::Sources, 4, 4),
            (Phase::Slices, 27, 27),
            (Phase::Recovery, 1, 1),
            (Phase::Reconstruction, 26, 26),
            (Phase::Verification, 2, 2),
        ]
    );
}

#[tokio::test]
async fn repair_refuses_more_than_eight_missing_slices() {
    // One 4096-byte article per slice; nine of them are gone.
    let a = post("many-a", "a.bin", &data(100_000), 4096);
    let b = post("many-b", "b.bin", &data(8192), 3000);
    let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i % 2 == 1 || i >= 18).then_some(article))
            .chain(b),
    )
    .await
    .unwrap();
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        nzb,
        Arc::new(metadata()),
        infinidysk_par2::read(INDEX).set_id.unwrap(),
        Limits {
            requests: 1000,
            ..limits()
        },
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .err();
    assert!(
        matches!(result, Some(Error::Limit("8 missing slice"))),
        "{result:?}"
    );
}

#[tokio::test]
async fn repair_refuses_a_release_over_16_gb_across_recovery_sets() {
    let a = post("large-a", "a.bin", &data(100_000), 1024);
    let b = post("large-b", "b.bin", &data(8192), 3000);
    let mut nzb = document(&[("one", &a), ("two", &b)]);
    // Two 9 GB files of other sets, unrelated to the set being repaired.
    let others = ["other-a", "other-b"].map(|name| {
        let mut other = nzb.files[1].clone();
        other.segments = (1..=3)
            .map(|number| nzb::Segment {
                id: format!("{name}-{number}@test"),
                bytes: 3_000_000_000,
                number,
                disputed: false,
            })
            .collect();
        other
    });
    nzb.files.extend(others);
    let result = infinidysk_queue::repair::execute(
        &client(&LoopbackServer::start(a.into_iter().chain(b)).await.unwrap()),
        Arc::new(nzb),
        Arc::new(metadata()),
        infinidysk_par2::read(INDEX).set_id.unwrap(),
        limits(),
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .err();
    assert!(
        matches!(result, Some(Error::Limit("16 GB release size"))),
        "{result:?}"
    );
}

#[test]
fn the_release_size_limit_is_exactly_16_gb() {
    let release = |sizes: &[u32]| {
        let mut nzb = document(&[("one", &post("size", "a.bin", &data(1), 1))]);
        nzb.files[0].segments = sizes
            .iter()
            .zip(1..)
            .map(|(&bytes, number)| nzb::Segment {
                id: format!("size-{number}@test"),
                bytes,
                number,
                disputed: false,
            })
            .collect();
        infinidysk_queue::repair::check_release_size(&nzb)
    };
    // Four 4 GB articles are exactly 16 GB; one byte more is refused.
    assert!(release(&[4_000_000_000; 4]).is_ok());
    assert!(matches!(
        release(&[4_000_000_000, 4_000_000_000, 4_000_000_000, 4_000_000_001]),
        Err(Error::Limit("16 GB release size"))
    ));
}

#[tokio::test]
async fn discovery_uses_the_index_before_downloading_recovery_volumes() {
    let index = post("index", "set.par2", INDEX, 7000);
    let volume = post(
        "volume",
        "set.vol0+3.par2",
        include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"),
        2000,
    );
    let nzb = document(&[("set.vol0+3.par2", &volume), ("set.par2", &index)]);
    let server = LoopbackServer::start(index.into_iter().chain(volume))
        .await
        .unwrap();
    let (reader, _, _) = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    // The index, then one probe article proving the volume belongs to the complete set.
    assert_eq!(server.body_commands(), 2);
    assert!(
        reader
            .repair_set(reader.sets()[0])
            .unwrap()
            .recovery()
            .is_empty()
    );

    // A repair can proceed from this index, but a future repair must not
    // skip discovery on the strength of an interrupted inventory.
    let (reader, parity, _, _) = infinidysk_queue::repair::discover_with_parity(
        &client(&server),
        &nzb,
        infinidysk_queue::repair::Limits {
            requests: 1,
            ..limits()
        },
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        reader.sets(),
        [infinidysk_par2::read(INDEX).set_id.unwrap()]
    );
    assert!(parity.stopped_early());
}

/// A checksum-valid recovery packet of `set` with `length` payload bytes.
fn recovery_packet(set: infinidysk_par2::Id, exponent: u32, length: usize) -> Vec<u8> {
    use md5::Digest as _;
    let mut rest = [
        set.as_slice(),
        b"PAR 2.0\0RecvSlic",
        &exponent.to_le_bytes(),
        &data(length),
    ]
    .concat();
    rest.resize(rest.len().next_multiple_of(4), 0);
    [
        b"PAR2\0PKT".as_slice(),
        &(32 + rest.len() as u64).to_le_bytes(),
        &md5::Md5::digest(&rest),
        &rest,
    ]
    .concat()
}

/// Issue #2147: many obfuscated recovery volumes, each a large recovery packet followed by
/// the metadata it repeats, posted in 700 KB articles. Discovery used to charge every
/// article read three times over and ran out of memory before it reached later sets.
#[tokio::test]
async fn discovery_of_many_redundant_volumes_keeps_only_what_it_needs() {
    const VOLUMES: u32 = 80;
    let set = infinidysk_par2::read(INDEX).set_id.unwrap();
    let index = post("index", "obfuscated-index", INDEX, 700_000);
    let volumes = (0..VOLUMES)
        .map(|i| {
            let body = [recovery_packet(set, i, 1_000_000), INDEX.to_vec()].concat();
            post(
                &format!("volume-{i}"),
                &format!("obfuscated-{i}"),
                &body,
                700_000,
            )
        })
        .collect::<Vec<_>>();
    // Another set, in more articles than any volume, so it is read last.
    let odd = include_bytes!("../../par2/tests/fixtures/odd.par2");
    let late = post("late", "obfuscated-late", odd, 64);
    let mut files = vec![("index".to_owned(), index.clone())];
    files.extend(
        volumes
            .iter()
            .enumerate()
            .map(|(i, articles)| (format!("volume-{i}"), articles.clone())),
    );
    files.push(("late".to_owned(), late.clone()));
    let nzb = document(
        &files
            .iter()
            .map(|(name, articles)| (name.as_str(), articles.as_slice()))
            .collect::<Vec<_>>(),
    );
    let server = LoopbackServer::start(
        index
            .into_iter()
            .chain(volumes.into_iter().flatten())
            .chain(late),
    )
    .await
    .unwrap();
    let limits = Limits {
        requests: 1_000,
        ..limits()
    };
    let (reader, remaining, _) = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        limits,
        &CancellationToken::new(),
    )
    .await
    .expect("redundant volumes fit the discovery budget");
    let other = infinidysk_par2::read(odd).set_id.unwrap();
    assert!(reader.sets().contains(&set));
    assert!(reader.sets().contains(&other), "the late set was read");
    assert!(reader.repair_set(set).is_ok());
    // 80 MB of volumes were read; the reader holds the capped recovery rows and metadata.
    let held = limits.memory_bytes - remaining.memory_bytes;
    assert_eq!(held, reader.retained_bytes());
    assert!(
        held <= limits.memory_bytes / 4 + 4_000_000,
        "{held} bytes held"
    );
}

#[tokio::test]
async fn one_complete_index_does_not_skip_another_sets_volumes() {
    let odd = post(
        "odd",
        "odd.par2",
        include_bytes!("../../par2/tests/fixtures/odd.par2"),
        7000,
    );
    let index = post("index", "set.par2", INDEX, 7000);
    let volume = post(
        "volume",
        "set.vol0+3.par2",
        include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"),
        2000,
    );
    // `odd` is read first, so the reader already holds a complete set when `set` is missing.
    let nzb = document(&[
        ("set.vol0+3.par2", &volume),
        ("odd.par2", &odd),
        ("set.par2", &index),
    ]);
    // The `set` index is gone; only its recovery volume survives.
    let server = LoopbackServer::start(odd.into_iter().chain(volume))
        .await
        .unwrap();
    let (reader, _, _) = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let set = infinidysk_par2::read(INDEX).set_id.unwrap();
    assert!(reader.sets().contains(&set), "the volume was read");
}

#[tokio::test]
async fn a_volume_named_after_a_complete_index_is_still_read_for_its_own_set() {
    let index = post("index", "set.par2", INDEX, 7000);
    let odd = include_bytes!("../../par2/tests/fixtures/odd.vol5+3.par2");
    // Another set's only metadata, posted under the complete index's stem.
    let volume = post("volume", "set.vol5+3.par2", odd, 7000);
    let nzb = document(&[("set.par2", &index), ("set.vol5+3.par2", &volume)]);
    let server = LoopbackServer::start(index.into_iter().chain(volume))
        .await
        .unwrap();
    let (reader, _, _) = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let other = infinidysk_par2::read(odd).set_id.unwrap();
    assert!(reader.sets().contains(&other), "the volume was probed");
}

#[tokio::test]
async fn par2_magic_split_across_the_first_two_articles_is_recognized() {
    let mut articles = post("split-head", "obfuscated", &INDEX[..4], 4);
    articles.extend(post("split-tail", "obfuscated", &INDEX[4..], INDEX.len()));
    let nzb = document(&[("obfuscated", &articles)]);
    let server = LoopbackServer::start(articles).await.unwrap();
    let (reader, _, _) = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .expect("the split magic is still a PAR2 posting");
    assert_eq!(
        reader.sets(),
        vec![infinidysk_par2::read(INDEX).set_id.unwrap()]
    );
}

#[tokio::test]
async fn a_part_omitted_from_the_nzb_ends_the_current_packet() {
    let first = usize::try_from(u64::from_le_bytes(INDEX[8..16].try_into().unwrap())).unwrap();
    let half = first / 2;
    let head = post("gap-head", "set.par2", &INDEX[..half], half);
    let tail = post("gap-tail", "set.par2", &INDEX[first..], INDEX.len());
    // Part 2, the rest of the first packet, is not listed.
    let xml = format!(
        "<nzb><file subject=\"set.par2\"><segments>\
         <segment bytes=\"1\" number=\"1\">{}</segment>\
         <segment bytes=\"1\" number=\"3\">{}</segment>\
         </segments></file></nzb>",
        head[0].message_id, tail[0].message_id
    );
    let nzb = nzb::parse(xml.as_bytes()).unwrap();
    let server = LoopbackServer::start(head.into_iter().chain(tail))
        .await
        .unwrap();
    let (reader, _, _) = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .expect("packets after the gap are scanned");
    assert_eq!(reader.index().set_id, infinidysk_par2::read(INDEX).set_id);
}

#[tokio::test]
async fn discovery_keeps_reading_metadata_after_a_recovery_packet() {
    let packets = |mut bytes: &[u8]| {
        let mut output = Vec::new();
        while !bytes.is_empty() {
            let len =
                usize::try_from(u64::from_le_bytes(bytes[8..16].try_into().unwrap())).unwrap();
            output.push(bytes[..len].to_vec());
            bytes = &bytes[len..];
        }
        output
    };
    let index = packets(INDEX);
    let volume = packets(include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"));
    let mut ordered = index
        .iter()
        .filter(|p| &p[48..64] != b"PAR 2.0\0IFSC\0\0\0\0")
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    ordered.extend_from_slice(
        volume
            .iter()
            .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
            .unwrap(),
    );
    let part_size = ordered.len();
    for packet in index
        .iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0IFSC\0\0\0\0")
    {
        ordered.extend_from_slice(packet);
    }
    for with_index in [false, true] {
        let articles = post(
            "ordered-packets",
            if with_index {
                "set.vol0+3.par2"
            } else {
                "set.par2"
            },
            &ordered,
            part_size,
        );
        let first = post(
            "partial-index",
            "set.par2",
            &ordered[..part_size],
            part_size,
        );
        let nzb = if with_index {
            document(&[("set.par2", &first), ("set.vol0+3.par2", &articles)])
        } else {
            document(&[("set.par2", &articles)])
        };
        let server = LoopbackServer::start(first.into_iter().chain(articles))
            .await
            .unwrap();
        let (reader, _, _) = infinidysk_queue::repair::discover(
            &client(&server),
            &nzb,
            limits(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            reader
                .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
                .is_ok(),
            "required checksums after recovery data must be fetched, even if an index has whole-file hashes"
        );
    }
}

#[tokio::test]
async fn verification_can_use_whole_file_hashes_without_slice_packets() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let nzb = document(&[("one", &a), ("two", &b)]);
    let expected_reads = a.len() + b.len();
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let mut reader = Reader::default();
    let mut packets = INDEX;
    while !packets.is_empty() {
        let len = usize::try_from(u64::from_le_bytes(packets[8..16].try_into().unwrap())).unwrap();
        if &packets[48..64] != b"PAR 2.0\0IFSC\0\0\0\0" {
            reader.push(&packets[..len]);
        }
        packets = &packets[len..];
    }
    let set = reader.sets()[0];
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        Arc::new(nzb),
        Arc::new(reader),
        set,
        limits(),
        true,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.verified_bytes, 108_192);
    assert_eq!(server.body_commands(), expected_reads);
    assert_eq!(
        result.patches,
        [] as [(infinidysk_core::repair::Patch, Vec<u8>); 0]
    );
    assert!(
        result
            .sources
            .iter()
            .all(|source| source.proof.slice_md5.is_empty())
    );
}

#[tokio::test]
async fn bounded_execution_verifies_whole_sources_before_returning_replacement_articles() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let nzb = document(&[("one", &a), ("two", &b)]);
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3).then_some(article))
            .chain(b),
    )
    .await
    .unwrap();
    let reader = metadata();
    let set_id = infinidysk_par2::read(INDEX).set_id.unwrap();
    let decoded_bytes = infinidysk_nntp::MAX_DECODED_LEN as u64 + 1_000_000;
    let progress = Arc::new(infinidysk_queue::repair::Progress::default());
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        Arc::new(nzb),
        Arc::new(reader),
        set_id,
        Limits {
            decoded_bytes,
            ..limits()
        },
        false,
        infinidysk_queue::repair::Context {
            progress: Some(Arc::clone(&progress)),
            ..infinidysk_queue::repair::Context::default()
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.patches.len(),
        3,
        "all articles intersecting damaged slices are covered"
    );
    let (completed, missing) = progress.requests();
    assert!(completed > missing && missing > 0);
    let (_, repaired) = result
        .patches
        .iter()
        .find(|(patch, _)| patch.source.range.start == 21_000)
        .unwrap();
    assert_eq!(repaired, &data(100_000)[21_000..28_000]);
    assert!(result.transferred_bytes > 108_192);
    assert_eq!(
        result.remaining.decoded_bytes + result.transferred_bytes,
        decoded_bytes,
        "clean missing replies carry no decoded article bytes"
    );
    assert_eq!(result.verified_bytes, 108_192);
    let source = &result.sources[0];
    let mut target = infinidysk_core::FileMeta::Nzb(infinidysk_core::NzbFile {
        segments: source.segments.clone(),
        proof: None,
    });
    let mut covered = Vec::new();
    let proof_bytes = source.proof.slice_md5.len() * 16 + source.proof.slice_crc32.len() * 4;
    let before = target.clone();
    assert!(matches!(
        infinidysk_queue::repair::refresh_metadata_bounded(&mut target, &result.sources, &mut covered, proof_bytes - 1),
        Err(Error::Memory { required, available }) if required == proof_bytes && available == proof_bytes - 1
    ));
    assert_eq!(target, before);
    assert!(
        infinidysk_queue::repair::refresh_metadata_bounded(
            &mut target,
            &result.sources,
            &mut covered,
            proof_bytes
        )
        .unwrap()
    );
    assert!(
        !infinidysk_queue::repair::refresh_metadata_bounded(
            &mut target,
            &result.sources,
            &mut covered,
            0
        )
        .unwrap()
    );
    infinidysk_queue::repair::refresh_metadata(&mut target, &result.sources, &mut covered);
    assert_eq!(covered, [true]);
    // A standalone file holding only the source's first article is not that source.
    let mut prefix = infinidysk_core::FileMeta::Nzb(infinidysk_core::NzbFile {
        segments: infinidysk_core::Segments {
            items: source.segments.items[..1].to_vec(),
            sizes_trusted: false,
            ..infinidysk_core::Segments::default()
        },
        proof: None,
    });
    covered.clear();
    assert!(!infinidysk_queue::repair::refresh_metadata(
        &mut prefix,
        &result.sources,
        &mut covered
    ));
    assert_eq!(covered, [false]);
    // A source from another PAR2 set must not replace the stored set identity.
    let mut other_set = target.clone();
    if let infinidysk_core::FileMeta::Nzb(file) = &mut other_set {
        let proof = file.proof.as_mut().unwrap();
        proof.set_id = Some([0xee; 16]);
        file.segments.sizes_trusted = false;
    }
    let before = other_set.clone();
    covered.clear();
    assert!(!infinidysk_queue::repair::refresh_metadata(
        &mut other_set,
        &result.sources,
        &mut covered
    ));
    assert_eq!(covered, [false]);
    assert_eq!(other_set, before);
    if let infinidysk_core::FileMeta::Nzb(file) = &mut target {
        file.segments.items[0].id = "unrelated@loopback".to_owned();
    }
    covered.clear();
    infinidysk_queue::repair::refresh_metadata(&mut target, &result.sources, &mut covered);
    assert_eq!(covered, [false]);

    // A part whose data runs past the verified sizes keeps its layout uncovered.
    let reach = source.segments.size();
    let mut target = infinidysk_core::FileMeta::Multipart(infinidysk_core::MultipartFile {
        parts: vec![infinidysk_core::FilePart {
            segments: source.segments.clone(),
            offset: 0,
            data: infinidysk_core::ByteRange {
                start: 0,
                end: reach + 1,
            },
            split_after: false,
            proof: None,
        }],
        crypt: None,
    });
    if let infinidysk_core::FileMeta::Multipart(file) = &mut target {
        file.parts[0].segments.items.last_mut().unwrap().size += 1;
    }
    let before = target.clone();
    covered.clear();
    assert!(!infinidysk_queue::repair::refresh_metadata(
        &mut target,
        &result.sources,
        &mut covered
    ));
    assert_eq!(covered, [false]);
    assert_eq!(target, before);
}

#[tokio::test]
async fn missing_reads_still_obey_the_request_limit_without_spending_payload_bytes() {
    let a = post("absent-a", "a.bin", &data(100_000), 7000);
    let b = post("absent-b", "b.bin", &data(8192), 3000);
    let nzb = document(&[("one", &a), ("two", &b)]);
    let server = LoopbackServer::start([]).await.unwrap();
    let reader = metadata();
    let set = reader.repair_set(reader.sets()[0]).unwrap();
    let result = resolve(
        &client(&server),
        &nzb,
        &set,
        Limits {
            requests: 2,
            decoded_bytes: infinidysk_nntp::MAX_DECODED_LEN as u64 + 1_000_000,
            ..limits()
        },
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(result, Err(Error::Limit("request"))), "{result:?}");
    assert_eq!(server.body_commands(), 2);
}

#[tokio::test]
async fn corrupt_reads_keep_the_conservative_payload_charge() {
    let mut a = post("corrupt-budget-a", "a.bin", &data(100_000), 7000);
    let b = post("corrupt-budget-b", "b.bin", &data(8192), 3000);
    a[0].wire = b"invalid body\r\n.\r\n".to_vec();
    let nzb = document(&[("one", &a), ("two", &b)]);
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let reader = metadata();
    let set = reader.repair_set(reader.sets()[0]).unwrap();
    let result = resolve(
        &client(&server),
        &nzb,
        &set,
        Limits {
            decoded_bytes: infinidysk_nntp::MAX_DECODED_LEN as u64 + 1_000_000,
            ..limits()
        },
        &CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(result, Err(Error::Limit("decoded byte"))),
        "{result:?}"
    );
}

#[tokio::test]
async fn missing_reads_report_progress_while_another_reply_waits() {
    let a = post("progress-a", "a.bin", &data(100_000), 7000);
    let b = post("progress-b", "b.bin", &data(8192), 3000);
    let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
    let first = a[0].message_id.clone();
    let server = LoopbackServer::start([a[0].clone()]).await.unwrap();
    // Held well past the wait below, so only a read beside it can report the miss.
    server.stall_article(&first, 1, Duration::from_secs(60));
    let reader = Arc::new(metadata());
    let set = reader.sets()[0];
    let progress = Arc::new(infinidysk_queue::repair::Progress::default());
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let client = client(&server);
        let progress = Arc::clone(&progress);
        let cancel = cancel.clone();
        async move {
            infinidysk_queue::repair::execute(
                &client,
                nzb,
                reader,
                set,
                Limits {
                    memory_bytes: 256_000_000,
                    ..limits()
                },
                false,
                infinidysk_queue::repair::Context {
                    progress: Some(progress),
                    ..infinidysk_queue::repair::Context::default()
                },
                &cancel,
            )
            .await
        }
    });
    let started = tokio::time::timeout(Duration::from_secs(10), async {
        while server.body_commands() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let observed = started.is_ok()
        && tokio::time::timeout(Duration::from_secs(2), async {
            while progress.requests().1 == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
    cancel.cancel();
    assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
    assert!(
        started.is_ok(),
        "repair never issued its first BODY command"
    );
    assert!(
        observed,
        "missing results must be visible before the batch finishes"
    );
    let (completed, missing) = progress.requests();
    assert!(missing > 0 && completed >= missing);
}

#[tokio::test]
async fn legacy_candidates_become_patches_only_after_complete_par2_verification() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let id = a[3].message_id.clone();
    let nzb = document(&[("one", &a), ("two", &b)]);
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3).then_some(article))
            .chain(b),
    )
    .await
    .unwrap();
    let candidates: Arc<infinidysk_nntp::RepairLookup> = Arc::new(Box::new(move |key| {
        let infinidysk_nntp::RepairKey::Article(found) = key else {
            return None;
        };
        if found != id {
            return None;
        }
        Some(Box::pin(async {
            Ok(Some(infinidysk_nntp::Body {
                announced: 7_000,
                data: data(100_000)[21_000..28_000].to_vec().into(),
                offset: 21_000,
                file_size: 100_000,
                part: Some(4),
                total: Some(15),
            }))
        }))
    }));
    let result = infinidysk_queue::repair::execute(
        &client(&server),
        Arc::new(nzb),
        Arc::new(metadata()),
        infinidysk_par2::read(INDEX).set_id.unwrap(),
        limits(),
        false,
        infinidysk_queue::repair::Context {
            source: None,
            candidates: Some(candidates),
            probe: None,
            progress: None,
            metadata: None,
            parity: None,
            run: None,
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.patches.len(), 1);
    assert_eq!(result.patches[0].1, data(100_000)[21_000..28_000]);
}

#[tokio::test]
async fn missing_and_omitted_parts_keep_exact_source_ranges() {
    for omitted in [false, true] {
        let a = post("a", "obfuscated", &data(100_000), 7000);
        let b = post("b", "obfuscated", &data(8192), 3000);
        let mut nzb = document(&[("obfuscated", &a), ("obfuscated", &b)]);
        if omitted {
            nzb.files[0].segments.remove(3);
            nzb.files[0].gap = true;
        }
        let server = LoopbackServer::start(
            a.into_iter()
                .enumerate()
                .filter_map(|(i, article)| (i != 3).then_some(article))
                .chain(b),
        )
        .await
        .unwrap();
        let reader = metadata();
        let set = reader
            .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
            .unwrap();
        let resolved = resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let layout = resolved.iter().find(|layout| layout.file() == 0).unwrap();
        let article = &layout.articles()[3];
        assert_eq!(article.range, 21_000..28_000);
        assert_eq!(article.id.is_none(), omitted);
        assert_eq!(
            article.damage,
            Some(if omitted {
                Damage::Omitted
            } else {
                Damage::Missing
            })
        );
    }
}

#[tokio::test]
async fn later_slice_proofs_identify_a_source_when_its_prefix_is_unavailable_or_corrupt() {
    for corrupt in [false, true] {
        let mut a = post("a", "obfuscated", &data(100_000), 7000);
        let b = post("b", "obfuscated", &data(8192), 3000);
        let nzb = document(&[("obfuscated", &a), ("obfuscated", &b)]);
        if corrupt {
            let at = a[0].wire.windows(7).position(|w| w == b"pcrc32=").unwrap();
            a[0].wire[at + 7..at + 15].copy_from_slice(b"00000000");
        } else {
            a.remove(0);
        }
        let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
        let reader = metadata();
        let set = reader
            .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
            .unwrap();
        let resolved = resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let layout = resolved.iter().find(|layout| layout.file() == 0).unwrap();
        assert_eq!(layout.articles()[0].range, 0..7000);
        assert_eq!(
            layout.articles()[0].damage,
            Some(if corrupt {
                Damage::Corrupt
            } else {
                Damage::Missing
            })
        );
    }
}

#[tokio::test]
async fn a_valid_yenc_crc_does_not_make_a_different_file_a_source_match() {
    let a = post("a", "a.bin", &vec![7; 100_000], 7000);
    let b = post("b", "b.bin", &data(8192), 3000);
    let nzb = document(&[("a.bin", &a), ("b.bin", &b)]);
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    assert!(matches!(
        resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Unavailable(_))
    ));
}

#[tokio::test]
async fn adjacent_missing_parts_do_not_get_guessed_boundaries() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let nzb = document(&[("obfuscated", &a), ("obfuscated", &b)]);
    let server = LoopbackServer::start(a.into_iter().skip(2).chain(b))
        .await
        .unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    assert!(matches!(
        resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Unavailable(_))
    ));
}

#[tokio::test]
async fn trusted_metadata_restores_trailing_omitted_parts_after_identity_checks() {
    use infinidysk_core::{FileMeta, NzbFile, Segment, Segments};
    let a = post("trailing-a", "a.bin", &data(100_000), 7000);
    let b = post("trailing-b", "b.bin", &data(8192), 2000);
    let nzb = Arc::new(document(&[("one", &a), ("two", &b[..3])]));
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: b
                .iter()
                .enumerate()
                .map(|(i, article)| Segment {
                    id: if i < 3 {
                        article.message_id.clone()
                    } else {
                        String::new()
                    },
                    size: u32::try_from((8192 - i * 2000).min(2000)).unwrap(),
                    number: None,
                    fallbacks: vec![],
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        },
        proof: None,
    });
    let server = LoopbackServer::start(a.into_iter().chain(b.into_iter().take(3)))
        .await
        .unwrap();
    for matching in [false, true] {
        let mut hint = meta.clone();
        if !matching && let FileMeta::Nzb(file) = &mut hint {
            file.segments.items[0].id = "unrelated@loopback".into();
        }
        let reader = metadata();
        let result = infinidysk_queue::repair::execute(
            &client(&server),
            nzb.clone(),
            Arc::new(reader),
            infinidysk_par2::read(INDEX).set_id.unwrap(),
            limits(),
            false,
            infinidysk_queue::repair::Context {
                metadata: Some(Arc::new(hint)),
                ..infinidysk_queue::repair::Context::default()
            },
            &CancellationToken::new(),
        )
        .await;
        if matching {
            let result = result.expect("trusted trailing boundaries allow reconstruction");
            assert_eq!(result.patches.len(), 3);
            assert_eq!(
                result
                    .patches
                    .iter()
                    .filter(|(patch, _)| patch.source.message_id.is_none())
                    .count(),
                2
            );
            assert!(result.patches.iter().all(|(patch, bytes)| {
                bytes.as_slice()
                    == &data(8192)[usize::try_from(patch.source.range.start).unwrap()
                        ..usize::try_from(patch.source.range.end).unwrap()]
            }));
        } else {
            assert!(
                result.is_err(),
                "unrelated metadata cannot supply missing boundaries"
            );
        }
    }
}

#[tokio::test]
async fn trusted_stored_ranges_allow_adjacent_or_entirely_missing_source_parts() {
    use infinidysk_core::{FileMeta, NzbFile, Par2Proof, Segment, Segments};
    for whole_file in [false, true] {
        let a_part_size = if whole_file { 7000 } else { 4000 };
        let a = post("stored-a", "a.bin", &data(100_000), a_part_size);
        let b = post("stored-b", "b.bin", &data(8192), 3000);
        let reader = Arc::new(metadata());
        let set_id = reader.sets()[0];
        let set = reader.repair_set(set_id).unwrap();
        let (articles, length, part_size) = if whole_file {
            (&b, 8192, 3000)
        } else {
            (&a, 100_000, 4000)
        };
        let source = &set
            .sources()
            .iter()
            .find(|s| s.file.length == length)
            .unwrap()
            .file;
        let meta = FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: articles
                    .iter()
                    .enumerate()
                    .map(|(i, article)| Segment {
                        id: article.message_id.clone(),
                        size: u32::try_from((length - i as u64 * part_size).min(part_size))
                            .unwrap(),
                        number: None,
                        fallbacks: vec![],
                    })
                    .collect(),
                sizes_trusted: true,
                ..Segments::default()
            },
            proof: Some(Par2Proof {
                set_id: Some(set_id),
                file_length: source.length,
                slice_size: u32::try_from(set.slice_size()).unwrap(),
                slice_md5: source.slices.iter().map(|s| s.md5).collect(),
                slice_crc32: source.slices.iter().map(|s| s.crc32).collect(),
                file_id: source.id,
                file_md5: source.hash,
                md5_16k: source.hash_16k,
            }),
        });
        let nzb = Arc::new(document(&[("one", &a), ("two", &b)]));
        let server = LoopbackServer::start(if whole_file {
            a
        } else {
            a.into_iter().skip(2).chain(b).collect()
        })
        .await
        .unwrap();
        for variant in 0..6 {
            let mut hint = meta.clone();
            if let FileMeta::Nzb(file) = &mut hint {
                match variant {
                    0 => file.segments.sizes_trusted = false,
                    1 => file.proof.as_mut().unwrap().file_id[0] ^= 1,
                    2 => file.segments.items[0].id = "unrelated@loopback".to_owned(),
                    4 => {
                        file.proof = None;
                        if !whole_file {
                            file.segments.items.truncate(3);
                        }
                    }
                    5 if !whole_file => {
                        file.segments.items[2].size += 1;
                        file.segments.items[3].size -= 1;
                    }
                    5 => file.proof.as_mut().unwrap().file_md5[0] ^= 1,
                    _ => {}
                }
            }
            let result = infinidysk_queue::repair::execute(
                &client(&server),
                nzb.clone(),
                reader.clone(),
                set_id,
                limits(),
                false,
                infinidysk_queue::repair::Context {
                    metadata: Some(Arc::new(hint)),
                    ..infinidysk_queue::repair::Context::default()
                },
                &CancellationToken::new(),
            )
            .await;
            let supported = variant == 3 || (variant == 4 && !whole_file);
            if !supported {
                assert!(
                    matches!(result, Err(Error::Unavailable(_) | Error::Changed(_))),
                    "untrusted sizes, mismatching proofs and unrelated article IDs must not supply missing boundaries"
                );
                continue;
            }
            let result =
                result.expect("trusted identities/ranges allow reconstruction without guessing");
            assert_eq!(result.verified_bytes, 108_192);
            assert_eq!(result.patches.len(), 3);
            for (patch, bytes) in result.patches {
                assert_eq!(
                    bytes,
                    data(usize::try_from(length).unwrap())[usize::try_from(patch.source.range.start)
                        .unwrap()
                        ..usize::try_from(patch.source.range.end).unwrap()]
                );
            }
        }
    }
}

#[tokio::test]
async fn duplicate_article_ownership_is_rejected_before_fetching() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let nzb = document(&[("one", &a), ("two", &a)]);
    let server = LoopbackServer::start(a).await.unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    assert!(matches!(
        resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Ambiguous(_))
    ));
    assert_eq!(server.body_commands(), 0);
}

#[tokio::test]
async fn distinct_postings_of_the_same_content_are_ambiguous() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let copy = post("copy", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let nzb = document(&[("one", &a), ("two", &copy), ("other", &b)]);
    let server = LoopbackServer::start(a.into_iter().chain(copy).chain(b))
        .await
        .unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    assert!(matches!(
        resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Ambiguous(_))
    ));
}

#[tokio::test]
async fn a_fully_verified_posting_wins_over_a_prefix_only_match() {
    let mut altered = data(100_000);
    altered[90_000] ^= 0xff;
    for real_first in [false, true] {
        let a = post("a", "obfuscated", &data(100_000), 7000);
        let fake = post("fake", "obfuscated", &altered, 7000);
        let b = post("b", "obfuscated", &data(8192), 3000);
        let files: [(&str, &[Article]); 3] = if real_first {
            [("one", &a), ("fake", &fake), ("other", &b)]
        } else {
            [("fake", &fake), ("one", &a), ("other", &b)]
        };
        let nzb = document(&files);
        let server = LoopbackServer::start(a.iter().chain(&fake).chain(&b).cloned())
            .await
            .unwrap();
        let reader = metadata();
        let set = reader
            .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
            .unwrap();
        let resolved = resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new(),
        )
        .await;
        assert!(resolved.is_ok(), "real first: {real_first}");
    }
}

#[tokio::test]
async fn source_resolution_honors_all_work_limits() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let nzb = document(&[("one", &a), ("two", &b)]);
    let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    for limit in [
        Limits {
            requests: 0,
            ..limits()
        },
        Limits {
            decoded_bytes: 0,
            ..limits()
        },
        Limits {
            memory_bytes: 0,
            ..limits()
        },
        Limits {
            comparisons: 0,
            ..limits()
        },
    ] {
        assert!(matches!(
            resolve(
                &client(&server),
                &nzb,
                &set,
                limit,
                &CancellationToken::new()
            )
            .await,
            Err(Error::Limit(_) | Error::Memory { .. })
        ));
    }
}

#[tokio::test]
async fn memory_limits_report_the_required_and_available_bytes() {
    let a = post("memory-a", "a.bin", &data(100_000), 7000);
    let nzb = document(&[("one", &a)]);
    let server = LoopbackServer::start(a).await.unwrap();
    assert!(matches!(
        infinidysk_queue::repair::discover(
            &client(&server),
            &nzb,
            Limits {
                memory_bytes: 128,
                ..limits()
            },
            &CancellationToken::new()
        )
        .await,
        Err(Error::Memory { available: 128, .. })
    ));
    let reader = metadata();
    let set = reader.repair_set(reader.sets()[0]).unwrap();
    let error = resolve(
        &client(&server),
        &nzb,
        &set,
        Limits {
            memory_bytes: 1,
            ..limits()
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("available") && error.contains("bytes"),
        "{error}"
    );
    assert_eq!(server.body_commands(), 0);
}

#[tokio::test]
async fn discovery_feed_memory_refusal_reports_required_and_available_bytes() {
    let index = post("mem-index", "set.par2", INDEX, 7000);
    let nzb = document(&[("set.par2", &index)]);
    let server = LoopbackServer::start(index).await.unwrap();
    // Covers the article scratch and file-name list, but leaves less than `INDEX.len()`
    // so `feed` itself fails inside the PAR2 reader with exact byte counts.
    let error = infinidysk_queue::repair::discover(
        &client(&server),
        &nzb,
        Limits {
            memory_bytes: infinidysk_nntp::MAX_DECODED_LEN + 256,
            ..limits()
        },
        &CancellationToken::new(),
    )
    .await
    .err();
    assert!(
        matches!(error, Some(Error::Memory { required, available }) if required > available),
        "{error:?}"
    );
    assert_eq!(server.body_commands(), 1);
}

#[tokio::test]
async fn provider_failures_are_not_misreported_as_missing_content() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let nzb = document(&[("one", &a)]);
    let server = LoopbackServer::start_limited(a, 0).await.unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    assert!(matches!(
        resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Source(_))
    ));
}

#[tokio::test]
async fn resolved_article_spans_reconstruct_missing_bytes_from_real_parity() {
    use infinidysk_core::{
        BlobId, ByteRange, JobId, PatchId, blob,
        repair::{Patch, Source as Posted},
    };
    use infinidysk_db::{Db, QueueEntry, repair::Owner};
    use infinidysk_nntp::patch::Store;
    use sha2::{Digest as _, Sha256};

    let a = post("a", "obfuscated", &data(100_000), 7000);
    let b = post("b", "obfuscated", &data(8192), 3000);
    let xml = document_xml(&[("one", &a), ("two", &b)]);
    let nzb = nzb::parse(xml.as_bytes()).unwrap();
    let root = std::env::temp_dir().join(format!("infinidysk-published-{}", JobId::new()));
    std::fs::create_dir(&root).unwrap();
    let _cleanup = Cleanup(root.clone());
    let url = format!("sqlite:{}", root.join("data.sqlite").display());
    let db = Db::connect(&url).await.unwrap();
    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "input.nzb".into(),
        job_name: "input".into(),
        category: String::new(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: xml.len() as u64,
        total_bytes: 108_192,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&job, &blob::encode_nzb(xml.as_bytes()).unwrap())
        .await
        .unwrap();
    let original = db
        .repair_source(Owner::Queue(job.id))
        .await
        .unwrap()
        .unwrap();
    let server = LoopbackServer::start(
        a.into_iter()
            .enumerate()
            .filter_map(|(i, article)| (i != 3).then_some(article))
            .chain(b),
    )
    .await
    .unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    let resolved = resolve(
        &client(&server),
        &nzb,
        &set,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut missing = Vec::new();
    let mut available = Vec::new();
    for index in 0..set.inputs().unwrap().len() {
        let (source, _) = set.source(index).unwrap();
        let layout = resolved
            .iter()
            .find(|layout| layout.source() == source)
            .unwrap();
        let source_bytes = data(usize::try_from(set.sources()[source].file.length).unwrap());
        let mut bytes = Vec::new();
        let mut lost = false;
        for (article, range) in layout.spans(&set, index).unwrap() {
            let article = &layout.articles()[article];
            lost |= article.damage.is_some();
            let offset = usize::try_from(article.range.start).unwrap();
            bytes.extend_from_slice(&source_bytes[offset + range.start..offset + range.end]);
        }
        if lost {
            missing.push(index);
        } else {
            available.push((index, bytes));
        }
    }
    assert_eq!(missing.len(), 2);
    let mut repair = infinidysk_par2::Repair::new(
        set.slice_size(),
        set.inputs().unwrap(),
        &missing,
        set.recovery(),
        2_000_000,
        || false,
    )
    .unwrap();
    for (index, bytes) in available {
        repair.feed(index, &bytes, || false).unwrap();
    }
    let recovered = repair.finish(|| false).unwrap();
    for recovered in &recovered {
        let (_, range) = set.source(recovered.index).unwrap();
        assert_eq!(
            recovered.data,
            data(usize::try_from(range.end).unwrap())[usize::try_from(range.start).unwrap()..]
        );
    }
    let layout = resolved.iter().find(|layout| layout.file() == 0).unwrap();
    let article = &layout.articles()[3];
    let mut payload = Vec::new();
    for recovered in &recovered {
        let (_, range) = set.source(recovered.index).unwrap();
        let start = article.range.start.max(range.start);
        let end = article.range.end.min(range.end);
        if start < end {
            payload.extend_from_slice(
                &recovered.data[usize::try_from(start - range.start).unwrap()
                    ..usize::try_from(end - range.start).unwrap()],
            );
        }
    }
    assert_eq!(payload.len(), 7000);
    let protected = &set.sources()[layout.source()].file;
    let mut repaired = data(100_000);
    repaired[21_000..28_000].copy_from_slice(&payload);
    let mut verifier = infinidysk_par2::Verifier::new(
        protected.length,
        protected.hash,
        set.slice_size() as u64,
        &protected.slices,
    )
    .unwrap();
    verifier.push(&repaired, || false).unwrap();
    verifier.finish(|| false).unwrap();
    let patch = Patch {
        id: PatchId::new(),
        source: Posted {
            set: layout.set_id(),
            file: layout.file_id(),
            range: ByteRange {
                start: article.range.start,
                end: article.range.end,
            },
            file_length: protected.length,
            message_id: article.id.clone(),
            part: Some(4),
            total: Some(15),
        },
        sha256: Sha256::digest(&payload).into(),
    };
    let store = Store::open(&root.join("repairs"), 1_000_000).unwrap();
    let durable = store.write(&patch, &payload, || false).unwrap();
    let id = article.id.as_deref().unwrap();
    assert!(
        db.article_patch(&original, id).await.unwrap().is_none(),
        "durable file alone is invisible"
    );
    assert!(
        db.publish_patches(durable, &original, std::slice::from_ref(&patch))
            .await
            .unwrap()
    );
    drop(store);
    db.close().await;
    let db = Db::connect(&url).await.unwrap();
    let store = Store::open(&root.join("repairs"), 1_000_000).unwrap();
    let committed = db.article_patch(&original, id).await.unwrap().unwrap();
    assert_eq!(store.read(&committed).unwrap().data.as_ref(), payload);
    assert!(store.used_bytes().unwrap() < 10_000);
    drop(store);
    db.close().await;
    std::fs::remove_dir_all(root).unwrap();
}

async fn wait_for_body(server: &LoopbackServer) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.body_commands() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("source read started");
}

#[tokio::test]
async fn cancellation_stops_a_pending_source_read() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let nzb = document(&[("one", &a)]);
    let server = LoopbackServer::start_stalling(a, 0, Duration::from_secs(30))
        .await
        .unwrap();
    let client = client(&server);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let running = tokio::spawn(async move {
        let reader = metadata();
        let set = reader
            .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
            .unwrap();
        resolve(&client, &nzb, &set, limits(), &stop).await
    });
    wait_for_body(&server).await;
    cancel.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap(),
        Err(Error::Cancelled)
    ));
}

#[tokio::test]
async fn aborting_a_caller_stops_its_worker_without_cancelling_the_parent() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let nzb = document(&[("one", &a)]);
    let server = LoopbackServer::start_stalling(a, 0, Duration::from_secs(30))
        .await
        .unwrap();
    let client = client(&server);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let running = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            let reader = metadata();
            let set = reader
                .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
                .unwrap();
            resolve(&client, &nzb, &set, limits(), &stop).await
        })
    };
    wait_for_body(&server).await;
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    assert!(!cancel.is_cancelled());
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    // A source-less call proves admission reopened without waiting for transport draining.
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        resolve(&client, &nzb::Nzb::default(), &set, limits(), &cancel),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::Unavailable(_))));
    assert!(!cancel.is_cancelled());
}

fn replace_wire(article: &mut Article, from: &[u8], to: &[u8]) {
    let start = article
        .wire
        .windows(from.len())
        .position(|part| part == from)
        .expect("synthetic article has the header field");
    article
        .wire
        .splice(start..start + from.len(), to.iter().copied());
}

#[tokio::test]
async fn contradictory_yenc_evidence_does_not_create_a_layout() {
    for change in 0..4 {
        let mut a = post("a", "obfuscated", &data(100_000), 7000);
        let b = post("b", "obfuscated", &data(8192), 3000);
        let nzb = document(&[("one", &a), ("two", &b)]);
        match change {
            0 => replace_wire(&mut a[1], b"size=100000 name=", b"size=100001 name="),
            1 => replace_wire(&mut a[1], b"part=2 total=", b"part=3 total="),
            2 => replace_wire(&mut a[1], b"begin=7001 end=14000", b"begin=7002 end=14001"),
            _ => replace_wire(&mut a[0], b"total=15 ", b"total=4294967295 "),
        }
        let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
        let reader = metadata();
        let set = reader
            .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
            .unwrap();
        assert!(matches!(
            resolve(
                &client(&server),
                &nzb,
                &set,
                limits(),
                &CancellationToken::new()
            )
            .await,
            Err(Error::Unavailable(_) | Error::Limit(_) | Error::Memory { .. })
        ));
    }
}

#[tokio::test]
async fn extreme_nzb_part_numbers_hit_metadata_limits_before_allocating_or_fetching() {
    let a = post("a", "obfuscated", &data(100_000), 7000);
    let mut nzb = document(&[("one", &a)]);
    nzb.files[0].segments[0].number = i64::MAX;
    let server = LoopbackServer::start(a).await.unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    assert!(matches!(
        resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new()
        )
        .await,
        Err(Error::Limit(_))
    ));
    assert_eq!(server.body_commands(), 0);
}

#[tokio::test]
async fn archive_sources_include_complete_posted_volumes_and_ciphertext_without_warming_cache() {
    // Independent index: par2 create -s512 -c1 -n1 sources.par2 over these unchanged fixtures.
    let volumes: [&[u8]; 3] = [
        include_bytes!("../../archive/tests/fixtures/Rar5.none.rar"),
        include_bytes!("../../archive/tests/fixtures/aes-5hp.rar"),
        include_bytes!("../../archive/tests/fixtures/7Zip.Copy.Aes.7z"),
    ];
    let posted: Vec<_> = volumes
        .iter()
        .enumerate()
        .map(|(i, bytes)| post(&format!("archive-{i}"), "obfuscated", bytes, 7000))
        .collect();
    let nzb = document(&[
        ("one", &posted[0]),
        ("two", &posted[1]),
        ("three", &posted[2]),
    ]);
    let server = LoopbackServer::start(posted.into_iter().flatten())
        .await
        .unwrap();
    let client = client(&server);
    let warmed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let inserts = Arc::clone(&warmed);
    client.set_sink(Box::new(move |_, workload, _, drained| {
        if workload == infinidysk_nntp::Workload::Queue
            || (drained && workload == infinidysk_nntp::Workload::Stream)
        {
            inserts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }));
    let index = include_bytes!("fixtures/source-volumes.par2");
    let mut reader = Reader::default();
    reader.push(index);
    let set = reader
        .repair_set(infinidysk_par2::read(index).set_id.unwrap())
        .unwrap();
    let resolved = resolve(&client, &nzb, &set, limits(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resolved.len(), 3);
    for layout in resolved {
        let volume = volumes[layout.file()];
        assert_eq!(layout.articles().first().unwrap().range.start, 0);
        assert_eq!(
            layout.articles().last().unwrap().range.end,
            volume.len() as u64
        );
        for index in set.sources()[layout.source()].slices.clone() {
            let mut bytes = Vec::new();
            for (article, range) in layout.spans(&set, index).unwrap() {
                let offset = usize::try_from(layout.articles()[article].range.start).unwrap();
                bytes.extend_from_slice(&volume[offset + range.start..offset + range.end]);
            }
            assert!(
                set.inputs().unwrap()[index]
                    .checksum
                    .matches(set.slice_size() as u64, &bytes)
            );
        }
    }
    let verified = infinidysk_queue::repair::execute(
        &client,
        Arc::new(nzb),
        Arc::new(reader),
        infinidysk_par2::read(index).set_id.unwrap(),
        limits(),
        true,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        verified.verified_bytes,
        volumes
            .iter()
            .map(|volume| volume.len() as u64)
            .sum::<u64>()
    );
    assert_eq!(warmed.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
async fn rejected_candidates_release_temporary_layout_memory() {
    let mut posted: Vec<_> = (0..8)
        .map(|i| post(&format!("noise-{i}"), "noise", &[7; 32], 32))
        .collect();
    posted.push(post("a", "obfuscated", &data(100_000), 7000));
    posted.push(post("b", "obfuscated", &data(8192), 3000));
    let entries: Vec<_> = posted
        .iter()
        .map(|articles| ("obfuscated", articles.as_slice()))
        .collect();
    let mut nzb = document(&entries);
    for file in &mut nzb.files[..8] {
        file.segments[0].number = 25_000;
    }
    let server = LoopbackServer::start(posted.into_iter().flatten())
        .await
        .unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    let limit = Limits {
        memory_bytes: 40_000_000,
        ..limits()
    };
    let resolved = resolve(
        &client(&server),
        &nzb,
        &set,
        limit,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(resolved.len(), 2);
}

/// Minimal PAR2 GF(2^16) encoder for generating multi-volume 8-slice test fixtures without
/// calling an external `par2` binary.
fn build_par2_fixture(
    name: &str,
    slice_size: usize,
    blocks: &[Vec<u8>],
    repeat: usize,
    exponents: &[u32],
) -> (Vec<u8>, infinidysk_par2::Id, Vec<u8>, Vec<Vec<u8>>) {
    assert_eq!(blocks[0].len() * repeat, slice_size);
    let mut set = build_set(&[(name, blocks.to_vec())], repeat, exponents);
    (set.files.remove(0), set.id, set.index, set.recovery)
}

/// One PAR2 recovery set over several files, encoded as the specification orders it:
/// Main lists the file IDs in ascending order and input slices follow that order.
struct Set {
    /// File bytes, in the order given.
    files: Vec<Vec<u8>>,
    id: infinidysk_par2::Id,
    /// Main, then each file's description and slice checksums.
    index: Vec<u8>,
    /// One recovery packet per exponent.
    recovery: Vec<Vec<u8>>,
}

/// Each slice repeats one block `repeat` times, so recovery rows stay cheap to compute.
fn build_set(files: &[(&str, Vec<Vec<u8>>)], repeat: usize, exponents: &[u32]) -> Set {
    use md5::Digest as _;

    // GF(2^16) with PAR2 polynomial 0x1100B.
    let mut exp = vec![0u16; 65_535];
    let mut log = vec![0u16; 65_536];
    let mut v = 1u32;
    for (i, slot) in exp.iter_mut().enumerate() {
        *slot = u16::try_from(v).expect("field value fits u16");
        log[usize::from(*slot)] = u16::try_from(i).expect("log fits u16");
        v <<= 1;
        if (v & 0x10000) != 0 {
            v ^= 0x1100B;
        }
    }
    let mul = |a: u16, b: u16| -> u16 {
        if a == 0 || b == 0 {
            0
        } else {
            exp[(usize::from(log[usize::from(a)]) + usize::from(log[usize::from(b)])) % 65_535]
        }
    };
    let pow = |base: u16, e: u32| -> u16 {
        exp[(usize::from(log[usize::from(base)]) * usize::try_from(e).expect("fits usize"))
            % 65_535]
    };
    let block_len = files[0].1[0].len();
    let slice_size = block_len * repeat;
    let inputs = files.iter().map(|(_, blocks)| blocks.len()).sum();
    let constants: Vec<u16> = (1usize..65_535)
        .filter(|&k| k % 3 != 0 && k % 5 != 0 && k % 17 != 0 && k % 257 != 0)
        .take(inputs)
        .map(|k| exp[k])
        .collect();

    let mut bytes = Vec::new();
    let mut ids = Vec::new();
    let mut packets = Vec::new();
    for (name, blocks) in files {
        let mut file_bytes = Vec::with_capacity(blocks.len() * slice_size);
        let mut ifsc_body = Vec::new();
        for block in blocks {
            assert_eq!(block.len(), block_len);
            let start = file_bytes.len();
            for _ in 0..repeat {
                file_bytes.extend_from_slice(block);
            }
            let slice = infinidysk_par2::Slice::checksum(slice_size as u64, &file_bytes[start..])
                .expect("slice matches slice_size");
            ifsc_body.extend_from_slice(&slice.md5);
            ifsc_body.extend_from_slice(&slice.crc32.to_le_bytes());
        }
        let hash_16k = infinidysk_par2::hash_16k(&file_bytes);
        let file_md5: [u8; 16] = md5::Md5::digest(&file_bytes).into();
        let length = file_bytes.len() as u64;
        let file_id: infinidysk_par2::Id = md5::Md5::digest(
            [hash_16k.as_slice(), &length.to_le_bytes(), name.as_bytes()].concat(),
        )
        .into();
        let desc_body = [
            file_id.as_slice(),
            &file_md5,
            &hash_16k,
            &length.to_le_bytes(),
            name.as_bytes(),
        ]
        .concat();
        packets.push((desc_body, [file_id.as_slice(), &ifsc_body].concat()));
        ids.push(file_id);
        bytes.push(file_bytes);
    }
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_key(|&i| ids[i]);

    let mut main_body = [
        (slice_size as u64).to_le_bytes().as_slice(),
        &u32::try_from(files.len()).expect("few files").to_le_bytes(),
    ]
    .concat();
    for &i in &order {
        main_body.extend_from_slice(&ids[i]);
    }
    let set_id: infinidysk_par2::Id = md5::Md5::digest(&main_body).into();

    let wrap = |kind: &[u8; 16], body: &[u8]| -> Vec<u8> {
        let mut rest = [set_id.as_slice(), kind, body].concat();
        rest.resize(rest.len().next_multiple_of(4), 0);
        [
            b"PAR2\0PKT".as_slice(),
            &(32 + rest.len() as u64).to_le_bytes(),
            &md5::Md5::digest(&rest),
            &rest,
        ]
        .concat()
    };

    let mut index = wrap(b"PAR 2.0\0Main\0\0\0\0", &main_body);
    for &i in &order {
        index.extend(wrap(b"PAR 2.0\0FileDesc", &packets[i].0));
        index.extend(wrap(b"PAR 2.0\0IFSC\0\0\0\0", &packets[i].1));
    }

    let recovery = exponents
        .iter()
        .map(|&exponent| {
            let mut row_block = vec![0u8; block_len];
            let blocks = order.iter().flat_map(|&i| &files[i].1);
            for (block, &constant) in blocks.zip(&constants) {
                let coeff = pow(constant, exponent);
                for (out, inp) in row_block
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(block.as_chunks::<2>().0)
                {
                    let word = u16::from_le_bytes(*inp);
                    let prod = mul(word, coeff).to_le_bytes();
                    out[0] ^= prod[0];
                    out[1] ^= prod[1];
                }
            }
            let mut body = Vec::with_capacity(4 + slice_size);
            body.extend_from_slice(&exponent.to_le_bytes());
            for _ in 0..repeat {
                body.extend_from_slice(&row_block);
            }
            wrap(b"PAR 2.0\0RecvSlic", &body)
        })
        .collect();
    Set {
        files: bytes,
        id: set_id,
        index,
        recovery,
    }
}

/// Two gaps of the same size can damage a different number of slices.
#[tokio::test]
async fn equal_gaps_need_different_slices_and_source_work() {
    const BOUNDS: [usize; 7] = [0, 16_384, 16_512, 16_768, 17_024, 17_408, 20_480];
    let blocks = data(20_480).chunks(512).map(<[u8]>::to_vec).collect();
    let set = build_set(&[("placed.bin", blocks)], 1, &[0, 1]);
    let original = &set.files[0];
    let articles: Vec<_> = BOUNDS
        .windows(2)
        .enumerate()
        .map(|(i, at)| {
            infinidysk_testkit::placed(
                &format!("gap-{i}@test"),
                i + 1,
                BOUNDS.len() - 1,
                original.len(),
                at[0],
                &original[at[0]..at[1]],
            )
        })
        .collect();
    // Each pass processes `work` decoded bytes: every article an intact slice overlaps.
    for (gap, slices, rows, work, bodies) in [
        (2, 1, 1, 20_096, 15),
        (3, 2, 1, 0, 8),
        (3, 2, 2, 19_456, 12),
    ] {
        let served = articles.iter().enumerate().filter(|&(i, _)| i != gap);
        let server = LoopbackServer::start(served.map(|(_, article)| article.clone()))
            .await
            .unwrap();
        let mut reader = Reader::default();
        reader.push(&set.index);
        // A repeated row adds nothing.
        reader.push(&set.recovery[0]);
        reader.push(&set.recovery[0]);
        if rows == 2 {
            reader.push(&set.recovery[1]);
        }
        let (sender, phases) = mpsc::sync_channel(5);
        let progress = infinidysk_queue::repair::Progress::with_observer(move |step| {
            let entered = step.estimated_remaining_source_bytes();
            sender
                .try_send((entered, step))
                .expect("each phase starts once");
        });
        let context = infinidysk_queue::repair::Context {
            progress: Some(Arc::new(progress)),
            ..infinidysk_queue::repair::Context::default()
        };
        let result = infinidysk_queue::repair::execute(
            &client(&server),
            Arc::new(document(&[("placed.bin", &articles)])),
            Arc::new(reader),
            set.id,
            // One article at a time, so read-ahead cannot change the request count.
            Limits {
                decoded_bytes: 2 * infinidysk_nntp::MAX_DECODED_LEN as u64 - 1,
                ..limits()
            },
            false,
            context,
            &CancellationToken::new(),
        )
        .await;
        // Phase, completed units, affected slices, then the estimate on entry and at the end.
        let mut expected = vec![
            (Phase::Sources, 1, None, None, None),
            (Phase::Slices, 40, None, None, None),
            (Phase::Recovery, rows, Some(slices), None, None),
        ];
        if rows == slices {
            let (_, bytes) = result
                .expect("enough independent rows")
                .patches
                .into_iter()
                .find(|(patch, _)| patch.source.range.start == BOUNDS[gap] as u64)
                .expect("the gap is rebuilt");
            assert_eq!(bytes, &original[BOUNDS[gap]..BOUNDS[gap + 1]]);
            let known = Some(slices);
            expected.extend([
                (
                    Phase::Reconstruction,
                    40 - slices,
                    known,
                    Some(2 * work),
                    Some(work),
                ),
                (Phase::Verification, 1, known, Some(work), Some(0)),
            ]);
        } else {
            let error = result.err();
            assert!(
                matches!(
                    error,
                    Some(Error::Content(infinidysk_par2::Error::InsufficientRecovery))
                ),
                "{error:?}"
            );
        }
        let seen: Vec<_> = phases
            .try_iter()
            .map(|(entered, step)| {
                (
                    step.phase(),
                    step.completed(),
                    step.affected_slices(),
                    entered,
                    step.estimated_remaining_source_bytes(),
                )
            })
            .collect();
        assert_eq!(seen, expected);
        assert_eq!(server.body_commands(), bodies, "the estimate reads nothing");
    }
}

/// PR 2 acceptance: realistic multi-volume reconstruction of 8 missing 8 MiB slices
/// (64 MiB of recovery parity across 4 `.vol` files, 700 KiB articles crossing slice
/// boundaries) succeeds inside the 256 MB budget and never re-probes non-PAR2 files.
#[tokio::test]
async fn multi_volume_eight_slice_reconstruction_fits_within_256_mb_and_skips_non_par2_files() {
    const BLOCK: usize = 65_536;
    const REPEAT: usize = 128; // 8 MiB slices (8,388,608 bytes)
    const SLICE: usize = BLOCK * REPEAT;
    const ARTICLE: usize = 716_800; // 700 KiB standard Usenet article

    let blocks: Vec<Vec<u8>> = (0..9usize)
        .map(|s| {
            (0..BLOCK)
                .map(|i| (i * (s * 2 + 17) + s * 31 + 5).to_le_bytes()[0])
                .collect()
        })
        .collect();
    let (original, set_id, index_bytes, rec_packets) = build_par2_fixture(
        "video.bin",
        SLICE,
        &blocks,
        REPEAT,
        &(0..8).collect::<Vec<_>>(),
    );

    let source_articles = post("mv-src", "video.bin", &original, ARTICLE);
    let index_articles = post("mv-idx", "release.par2", &index_bytes, ARTICLE);
    let nfo_articles = post("mv-nfo", "release.nfo", b"release info text", 17);
    let nfo_id = nfo_articles[0].message_id.clone();

    // 4 `.vol` files holding 2 recovery slices (16 MiB) each plus repeated metadata.
    let mut vol_articles = Vec::new();
    for (v, pair) in rec_packets.chunks(2).enumerate() {
        let mut vol_bytes = Vec::with_capacity(pair[0].len() + pair[1].len() + index_bytes.len());
        vol_bytes.extend_from_slice(&pair[0]);
        vol_bytes.extend_from_slice(&pair[1]);
        vol_bytes.extend_from_slice(&index_bytes);
        vol_articles.push((
            format!("release.vol{:02}+02.par2", v * 2),
            post(
                &format!("mv-vol-{v}"),
                &format!("release.vol{:02}+02.par2", v * 2),
                &vol_bytes,
                ARTICLE,
            ),
        ));
    }

    // Drop one interior article inside each of slices 1..=8 (8 missing slices total).
    let missing_indices: std::collections::HashSet<usize> = (1..=8usize)
        .map(|s| (s * SLICE + SLICE / 2) / ARTICLE)
        .collect();
    assert_eq!(missing_indices.len(), 8);

    let mut nzb_entries: Vec<(&str, &[infinidysk_testkit::Article])> = vec![
        ("video.bin", &source_articles),
        ("release.nfo", &nfo_articles),
        ("release.par2", &index_articles),
    ];
    for (name, articles) in &vol_articles {
        nzb_entries.push((name.as_str(), articles.as_slice()));
    }
    let nzb = Arc::new(document(&nzb_entries));

    let served = source_articles
        .iter()
        .enumerate()
        .filter(|(i, _)| !missing_indices.contains(i))
        .map(|(_, a)| a.clone())
        .chain(nfo_articles.clone())
        .chain(index_articles.clone())
        .chain(vol_articles.iter().flat_map(|(_, a)| a.iter().cloned()));
    let server = LoopbackServer::start(served).await.unwrap();
    let nntp = client(&server);

    // Budget matching the 256 MB worker cap minus NZB/worker overhead (~240 MB).
    let budget_limits = Limits {
        requests: 10_000,
        decoded_bytes: 10_000_000_000,
        memory_bytes: 240_000_000,
        comparisons: 10_000_000,
        retained_bytes: 4_000_000_000,
    };
    let (reader, parity, remaining, _) = infinidysk_queue::repair::discover_with_parity(
        &nntp,
        &nzb,
        budget_limits,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .expect("discovery succeeds within 256 MB");
    let nfo_after_discovery = server.body_counts().get(&nfo_id).copied().unwrap_or(0);
    assert_eq!(nfo_after_discovery, 1, "discovery classifies the .nfo once");

    let context = infinidysk_queue::repair::Context {
        parity: Some(Arc::new(parity)),
        ..infinidysk_queue::repair::Context::default()
    };
    let result = infinidysk_queue::repair::execute(
        &nntp,
        nzb,
        Arc::new(reader),
        set_id,
        remaining,
        false,
        context,
        &CancellationToken::new(),
    )
    .await
    .expect("8 missing 8 MiB slices reconstruct cleanly within 256 MB");

    // Non-PAR2 `.nfo` was never re-probed during supplemental recovery.
    assert_eq!(
        server.body_counts().get(&nfo_id).copied().unwrap_or(0),
        nfo_after_discovery + 1,
        "only source resolution inspects the .nfo; supplemental recovery skips it"
    );
    // Every missing article is reconstructed with exact original bytes.
    for &idx in &missing_indices {
        let id = source_articles[idx].message_id.as_str();
        let (_, bytes) = result
            .patches
            .iter()
            .find(|(patch, _)| patch.source.message_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing article {idx} was rebuilt"));
        let start = idx * ARTICLE;
        let end = (start + ARTICLE).min(original.len());
        assert_eq!(bytes.as_slice(), &original[start..end]);
    }
}

/// Cross-boundary articles overlapping multiple slices are accounted accurately in Pass 4,
/// and a budget that passes resolution and Pass 2 fails at the Pass 4 preflight gate before
/// fetching supplemental parity.
#[tokio::test]
async fn cross_boundary_pass4_peak_rebuilds_exact_bytes_and_fails_fast_below_budget() {
    let original = data(100_000);
    // 10,000-byte articles cross 4,096-byte slice boundaries: article 1 spans 10,000..20,000
    // (slices 2..=4 -> 3 missing slices), overlapping articles 0, 1, and 2 (30,000 B of patches
    // plus 3 * 1,024 B patch overhead + 10,000 B cached_article -> ~49 KB above MAX_DECODED_LEN,
    // which is above resolution's ~25 KB and Pass 2's ~18 KB).
    let a = post("xb-a", "a.bin", &original, 10_000);
    let b = post("xb-b", "b.bin", &data(8192), 3_000);
    let index = post("xb-index", "set.par2", INDEX, 7000);
    let volume = post(
        "xb-vol",
        "set.vol0+3.par2",
        include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"),
        7000,
    );
    let a0_id = a[0].message_id.clone();
    let vol0_id = volume[0].message_id.clone();
    let vol1_id = volume[1].message_id.clone();
    let missing_id = a[1].message_id.clone();
    let nzb = Arc::new(document(&[
        ("a.bin", &a),
        ("b.bin", &b),
        ("set.par2", &index),
        ("set.vol0+3.par2", &volume),
    ]));
    let server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter(|&(i, _)| i != 1)
            .map(|(_, art)| art.clone())
            .chain(b)
            .chain(index)
            .chain(volume),
    )
    .await
    .unwrap();
    let nntp = client(&server);
    let set_id = infinidysk_par2::read(INDEX).set_id.unwrap();
    // Seed only the index so Pass 3 MUST invoke supplemental recovery (zero buffered rows).
    let mut index_only = Reader::default();
    index_only.push(INDEX);
    index_only.end_volume();
    assert!(index_only.repair_set(set_id).unwrap().recovery().is_empty());
    let reader = Arc::new(index_only);

    // Budget passes resolution (~25 KB above MAX_DECODED_LEN) and Pass 2 (~18 KB), then fails
    // specifically at Pass 4's preflight gate (`pass4_min > MAX_DECODED_LEN + 40 KB`) before
    // `read_recovery` fetches supplemental parity.
    let tight = Limits {
        memory_bytes: infinidysk_nntp::MAX_DECODED_LEN + 38_000,
        ..limits()
    };
    let err = infinidysk_queue::repair::execute(
        &nntp,
        Arc::clone(&nzb),
        Arc::clone(&reader),
        set_id,
        tight,
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .err();
    assert!(
        matches!(
            err,
            Some(Error::Memory { required, available })
                if required > available && required > infinidysk_nntp::MAX_DECODED_LEN + 30_000
        ),
        "expected Pass 4 preflight Memory error (`pass4_min`), got {err:?}"
    );
    assert!(
        server.body_counts().get(&a0_id).copied().unwrap_or(0) >= 1,
        "resolution and Pass 2 must have run before hitting the Pass 4 preflight gate"
    );
    // Resolution probes `vol[0]` once to check file length; `read_recovery` must never run.
    assert_eq!(
        server.body_counts().get(&vol0_id).copied().unwrap_or(0),
        1,
        "only source resolution should have probed the volume's first article"
    );
    assert_eq!(
        server.body_counts().get(&vol1_id).copied().unwrap_or(0),
        0,
        "Pass 4 peak check refuses before reading supplemental parity"
    );

    // With full budget, supplemental recovery reads the volume and rebuilds exact bytes.
    let result = infinidysk_queue::repair::execute(
        &nntp,
        nzb,
        reader,
        set_id,
        Limits {
            requests: 1_000,
            ..limits()
        },
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        server.body_counts().get(&vol1_id).copied().unwrap_or(0) >= 1,
        "wider control must read supplemental parity when the reader holds no buffered rows"
    );
    let (_, rebuilt) = result
        .patches
        .iter()
        .find(|(patch, _)| patch.source.message_id.as_deref() == Some(missing_id.as_str()))
        .expect("cross-boundary missing article rebuilt");
    assert_eq!(rebuilt.as_slice(), &original[10_000..20_000]);
}

/// Large advertised yEnc `total` part counts during batched resolution fit inside
/// `admit_reads` headroom without exhausting memory, even on a budget that would allow a
/// second concurrent body reservation without headroom.
#[tokio::test]
async fn batched_resolution_handles_large_advertised_part_totals() {
    let original = data(100_000);
    let a = post("total-a", "a.bin", &original, 7000);
    let b = post("total-b", "b.bin", &data(8192), 3000);
    // A noise posting whose yEnc header advertises 25,000 parts (~1.6 MB of `Slots` entries)
    // while the NZB lists only 2.
    let mut noise = post("total-noise", "noise.bin", &[0xaa; 64], 32);
    for art in &mut noise {
        let needle = b"total=2 ";
        let pos = art
            .wire
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("yEnc header has total=2");
        art.wire
            .splice(pos..pos + needle.len(), b"total=25000 ".iter().copied());
    }
    let nzb = document(&[("noise.bin", &noise), ("a.bin", &a), ("b.bin", &b)]);
    let server = LoopbackServer::start(noise.into_iter().chain(a).chain(b))
        .await
        .unwrap();
    let reader = metadata();
    let set = reader
        .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
        .unwrap();
    // 2 * MAX_DECODED_LEN + 500 KB: without `MAX_DECODED_LEN` headroom, `admit_reads` admits
    // `width = 2`, leaving < 500 KB and failing `Slots::grow(25_000)`. With headroom, `width = 1`
    // leaves > 33 MB and succeeds.
    let competing = Limits {
        memory_bytes: 2 * infinidysk_nntp::MAX_DECODED_LEN + 500_000,
        ..limits()
    };
    let resolved = resolve(
        &client(&server),
        &nzb,
        &set,
        competing,
        &CancellationToken::new(),
    )
    .await
    .expect("admit_reads headroom preserves room for Slots::grow(25_000)");
    assert_eq!(resolved.len(), 2);
}

/// Supplemental recovery rejects a conflicting recovery row even when discovery dropped
/// the original row under its recovery cap.
#[tokio::test]
async fn supplemental_recovery_rejects_conflicting_rows_against_discovery() {
    use md5::Digest as _;
    let original = data(100_000);
    let a = post("conf-a", "a.bin", &original, 7000);
    let b = post("conf-b", "b.bin", &data(8192), 3000);
    let index = post("conf-idx", "set.par2", INDEX, 7000);
    let volume_bytes = include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2");
    let vol_good = post("conf-vol0", "set.vol0+3.par2", volume_bytes, 7000);
    let mut bad_vol_bytes = volume_bytes.to_vec();
    // Flip a byte in the first recovery packet's payload and rehash its MD5.
    let rec_pos = bad_vol_bytes
        .windows(16)
        .position(|w| w == b"PAR 2.0\0RecvSlic")
        .unwrap()
        - 48;
    let rec_len = usize::try_from(u64::from_le_bytes(
        bad_vol_bytes[rec_pos + 8..rec_pos + 16].try_into().unwrap(),
    ))
    .unwrap();
    bad_vol_bytes[rec_pos + 68] ^= 0xff;
    let digest: [u8; 16] = md5::Md5::digest(&bad_vol_bytes[rec_pos + 32..rec_pos + rec_len]).into();
    bad_vol_bytes[rec_pos + 16..rec_pos + 32].copy_from_slice(&digest);
    let vol_bad = post("conf-vol1", "set.vol3+3.par2", &bad_vol_bytes, 7000);

    let nzb = Arc::new(document(&[
        ("a.bin", &a),
        ("b.bin", &b),
        ("set.par2", &index),
        ("set.vol0+3.par2", &vol_good),
        ("set.vol3+3.par2", &vol_bad),
    ]));
    // Remove 2 articles in different slices so supplemental recovery must read both volumes.
    let server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter(|&(i, _)| i != 1 && i != 4)
            .map(|(_, art)| art.clone())
            .chain(b)
            .chain(index)
            .chain(vol_good)
            .chain(vol_bad),
    )
    .await
    .unwrap();
    let nntp = client(&server);
    let set_id = infinidysk_par2::read(INDEX).set_id.unwrap();
    // Seed a Reader with discovery cap 0 that already saw `vol_good`'s row 0 and dropped it.
    let mut reader = Reader::with_recovery_limit(0);
    reader.push(INDEX);
    reader.end_volume();
    reader.push(volume_bytes);
    reader.end_volume();
    assert!(reader.repair_set(set_id).unwrap().recovery().is_empty());

    let err = infinidysk_queue::repair::execute(
        &nntp,
        nzb,
        Arc::new(reader),
        set_id,
        limits(),
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .err();
    assert!(
        matches!(
            err,
            Some(Error::Content(infinidysk_par2::Error::Invalid(
                "conflicting recovery slices"
            )))
        ),
        "{err:?}"
    );
}

/// An obfuscated recovery volume whose first article is 430 during discovery must not be
/// permanently excluded as non-PAR2: if the first article is available during reconstruction,
/// supplemental recovery still reads and uses it.
#[tokio::test]
async fn obfuscated_volume_with_missing_first_article_during_discovery_repairs_when_available() {
    let original = data(100_000);
    let a = post("obf-a", "a.bin", &original, 4_096);
    let b = post("obf-b", "b.bin", &data(8192), 4_096);
    let index = post("obf-idx", "set.par2", INDEX, 7000);
    // Split the recovery volume across 3 articles under a non-PAR2 filename so article 1
    // begins mid-packet (not `PAR2\0PKT`).
    let volume = post(
        "obf-vol",
        "opaque.bin",
        include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"),
        5_000,
    );
    assert!(volume.len() >= 2);
    let nzb = Arc::new(document(&[
        ("a.bin", &a),
        ("b.bin", &b),
        ("set.par2", &index),
        ("opaque.bin", &volume),
    ]));

    // During discovery, `opaque.bin` article 0 returns 430 while article 1 is served.
    let discovery_server =
        LoopbackServer::start(index.iter().cloned().chain(volume.iter().skip(1).cloned()))
            .await
            .unwrap();
    let (reader, parity, remaining, _) = infinidysk_queue::repair::discover_with_parity(
        &client(&discovery_server),
        &nzb,
        Limits {
            requests: 1_000,
            ..limits()
        },
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let set_id = infinidysk_par2::read(INDEX).set_id.unwrap();
    assert!(reader.repair_set(set_id).unwrap().recovery().is_empty());

    // During reconstruction, `opaque.bin` article 0 is available again and `a[1]` is missing.
    let missing_id = a[1].message_id.clone();
    let repair_server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter(|&(i, _)| i != 1)
            .map(|(_, art)| art.clone())
            .chain(b)
            .chain(index)
            .chain(volume),
    )
    .await
    .unwrap();
    let ctx = infinidysk_queue::repair::Context {
        parity: Some(Arc::new(parity)),
        ..infinidysk_queue::repair::Context::default()
    };
    let result = infinidysk_queue::repair::execute(
        &client(&repair_server),
        nzb,
        Arc::new(reader),
        set_id,
        remaining,
        false,
        ctx,
        &CancellationToken::new(),
    )
    .await
    .expect("uncertain obfuscated volume must remain eligible for supplemental recovery");
    let (_, rebuilt) = result
        .patches
        .iter()
        .find(|(patch, _)| patch.source.message_id.as_deref() == Some(missing_id.as_str()))
        .expect("missing article rebuilt from previously 430-headed obfuscated volume");
    assert_eq!(rebuilt.as_slice(), &original[4_096..8_192]);
}

/// Supplemental recovery tries known target-set volumes and unclassified candidates before
/// reading volumes already classified as belonging to an unrelated recovery set.
#[tokio::test]
async fn supplemental_recovery_avoids_unrelated_set_volumes_before_unknown_candidates() {
    let original = data(100_000);
    let a = post("ord-a", "a.bin", &original, 4_096);
    let b = post("ord-b", "b.bin", &data(8192), 4_096);
    let index = post("ord-idx", "set.par2", INDEX, 7000);
    // Unrelated set (`odd.par2` + `odd.vol5+3.par2`, only 1 segment — fewer than `mystery.dat`).
    let odd_idx = post(
        "ord-odd-idx",
        "odd.par2",
        include_bytes!("../../par2/tests/fixtures/odd.par2"),
        7000,
    );
    let odd_vol = post(
        "ord-odd-vol",
        "odd.vol5+3.par2",
        include_bytes!("../../par2/tests/fixtures/odd.vol5+3.par2"),
        1_100,
    );
    assert_eq!(odd_vol.len(), 2);
    let odd_vol0_id = odd_vol[0].message_id.clone();
    let odd_vol1_id = odd_vol[1].message_id.clone();
    // Target volume with 3 segments under an unclassified name whose article 0 is 430 at discovery.
    let mystery = post(
        "ord-mystery",
        "mystery.dat",
        include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2"),
        5_000,
    );
    assert!(mystery.len() > odd_vol.len());
    let nzb = Arc::new(document(&[
        ("a.bin", &a),
        ("b.bin", &b),
        ("set.par2", &index),
        ("odd.par2", &odd_idx),
        ("odd.vol5+3.par2", &odd_vol),
        ("mystery.dat", &mystery),
    ]));

    let discovery_server = LoopbackServer::start(
        index
            .iter()
            .cloned()
            .chain(odd_idx.iter().cloned())
            .chain(odd_vol.iter().cloned())
            .chain(mystery.iter().skip(1).cloned()),
    )
    .await
    .unwrap();
    let (reader, parity, remaining, _) = infinidysk_queue::repair::discover_with_parity(
        &client(&discovery_server),
        &nzb,
        Limits {
            requests: 1_000,
            ..limits()
        },
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let set_id = infinidysk_par2::read(INDEX).set_id.unwrap();

    // During reconstruction, both `odd.vol5+3.par2` and `mystery.dat` are served.
    let repair_server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter(|&(i, _)| i != 1)
            .map(|(_, art)| art.clone())
            .chain(b)
            .chain(index)
            .chain(odd_idx)
            .chain(odd_vol)
            .chain(mystery),
    )
    .await
    .unwrap();
    let ctx = infinidysk_queue::repair::Context {
        parity: Some(Arc::new(parity)),
        ..infinidysk_queue::repair::Context::default()
    };
    infinidysk_queue::repair::execute(
        &client(&repair_server),
        nzb,
        Arc::new(reader),
        set_id,
        remaining,
        false,
        ctx,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    // Resolution probes article 0 once to check `body.file_size`; `read_recovery` must not
    // touch `odd.vol5+3.par2` at all (`odd_vol[0] == 1` and `odd_vol[1] == 0`).
    assert_eq!(
        repair_server
            .body_counts()
            .get(&odd_vol0_id)
            .copied()
            .unwrap_or(0),
        1,
        "known unrelated-set volume must not be read by supplemental recovery"
    );
    assert_eq!(
        repair_server
            .body_counts()
            .get(&odd_vol1_id)
            .copied()
            .unwrap_or(0),
        0,
        "known unrelated-set volume must not be read while unknown candidates satisfy rank"
    );
}

/// When `end_volume` recovers a packet buffered after a truncated header and completes `rank`,
/// supplemental recovery stops immediately without requesting subsequent volumes.
#[tokio::test]
async fn supplemental_recovery_stops_when_end_volume_completes_rank() {
    use md5::Digest as _;

    let original = data(100_000);
    let a = post("ev-a", "a.bin", &original, 4_096);
    let b = post("ev-b", "b.bin", &data(8192), 4_096);
    let index = post("ev-idx", "set.par2", INDEX, 7000);
    let set_id = infinidysk_par2::read(INDEX).set_id.unwrap();
    let vol_bytes = include_bytes!("../../par2/tests/fixtures/set.vol0+3.par2");
    // Extract the first recovery packet from `set.vol0+3.par2`.
    let rec_pos = vol_bytes
        .windows(16)
        .position(|w| w == b"PAR 2.0\0RecvSlic")
        .unwrap()
        - 48;
    let rec_len = usize::try_from(u64::from_le_bytes(
        vol_bytes[rec_pos + 8..rec_pos + 16].try_into().unwrap(),
    ))
    .unwrap();
    let first_row = &vol_bytes[rec_pos..rec_pos + rec_len];

    // Prepend a truncated 5,000-byte Main packet header (only 200 bytes present) before
    // `first_row`. Because the outer Main header stays waiting during `push_retained`,
    // `first_row` is recovered ONLY when `end_volume` runs at the end of `vol1`.
    let mut main_pkt = Vec::with_capacity(64 + 5_000);
    main_pkt.extend_from_slice(b"PAR2\0PKT");
    main_pkt.extend_from_slice(&(64u64 + 5_000).to_le_bytes());
    main_pkt.extend_from_slice(&[0u8; 16]);
    main_pkt.extend_from_slice(&set_id);
    main_pkt.extend_from_slice(b"PAR 2.0\0Main\0\0\0\0");
    main_pkt.resize(64 + 5_000, 0);
    let digest: [u8; 16] = md5::Md5::digest(&main_pkt[32..]).into();
    main_pkt[16..32].copy_from_slice(&digest);
    let mut vol1_bytes = main_pkt[..200].to_vec();
    vol1_bytes.extend_from_slice(first_row);

    let vol1 = post("ev-vol1", "set.vol0+1.par2", &vol1_bytes, 10_000);
    let vol1_0_id = vol1[0].message_id.clone();
    let vol2 = post("ev-vol2", "set.vol1+2.par2", vol_bytes, 7_000);
    let vol2_0_id = vol2[0].message_id.clone();
    let vol2_1_id = vol2[1].message_id.clone();

    let nzb = Arc::new(document(&[
        ("a.bin", &a),
        ("b.bin", &b),
        ("set.par2", &index),
        ("set.vol0+1.par2", &vol1),
        ("set.vol1+2.par2", &vol2),
    ]));
    let server = LoopbackServer::start(
        a.iter()
            .enumerate()
            .filter(|&(i, _)| i != 1)
            .map(|(_, art)| art.clone())
            .chain(b)
            .chain(index)
            .chain(vol1)
            .chain(vol2),
    )
    .await
    .unwrap();
    // Seed only the index so Pass 3 must read `vol1` via supplemental recovery (0 buffered rows).
    let mut index_only = Reader::default();
    index_only.push(INDEX);
    index_only.end_volume();
    assert!(index_only.repair_set(set_id).unwrap().recovery().is_empty());
    let reader = Arc::new(index_only);
    infinidysk_queue::repair::execute(
        &client(&server),
        nzb,
        reader,
        set_id,
        Limits {
            requests: 1_000,
            ..limits()
        },
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    // Resolution probes `vol1[0]` once and `read_recovery` fetches it a second time.
    assert_eq!(
        server.body_counts().get(&vol1_0_id).copied().unwrap_or(0),
        2,
        "supplemental recovery must read vol1 when no recovery rows were preloaded"
    );
    // Resolution probes `vol2[0]` once to check file length; `read_recovery` must stop right
    // after `vol1`'s `end_volume` completes `rank` (`vol2[0] == 1` and `vol2[1] == 0`).
    assert_eq!(
        server.body_counts().get(&vol2_0_id).copied().unwrap_or(0),
        1,
        "supplemental recovery must stop once end_volume completes rank"
    );
    assert_eq!(
        server.body_counts().get(&vol2_1_id).copied().unwrap_or(0),
        0,
        "supplemental recovery must not fetch later articles of vol2"
    );
}

// Source reads stop once proven damage settles the repair (#2238). Seven files of 16 slices
// of 64 KiB form one set with nine recovery rows. Articles are 16 KiB, four per slice, so
// article `k` lies in slice `k / 4` and the first article proves the 16 KiB prefix.
const EARLY_SLICE: usize = 65_536;
const EARLY_ARTICLE: usize = 16_384;
const EARLY_SLICES: usize = 16;
const EARLY_FILES: usize = 7;
const EARLY_FILE_BYTES: u64 = (EARLY_SLICE * EARLY_SLICES) as u64;

struct Release {
    set: Set,
    posted: Vec<Vec<Article>>,
}

impl Release {
    fn new() -> Self {
        let block = 512;
        let files: Vec<(String, Vec<Vec<u8>>)> = (0..EARLY_FILES)
            .map(|f| {
                let blocks = (0..EARLY_SLICES)
                    .map(|s| {
                        (0..block)
                            .map(|i| {
                                (i * (f * 7 + s * 2 + 17) + f * 13 + s * 31 + 5).to_le_bytes()[0]
                            })
                            .collect()
                    })
                    .collect();
                (format!("part{}.bin", f + 1), blocks)
            })
            .collect();
        let named: Vec<(&str, Vec<Vec<u8>>)> = files
            .iter()
            .map(|(name, blocks)| (name.as_str(), blocks.clone()))
            .collect();
        let set = build_set(&named, EARLY_SLICE / block, &(0..9).collect::<Vec<_>>());
        let posted = set
            .files
            .iter()
            .zip(&files)
            .enumerate()
            .map(|(f, (bytes, (name, _)))| post(&format!("early{f}"), name, bytes, EARLY_ARTICLE))
            .collect();
        Self { set, posted }
    }

    fn reader(&self) -> Reader {
        let mut reader = Reader::default();
        reader.push(&self.set.index);
        for row in &self.set.recovery {
            reader.push(row);
        }
        reader
    }

    fn nzb(&self) -> nzb::Nzb {
        let files: Vec<(String, &[Article])> = self
            .posted
            .iter()
            .enumerate()
            .map(|(f, articles)| (format!("part{}.bin", f + 1), articles.as_slice()))
            .collect();
        let files: Vec<(&str, &[Article])> = files
            .iter()
            .map(|(name, articles)| (name.as_str(), *articles))
            .collect();
        document(&files)
    }

    /// Every posted article except `missing` (file, article) pairs.
    fn serve(&self, missing: &[(usize, usize)]) -> Vec<Article> {
        self.posted
            .iter()
            .enumerate()
            .flat_map(|(f, articles)| {
                articles
                    .iter()
                    .enumerate()
                    .filter(move |(k, _)| !missing.contains(&(f, *k)))
                    .map(|(_, article)| article.clone())
            })
            .collect()
    }

    fn id(&self, file: usize, article: usize) -> &str {
        &self.posted[file][article].message_id
    }
}

/// Articles `4j + 1` of file 0, one per slice `j`.
fn one_per_slice(slices: std::ops::RangeInclusive<usize>) -> Vec<(usize, usize)> {
    slices.map(|j| (0, 4 * j + 1)).collect()
}

fn early_limits() -> Limits {
    Limits {
        requests: 100_000,
        retained_bytes: 4_000_000,
        ..limits()
    }
}

struct Run {
    result: Result<infinidysk_queue::repair::Execution, Error>,
    bodies: usize,
    requests: (u64, u64),
}

/// Executes the reader's only set.
async fn run_case(
    client: &Arc<Client>,
    server: &LoopbackServer,
    nzb: nzb::Nzb,
    reader: Reader,
    limits: Limits,
    verify_only: bool,
    mut context: infinidysk_queue::repair::Context,
) -> Run {
    let set = reader.sets()[0];
    let before = server.body_commands();
    let progress = Arc::new(infinidysk_queue::repair::Progress::default());
    context.progress = Some(Arc::clone(&progress));
    let result = infinidysk_queue::repair::execute(
        client,
        Arc::new(nzb),
        Arc::new(reader),
        set,
        limits,
        verify_only,
        context,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(server.stat_commands(), 0, "no STAT pass");
    Run {
        result,
        bodies: server.body_commands() - before,
        requests: progress.requests(),
    }
}

async fn early_case(release: &Release, missing: &[(usize, usize)], verify_only: bool) -> Run {
    let server = LoopbackServer::start(release.serve(missing))
        .await
        .expect("loopback server");
    run_case(
        &client(&server),
        &server,
        release.nzb(),
        release.reader(),
        early_limits(),
        verify_only,
        infinidysk_queue::repair::Context::default(),
    )
    .await
}

fn assert_repaired(release: &Release, run: &Run, patches: usize) {
    let execution = run
        .result
        .as_ref()
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(execution.patches.len(), patches);
    assert_eq!(
        execution.verified_bytes,
        EARLY_FILE_BYTES * EARLY_FILES as u64
    );
    for (patch, bytes) in &execution.patches {
        let id = patch.source.message_id.as_deref().expect("listed article");
        let (f, k) = (0..EARLY_FILES)
            .flat_map(|f| (0..release.posted[f].len()).map(move |k| (f, k)))
            .find(|&(f, k)| release.id(f, k) == id)
            .expect("a posted article");
        let start = k * EARLY_ARTICLE;
        assert_eq!(
            bytes.as_slice(),
            &release.set.files[f][start..start + EARLY_ARTICLE]
        );
    }
}

#[tokio::test]
async fn a_ninth_missing_slice_stops_the_source_read() {
    let release = Release::new();
    // Slices 5..=13 each lose one article; the ninth range closes at article 54.
    let missing = one_per_slice(5..=13);
    let run = early_case(&release, &missing, false).await;
    assert!(
        matches!(run.result, Err(Error::Limit("8 missing slice"))),
        "{:?}",
        run.result.err()
    );
    assert_eq!(run.bodies, 55, "articles 0..=54 of the first file only");
    assert_eq!(run.requests, (55, 9));

    // Verification reports every damaged slice, so it still reads every article and asks
    // again for each missing one in its slice pass.
    let run = early_case(&release, &missing, true).await;
    assert!(
        matches!(
            run.result,
            Err(Error::Unavailable(
                "complete source verification found damaged slices"
            ))
        ),
        "{:?}",
        run.result.err()
    );
    assert_eq!(run.bodies, 448 + 9);
}

#[tokio::test]
async fn adjacent_unavailable_articles_stop_the_source_read() {
    let release = Release::new();
    let run = early_case(&release, &[(0, 20), (0, 21)], false).await;
    assert!(
        matches!(
            run.result,
            Err(Error::Unavailable(reason)) if reason.starts_with("adjacent unavailable articles")
        ),
        "{:?}",
        run.result.err()
    );
    assert_eq!(run.bodies, 22, "articles 0..=21 of the first file only");
    assert_eq!(run.requests, (22, 2));
}

#[tokio::test]
async fn missing_slices_add_up_across_files() {
    let release = Release::new();
    // Five slices in the first file and four in the second.
    let mut missing = one_per_slice(5..=9);
    missing.extend((5..=8).map(|j| (1, 4 * j + 1)));
    let run = early_case(&release, &missing, false).await;
    assert!(
        matches!(run.result, Err(Error::Limit("8 missing slice"))),
        "{:?}",
        run.result.err()
    );
    // All 64 articles of the first file, then articles 0..=34 of the second.
    assert_eq!(run.bodies, 99);
}

#[tokio::test]
async fn damage_within_the_limit_still_repairs() {
    let release = Release::new();
    // Exactly eight slices.
    let run = early_case(&release, &one_per_slice(5..=12), false).await;
    assert_repaired(&release, &run, 32);
    assert_eq!(run.bodies, 1288);
    // Ten articles in five slices.
    let missing: Vec<_> = (5..=9)
        .flat_map(|j| [(0, 4 * j + 1), (0, 4 * j + 3)])
        .collect();
    let run = early_case(&release, &missing, false).await;
    assert_repaired(&release, &run, 20);
    assert_eq!(run.bodies, 1309);
}

#[tokio::test]
async fn stored_ranges_count_a_missing_article_without_its_neighbour() {
    use infinidysk_core::{FileMeta, NzbFile, Segment, Segments};

    let release = Release::new();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: release.posted[0]
                .iter()
                .map(|article| Segment {
                    id: article.message_id.clone(),
                    size: u32::try_from(EARLY_ARTICLE).unwrap(),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            missing: Vec::new(),
            corrupt: Vec::new(),
        },
        proof: None,
    });
    let release = &release;
    let stored = |missing: &[(usize, usize)]| {
        let server = release.serve(missing);
        let meta = meta.clone();
        async move {
            let server = LoopbackServer::start(server).await.unwrap();
            run_case(
                &client(&server),
                &server,
                release.nzb(),
                release.reader(),
                early_limits(),
                false,
                infinidysk_queue::repair::Context {
                    metadata: Some(Arc::new(meta)),
                    ..infinidysk_queue::repair::Context::default()
                },
            )
            .await
        }
    };
    // Stored ranges place adjacent unavailable articles, so the pair repairs.
    let run = stored(&[(0, 20), (0, 21)]).await;
    assert_repaired(release, &run, 4);
    assert_eq!(run.bodies, 1336);

    let run = stored(&one_per_slice(5..=13)).await;
    assert!(
        matches!(run.result, Err(Error::Limit("8 missing slice"))),
        "{:?}",
        run.result.err()
    );
    assert_eq!(
        run.bodies, 54,
        "the ninth missing article is the last one read"
    );
}

#[tokio::test]
async fn a_later_intact_posting_still_rescues_a_damaged_source() {
    let release = Release::new();
    let copy = post("copy", "part1.bin", &release.set.files[0], EARLY_ARTICLE);
    let missing = one_per_slice(5..=13);
    for copy_first in [true, false] {
        let mut files: Vec<(String, &[Article])> = release
            .posted
            .iter()
            .enumerate()
            .map(|(f, articles)| (format!("part{}.bin", f + 1), articles.as_slice()))
            .collect();
        let at = if copy_first { 0 } else { files.len() };
        files.insert(at, ("copy.bin".to_owned(), copy.as_slice()));
        let files: Vec<(&str, &[Article])> = files
            .iter()
            .map(|(name, articles)| (name.as_str(), *articles))
            .collect();
        let server = LoopbackServer::start(release.serve(&missing).into_iter().chain(copy.clone()))
            .await
            .unwrap();
        // Exactly the requests a read without the early stop needs: probes must not
        // spend the allowance the rescue needs.
        let run = run_case(
            &client(&server),
            &server,
            document(&files),
            release.reader(),
            Limits {
                requests: 512,
                ..early_limits()
            },
            false,
            infinidysk_queue::repair::Context::default(),
        )
        .await;
        assert_repaired(&release, &run, 0);
        // Listed last, the copy is one of seven later postings that could rescue the
        // damaged file. One probe each finds their lengths match, so reading goes on.
        assert_eq!(run.bodies, if copy_first { 512 } else { 512 + 7 });
        assert_eq!(run.requests.0, run.bodies as u64);
    }
}

#[tokio::test]
async fn a_posting_that_starts_with_par2_packets_can_still_supply_a_source() {
    // An alternate posting of the first file whose first slice holds this set's PAR2
    // packets. Discovery classes it as this set's parity, but its other slices are the
    // source, so it still rescues the original with two adjacent unavailable articles.
    let release = Release::new();
    let mut bytes = release.set.files[0].clone();
    assert!(release.set.index.len() < EARLY_SLICE);
    bytes[..release.set.index.len()].copy_from_slice(&release.set.index);
    let copy = post("packet-copy", "copy.bin", &bytes, EARLY_ARTICLE);
    let volume: Vec<u8> = release.set.recovery.concat();
    let volume = post("packet-volume", "set.vol00+09.par2", &volume, 700_000);
    let mut files: Vec<(&str, &[Article])> = release
        .posted
        .iter()
        .map(|articles| ("part.bin", articles.as_slice()))
        .collect();
    files.push(("copy.bin", &copy));
    files.push(("set.vol00+09.par2", &volume));
    let nzb = document(&files);
    let served = release
        .serve(&[(0, 20), (0, 21)])
        .into_iter()
        .chain(copy.clone())
        .chain(volume.clone());
    let server = LoopbackServer::start(served).await.unwrap();
    let client = client(&server);
    let (reader, parity, _, _) = infinidysk_queue::repair::discover_with_parity(
        &client,
        &nzb,
        early_limits(),
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let context = infinidysk_queue::repair::Context {
        parity: Some(Arc::new(parity)),
        ..infinidysk_queue::repair::Context::default()
    };
    let run = run_case(
        &client,
        &server,
        nzb,
        reader,
        early_limits(),
        false,
        context,
    )
    .await;
    let execution = run.result.unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        execution.verified_bytes,
        EARLY_FILE_BYTES * EARLY_FILES as u64
    );
}

#[tokio::test]
async fn surplus_files_are_ruled_out_before_stopping() {
    let release = Release::new();
    let index = post("early-index", "set.par2", &release.set.index, EARLY_ARTICLE);
    let volume: Vec<u8> = release.set.recovery.concat();
    let volume = post("early-volume", "set.vol00+09.par2", &volume, 700_000);
    let info = post("early-info", "release.nfo", b"release notes", 13);
    let missing = one_per_slice(5..=13);
    for discovered in [true, false] {
        let mut files: Vec<(String, &[Article])> = release
            .posted
            .iter()
            .enumerate()
            .map(|(f, articles)| (format!("part{}.bin", f + 1), articles.as_slice()))
            .collect();
        files.push(("release.nfo".to_owned(), &info));
        files.push(("set.par2".to_owned(), &index));
        files.push(("set.vol00+09.par2".to_owned(), &volume));
        let files: Vec<(&str, &[Article])> = files
            .iter()
            .map(|(name, articles)| (name.as_str(), *articles))
            .collect();
        let nzb = document(&files);
        let served = release
            .serve(&missing)
            .into_iter()
            .chain(info.clone())
            .chain(index.clone())
            .chain(volume.clone());
        let server = LoopbackServer::start(served).await.unwrap();
        let client = client(&server);
        let (reader, context) = if discovered {
            let (reader, parity, _, _) = infinidysk_queue::repair::discover_with_parity(
                &client,
                &nzb,
                early_limits(),
                infinidysk_queue::repair::Context::default(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let context = infinidysk_queue::repair::Context {
                parity: Some(Arc::new(parity)),
                ..infinidysk_queue::repair::Context::default()
            };
            (reader, context)
        } else {
            (
                release.reader(),
                infinidysk_queue::repair::Context::default(),
            )
        };
        let run = run_case(
            &client,
            &server,
            nzb,
            reader,
            early_limits(),
            false,
            context,
        )
        .await;
        assert!(
            matches!(run.result, Err(Error::Limit("8 missing slice"))),
            "{:?}",
            run.result.err()
        );
        // Probes read the first article of later files until too few could help. Files
        // whose declared size is furthest from a needed length go first: the fixture
        // declares one byte per article, so the three single-article files lead, and none
        // of their lengths match. Discovery's classification is not proof and changes
        // nothing.
        assert_eq!(run.bodies, 55 + 3, "discovered: {discovered}");
    }
}

#[tokio::test]
async fn a_second_provider_and_omitted_parts_do_not_stop_the_read() {
    let release = Release::new();
    let missing = one_per_slice(5..=13);

    // The articles one provider lacks come from the next priority level.
    let first = LoopbackServer::start(release.serve(&missing))
        .await
        .unwrap();
    let second = LoopbackServer::start(release.serve(&[])).await.unwrap();
    let both = two_providers(&first, &second);
    let run = run_case(
        &both,
        &first,
        release.nzb(),
        release.reader(),
        early_limits(),
        false,
        infinidysk_queue::repair::Context::default(),
    )
    .await;
    assert_repaired(&release, &run, 0);
    assert_eq!(run.requests, (448, 0));
    assert_eq!(first.body_commands() + second.body_commands(), 457);

    // A part left out of the NZB is not counted: a saved repair may still supply it.
    let mut nzb = release.nzb();
    nzb.files[0].segments.retain(|segment| segment.number != 22);
    nzb.files[0].gap = true;
    let server = LoopbackServer::start(release.serve(&one_per_slice(6..=13)))
        .await
        .unwrap();
    let run = run_case(
        &client(&server),
        &server,
        nzb,
        release.reader(),
        early_limits(),
        false,
        infinidysk_queue::repair::Context::default(),
    )
    .await;
    assert!(
        matches!(run.result, Err(Error::Limit("8 missing slice"))),
        "{:?}",
        run.result.err()
    );
    assert_eq!(run.bodies, 456);
}

#[tokio::test]
async fn concurrent_reads_stop_after_the_proving_batch() {
    let release = Release::new();
    let server = LoopbackServer::start(release.serve(&one_per_slice(5..=13)))
        .await
        .unwrap();
    let client = client(&server);
    let run = run_case(
        &client,
        &server,
        release.nzb(),
        release.reader(),
        Limits {
            memory_bytes: 1_000_000_000,
            decoded_bytes: 10_000_000_000,
            ..early_limits()
        },
        false,
        infinidysk_queue::repair::Context::default(),
    )
    .await;
    assert!(
        matches!(run.result, Err(Error::Limit("8 missing slice"))),
        "{:?}",
        run.result.err()
    );
    // Batches of 16: the ninth range closes in the batch of articles 48..=63.
    assert_eq!(run.bodies, 64);
    let counts = server.body_counts();
    assert!((1..EARLY_FILES).all(|f| !counts.contains_key(release.id(f, 0))));
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.free_permits() != Some(16) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every download permit returns");
}

// An article can expire between two passes of one repair. Slice 5 of file 0 is rebuilt.
// Article 40 lies in slice 10, whose checksum matched during resolution. Reconstruction
// sends its second BODY and final verification its third.

/// Room for a full batch of concurrent reads; `early_limits` admits one at a time.
fn wide_limits() -> Limits {
    Limits {
        memory_bytes: 1_000_000_000,
        decoded_bytes: 10_000_000_000,
        ..early_limits()
    }
}

/// The release without article 21 of file 0, losing `article` of it from its `nth` BODY.
async fn losing(release: &Release, article: usize, nth: usize) -> LoopbackServer {
    let server = LoopbackServer::start(release.serve(&[(0, 21)]))
        .await
        .expect("loopback server");
    server.lose_article(release.id(0, article), nth);
    server
}

/// The run ended with the loss of article 40 of file 0 in `pass`.
fn assert_lost(release: &Release, run: &Run, pass: Pass) {
    let reader = release.reader();
    let set = reader.repair_set(reader.sets()[0]).expect("complete set");
    let source = set
        .sources()
        .iter()
        .find(|source| source.file.name == "part1.bin")
        .expect("file 0 is protected");
    let start = 40 * EARLY_ARTICLE as u64;
    let expected = Loss {
        pass,
        set: set.id(),
        file: source.file.id,
        range: start..start + EARLY_ARTICLE as u64,
    };
    match &run.result {
        Err(Error::Lost(loss)) => assert_eq!(*loss, expected),
        result => panic!("{pass:?}: {:?}", result.as_ref().err()),
    }
}

/// The release with article 21 of file 0 left out of the NZB, so slice 5 needs rebuilding
/// although no provider misses anything.
fn unlisted(release: &Release) -> nzb::Nzb {
    let mut nzb = release.nzb();
    nzb.files[0].segments.retain(|segment| segment.number != 22);
    nzb.files[0].gap = true;
    nzb
}

async fn rebuild(
    release: &Release,
    client: &Arc<Client>,
    server: &LoopbackServer,
    nzb: nzb::Nzb,
    limits: Limits,
) -> Run {
    let context = infinidysk_queue::repair::Context::default();
    run_case(
        client,
        server,
        nzb,
        release.reader(),
        limits,
        false,
        context,
    )
    .await
}

#[tokio::test]
async fn an_article_lost_between_passes_names_the_pass_and_its_place() {
    let release = Release::new();
    for (limits, ahead) in [(early_limits(), 0), (wide_limits(), 1)] {
        for (nth, pass) in [(2, Pass::Reconstruction), (3, Pass::Verification)] {
            let server = losing(&release, 40, nth).await;
            let run = rebuild(&release, &client(&server), &server, release.nzb(), limits).await;
            assert_lost(&release, &run, pass);
            let counts = server.body_counts();
            assert_eq!(counts[release.id(0, 40)], nth);
            assert_eq!(
                counts[release.id(0, 41)],
                nth - 1 + ahead,
                "only a batched read has asked for the next article too"
            );
        }
    }
}

#[tokio::test]
async fn a_loss_read_ahead_but_never_needed_does_not_stop_the_repair() {
    let release = Release::new();
    // In the slice being rebuilt: batches read it, no later pass uses it.
    let server = losing(&release, 22, 2).await;
    let nntp = client(&server);
    let run = rebuild(&release, &nntp, &server, release.nzb(), wide_limits()).await;
    assert_repaired(&release, &run, 4);
    assert_eq!(
        server.body_counts()[release.id(0, 22)],
        2,
        "reconstruction read the lost article ahead"
    );
}

#[tokio::test]
async fn a_late_miss_beside_a_spent_quota_is_a_loss_only_on_the_same_backbone() {
    let release = Release::new();
    for (limits, ahead) in [(early_limits(), 0), (wide_limits(), 1)] {
        for (nth, pass) in [(2, Pass::Reconstruction), (3, Pass::Verification)] {
            for backbone in [None, Some("shared")] {
                let server = losing(&release, 40, nth).await;
                let nntp = tiers([over_quota(&server), endpoint(&server)], backbone);
                let run = rebuild(&release, &nntp, &server, unlisted(&release), limits).await;
                // On one backbone the 430 answers for the provider skipped before it.
                if backbone.is_some() {
                    assert_lost(&release, &run, pass);
                } else {
                    assert!(
                        matches!(
                            &run.result,
                            Err(Error::Source(infinidysk_nntp::Error::PartialQuota(answer)))
                                if matches!(**answer, infinidysk_nntp::Error::NotFound)
                        ),
                        "{pass:?}: {:?}",
                        run.result.err()
                    );
                }
                assert_eq!(
                    run.requests,
                    (run.bodies as u64, u64::from(backbone.is_some())),
                    "only a covered miss counts as missing"
                );
                let counts = server.body_counts();
                assert_eq!(counts[release.id(0, 40)], nth);
                assert_eq!(counts[release.id(0, 41)], nth - 1 + ahead);
            }
        }
    }
}

#[tokio::test]
async fn another_providers_answer_decides_whether_an_article_is_lost() {
    let release = Release::new();
    let run_with = async |second: &LoopbackServer, quota: bool| {
        let first = losing(&release, 40, 2).await;
        let skipped = quota.then(|| over_quota(&first));
        let answering = [endpoint(&first), endpoint(second)];
        let nntp = tiers(answering.into_iter().chain(skipped), None);
        let nzb = unlisted(&release);
        let run = rebuild(&release, &nntp, &first, nzb, early_limits()).await;
        assert_eq!(run.requests.1, 0, "no definitive miss is counted");
        run.result
    };

    // A good copy still completes the repair.
    let good = release.posted[0][40].clone();
    let second = LoopbackServer::start([good.clone()]).await.unwrap();
    let execution = run_with(&second, false)
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(second.body_commands(), 2, "one for each late pass");
    assert_eq!(execution.patches.len(), 4);

    let mut corrupt = good.clone();
    corrupt.wire = b"invalid body\r\n.\r\n".to_vec();
    let mut misplaced = release.posted[0][41].clone();
    misplaced.message_id = good.message_id;
    // A provider over its quota may hold the good copy, so this one settles nothing.
    let second = LoopbackServer::start([corrupt.clone()]).await.unwrap();
    let result = run_with(&second, true).await;
    assert!(
        matches!(
            &result,
            Err(Error::Source(infinidysk_nntp::Error::PartialQuota(answer)))
                if answer.is_bad_copy()
        ),
        "{:?}",
        result.err()
    );
    for (copy, expected) in [
        (corrupt, "an article read earlier is now corrupt"),
        (misplaced, "article layout changed"),
    ] {
        let second = LoopbackServer::start([copy]).await.unwrap();
        let result = run_with(&second, false).await;
        assert!(
            matches!(result, Err(Error::Changed(reason)) if reason == expected),
            "{expected}: {:?}",
            result.err()
        );
    }

    let down = LoopbackServer::start_limited([], 0).await.unwrap();
    let result = run_with(&down, false).await;
    assert!(
        matches!(
            &result,
            Err(Error::Source(error)) if !matches!(error, infinidysk_nntp::Error::NotFound)
        ),
        "{:?}",
        result.err()
    );
}

#[tokio::test]
async fn a_local_replacement_gone_before_verification_is_not_a_lost_article() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let release = Release::new();
    let server = LoopbackServer::start(release.serve(&[(0, 21)]))
        .await
        .unwrap();
    let client = client(&server);
    let start = 21 * EARLY_ARTICLE;
    let part = release.set.files[0][start..start + EARLY_ARTICLE].to_vec();
    let reads = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&reads);
    client.set_repairs(Box::new(move |key| {
        let infinidysk_nntp::RepairKey::Omitted(_) = key else {
            return None;
        };
        // The slice pass finds the replacement; final verification does not.
        let body = (seen.fetch_add(1, Ordering::SeqCst) == 0).then(|| infinidysk_nntp::Body {
            announced: EARLY_ARTICLE as u64,
            data: part.clone().into(),
            offset: start as u64,
            file_size: EARLY_FILE_BYTES,
            part: Some(22),
            total: Some(64),
        });
        Some(Box::pin(async move { Ok(body) }))
    }));
    let run = run_case(
        &client,
        &server,
        unlisted(&release),
        release.reader(),
        early_limits(),
        false,
        infinidysk_queue::repair::Context {
            source: Some((infinidysk_core::BlobId::new(), 1)),
            ..infinidysk_queue::repair::Context::default()
        },
    )
    .await;
    assert!(
        matches!(
            run.result,
            Err(Error::Changed("a local replacement read earlier is gone"))
        ),
        "{:?}",
        run.result.err()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

// Kept PAR2 data (#2236): stored indexes and recovery rows outlive the provider's parity.

mod kept {
    use std::collections::HashMap;
    use std::sync::Arc;

    use infinidysk_par2::{CriticalSet, Id, OwnedRecovery};
    use infinidysk_queue::repair::{
        ArchiveOutcomes, ArchiveReport, ArchivedRecovery, Capture, Context, Error, Fetched, Limits,
        RecoveryFetch, Seed, Supplement, collect_recovery, discover, discover_seeded, execute_with,
    };
    use infinidysk_testkit::{Article, LoopbackServer, post};
    use tokio_util::sync::CancellationToken;

    use super::{build_set, client, document};

    const BLOCK: usize = 1024;
    const REPEAT: usize = 4;
    const SLICE: usize = BLOCK * REPEAT;
    const ARTICLE: usize = 3000;
    /// The missing source article; it lies inside slice 2 only.
    const LOST: usize = 3;

    struct Posting {
        file: Vec<u8>,
        set: Id,
        source: Vec<Article>,
        parity: Vec<Article>,
        parity_ids: Vec<String>,
        nzb: Arc<infinidysk_queue::nzb::Nzb>,
    }

    /// One 8-slice file, its index and two volumes of `rows / 2` recovery packets each.
    fn posting(rows: u32) -> Posting {
        let blocks: Vec<Vec<u8>> = (0..8usize)
            .map(|s| {
                (0..BLOCK)
                    .map(|i| (i * (s + 3) + s * 7).to_le_bytes()[0])
                    .collect()
            })
            .collect();
        let exponents: Vec<u32> = (0..rows).collect();
        let mut set = build_set(&[("video.bin", blocks)], REPEAT, &exponents);
        let file = set.files.remove(0);
        let source = post("kept-src", "video.bin", &file, ARTICLE);
        let index = post("kept-idx", "set.par2", &set.index, ARTICLE);
        let half = set.recovery.len() / 2;
        let volumes: Vec<(String, Vec<Article>)> = set
            .recovery
            .chunks(half)
            .enumerate()
            .map(|(v, rows)| {
                let name = format!("set.vol{:02}+{half:02}.par2", v * half);
                let bytes = [rows.concat(), set.index.clone()].concat();
                let articles = post(&format!("kept-vol{v}"), &name, &bytes, ARTICLE);
                (name, articles)
            })
            .collect();
        let mut files: Vec<(&str, &[Article])> = vec![("video.bin", &source), ("set.par2", &index)];
        for (name, articles) in &volumes {
            files.push((name, articles));
        }
        let nzb = Arc::new(document(&files));
        let parity: Vec<Article> = index
            .iter()
            .chain(volumes.iter().flat_map(|(_, articles)| articles))
            .cloned()
            .collect();
        Posting {
            file,
            set: set.id,
            parity_ids: parity.iter().map(|a| a.message_id.clone()).collect(),
            source,
            parity,
            nzb,
        }
    }

    fn limits() -> Limits {
        Limits {
            requests: 1000,
            decoded_bytes: 512_000_000,
            memory_bytes: 64_000_000,
            comparisons: 1_000_000,
            retained_bytes: 1_000_000,
        }
    }

    fn exponent(packet: &[u8]) -> u32 {
        u32::from_le_bytes(packet[64..68].try_into().expect("recovery packet exponent"))
    }

    /// Serves stored packets from memory, as a bucket would.
    fn store(packets: HashMap<u32, Fetched>) -> RecoveryFetch {
        let packets = Arc::new(std::sync::Mutex::new(packets));
        Arc::new(move |exponent, max| {
            let fetched = match packets.lock().expect("store lock").remove(&exponent) {
                Some(Fetched::Packet(packet)) if packet.len() > max => Fetched::Missing,
                Some(fetched) => fetched,
                None => Fetched::Missing,
            };
            Box::pin(async move { fetched })
        })
    }

    fn kept(
        exponents: Vec<u32>,
        packets: HashMap<u32, Fetched>,
    ) -> (ArchivedRecovery, Arc<ArchiveReport>) {
        let report = Arc::new(ArchiveReport::default());
        (
            ArchivedRecovery {
                exponents,
                fetch: store(packets),
                report: Arc::clone(&report),
            },
            report,
        )
    }

    /// Sources without `LOST`, and no PAR2 article at all.
    async fn expired(posting: &Posting) -> LoopbackServer {
        LoopbackServer::start(
            posting
                .source
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != LOST)
                .map(|(_, article)| article.clone()),
        )
        .await
        .expect("loopback server starts")
    }

    /// Phase one: everything is posted. Keep what a healthy check and a collection read.
    async fn keep(posting: &Posting) -> (CriticalSet, HashMap<u32, Vec<u8>>) {
        let server = LoopbackServer::start(posting.source.iter().chain(&posting.parity).cloned())
            .await
            .expect("loopback server starts");
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        let (reader, remaining, _) = discover(&nntp, &posting.nzb, limits(), &cancel)
            .await
            .expect("posted parity is found");
        let result = execute_with(
            &nntp,
            Arc::clone(&posting.nzb),
            Arc::new(reader),
            posting.set,
            remaining,
            false,
            Context::default(),
            Supplement {
                recovery: None,
                capture: Some(Capture {
                    max_packets: 16,
                    byte_limit: 1_000_000,
                    known: Vec::new(),
                }),
            },
            &cancel,
        )
        .await
        .expect("healthy sources verify");
        assert_eq!(result.patches.len(), 0);
        let captured = result.captured.expect("capture was asked for");
        let critical = captured
            .critical
            .expect("a verified set yields its critical packets");
        let mut packets: HashMap<u32, Vec<u8>> = captured
            .recovery
            .into_iter()
            .map(|p| (exponent(&p), p))
            .collect();
        let known: Vec<u32> = packets.keys().copied().collect();
        let collection = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &known,
            limits(),
            Context::default(),
            &cancel,
        )
        .await
        .expect("collection reads the volumes");
        assert!(collection.stopped.is_none(), "{:?}", collection.stopped);
        for packet in collection.packets {
            assert!(
                packets.insert(exponent(&packet), packet).is_none(),
                "known rows are not read again"
            );
        }
        (critical, packets)
    }

    #[tokio::test]
    async fn kept_index_and_rows_repair_after_all_provider_parity_disappears() {
        let posting = posting(20);
        let (critical, packets) = keep(&posting).await;
        assert_eq!(packets.len(), 16, "collection stops at 16 rows per set");
        for packet in packets.values() {
            OwnedRecovery::from_packet(packet.clone(), posting.set, SLICE)
                .expect("every kept packet is an exact verified packet");
        }

        let server = expired(&posting).await;
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        assert!(
            matches!(
                discover(&nntp, &posting.nzb, limits(), &cancel).await,
                Err(Error::Unavailable(_))
            ),
            "without kept data, discovery finds no PAR2 set"
        );
        let seed = Seed {
            indexes: vec![(posting.set, critical.as_bytes().to_vec())],
            inventory: vec![posting.set],
        };
        let requests = server.body_commands();
        let seeded = discover_seeded(
            &nntp,
            &posting.nzb,
            limits(),
            Context::default(),
            &seed,
            &cancel,
        )
        .await
        .expect("the kept index seeds discovery");
        assert_eq!(seeded.rejected, Vec::<Id>::new());
        assert!(
            seeded.provider_skipped,
            "a complete inventory needs no provider discovery"
        );
        assert_eq!(server.body_commands(), requests);
        let mut exponents: Vec<u32> = packets.keys().copied().collect();
        exponents.sort_unstable();
        let (recovery, report) = kept(
            exponents,
            packets
                .into_iter()
                .map(|(e, p)| (e, Fetched::Packet(p)))
                .collect(),
        );
        let before = server.body_counts();
        let result = execute_with(
            &nntp,
            Arc::clone(&posting.nzb),
            Arc::new(seeded.reader),
            posting.set,
            seeded.limits,
            false,
            Context::default(),
            Supplement {
                recovery: Some(recovery),
                capture: None,
            },
            &cancel,
        )
        .await
        .expect("kept rows rebuild the lost article");
        let lost = &posting.source[LOST].message_id;
        let (_, bytes) = result
            .patches
            .iter()
            .find(|(patch, _)| patch.source.message_id.as_ref() == Some(lost))
            .expect("the lost article is rebuilt");
        assert_eq!(bytes, &posting.file[LOST * ARTICLE..(LOST + 1) * ARTICLE]);
        assert_eq!(
            report.outcomes().used.len(),
            1,
            "one missing slice needs one row"
        );
        let after = server.body_counts();
        assert!(
            posting
                .parity_ids
                .iter()
                .all(|id| after.get(id) == before.get(id)),
            "rank was full before supplemental provider parity"
        );
    }

    #[tokio::test]
    async fn bad_kept_rows_are_quarantined_and_an_outage_defers_the_verdict() {
        let posting = posting(4);
        let (critical, mut packets) = keep(&posting).await;
        let seed = Seed {
            indexes: vec![(posting.set, critical.as_bytes().to_vec())],
            inventory: vec![posting.set],
        };
        let mut corrupt = packets[&0].clone();
        corrupt[100] ^= 1;
        let truncated = packets[&1][..100].to_vec();
        // A verified packet filed under a different but rank-equivalent exponent.
        let misfiled = packets[&3].clone();
        let good = packets.remove(&2).expect("row 2 was kept");
        let run = |recovery: ArchivedRecovery| {
            let posting = &posting;
            let seed = &seed;
            async move {
                let server = expired(posting).await;
                let nntp = client(&server);
                let cancel = CancellationToken::new();
                let seeded = discover_seeded(
                    &nntp,
                    &posting.nzb,
                    limits(),
                    Context::default(),
                    seed,
                    &cancel,
                )
                .await
                .expect("the kept index seeds discovery");
                execute_with(
                    &nntp,
                    Arc::clone(&posting.nzb),
                    Arc::new(seeded.reader),
                    posting.set,
                    seeded.limits,
                    false,
                    Context::default(),
                    Supplement {
                        recovery: Some(recovery),
                        capture: None,
                    },
                    &cancel,
                )
                .await
            }
        };
        let (recovery, report) = kept(
            vec![0, 1, 7, 65_538, 65_535, 2],
            HashMap::from([
                (0, Fetched::Packet(corrupt)),
                (1, Fetched::Packet(truncated)),
                (65_538, Fetched::Packet(misfiled)),
                (2, Fetched::Packet(good.clone())),
            ]),
        );
        run(recovery)
            .await
            .expect("a good row replaces the bad ones");
        assert_eq!(
            report.outcomes(),
            ArchiveOutcomes {
                used: vec![2],
                rejected: vec![0, 1, 65_538],
                missing: vec![7],
                unavailable: Vec::new(),
            },
            "65535 repeats exponent 0 and is not read again"
        );

        let (recovery, report) = kept(
            vec![2, 3],
            HashMap::from([(2, Fetched::Unavailable), (3, Fetched::Unavailable)]),
        );
        assert!(
            matches!(run(recovery).await, Err(Error::Archive(_))),
            "an unreachable store is not a missing-parity verdict"
        );
        assert_eq!(report.outcomes().unavailable, vec![2, 3]);
    }

    #[tokio::test]
    async fn seeds_cannot_make_a_partial_inventory_look_complete() {
        let posting = posting(4);
        let (critical, _) = keep(&posting).await;
        let server = expired(&posting).await;
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        let index = (posting.set, critical.as_bytes().to_vec());
        let partial = Seed {
            indexes: vec![index.clone()],
            inventory: vec![posting.set, [7; 16]],
        };
        assert!(matches!(
            discover_seeded(
                &nntp,
                &posting.nzb,
                limits(),
                Context::default(),
                &partial,
                &cancel
            )
            .await,
            Err(Error::Unavailable(_))
        ));
        // A damaged or foreign stored index is not used; provider discovery still runs.
        let mut damaged = index.1.clone();
        damaged.push(0);
        let foreign = Seed {
            indexes: vec![(posting.set, damaged), ([7; 16], index.1.clone())],
            inventory: Vec::new(),
        };
        let parity = LoopbackServer::start(posting.parity.iter().cloned())
            .await
            .expect("loopback server starts");
        let seeded = discover_seeded(
            &client(&parity),
            &posting.nzb,
            limits(),
            Context::default(),
            &foreign,
            &cancel,
        )
        .await
        .expect("provider parity still answers");
        assert_eq!(seeded.rejected, vec![posting.set, [7; 16]]);
        assert!(!seeded.provider_skipped);
        assert!(seeded.reader.repair_set(posting.set).is_ok());
    }

    #[tokio::test]
    async fn collection_reads_only_parity_and_keeps_partial_progress_at_its_budget() {
        let posting = posting(20);
        let server = LoopbackServer::start(posting.source.iter().chain(&posting.parity).cloned())
            .await
            .expect("loopback server starts");
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        let (reader, _, _) = discover(&nntp, &posting.nzb, limits(), &cancel)
            .await
            .expect("posted parity is found");
        let critical = reader
            .critical_set(posting.set, usize::MAX)
            .expect("discovery read the whole index");
        let before = server.body_counts();
        let known = [0, 1, 65_537];
        let collection = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &known,
            limits(),
            Context::default(),
            &cancel,
        )
        .await
        .expect("collection reads the volumes");
        assert!(collection.stopped.is_none());
        let mut exponents: Vec<u32> = collection.packets.iter().map(|p| exponent(p)).collect();
        exponents.sort_unstable();
        assert_eq!(
            exponents,
            (3..16).collect::<Vec<_>>(),
            "16 rows in all, known ones skipped"
        );
        let after = server.body_counts();
        let source_reads: usize = posting
            .source
            .iter()
            .map(|a| {
                after.get(&a.message_id).unwrap_or(&0) - before.get(&a.message_id).unwrap_or(&0)
            })
            .sum();
        assert_eq!(source_reads, 0, "collection ends once it holds 16 rows");
        assert!(collection.remaining.requests < limits().requests);

        let short = Limits {
            requests: 4,
            ..limits()
        };
        let partial = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &[],
            short,
            Context::default(),
            &cancel,
        )
        .await
        .expect("a budget stop keeps what was read");
        assert!(
            matches!(partial.stopped, Some(Error::Limit(_))),
            "{:?}",
            partial.stopped
        );
        // Four 3000-byte articles of the first volume hold two whole 4164-byte packets.
        assert_eq!(partial.packets.len(), 2);
        for packet in &partial.packets {
            OwnedRecovery::from_packet(packet.clone(), posting.set, SLICE)
                .expect("only complete verified packets are kept");
        }

        cancel.cancel();
        let requests = server.body_commands();
        let cancelled = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &[],
            limits(),
            Context::default(),
            &cancel,
        )
        .await;
        assert!(
            matches!(cancelled, Err(Error::Cancelled))
                || cancelled.is_ok_and(|c| matches!(c.stopped, Some(Error::Cancelled)))
        );
        assert_eq!(server.body_commands(), requests);
    }

    #[tokio::test]
    async fn one_run_budget_spans_discovery_and_collection_and_stops_them() {
        use infinidysk_nntp::RunBudget;
        let posting = posting(20);
        let server = LoopbackServer::start(posting.source.iter().chain(&posting.parity).cloned())
            .await
            .expect("loopback server starts");
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        let run = Arc::new(RunBudget::new(100 * RunBudget::RESERVE));
        let context = Context {
            run: Some(Arc::clone(&run)),
            ..Context::default()
        };
        let (reader, _, discovered) = infinidysk_queue::repair::discover_with_context(
            &nntp,
            &posting.nzb,
            limits(),
            context.clone(),
            &cancel,
        )
        .await
        .expect("posted parity is found");
        let after_discovery = run.spent();
        assert!(after_discovery >= discovered && after_discovery > 0);
        let critical = reader
            .critical_set(posting.set, usize::MAX)
            .expect("discovery read the whole index");
        let collection = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &[],
            limits(),
            context,
            &cancel,
        )
        .await
        .expect("collection reads the volumes");
        assert!(collection.stopped.is_none(), "{:?}", collection.stopped);
        assert!(run.spent() >= after_discovery + collection.transferred_bytes);
        assert!(collection.transferred_bytes > 0);

        // Room for a few 3000-byte articles past one reservation: collection keeps
        // what it read and stops at the run's limit, as at its own.
        let budget = RunBudget::RESERVE + 10_000;
        let run = Arc::new(RunBudget::new(budget));
        let requests = server.body_commands();
        let partial = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &[],
            limits(),
            Context {
                run: Some(Arc::clone(&run)),
                ..Context::default()
            },
            &cancel,
        )
        .await
        .expect("a budget stop keeps what was read");
        assert!(
            matches!(partial.stopped, Some(Error::Limit("provider download"))),
            "{:?}",
            partial.stopped
        );
        let sent = server.body_commands() - requests;
        assert!((1..=3).contains(&sent), "{sent} reads");
        assert!(run.exhausted() && run.spent() <= budget);
        assert!(partial.remaining.requests > limits().requests - 10);
    }

    #[tokio::test]
    async fn collection_probes_a_source_posting_but_never_reads_it_whole() {
        let mut posting = posting(8);
        let server = LoopbackServer::start(posting.source.iter().chain(&posting.parity).cloned())
            .await
            .expect("loopback server starts");
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        let (reader, _, _) = discover(&nntp, &posting.nzb, limits(), &cancel)
            .await
            .expect("posted parity is found");
        let critical = reader
            .critical_set(posting.set, usize::MAX)
            .expect("discovery read the whole index");
        // A misleading extension must not turn the source into a parity download.
        Arc::get_mut(&mut posting.nzb).unwrap().files[0].subject = "source.par2".into();
        let before = server.body_counts();
        let collection = collect_recovery(
            &nntp,
            &posting.nzb,
            &critical,
            &[],
            limits(),
            Context::default(),
            &cancel,
        )
        .await
        .expect("collection reads the volumes");
        assert!(collection.stopped.is_none());
        assert_eq!(
            collection.packets.len(),
            8,
            "every posted row, short of the target"
        );
        let after = server.body_counts();
        let reads: usize = posting
            .source
            .iter()
            .map(|a| {
                after.get(&a.message_id).unwrap_or(&0) - before.get(&a.message_id).unwrap_or(&0)
            })
            .sum();
        assert_eq!(reads, 1, "one probe shows it is not PAR2");
    }

    #[tokio::test]
    async fn a_repair_captures_the_rows_it_read_and_skips_copies_without_room() {
        let posting = posting(4);
        let server = LoopbackServer::start(
            posting
                .source
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != LOST)
                .map(|(_, article)| article)
                .chain(&posting.parity)
                .cloned(),
        )
        .await
        .expect("loopback server starts");
        let nntp = client(&server);
        let cancel = CancellationToken::new();
        let repair = |capture: Capture| {
            let nntp = Arc::clone(&nntp);
            let posting = &posting;
            let cancel = cancel.clone();
            async move {
                let (reader, remaining, _) = discover(&nntp, &posting.nzb, limits(), &cancel)
                    .await
                    .expect("posted parity is found");
                execute_with(
                    &nntp,
                    Arc::clone(&posting.nzb),
                    Arc::new(reader),
                    posting.set,
                    remaining,
                    false,
                    Context::default(),
                    Supplement {
                        recovery: None,
                        capture: Some(capture),
                    },
                    &cancel,
                )
                .await
                .expect("posted parity repairs the lost article")
            }
        };
        let result = repair(Capture {
            max_packets: 16,
            byte_limit: 1_000_000,
            known: Vec::new(),
        })
        .await;
        let patches = result.patches.len();
        assert!(patches > 0);
        let captured = result.captured.expect("capture was asked for");
        assert!(captured.critical.is_some());
        assert_ne!(captured.recovery.len(), 0);
        let mut seen = std::collections::HashSet::new();
        for packet in &captured.recovery {
            assert!(seen.insert(exponent(packet) % 65_535));
            OwnedRecovery::from_packet(packet.clone(), posting.set, SLICE).expect("exact packet");
        }

        let result = repair(Capture {
            max_packets: 16,
            byte_limit: 100,
            known: Vec::new(),
        })
        .await;
        assert_eq!(
            result.patches.len(),
            patches,
            "optional copies never block a repair"
        );
        let captured = result.captured.expect("capture was asked for");
        assert!(captured.critical.is_none() && captured.recovery.is_empty());
    }
}

#[tokio::test]
async fn a_repeated_or_reposted_part_leaves_only_the_real_gap() {
    for order in [[0, 4, 1, 3, 4], [0, 1, 3, 4, 4]] {
        for repost in [false, true] {
            let mut a = post("a", "a.bin", &data(100_000), 20_000);
            let b = post("b", "b.bin", &data(8192), 3000);
            let mut listed = order.map(|i| a[i].clone());
            a.remove(2);
            if repost {
                let extra = &mut listed[order.iter().position(|&i| i == 4).unwrap()];
                extra.message_id = "extra@test".to_owned();
                a.push(extra.clone());
            }
            let nzb = document(&[("one", &listed), ("two", &b)]);
            let server = LoopbackServer::start(a.iter().chain(&b).cloned())
                .await
                .unwrap();
            let reader = metadata();
            let set = reader
                .repair_set(infinidysk_par2::read(INDEX).set_id.unwrap())
                .unwrap();
            let layouts = resolve(
                &client(&server),
                &nzb,
                &set,
                limits(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let parts = layouts.iter().find(|l| l.file() == 0).unwrap().articles();
            assert_eq!(parts.len(), 5);
            assert_eq!(parts[1].id.as_ref(), Some(&a[1].message_id));
            assert_eq!(parts[1].range, 20_000..40_000);
            assert_eq!(parts[2].range, 40_000..60_000);
            assert_eq!(parts[2].id, None);
            assert_eq!(parts[2].damage, Some(Damage::Omitted));
            assert_eq!(parts.iter().filter(|p| p.damage.is_some()).count(), 1);
        }
    }
}

#[tokio::test]
async fn repaired_omission_survives_queue_retry_and_reopening_the_file() {
    repair_duplicate(Duplicate::Repeated, None, 20_000, 100_000, 40_000).await;
    // A short tail listed twice understates the protected length on retry.
    repair_duplicate(Duplicate::Repeated, None, 20_000, 92_000, 40_000).await;
    repair_duplicate(Duplicate::Repeated, None, 8_000, 100_000, 40_000).await;
}

#[tokio::test]
async fn an_omitted_first_article_supplies_the_header_on_retry() {
    repair_duplicate(Duplicate::Repeated, None, 20_000, 100_000, 0).await;
    repair_duplicate(Duplicate::Repeated, Some(0), 8_000, 100_000, 0).await;
}

#[tokio::test]
async fn a_repaired_repost_refreshes_the_stored_layout_and_survives_restart() {
    repair_duplicate(Duplicate::Repost, None, 20_000, 100_000, 40_000).await;
}

#[tokio::test]
async fn offset_verification_waits_for_repair_before_publishing_a_repost() {
    repair_duplicate(Duplicate::VerifiedRepost, None, 20_000, 100_000, 40_000).await;
}

#[tokio::test]
async fn a_leading_duplicate_keeps_the_middle_repair_on_retry() {
    for kind in [Duplicate::LeadingRepost, Duplicate::LeadingRepeat] {
        repair_duplicate(kind, None, 20_000, 100_000, 40_000).await;
    }
}

// Without its first article nothing links the repaired file to its patch.
#[tokio::test]
async fn an_unrecognized_repaired_file_fails_the_import_unless_it_is_a_sidecar() {
    use infinidysk_nntp::{Body, RepairKey};
    use infinidysk_queue::import::{self, Imported, Rules};

    let mut bytes = data(100_000);
    bytes[..5].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3, 0xff]);
    let mut altered = bytes.clone();
    altered[100] ^= 1;
    let mut clip = data(90_000);
    clip[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    // An article under 16 KB cannot match the PAR2 prefix, so the archive's damaged start
    // must not make it a sidecar.
    for (name, size) in [("b.mkv", 20_000), ("b.bin", 20_000), ("b.rar", 10_000)] {
        let clip = post("c", "clip.mkv", &clip, size);
        let posted = post("b", "abc123", &bytes, size);
        let changed = post("b", "abc123", &altered, size);
        let blocks = bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
        let set = build_set(&[(name, blocks)], 1, &[]);
        let index = post("p", "set.par2", &set.index, size);
        let nzb = document(&[
            ("clip.mkv", &clip),
            ("abc123", &posted),
            ("set.par2", &index),
        ]);
        let par2 = infinidysk_par2::read(&set.index);
        let key = infinidysk_core::repair::Omitted {
            nzb: infinidysk_core::BlobId::new(),
            generation: 0,
            set: par2.set_id.unwrap(),
            file: par2.files[0].id,
            file_length: 100_000,
            range: infinidysk_core::ByteRange {
                start: 40_000,
                end: 40_000 + size as u64,
            },
        };
        // The proved bytes say what an intact file is, whatever its name says.
        for (first, intact) in [
            (&[][..], false),
            (&changed[..1], false),
            (&posted[..1], true),
        ] {
            let served = [&clip, first, &posted[1..], &index].concat();
            let server = LoopbackServer::start(served).await.unwrap();
            let pool = client(&server);
            let patch = Body {
                data: bytes[40_000..40_000 + size].to_vec().into(),
                offset: 40_000,
                file_size: 100_000,
                announced: size as u64,
                part: None,
                total: None,
            };
            pool.set_repairs(Box::new(move |wanted| {
                let patch = matches!(wanted, RepairKey::Omitted(_)).then(|| patch.clone());
                Some(Box::pin(async { Ok(patch) }))
            }));
            let result = import::import(
                &pool,
                &nzb,
                "input",
                "tv",
                &Rules::default(),
                None,
                Arc::default(),
                None,
                Some((key.nzb, 0)),
                true,
                &omitted(&[key]),
            )
            .await;
            if intact || name == "b.bin" {
                let Ok(Imported::Files { outputs, .. }) = result else {
                    panic!("neither a lost sidecar nor an intact file should fail the import");
                };
                assert_eq!(outputs.len(), 1 + usize::from(intact));
                assert!(outputs.iter().any(|o| o.path == ["input.mkv"]));
            } else {
                assert!(matches!(result, Err(import::Error::Missing(reason))
                    if reason == format!("{name}: the NZB lacks segments of this file")));
            }
        }
    }
}

fn omitted(keys: &[infinidysk_core::repair::Omitted]) -> infinidysk_db::repair::Committed {
    infinidysk_db::repair::Committed {
        omitted: keys.to_vec(),
        ..Default::default()
    }
}

/// Imports `nzb` again after a repair committed `patch` for the omitted article `key`.
/// A lookup of the article `damaged` finds its own committed repair damaged.
async fn retry_import(
    server: &LoopbackServer,
    nzb: &nzb::Nzb,
    key: infinidysk_core::repair::Omitted,
    patch: &[u8],
    damaged: Option<&str>,
) -> Result<infinidysk_queue::import::Imported, infinidysk_queue::import::Error> {
    use infinidysk_nntp::{Body, Error, RepairKey};

    let patch = Body {
        data: patch.to_vec().into(),
        offset: key.range.start,
        file_size: key.file_length,
        announced: patch.len() as u64,
        part: None,
        total: None,
    };
    let damaged = damaged.map(str::to_owned);
    let pool = client(server);
    pool.set_repairs(Box::new(move |wanted| {
        let found = match wanted {
            RepairKey::Omitted(_) => Ok(Some(patch.clone())),
            RepairKey::Article(id) if damaged.as_deref() == Some(id) => {
                Err(Error::DamagedRepair(0))
            }
            RepairKey::Article(_) => return None,
        };
        Some(Box::pin(async { found }))
    }));
    infinidysk_queue::import::import(
        &pool,
        nzb,
        "input",
        "tv",
        &infinidysk_queue::import::Rules::default(),
        None,
        Arc::default(),
        None,
        Some((key.nzb, key.generation)),
        true,
        &omitted(&[key]),
    )
    .await
}

// The provider still serves the copy that the damaged repair replaced. The repair never
// comes back, so it is no reason to retry.
#[tokio::test]
async fn a_damaged_repair_behind_a_wrong_provider_copy_is_missing() {
    let mut bytes = data(100_000);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let posted = post("b", "b.mkv", &bytes, 20_000);
    let mut altered = bytes.clone();
    altered[20_100] ^= 1;
    let changed = post("b", "b.mkv", &altered, 20_000);
    let blocks = bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
    let set = build_set(&[("b.mkv", blocks)], 1, &[]);
    let index = post("p", "set.par2", &set.index, 20_000);
    let listing = [&posted[..2], &posted[3..]].concat();
    let nzb = document(&[("b.mkv", &listing), ("set.par2", &index)]);
    let key = infinidysk_core::repair::Omitted {
        nzb: infinidysk_core::BlobId::new(),
        generation: 0,
        set: set.id,
        file: infinidysk_par2::read(&set.index).files[0].id,
        file_length: 100_000,
        range: infinidysk_core::ByteRange {
            start: 40_000,
            end: 60_000,
        },
    };
    let served = [&posted[..1], &changed[1..2], &posted[3..], &index].concat();
    let server = LoopbackServer::start(served).await.unwrap();
    let damaged = Some(changed[1].message_id.as_str());
    let result = retry_import(&server, &nzb, key, &bytes[40_000..60_000], damaged).await;
    assert!(matches!(
        result,
        Err(infinidysk_queue::import::Error::Missing(reason))
            if reason == "b.mkv: the NZB lacks segments of this file"
    ));
}

#[tokio::test]
async fn an_omitted_first_article_uses_the_set_its_repair_names() {
    use infinidysk_queue::import::Imported;

    let mut bytes = data(100_000);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let posted = post("b", "abc123", &bytes, 20_000);
    let blocks: Vec<_> = bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
    // Both sets protect the file. The second one also lists another file.
    let first = build_set(&[("b.mkv", blocks.clone())], 1, &[]);
    let notes = vec![vec![7; 4_000]];
    let second = build_set(&[("b.mkv", blocks), ("notes.txt", notes)], 1, &[]);
    assert_ne!(first.id, second.id);
    let file = infinidysk_par2::read(&first.index).files[0].id;
    let indexes = [
        post("p", "first.par2", &first.index, 20_000),
        post("q", "second.par2", &second.index, 20_000),
    ];
    let nzb = document(&[
        ("abc123", &posted[1..]),
        ("first.par2", &indexes[0]),
        ("second.par2", &indexes[1]),
    ]);
    let served = [&posted[1..], &indexes[0], &indexes[1]].concat();
    let server = LoopbackServer::start(served).await.unwrap();
    for set in [first.id, second.id] {
        let key = infinidysk_core::repair::Omitted {
            nzb: infinidysk_core::BlobId::new(),
            generation: 0,
            set,
            file,
            file_length: 100_000,
            range: infinidysk_core::ByteRange {
                start: 0,
                end: 20_000,
            },
        };
        let result = retry_import(&server, &nzb, key, &bytes[..20_000], None).await;
        let Ok(Imported::Files { outputs, .. }) = result else {
            panic!("the repair names the set that proves the file");
        };
        assert_eq!(outputs.len(), 1);
        let infinidysk_core::FileMeta::Nzb(file) = &outputs[0].meta else {
            panic!("plain file")
        };
        assert_eq!(file.proof.as_ref().unwrap().set_id, Some(set));
    }
}

#[tokio::test]
async fn an_omitted_first_article_uses_the_file_its_repair_names() {
    use infinidysk_queue::import::Imported;

    // Another file of the set has the same length and the same first 16 KB.
    let mut bytes = data(100_000);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let mut other = bytes.clone();
    other[90_000] ^= 1;
    let blocks = |bytes: &[u8]| bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
    let set = build_set(
        &[("b.mkv", blocks(&bytes)), ("c.mkv", blocks(&other))],
        1,
        &[],
    );
    let files = infinidysk_par2::read(&set.index).files;
    let index = post("p", "set.par2", &set.index, 20_000);
    for (name, bytes) in [("b.mkv", &bytes), ("c.mkv", &other)] {
        let file = files.iter().find(|f| f.name == name).unwrap();
        let posted = post("b", "abc123", bytes, 20_000);
        let nzb = document(&[("abc123", &posted[1..]), ("set.par2", &index)]);
        let server = LoopbackServer::start([&posted[1..], &index].concat())
            .await
            .unwrap();
        let key = infinidysk_core::repair::Omitted {
            nzb: infinidysk_core::BlobId::new(),
            generation: 0,
            set: set.id,
            file: file.id,
            file_length: 100_000,
            range: infinidysk_core::ByteRange {
                start: 0,
                end: 20_000,
            },
        };
        let result = retry_import(&server, &nzb, key, &bytes[..20_000], None).await;
        let Ok(Imported::Files { outputs, .. }) = result else {
            panic!("the repair names the file");
        };
        assert_eq!(outputs.len(), 1);
        let infinidysk_core::FileMeta::Nzb(meta) = &outputs[0].meta else {
            panic!("plain file")
        };
        assert_eq!(meta.proof.as_ref().unwrap().file_id, file.id);
    }
}

// The lookup of a leading article fails once, and by then no provider has the article.
#[tokio::test]
async fn an_outage_while_a_repaired_posting_is_probed_is_retried() {
    use infinidysk_nntp::{Body, Error, RepairKey};
    use infinidysk_queue::import::{self, Rules};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let bytes = data(100_000);
    let posted = post("b", "abc123", &bytes, 20_000);
    let blocks = bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
    let set = build_set(&[("b.mkv", blocks)], 1, &[]);
    let index = post("p", "set.par2", &set.index, 20_000);
    let nzb = document(&[("abc123", &posted), ("set.par2", &index)]);
    // The start still matches the PAR2 prefix, but its slice does not.
    let mut wrong = bytes[..20_000].to_vec();
    wrong[18_000] ^= 1;
    // No committed first article has the length of this posting, its patch is gone, or the
    // patch holds other bytes.
    let cases = [(90_000, None), (100_000, None), (100_000, Some(wrong))];
    for (file_length, patch) in cases {
        let key = infinidysk_core::repair::Omitted {
            nzb: infinidysk_core::BlobId::new(),
            generation: 0,
            set: set.id,
            file: infinidysk_par2::read(&set.index).files[0].id,
            file_length,
            range: infinidysk_core::ByteRange {
                start: 0,
                end: 20_000,
            },
        };
        let patch = patch.map(|data| Body {
            data: data.into(),
            offset: 0,
            file_size: file_length,
            announced: 20_000,
            part: None,
            total: None,
        });
        // The second article answers, or it is gone too.
        for served in [&posted[1..], &posted[2..]] {
            for outage in [true, false] {
                let server = LoopbackServer::start([served, &index].concat())
                    .await
                    .unwrap();
                let pool = client(&server);
                let first = posted[0].message_id.clone();
                let lookups = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&lookups);
                let patch = patch.clone();
                pool.set_repairs(Box::new(move |wanted| {
                    match wanted {
                        RepairKey::Omitted(_) => {
                            let patch = patch.clone();
                            return Some(Box::pin(async { Ok(patch) }));
                        }
                        RepairKey::Article(id) if id == first => {}
                        RepairKey::Article(_) => return None,
                    }
                    // The first lookup belongs to the header step, the second to the probe.
                    let failed = seen.fetch_add(1, Ordering::Relaxed) == 1 && outage;
                    Some(Box::pin(async move {
                        if failed {
                            Err(Error::RepairUnavailable)
                        } else {
                            Ok(None)
                        }
                    }))
                }));
                let result = import::import(
                    &pool,
                    &nzb,
                    "input",
                    "tv",
                    &Rules::default(),
                    None,
                    Arc::default(),
                    None,
                    Some((key.nzb, 0)),
                    true,
                    &omitted(&[key]),
                )
                .await;
                assert!(lookups.load(Ordering::Relaxed) >= 2);
                if outage {
                    assert!(matches!(
                        result,
                        Err(import::Error::Retry(Error::RepairUnavailable))
                    ));
                } else {
                    assert!(matches!(result, Err(import::Error::Missing(_))));
                }
            }
        }
    }
}

#[path = "support/sevenzip.rs"]
mod archive_fixture;

#[tokio::test]
async fn a_stored_member_reads_across_the_repaired_omission() {
    repair_duplicate(Duplicate::Repeated, Some(0), 20_000, 100_000, 40_000).await;
    repair_duplicate(Duplicate::Repost, Some(0), 20_000, 100_000, 40_000).await;
    // Reading the signature of the second member exposes the repost at
    // import. Repair must belong to the queue before any item exists.
    repair_duplicate(Duplicate::Repost, Some(20_000), 20_000, 100_000, 40_000).await;
}

#[derive(PartialEq, Eq)]
enum Duplicate {
    Repeated,
    Repost,
    VerifiedRepost,
    LeadingRepost,
    LeadingRepeat,
}

#[allow(clippy::unwrap_used)] // Test setup and assertions shared by the delivery cases.
async fn repair_duplicate(
    listing_kind: Duplicate,
    padding: Option<usize>,
    size: usize,
    length: usize,
    offset: usize,
) {
    use infinidysk_core::{ItemId, blob};
    use infinidysk_db::{Db, JobStatus, repair::Owner};
    use infinidysk_nntp::{RepairKey, patch::Store};
    use infinidysk_queue::{Queue, Submission, repair};

    let mut bytes = data(length);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let (name, posted) = if let Some(padding) = padding {
        let pad = vec![0; padding];
        let pack = |data: &[u8]| {
            if pad.is_empty() {
                archive_fixture::sevenzip(&[("clip.mkv", data)])
            } else {
                archive_fixture::sevenzip(&[("padding.bin", &pad), ("clip.mkv", data)])
            }
        };
        let overhead = pack(&bytes).len() - bytes.len();
        bytes.truncate(bytes.len() - overhead);
        ("data.7z", pack(&bytes))
    } else {
        ("clip.mkv", bytes.clone())
    };
    assert_eq!(posted.len(), length);
    let blocks = posted
        .as_chunks::<4000>()
        .0
        .iter()
        .map(|block| block.to_vec())
        .collect();
    let set = build_set(&[(name, blocks)], 1, &[0, 1, 2, 3, 4]);
    let parts = post("a", name, &posted, size);
    let mut listing = parts.clone();
    let gap = offset / size;
    listing.remove(gap);
    let duplicate = match listing_kind {
        Duplicate::LeadingRepost | Duplicate::LeadingRepeat => 0,
        _ => gap.min(1),
    };
    listing.insert(duplicate, parts.last().unwrap().clone());
    // Copies of the header and the second part under other IDs.
    let copies: Vec<_> = if offset == 0 {
        [("head@test", &parts[0]), ("copy@test", &parts[1])]
            .map(|(id, article)| {
                let mut article = article.clone();
                id.clone_into(&mut article.message_id);
                article
            })
            .into()
    } else {
        Vec::new()
    };
    let mut served = parts
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| (i != gap).then_some(a))
        .collect::<Vec<_>>();
    if !matches!(listing_kind, Duplicate::Repeated | Duplicate::LeadingRepeat) {
        "extra@test".clone_into(&mut listing[duplicate].message_id);
        served.push(listing[duplicate].clone());
    }
    let index = post("p", "set.par2", &set.index, 20_000);
    let rows = post("r", "set.vol0+5.par2", &set.recovery.concat(), 20_000);
    let subject = if padding.is_some() && offset == 0 {
        "source.bin"
    } else {
        name
    };
    let mut xml = document_xml(&[
        (subject, &listing),
        ("set.par2", &index),
        ("set.vol0+5.par2", &rows),
    ]);
    for article in listing.iter().chain(&index).chain(&rows) {
        xml = xml.replacen(
            "bytes=\"1\"",
            &format!("bytes=\"{}\"", article.wire.len()),
            1,
        );
    }
    // A different posting of the same length for the retry identity checks.
    let other = if offset == 0 {
        let mut other = bytes.clone();
        other.resize(length, 0);
        other[3 * size] ^= 1;
        post("other", "other.mkv", &other, size)
    } else {
        Vec::new()
    };
    served.extend(other.iter().chain(&copies).cloned());
    let server = LoopbackServer::start(served.into_iter().chain(index.clone()).chain(rows.clone()))
        .await
        .unwrap();
    let root = std::env::temp_dir().join(format!("infinidysk-omitted-{}", ItemId::new()));
    std::fs::create_dir(&root).unwrap();
    let _cleanup = Cleanup(root.clone());
    let url = format!("sqlite:{}", root.join("data.sqlite").display());
    let db = Db::connect(&url).await.unwrap();
    let store = Store::open(&root.join("store"), 1_000_000).unwrap();
    let install = |client: &Client, db: &Db, store: Store| {
        let db = db.clone();
        client.set_repairs(Box::new(move |key| {
            let RepairKey::Omitted(key) = key else {
                return None;
            };
            let (db, store, key) = (db.clone(), store.clone(), *key);
            Some(Box::pin(async move {
                Ok(db
                    .omitted_patch(&key)
                    .await
                    .unwrap()
                    .map(|patch| store.read(&patch).unwrap()))
            }))
        }));
    };
    let pool = client(&server);
    install(&pool, &db, store.clone());
    let queue = Queue::new(db.clone(), Arc::clone(&pool));
    queue.enable_par2();
    if listing_kind == Duplicate::VerifiedRepost {
        queue.update_rules(|rules| rules.verify_article_offsets = true);
    }
    let id = queue
        .enqueue(
            &Submission {
                file_name: "input.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            },
            xml.as_bytes(),
        )
        .await
        .unwrap();
    assert!(queue.process_next().await);
    let after_import = listing_kind == Duplicate::Repost && padding.unwrap_or_default() == 0;
    let (owner, metadata) = if after_import {
        let item = db
            .item_by_path("/content/tv/input/input.mkv")
            .await
            .unwrap()
            .unwrap();
        let raw = db.blob(item.meta_blob.unwrap()).await.unwrap().unwrap();
        let owner = Owner::Item(item.id);
        db.request_par2(owner, false, infinidysk_db::now_ms())
            .await
            .unwrap();
        (owner, Some(blob::decode_meta(&raw).unwrap()))
    } else {
        assert!(db.history_entry(id).await.unwrap().is_none());
        assert!(
            db.item_by_path("/content/tv/input/input.mkv")
                .await
                .unwrap()
                .is_none()
        );
        (Owner::Queue(id), None)
    };
    let job = db
        .claim_par2(infinidysk_db::now_ms())
        .await
        .unwrap()
        .unwrap();
    let source = db.repair_source(owner).await.unwrap().unwrap();
    let nzb = Arc::new(nzb::parse(xml.as_bytes()).unwrap());
    let cancel = CancellationToken::new();
    let (reader, remaining, _) = repair::discover(&pool, &nzb, limits(), &cancel)
        .await
        .unwrap();
    let result = repair::execute(
        &pool,
        nzb,
        Arc::new(reader),
        set.id,
        remaining,
        false,
        repair::Context {
            source: Some((source.nzb(), source.generation())),
            metadata: metadata.clone().map(Arc::new),
            ..repair::Context::default()
        },
        &cancel,
    )
    .await
    .unwrap();
    let [(patch, payload)] = &result.patches[..] else {
        panic!("only the omitted part needs repair")
    };
    assert!(patch.source.message_id.is_none());
    assert!(payload == &posted[offset..offset + size]);
    let receipt = store.write(patch, payload, || false).unwrap();
    assert_eq!(db.committed_repairs(&source).await.unwrap().omitted, []);
    let refreshed = metadata.map(|mut meta| {
        let mut covered = Vec::new();
        assert!(repair::refresh_metadata(
            &mut meta,
            &result.sources,
            &mut covered
        ));
        assert_eq!(covered, [true]);
        // A discarded repost makes even unchanged IDs ambiguous.
        assert!(
            meta.segment_lists()
                .iter()
                .flat_map(|s| &s.items)
                .all(|s| s.number.is_none())
        );
        blob::encode_meta(&meta).unwrap()
    });
    assert!(
        db.publish_repair(
            receipt,
            &source,
            std::slice::from_ref(patch),
            refreshed.as_deref()
        )
        .await
        .unwrap()
    );
    let ranges = db.committed_repairs(&source).await.unwrap().omitted;
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].range, patch.source.range);
    assert_eq!(ranges[0].generation, source.generation());
    if matches!(listing_kind, Duplicate::Repeated | Duplicate::Repost)
        && padding.is_none()
        && offset != 0
    {
        use infinidysk_queue::import::{self, Imported, Rules};
        use std::sync::atomic::{AtomicBool, Ordering};

        // The first article changes, which hides the file from PAR2, or the one after the
        // gap: same ID, range and length, with a valid CRC.
        // The one before the gap changes while no patch can be read. Storage answers again
        // for that article after one failed read, which must not turn into a verdict.
        let outage = Some(offset - 1);
        let changes = [Some(100), outage, Some(offset + size + 143), None];
        let nzb = nzb::parse(xml.as_bytes()).unwrap();
        let source = Some((ranges[0].nzb, ranges[0].generation));
        // Without its Main packet the index gives no slice size.
        let main = usize::from(set.index[8]);
        let bare = post("p", "set.par2", &set.index[main..], size);
        assert_eq!(bare.len(), index.len());
        for verify in [false, true] {
            for change in changes {
                let mut content = posted.clone();
                if let Some(at) = change {
                    content[at] ^= 1;
                }
                let mut survivors = post("a", name, &content, size);
                survivors.remove(gap);
                if listing_kind == Duplicate::Repost {
                    let mut extra = listing[duplicate].clone();
                    if verify {
                        // It now serves other bytes in the gap, past the end of the file.
                        let (id, bytes) = (extra.message_id, vec![7; length - offset + 1]);
                        extra = infinidysk_testkit::placed(&id, 1, 1, length, offset, &bytes);
                    }
                    survivors.push(extra);
                }
                let index = if verify { &bare } else { &index };
                survivors.extend(index.iter().chain(&rows).cloned());
                let server = LoopbackServer::start(survivors).await.unwrap();
                let pool = client(&server);
                if change == outage {
                    let before = format!("a-{}@loopback", gap - 1);
                    let failed = AtomicBool::new(false);
                    pool.set_repairs(Box::new(move |key| {
                        if let RepairKey::Article(id) = key
                            && (id != before || failed.swap(true, Ordering::Relaxed))
                        {
                            return None;
                        }
                        Some(Box::pin(async {
                            Err(infinidysk_nntp::Error::RepairUnavailable)
                        }))
                    }));
                } else {
                    install(&pool, &db, store.clone());
                }
                let rules = Rules {
                    verify_article_offsets: verify,
                    ..Rules::default()
                };
                let result = import::import(
                    &pool,
                    &nzb,
                    "input",
                    "tv",
                    &rules,
                    None,
                    Arc::default(),
                    None,
                    source,
                    true,
                    &omitted(&ranges),
                )
                .await;
                if change == outage {
                    assert!(matches!(result, Err(import::Error::Retry(_))));
                    continue;
                }
                if change.is_some() {
                    assert!(matches!(result, Err(import::Error::Missing(reason))
                        if reason.ends_with("the NZB lacks segments of this file")));
                    continue;
                }
                let Ok(Imported::Files { outputs, .. }) = result else {
                    panic!("the unchanged posting should verify");
                };
                let infinidysk_core::FileMeta::Nzb(file) = &outputs[0].meta else {
                    panic!("plain file")
                };
                assert_eq!(file.segments.items.len(), length.div_ceil(size));
                assert!(file.segments.items.iter().enumerate().all(|(i, s)| {
                    if i == gap {
                        s.id.is_empty()
                    } else {
                        s.id == format!("a-{i}@loopback")
                    }
                }));
                // Hashed as it is measured, and never asked for the patched gap.
                let after = format!("a-{}@loopback", gap + 1);
                assert_eq!(server.body_counts()[&after], 1);
            }
        }
    }
    if offset == 0 {
        check_header_retry(
            &pool,
            nzb::parse(xml.as_bytes()).unwrap(),
            ranges[0],
            &other,
            &copies,
            padding.is_some(),
        )
        .await;
    }
    db.finish_par2(
        job.claim(),
        3,
        "repaired",
        i64::try_from(length).unwrap(),
        i64::try_from(size).unwrap(),
        infinidysk_db::now_ms(),
        None,
        0,
    )
    .await
    .unwrap();
    if !after_import {
        assert!(queue.process_next().await);
    }
    let history = db.history_entry(id).await.unwrap().unwrap();
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    // Include the archive header in the posted offset. Start the seek
    // far enough back to cross the repaired boundary inside the member.
    let seek = if offset == 0 { size - 64 } else { offset - 1 };
    if offset == 0 {
        check_read(&db, Arc::clone(&pool), &bytes, seek, None).await;
    }
    drop((queue, pool, store));
    db.close().await;

    let db = Db::connect(&url).await.unwrap();
    let pool = client(&server);
    install(
        &pool,
        &db,
        Store::open(&root.join("store"), 1_000_000).unwrap(),
    );
    check_read(&db, pool, &bytes, seek, None).await;
    db.close().await;
}

async fn check_header_retry(
    pool: &Arc<Client>,
    mut nzb: nzb::Nzb,
    key: infinidysk_core::repair::Omitted,
    other: &[Article],
    copies: &[Article],
    archive: bool,
) {
    use infinidysk_queue::import::{self, Imported, Rules};

    let attempt = async |nzb: &nzb::Nzb, generation| {
        import::import(
            pool,
            nzb,
            "input",
            "tv",
            &Rules::default(),
            None,
            Arc::default(),
            None,
            Some((key.nzb, generation)),
            true,
            &omitted(&[key]),
        )
        .await
    };
    let rejected = async |nzb: &nzb::Nzb, generation| {
        assert!(matches!(attempt(nzb, generation).await,
            Err(import::Error::Missing(reason)) if reason.ends_with("the NZB lacks segments of this file")));
    };
    if archive {
        // The subject hides the archive. Another output cannot turn a failed
        // archive repair into a dropped sidecar and a successful import.
        nzb.files.extend(document(&[("other.mkv", other)]).files);
    } else {
        // Reordering the survivors requires a second read of the displaced suffix.
        let segments = &mut nzb.files[0].segments;
        segments[0] = segments[1].clone();
        segments.swap(2, 4);
        let segments_count = segments.len();
        rejected(&nzb, key.generation + 1).await;
        let Ok(Imported::Files { outputs, .. }) = attempt(&nzb, key.generation).await else {
            panic!("the committed header and reordered survivors should verify");
        };
        let infinidysk_core::FileMeta::Nzb(file) = &outputs[0].meta else {
            panic!("plain file")
        };
        assert!(file.segments.sizes_trusted);
        assert_eq!(file.segments.items.len(), segments_count);
        assert_eq!(file.segments.items[0].id, "");
        assert!(
            file.segments.items[1..]
                .iter()
                .enumerate()
                .all(|(i, s)| s.id == format!("a-{}@loopback", i + 1))
        );
        // After a header copy, the next listed copy of a verified part holds
        // the same bytes at the same place. Keep the verified IDs.
        let reordered = nzb.files[0].segments.clone();
        let copy = |i: usize, article: &Article| {
            let mut segment = reordered[i].clone();
            segment.id.clone_from(&article.message_id);
            segment
        };
        nzb.files[0].segments = vec![
            reordered[0].clone(),
            copy(0, &copies[0]),
            copy(0, &copies[1]),
            reordered[4].clone(),
            reordered[3].clone(),
            reordered[2].clone(),
        ];
        let Ok(Imported::Files { outputs, .. }) = attempt(&nzb, key.generation).await else {
            panic!("a copy at a verified place should not reject the file");
        };
        let infinidysk_core::FileMeta::Nzb(file) = &outputs[0].meta else {
            panic!("plain file")
        };
        let ids: Vec<_> = file.segments.items.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "head@test",
                "a-1@loopback",
                "a-2@loopback",
                "a-3@loopback",
                "a-4@loopback"
            ]
        );
        nzb.files[0].segments = reordered;
        nzb.files.push(nzb.files[0].clone());
        rejected(&nzb, key.generation).await;
        nzb.files.pop();
    }
    // Same length and repaired prefix, but a foreign article beyond it.
    nzb.files[0].segments[3].id.clone_from(&other[3].message_id);
    rejected(&nzb, key.generation).await;
}

#[allow(clippy::unwrap_used)] // A failed read fails this test.
async fn check_read(
    db: &infinidysk_db::Db,
    pool: Arc<Client>,
    bytes: &[u8],
    seek: usize,
    cache: Option<Arc<infinidysk_stream::Cache>>,
) {
    use infinidysk_vfs::{Delivery, Origin, Vfs};
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

    let vfs = Vfs::new(
        db.clone(),
        pool,
        infinidysk_stream::Budget::new(4 << 20),
        1 << 20,
        "/mnt",
    );
    let vfs = if let Some(cache) = cache {
        vfs.with_cache(cache)
    } else {
        vfs
    };
    let node = vfs
        .lookup("/content/tv/input/input.mkv")
        .await
        .unwrap()
        .unwrap();
    let mut handle = vfs
        .open(
            &node,
            Origin {
                delivery: Delivery::WebDav,
                client: "test".into(),
                player: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    let mut read = Vec::new();
    handle.read_to_end(&mut read).await.unwrap();
    assert!(read == bytes);
    handle
        .seek(std::io::SeekFrom::Start(seek as u64))
        .await
        .unwrap();
    handle.read_exact(&mut read[..20_002]).await.unwrap();
    assert!(read[..20_002] == bytes[seek..seek + 20_002]);
}

#[tokio::test]
async fn a_repeated_id_on_two_providers_can_supply_both_ranges_during_verification() {
    let mut parts = post("a", "a.bin", &data(100_000), 20_000);
    let small = post("b", "b.bin", &data(8192), 3000);
    let listed = [0, 4, 1, 3, 4].map(|i| parts[i].clone());
    let nzb = document(&[("one", &listed), ("two", &small)]);
    let mut missing = parts.remove(2);
    missing.message_id.clone_from(&parts[3].message_id);
    let primary = LoopbackServer::start(parts.into_iter().chain(small))
        .await
        .unwrap();
    let secondary = LoopbackServer::start([missing]).await.unwrap();
    let reader = metadata();
    let set = reader.sets()[0];
    let result = infinidysk_queue::repair::execute(
        &two_providers(&primary, &secondary),
        Arc::new(nzb),
        Arc::new(reader),
        set,
        limits(),
        false,
        infinidysk_queue::repair::Context::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.verified_bytes, 108_192);
    assert_eq!(result.patches.len(), 0);
    assert!(secondary.body_commands() >= 2);
}

#[tokio::test]
async fn surplus_entries_leave_only_separately_bounded_omissions() {
    let a = post("a", "a.bin", &data(100_000), 10_000);
    let b = post("b", "b.bin", &data(8192), 3000);
    let server = LoopbackServer::start(a.iter().chain(&b).cloned())
        .await
        .unwrap();
    let reader = metadata();
    let set = reader.repair_set(reader.sets()[0]).unwrap();
    for gaps in [&[][..], &[2, 6]] {
        let mut listed = a
            .iter()
            .enumerate()
            .filter(|(i, _)| !gaps.contains(i))
            .map(|(_, part)| part.clone())
            .collect::<Vec<_>>();
        listed.insert(1, a[4].clone());
        listed.push(a[9].clone());
        let nzb = document(&[("one", &listed), ("two", &b)]);
        let layouts = resolve(
            &client(&server),
            &nzb,
            &set,
            limits(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let parts = layouts.iter().find(|l| l.file() == 0).unwrap().articles();
        assert_eq!(parts.len(), a.len());
        for (i, part) in parts.iter().enumerate() {
            let start = i as u64 * 10_000;
            assert_eq!(part.range, start..start + 10_000);
            assert_eq!(
                part.id.as_ref(),
                (!gaps.contains(&i)).then_some(&a[i].message_id)
            );
            assert_eq!(part.damage, gaps.contains(&i).then_some(Damage::Omitted));
        }
    }
}

#[tokio::test]
async fn a_repost_cannot_cover_conflicting_bytes_or_insufficient_parity() {
    use infinidysk_queue::repair;
    for conflict in [false, true] {
        let mut bytes = data(100_000);
        let mut a = post("a", "a.bin", &bytes, 20_000);
        let b = post("b", "b.bin", &data(8192), 3000);
        if conflict {
            bytes[90_000] ^= 1;
        }
        // Both copies have valid yEnc checksums. Only one matches the source.
        let extra = post("extra", "a.bin", &bytes, 20_000).pop().unwrap();
        a.remove(2);
        a.insert(1, extra);
        let nzb = document(&[("one", &a), ("two", &b)]);
        let server = LoopbackServer::start(a.into_iter().chain(b)).await.unwrap();
        let reader = metadata();
        let set = reader.sets()[0];
        let (context, phases) = recorded();
        let error = repair::execute(
            &client(&server),
            Arc::new(nzb),
            Arc::new(reader),
            set,
            limits(),
            false,
            context,
            &CancellationToken::new(),
        )
        .await
        .err();
        if conflict {
            assert!(
                matches!(
                    error,
                    Some(Error::Unavailable("copies of a posted part disagree"))
                ),
                "{error:?}"
            );
        } else {
            // Six damaged slices, only three recovery rows.
            assert!(
                matches!(
                    error,
                    Some(Error::Content(infinidysk_par2::Error::InsufficientRecovery))
                ),
                "{error:?}"
            );
            assert_eq!(
                counts(&phases),
                [
                    (Phase::Sources, 2, 2),
                    (Phase::Slices, 27, 27),
                    (Phase::Recovery, 3, 6),
                ],
                "too few rows never start a reconstruction"
            );
        }
    }
}

/// A repair of an article that the NZB lists says nothing about the other articles of the
/// file. The retry checks them all, also once PAR2 is off.
#[tokio::test]
async fn a_repaired_listed_article_never_publishes_a_changed_neighbour() {
    use infinidysk_db::{Db, JobStatus, repair::Owner};
    use infinidysk_nntp::{RepairKey, patch::Store};
    use infinidysk_queue::{Queue, Submission, repair};

    let mut bytes = data(100_000);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let blocks = bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
    let set = build_set(&[("clip.mkv", blocks)], 1, &[0, 1, 2, 3, 4]);
    let listing = post("a", "clip.mkv", &bytes, 20_000);
    let index = post("p", "set.par2", &set.index, 20_000);
    let rows = post("r", "set.vol0+5.par2", &set.recovery.concat(), 20_000);
    let mut xml = document_xml(&[
        ("clip.mkv", &listing),
        ("set.par2", &index),
        ("set.vol0+5.par2", &rows),
    ]);
    for article in listing.iter().chain(&index).chain(&rows) {
        let size = format!("bytes=\"{}\"", article.wire.len());
        xml = xml.replacen("bytes=\"1\"", &size, 1);
    }
    let missing = &listing[2].message_id;
    // Every available article as a provider serves it, with its own valid CRC.
    let serve = |changes: &[usize], conflict: bool| {
        let mut now = bytes.clone();
        for &at in changes {
            now[at] ^= 1;
        }
        let mut articles = post("a", "clip.mkv", &now, 20_000);
        if conflict {
            replace_wire(&mut articles[0], b"part=1 total=", b"part=2 total=");
            replace_wire(&mut articles[3], b"part=4 total=", b"part=5 total=");
        }
        let left = articles.into_iter().filter(|a| a.message_id != *missing);
        LoopbackServer::start(left.chain(index.clone()).chain(rows.clone()))
    };
    // The first article hides the file from PAR2. No sample reads the one after the gap.
    for (change, conflict) in [
        (None, false),
        (Some(100), false),
        (Some(60_143), false),
        (None, true),
    ] {
        for (offsets, still_on) in [(false, true), (true, true), (false, false)] {
            let case = format!(
                "change {change:?}, conflict {conflict}, offsets {offsets}, PAR2 {still_on}"
            );
            let server = serve(&[], false).await.unwrap();
            let root = tempfile::tempdir().unwrap();
            let url = format!("sqlite:{}", root.path().join("data.sqlite").display());
            let db = Db::connect(&url).await.unwrap();
            let store = Store::open(&root.path().join("store"), 1_000_000).unwrap();
            let pool = client(&server);
            let queue = Queue::new(db.clone(), Arc::clone(&pool));
            queue.enable_par2();
            queue.update_rules(|rules| rules.check_percent = 100);
            let submission = Submission {
                file_name: "input.nzb",
                category: "tv",
                priority: 0,
                post_processing: 0,
            };
            let id = queue.enqueue(&submission, xml.as_bytes()).await.unwrap();
            assert!(queue.process_next().await);
            let now = infinidysk_db::now_ms();
            let job = db.claim_par2(now).await.unwrap().unwrap();
            let source = db.repair_source(Owner::Queue(id)).await.unwrap().unwrap();
            let nzb = Arc::new(nzb::parse(xml.as_bytes()).unwrap());
            let cancel = CancellationToken::new();
            let (reader, remaining, _) = repair::discover(&pool, &nzb, limits(), &cancel)
                .await
                .unwrap();
            let context = repair::Context {
                source: Some((source.nzb(), source.generation())),
                ..repair::Context::default()
            };
            let reader = Arc::new(reader);
            let result = repair::execute(
                &pool, nzb, reader, set.id, remaining, false, context, &cancel,
            )
            .await
            .unwrap();
            let [(patch, payload)] = &result.patches[..] else {
                panic!("one article is missing")
            };
            assert_eq!(patch.source.message_id.as_ref(), Some(missing));
            let receipt = store.write(patch, payload, || false).unwrap();
            let patches = std::slice::from_ref(patch);
            assert!(
                db.publish_repair(receipt, &source, patches, None)
                    .await
                    .unwrap()
            );
            db.finish_par2(job.claim(), 3, "repaired", 0, 0, now, None, 0)
                .await
                .unwrap();

            let server = serve(change.as_slice(), conflict).await.unwrap();
            // Nothing is read again while the storage of the repair is out of reach.
            let pool = client(&server);
            pool.set_repairs(Box::new(|_| {
                Some(Box::pin(async {
                    Err(infinidysk_nntp::Error::RepairUnavailable)
                }))
            }));
            let queue = Queue::new(db.clone(), pool);
            assert!(queue.process_next().await);
            assert!(db.history_entry(id).await.unwrap().is_none(), "{case}");
            assert_eq!(server.body_commands(), 0, "{case}");
            db.requeue_stuck(id, "due now").await.unwrap();

            // Only the primary passes the proof. The backup has the NZB numbers
            // but different bytes both in the header and after the gap.
            let backup = if conflict {
                Some(serve(&[17_143, 60_143], false).await.unwrap())
            } else {
                None
            };
            let pool = backup
                .as_ref()
                .map_or_else(|| client(&server), |b| two_providers(&server, b));
            let cache = Arc::new(infinidysk_stream::Cache::new(true, 4 << 20));
            cache.attach(&pool);
            // Cover both a cold retry and copies cached by a previous import.
            if offsets && let Some(other) = &backup {
                let earlier = client(other);
                for i in [0, 3] {
                    let id = &listing[i].message_id;
                    cache.insert(id, &earlier.sized_body(id).await.unwrap());
                }
            }
            let patches = db.clone();
            pool.set_repairs(Box::new(move |key| {
                let RepairKey::Article(id) = key else {
                    return None;
                };
                let (db, store, id) = (patches.clone(), store.clone(), id.to_owned());
                Some(Box::pin(async move {
                    let found = db.article_repairs(&id).await.unwrap();
                    Ok(found.first().map(|patch| store.read(patch).unwrap()))
                }))
            }));
            let queue = Queue::new(db.clone(), Arc::clone(&pool));
            if still_on {
                queue.enable_par2();
            }
            queue.update_rules(|rules| {
                rules.check_percent = 5;
                rules.verify_article_offsets = offsets;
            });
            assert!(queue.process_next().await);
            let history = db.history_entry(id).await.unwrap().unwrap();
            if change.is_some() {
                assert_eq!(history.status, JobStatus::Failed, "{case}");
                let message = history.fail_message.unwrap();
                assert!(
                    message.ends_with("the NZB lacks segments of this file"),
                    "{case}: {message}"
                );
            } else {
                assert_eq!(history.status, JobStatus::Completed, "{case}: {history:?}");
                check_read(&db, pool, &bytes, 39_999, Some(cache)).await;
                if let Some(backup) = backup {
                    let counts = backup.body_counts();
                    for i in [0, 3] {
                        assert_eq!(
                            counts.get(&listing[i].message_id).copied().unwrap_or(0),
                            usize::from(offsets),
                            "{case}"
                        );
                    }
                }
            }
            db.close().await;
        }
    }
}

/// The repair names the file by its PAR2 ID and one listed article. Neither a short first
/// article nor the lost index of its set may refuse an intact file.
#[tokio::test]
async fn a_repaired_listed_article_finds_its_file_without_a_prefix_or_an_index() {
    use infinidysk_nntp::{Body, RepairKey};
    use infinidysk_queue::import::{self, Imported, Rules};

    let mut bytes = data(100_000);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let blocks = bytes.chunks(4_000).map(<[u8]>::to_vec).collect();
    let set = build_set(&[("clip.mkv", blocks)], 1, &[0]);
    // The other set describes a file of the same name, length and start, so of the same ID.
    let mut later = bytes.clone();
    later[90_000] ^= 1;
    let blocks = later.chunks(4_000).map(<[u8]>::to_vec).collect();
    let notes = vec![vec![7; 4_000]];
    let other = build_set(&[("clip.mkv", blocks), ("notes.txt", notes)], 1, &[]);
    assert_ne!(set.id, other.id);
    let posted = post("a", "abc123", &bytes, 10_000);
    // The description follows a recovery slice longer than an article.
    let volume = [&set.recovery[0][..], &set.index].concat();
    let volume = post("v", "one.vol0+1.par2", &volume, 3_000);
    let index = post("p", "two.par2", &other.index, 20_000);
    let nzb = document(&[
        ("abc123", &posted),
        ("two.par2", &index),
        ("one.vol0+1.par2", &volume),
    ]);
    let missing = posted[4].message_id.clone();
    let served = [&posted[..4], &posted[5..], &index, &volume].concat();
    let server = LoopbackServer::start(served).await.unwrap();
    let pool = client(&server);
    let patch = Body {
        data: bytes[40_000..50_000].to_vec().into(),
        offset: 40_000,
        file_size: 100_000,
        announced: 10_000,
        part: Some(5),
        total: Some(10),
    };
    let id = missing.clone();
    pool.set_repairs(Box::new(move |key| {
        if !matches!(key, RepairKey::Article(wanted) if wanted == id) {
            return None;
        }
        let patch = patch.clone();
        Some(Box::pin(async { Ok(Some(patch)) }))
    }));
    let source = infinidysk_core::repair::Source {
        set: set.id,
        file: infinidysk_par2::read(&set.index).files[0].id,
        range: infinidysk_core::ByteRange {
            start: 40_000,
            end: 50_000,
        },
        file_length: 100_000,
        message_id: Some(missing.clone()),
        part: Some(5),
        total: Some(10),
    };
    let result = import::import(
        &pool,
        &nzb,
        "input",
        "tv",
        &Rules::default(),
        None,
        Arc::default(),
        None,
        Some((infinidysk_core::BlobId::new(), 0)),
        true,
        &infinidysk_db::repair::Committed {
            listed: [(missing, source)].into(),
            ..Default::default()
        },
    )
    .await;
    let Ok(Imported::Files { outputs, .. }) = result else {
        panic!("an intact repaired file should import: {:?}", result.err())
    };
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].path, ["input.mkv"]);
}

/// Another file of the same NZB can be repaired while the import runs. The article it saved
/// may have been served to this import, whose file was not checked in full.
#[tokio::test]
async fn a_repair_saved_during_the_import_sends_it_back() {
    use infinidysk_core::{ByteRange, PatchId, repair::Patch};
    use infinidysk_db::{Db, repair::Owner};
    use infinidysk_queue::{Queue, Submission};

    let mut bytes = data(100_000);
    bytes[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    let articles = post("a", "clip.mkv", &bytes, 20_000);
    let xml = document_xml(&[("clip.mkv", &articles)]);
    let ids: Vec<_> = articles.iter().map(|a| a.message_id.clone()).collect();
    let server = LoopbackServer::start(articles).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", root.path().join("data.sqlite").display());
    let db = Db::connect(&url).await.unwrap();
    let queue = Queue::new(db.clone(), client(&server));
    queue.enable_par2();
    let submission = Submission {
        file_name: "input.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&submission, xml.as_bytes()).await.unwrap();
    let source = db.repair_source(Owner::Queue(id)).await.unwrap().unwrap();
    let patch = Patch {
        id: PatchId::new(),
        source: infinidysk_core::repair::Source {
            set: [1; 16],
            file: [2; 16],
            range: ByteRange {
                start: 40_000,
                end: 60_000,
            },
            file_length: 100_000,
            message_id: Some(ids[2].clone()),
            part: Some(3),
            total: Some(5),
        },
        sha256: [3; 32],
    };
    let (arrived, release) = server.hold_article(&ids[0]);
    let (ran, ()) = tokio::join!(queue.process_next(), async {
        arrived.await.unwrap();
        assert!(db.publish_patches((), &source, &[patch]).await.unwrap());
        release.send(()).unwrap();
    });
    assert!(ran);
    assert!(db.history_entry(id).await.unwrap().is_none());
    assert_eq!(
        db.queue().await.unwrap()[0].last_error.as_deref(),
        Some("PAR2 completed during the import.")
    );
    db.close().await;
}
