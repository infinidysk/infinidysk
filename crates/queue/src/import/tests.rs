use infinidysk_core::{ByteRange, Segment, Segments};

use super::archive::key;
use super::check::check_ready;
use super::*;

const POSTED: Origin = Origin {
    source: NameSource::Subject,
    set: None,
};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../archive/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn held_bodies_serve_only_the_bytes_they_keep() {
    let data: Bytes = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let tail = 100_000 - TAIL;
    let held = Held::cut(0, Bytes::copy_from_slice(&data), HEAD, tail);
    assert_eq!(held.len, 100_000);
    assert_eq!(held.head.len() + held.tail.len(), HEAD + TAIL);
    assert!(held.data().is_none());
    assert_eq!(held.get(0..8), Some(&data[..8]));
    let tail = tail as u64;
    assert_eq!(
        held.get(tail..tail + 14),
        Some(&data[100_000 - TAIL..][..14])
    );
    assert_eq!(held.get(99_986..100_000), Some(&data[99_986..]));
    let edge = HEAD as u64;
    assert_eq!(held.get(edge - 1..edge + 1), None);
    assert_eq!(held.get(tail - 1..tail + 1), None);
    let head_only = Held::cut(0, Bytes::copy_from_slice(&data), HEAD, 100_000);
    assert_eq!(head_only.get(99_999..100_000), None);
    assert!(head_only.data().is_none());
    // Nothing between the ends: the body stays whole.
    let short = Held::cut(0, Bytes::copy_from_slice(&data), HEAD, HEAD);
    assert_eq!(short.data(), Some(&data));
}

#[test]
fn a_body_the_cache_also_holds_is_cut_only_once_the_cache_lets_go() {
    let data: Bytes = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    // A whole body as the network decodes it, and the cache's handle to it.
    let body = Bytes::from(data.to_vec());
    let cached = body.clone();
    let mut held = Held::cut(0, body, HEAD, 100_000 - TAIL);
    held.settle();
    assert_eq!(held.data(), Some(&data), "kept whole, no copy of its ends");
    assert_eq!(held.head.as_ptr(), cached.as_ptr());
    assert_eq!(held.get(50_000..50_010), Some(&data[50_000..50_010]));
    drop(cached);
    held.settle();
    assert!(held.data().is_none());
    assert_eq!(held.head.len() + held.tail.len(), HEAD + TAIL);
    assert_eq!(held.get(99_990..100_000), Some(&data[99_990..]));
}

#[test]
fn only_later_volumes_keep_just_their_ends() {
    for (name, later) in [
        ("Rar4.multi.part01.rar", false),
        ("Rar4.multi.part02.rar", true),
        ("Rar5.multi.none.part01.rar", false),
        ("Rar5.multi.none.part03.rar", true),
    ] {
        let data = fixture(name);
        // The headers decide; an obfuscated name says nothing. The first article of a
        // volume posted in several.
        let head = &data[..4_000];
        assert_eq!(later_volume(head), later, "{name}");
    }
    // Only RAR volumes are cut: other sets are read as on main.
    assert!(scan(&[0; 64]).is_none());
    // Nor volumes whose member is itself an archive volume.
    let same = rar5_member_renamed(&fixture("Rar5.multi.none.part03.rar"), "plain1.bin");
    assert!(
        later_volume(&same[..4_000]),
        "the renamed header still scans"
    );
    for inner in ["inner1.rar", "dd/in1.rar", "abc.7z.001", "inner1.r00"] {
        let data = rar5_member_renamed(&fixture("Rar5.multi.none.part03.rar"), inner);
        assert!(scan(&data[..4_000]).is_none(), "{inner}");
    }
    assert!(scan(PAR2_MAGIC).is_none());
}

/// `data`, a RAR5 volume whose member `stored.bin` is renamed to `name` of the same
/// length, with its header CRC fixed.
fn rar5_member_renamed(data: &[u8], name: &str) -> Vec<u8> {
    const OLD: &[u8] = b"stored.bin";
    assert_eq!(name.len(), OLD.len());
    let mut data = data.to_vec();
    let at_name = data.windows(OLD.len()).position(|w| w == OLD).unwrap();
    // The header holding the name: its CRC covers its size field and the header.
    let covered = |data: &[u8], at: usize| {
        let (mut size, mut n) = (0, 0);
        while data[at + 4 + n] & 0x80 != 0 {
            size |= usize::from(data[at + 4 + n] & 0x7f) << (7 * n);
            n += 1;
        }
        size |= usize::from(data[at + 4 + n]) << (7 * n);
        at + 4..at + 5 + n + size
    };
    let at = (8..at_name)
        .find(|&at| {
            let r = covered(&data, at);
            r.end > at_name
                && r.end <= data.len()
                && simd_yenc::crc32(0, &data[r])
                    == u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
        })
        .unwrap();
    data[at_name..at_name + OLD.len()].copy_from_slice(name.as_bytes());
    let crc = simd_yenc::crc32(0, &data[covered(&data, at)]);
    data[at..at + 4].copy_from_slice(&crc.to_le_bytes());
    data
}

fn later_volume(head: &[u8]) -> bool {
    scan(head).is_some_and(|s| s.later)
}

#[test]
fn the_scan_of_a_later_volume_resumes_where_its_member_chunk_ends() {
    for name in ["Rar4.multi.part02.rar", "Rar5.multi.none.part03.rar"] {
        let data = fixture(name);
        let s = scan(&data[..4_000]).unwrap();
        let rar::Step::Entry(e) = rar::Scanner::new().next(0, &data).unwrap() else {
            panic!("{name} opens with a member")
        };
        assert!(s.later);
        assert_eq!(s.resume, e.data.end, "{name}");
        assert!(s.read <= e.data.start + 64, "{name}: {} read", s.read);
    }
}

/// Clears `clear` in the flags of the RAR4 block at `at` and fixes its header CRC.
fn rar4_clear_flags(data: &mut [u8], at: usize, clear: u16) {
    let flags = u16::from_le_bytes([data[at + 3], data[at + 4]]) & !clear;
    data[at + 3..at + 5].copy_from_slice(&flags.to_le_bytes());
    let size = usize::from(u16::from_le_bytes([data[at + 5], data[at + 6]]));
    let crc = (simd_yenc::crc32(0, &data[at + 2..at + size]) & 0xffff) as u16;
    data[at..at + 2].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn a_rar_volume_is_later_only_when_its_first_member_continues_into_the_next_article() {
    // RAR 2.x never sets the main header's first-volume flag (0x0100): the first
    // volume is still not later.
    let mut first = fixture("Rar4.multi.part01.rar");
    rar4_clear_flags(&mut first, 7, 0x0100);
    let mut scanner = rar::Scanner::new();
    assert!(matches!(
        scanner.next(0, &first[..4_000]),
        Ok(rar::Step::Entry(_))
    ));
    assert!(!scanner.volume().first, "the fixture now reads as RAR 2.x");
    assert!(!later_volume(&first[..4_000]));

    // A later volume opening with a new member, not the rest of one: its header is
    // read again for the member's first health check.
    let mut later = fixture("Rar4.multi.part02.rar");
    let main = usize::from(u16::from_le_bytes([later[12], later[13]]));
    rar4_clear_flags(&mut later, 7 + main, 0x0001);
    assert!(!later_volume(&later[..4_000]));

    // The continued member ends inside this article: the next member's header follows
    // within it, past what a cut article would keep.
    let whole = fixture("Rar4.multi.part02.rar");
    assert!(later_volume(&whole[..4_000]));
    assert!(!later_volume(&whole));
}

/// Plans `files` posted in `article`-byte articles from a loopback server.
async fn plan_posted(
    files: &[(String, Vec<u8>)],
    article: usize,
) -> (
    infinidysk_testkit::LoopbackServer,
    Arc<Job>,
    Nzb,
    Vec<Output>,
) {
    plan_cached(files, article, None).await
}

/// [`plan_posted`] with every body a provider serves also held in `cache`, as the
/// segment cache does.
async fn plan_cached(
    files: &[(String, Vec<u8>)],
    article: usize,
    cache: Option<Arc<Mutex<Vec<Bytes>>>>,
) -> (
    infinidysk_testkit::LoopbackServer,
    Arc<Job>,
    Nzb,
    Vec<Output>,
) {
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{LoopbackServer, post};

    let mut articles = Vec::new();
    let mut nzb = Nzb::default();
    for (i, (name, data)) in files.iter().enumerate() {
        let posted = post(&format!("v{i}"), name, data, article);
        nzb.files.push(nzb::File {
            subject: name.clone(),
            date: None,
            segments: posted
                .iter()
                .zip(1..)
                .map(|(a, number)| nzb::Segment {
                    id: a.message_id.clone(),
                    bytes: u32::try_from(article).unwrap(),
                    number,
                })
                .collect(),
            gap: false,
        });
        articles.extend(posted);
    }
    let server = LoopbackServer::start(articles).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: "test".to_owned(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    if let Some(cache) = cache {
        client.set_sink(Box::new(move |_, _, body, _| {
            cache.lock().unwrap().push(body.data.clone());
        }));
    }
    let job = job(
        &client,
        &Rules::default(),
        None,
        Arc::default(),
        None,
        None,
        false,
    );
    let (outputs, _) = plan(&job, &nzb, 0, Instant::now(), &mut Timings::default(), &[])
        .await
        .unwrap();
    (server, job, nzb, outputs)
}

/// Bytes the job holds now.
fn held_bytes(job: &Job) -> usize {
    job.bodies()
        .entries
        .values()
        .map(|held| held.head.len() + held.tail.len())
        .sum()
}

/// Bytes the job holds after a sweep.
fn kept(job: &Job) -> usize {
    job.sweep();
    held_bytes(job)
}

fn ranges(output: &Output) -> Vec<(u64, u64)> {
    let FileMeta::Multipart(m) = &output.meta else {
        panic!("a set member is multipart")
    };
    m.parts.iter().map(|p| (p.data.start, p.data.end)).collect()
}

#[tokio::test]
async fn a_rar_set_keeps_only_the_ends_of_articles_read_for_headers() {
    // Two articles per volume; the first longer than its kept start.
    const ARTICLE: usize = 60_000;
    let vols: Vec<_> = (1..=3)
        .map(|i| {
            (
                format!("q7x2m9p4{i}"),
                fixture(&format!("Rar5.multi.none.part0{i}.rar")),
            )
        })
        .collect();
    let (server, job, nzb, outputs) = plan_posted(&vols, ARTICLE).await;

    let [output] = &outputs[..] else {
        panic!("one member")
    };
    assert_eq!(
        ranges(output),
        [(44, 100_044), (45, 100_045), (49, 100_049)]
    );
    // Each volume's first and last article, once.
    assert_eq!(server.body_commands(), 6);
    // The member starts in the first volume's first article, kept whole; later
    // volumes keep the start of theirs. Last articles shorter than both ends stay whole.
    let lasts: usize = vols.iter().map(|(_, v)| v.len() - ARTICLE).sum();
    assert_eq!(kept(&job), ARTICLE + 2 * HEAD + lasts);

    // A reader of whole bodies gets the whole article, read again.
    let id = &nzb.files[1].segments[0].id;
    let body = job.body(id, None).await.unwrap();
    assert_eq!(body.as_ref(), &vols[1].1[..ARTICLE]);
    assert_eq!(server.body_commands(), 7);
}

#[tokio::test]
async fn a_read_between_the_kept_ends_leaves_the_article_cut() {
    const ARTICLE: usize = 60_000;
    let vols: Vec<_> = (1..=3)
        .map(|i| {
            (
                format!("q7x2m9p4{i}"),
                fixture(&format!("Rar5.multi.none.part0{i}.rar")),
            )
        })
        .collect();
    let (server, job, _, outputs) = plan_posted(&vols, ARTICLE).await;
    let kept_before = kept(&job);
    let member = Volume::of(outputs[0].path.join("/"), &outputs[0].meta);
    // Member byte 130,000 is volume 2's byte 30,045: inside its first article, past
    // the kept start.
    let read = member.read(&job, 130_000, 10).await.unwrap();
    assert_eq!(read, vols[1].1[30_045..30_055]);
    assert_eq!(server.body_commands(), 7);
    assert_eq!(
        kept(&job),
        kept_before,
        "the refetched article is cut again"
    );
}

#[tokio::test]
async fn a_later_volume_posted_in_one_article_stays_whole() {
    // One article per volume; the last volume ends with its member chunk, no
    // end-of-archive block.
    let mut vols: Vec<_> = (1..=3)
        .map(|i| {
            (
                format!("q7x2m9p4{i}"),
                fixture(&format!("Rar5.multi.none.part0{i}.rar")),
            )
        })
        .collect();
    let last = &mut vols[2].1;
    let rar::Step::Entry(e) = rar::Scanner::new().next(0, last).unwrap() else {
        panic!("the volume opens with a member")
    };
    last.truncate(usize::try_from(e.data.end).unwrap());
    let (server, job, _, outputs) = plan_posted(&vols, 200_000).await;
    assert_eq!(server.body_commands(), 3);
    let member = Volume::of(outputs[0].path.join("/"), &outputs[0].meta);
    check_ready(&job, &member).await.unwrap();
    assert_eq!(
        server.body_commands(),
        3,
        "the last byte is read from the kept article"
    );
}

#[tokio::test]
async fn articles_the_segment_cache_holds_are_not_copied_until_it_lets_go() {
    const ARTICLE: usize = 60_000;
    let vols: Vec<_> = (1..=3)
        .map(|i| {
            (
                format!("q7x2m9p4{i}"),
                fixture(&format!("Rar5.multi.none.part0{i}.rar")),
            )
        })
        .collect();
    let cache = Arc::new(Mutex::new(Vec::new()));
    let (server, job, nzb, outputs) = plan_cached(&vols, ARTICLE, Some(Arc::clone(&cache))).await;
    assert_eq!(outputs.len(), 1);
    assert_eq!(server.body_commands(), 6);
    // Every body is the cache's allocation: the job adds no bytes of its own.
    let whole: usize = vols.iter().map(|(_, v)| v.len()).sum();
    assert_eq!(kept(&job), whole);
    {
        let cached = cache.lock().unwrap();
        assert!(job.bodies().entries.values().all(|held| {
            held.data()
                .is_some_and(|data| cached.iter().any(|c| c.as_ptr() == data.as_ptr()))
        }));
    }
    // The cache lets go. A reader of whole bodies still gets one the job holds whole.
    cache.lock().unwrap().clear();
    let later = &nzb.files[1].segments[0].id;
    let body = job.body(later, None).await.unwrap();
    assert_eq!(body.as_ref(), &vols[1].1[..ARTICLE]);
    drop(body);
    assert_eq!(server.body_commands(), 6);
    // A read of one article cuts that one only.
    assert_eq!(
        job.held(later, infinidysk_nntp::Expect::at(0), 0..8)
            .unwrap()
            .0,
        vols[1].1[..8],
        "served from the kept start"
    );
    assert_eq!(held_bytes(&job), whole - (ARTICLE - HEAD));
    // The next sweep cuts the rest: the job keeps only what later steps read, as
    // without a cache.
    let lasts: usize = vols.iter().map(|(_, v)| v.len() - ARTICLE).sum();
    assert_eq!(kept(&job), ARTICLE + 2 * HEAD + lasts);
}

#[tokio::test]
async fn bodies_the_cache_lets_go_of_are_cut_as_the_job_grows() {
    let job = job(
        &Arc::new(Client::new([])),
        &Rules::default(),
        None,
        Arc::default(),
        None,
        None,
        false,
    );
    let body = || Bytes::from(vec![7; 100_000]);
    let cut = |data: Bytes| Held::cut(0, data, HEAD, 100_000 - TAIL);
    // The cache holds every body while the job takes it.
    let mut cache = Vec::new();
    for i in 1..SWEEP_EVERY {
        let data = body();
        cache.push(data.clone());
        job.hold(format!("{i}@loopback"), cut(data));
    }
    cache.clear();
    // Nothing reads them again; one that replaces a body does not count as growth.
    job.hold("1@loopback".into(), Held::whole(0, body()));
    assert_eq!(held_bytes(&job), (SWEEP_EVERY - 1) * 100_000);
    job.hold("more@loopback".into(), Held::whole(0, body()));
    assert_eq!(
        held_bytes(&job),
        2 * 100_000 + (SWEEP_EVERY - 2) * (HEAD + TAIL)
    );
}

#[tokio::test]
async fn growth_sweeps_visit_a_linear_number_of_entries() {
    let job = job(
        &Arc::new(Client::new([])),
        &Rules::default(),
        None,
        Arc::default(),
        None,
        None,
        false,
    );
    let mut next = SWEEP_EVERY;
    let mut visits = 0;
    for len in 1..=100_000 {
        job.hold(len.to_string(), Held::whole(0, Bytes::new()));
        let scheduled = job.bodies().next_sweep;
        if scheduled != next {
            assert_eq!(len, next);
            visits += len;
            next = scheduled;
        }
    }
    assert!(visits > 100_000 && visits < 70 * 100_000);
}

#[tokio::test]
async fn blocked_file_sharing_a_first_article_preserves_the_wanted_body() {
    let (server, job, mut nzb, _) = plan_posted(&[("a.mkv".into(), vec![7; 500])], 1_000).await;
    let mut blocked = nzb.files[0].clone();
    blocked.subject = "a.nfo".into();
    nzb.files.push(blocked);
    let (outputs, _) = plan(&job, &nzb, 0, Instant::now(), &mut Timings::default(), &[])
        .await
        .unwrap();
    let [output] = &outputs[..] else {
        panic!("only the wanted file is imported")
    };
    let before = server.body_commands();
    let volume = Volume::of(output.path.join("/"), &output.meta);
    assert_eq!(volume.read(&job, 0, 1).await.unwrap(), [7]);
    assert_eq!(server.body_commands(), before);
}

#[tokio::test]
async fn split_sets_and_plain_files_keep_their_articles_whole() {
    // Three articles per volume, each longer than both ends together.
    const ARTICLE: usize = 100_000;
    let data: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
    let vols: Vec<_> = data
        .chunks(300_000)
        .zip(1..)
        .map(|(v, i)| (format!("a.mkv.{i:03}"), v.to_vec()))
        .collect();
    let (server, job, _, outputs) = plan_posted(&vols, ARTICLE).await;
    let [output] = &outputs[..] else {
        panic!("one joined file")
    };
    assert_eq!(ranges(output), [(0, 300_000), (0, 300_000)]);
    assert_eq!(server.body_commands(), 4);
    // Each volume's first and last article, whole: media structure reads land there.
    assert_eq!(kept(&job), 4 * ARTICLE);

    // A plain MP4 keeps its last article whole: its `moov` may start anywhere in it.
    let mut mp4 = data[..300_000].to_vec();
    mp4[4..8].copy_from_slice(b"ftyp");
    let (server, job, _, _) = plan_posted(&[("a.mp4".to_owned(), mp4)], ARTICLE).await;
    assert_eq!(server.body_commands(), 2);
    assert_eq!(kept(&job), 2 * ARTICLE);
}

#[tokio::test]
async fn omitted_import_checks_and_member_reads_keep_distinct_posted_identities() {
    use infinidysk_nntp::RepairKey;
    let nzb = BlobId::new();
    let corrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fault = Arc::clone(&corrupt);
    let client = Arc::new(Client::new([]));
    client.set_repairs(Box::new(move |key| {
        let (data, offset, file_size) = match key {
            RepairKey::Omitted(key)
                if key.nzb == nzb
                    && key.generation == 0
                    && key.set == [7; 16]
                    && key.range
                        == (ByteRange {
                            start: 128,
                            end: 131,
                        }) =>
            {
                let data = if key.file == [1; 16] {
                    b"abc"
                } else if key.file == [2; 16] {
                    b"xyz"
                } else {
                    return None;
                };
                (data.as_slice(), 128, 200)
            }
            RepairKey::Article("named@loopback") => (&b"new"[..], 0, 3),
            _ => return None,
        };
        let corrupt = fault.load(Ordering::Relaxed);
        Some(Box::pin(async move {
            if corrupt {
                return Err(infinidysk_nntp::Error::Repair("stored article is corrupt"));
            }
            Ok(Some(Body {
                provider: None,
                inferred: None,
                announced: data.len() as u64,
                data: Bytes::from_static(data),
                offset,
                file_size,
                part: None,
                total: None,
            }))
        }))
    }));
    let mut job = Arc::new(Job {
        client,
        source: Some((nzb, 0)),
        repair: true,
        inspection: None,
        requests: Semaphore::new(CONCURRENCY),
        progress: Arc::new(Progress::default()),
        verify_article_offsets: false,
        blocklist: vec![],
        bodies: Mutex::default(),
        password: None,
        keys: Mutex::default(),
        waits: Mutex::default(),
    });
    job.bodies()
        .entries
        .insert(String::new(), Held::whole(0, Bytes::from_static(b"bad")));
    job.bodies().entries.insert(
        "named@loopback".into(),
        Held::whole(0, Bytes::from_static(b"old")),
    );
    let output = |file: u8| Output {
        path: vec![format!("source-{file}.bin")],
        origin: POSTED,
        meta: FileMeta::Multipart(MultipartFile {
            parts: vec![FilePart {
                segments: Segments {
                    items: vec![Segment {
                        id: String::new(),
                        size: 3,
                        fallbacks: vec![],
                    }],
                    sizes_trusted: true,
                    ..Segments::default()
                },
                offset: 128,
                data: ByteRange {
                    start: 128,
                    end: 131,
                },
                split_after: false,
                proof: Some(Par2Proof {
                    set_id: Some([7; 16]),
                    file_id: [file; 16],
                    file_length: 200,
                    slice_size: 4,
                    slice_md5: vec![],
                    slice_crc32: vec![],
                    file_md5: [3; 16],
                    md5_16k: [4; 16],
                }),
            }],
            crypt: None,
        }),
    };
    let outputs = check_articles(&job, vec![output(1), output(2)], 1)
        .await
        .unwrap();
    assert_eq!(outputs.len(), 2);
    for (output, expected) in outputs.iter().zip([b"abc", b"xyz"]) {
        assert_eq!(
            Volume::of(output.path.join("/"), &output.meta)
                .read(&job, 0, 3)
                .await
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        job.body("named@loopback", Some(Expect::at(0)))
            .await
            .unwrap()
            .as_ref(),
        b"new"
    );
    assert_eq!(
        job.bodies()
            .entries
            .get("")
            .unwrap()
            .data()
            .unwrap()
            .as_ref(),
        b"bad"
    );
    corrupt.store(true, Ordering::Relaxed);
    assert!(matches!(
        check_articles(&job, vec![output(1)], 100).await,
        Err(Error::Retry(_))
    ));
    corrupt.store(false, Ordering::Relaxed);
    let mut invalid = output(1);
    let FileMeta::Multipart(file) = &mut invalid.meta else {
        unreachable!()
    };
    file.parts[0].offset = u64::MAX - 1;
    file.parts[0].data = ByteRange {
        start: u64::MAX - 1,
        end: u64::MAX,
    };
    assert!(matches!(
        check_articles(&job, vec![invalid.clone()], 100).await,
        Err(Error::Retry(_))
    ));
    assert!(
        Volume::of("source.bin".into(), &invalid.meta)
            .read(&job, 0, 3)
            .await
            .is_err()
    );
    Arc::get_mut(&mut job).unwrap().source = None;
    assert!(matches!(
        check_articles(&job, vec![output(1)], 100).await,
        Err(Error::Missing(_))
    ));
    assert!(matches!(
        Volume::of("source.bin".into(), &output(1).meta)
            .read(&job, 0, 3)
            .await,
        Err(Error::Missing(_))
    ));
}

fn check_client(server: &infinidysk_testkit::LoopbackServer, connections: usize) -> Arc<Client> {
    check_clients(&[server], connections)
}

/// A client whose providers are `servers`, tried in order.
fn check_clients(
    servers: &[&infinidysk_testkit::LoopbackServer],
    connections: usize,
) -> Arc<Client> {
    use infinidysk_nntp::{Endpoint, Pool, PoolConfig, Provider, TlsMode};

    let config = PoolConfig {
        max_connections: connections,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    Arc::new(Client::new(servers.iter().zip(0..).map(
        |(server, priority)| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: format!("test{priority}"),
                name: String::new(),
                priority,
                backbone: None,
            }
        },
    )))
}

fn check_job(client: &Arc<Client>) -> Arc<Job> {
    job(
        client,
        &Rules::default(),
        None,
        Arc::default(),
        None,
        None,
        false,
    )
}

#[tokio::test]
async fn alternate_headers_recheck_the_source_and_share_the_pending_limit() {
    let data = vec![42; 4 * HEAD];
    let mut parts = infinidysk_testkit::post("header", "file.bin", &data, 2 * HEAD);
    infinidysk_testkit::omit_ranges(&mut parts);
    let id = parts[0].message_id.clone();
    let server = infinidysk_testkit::LoopbackServer::start(parts)
        .await
        .unwrap();
    let job = check_job(&check_client(&server, 1));
    let search = |hash| {
        let options = HashMap::from([((data.len() as u64, hash), None)]);
        articles::search(&job, &id, u16::MAX, Expect::header(), options)
    };
    let hash = infinidysk_par2::hash_16k(&data);
    assert!(search([0; 16]).await.unwrap().0.is_none());
    job.bodies().pending_bytes = PAR2_TOTAL_BYTES;
    let (Some(articles::Sample::Numbered(part)), retained) = search(hash).await.unwrap() else {
        panic!("a different source matches the same ID");
    };
    let first = First::numbered(part, retained);
    assert_eq!(first.len, (2 * HEAD) as u64);
    assert_eq!(first.pending.unwrap().data.len(), HEAD);
    assert!(job.bodies().followed.is_empty());
    assert_eq!(server.body_commands(), 2);
}

#[tokio::test]
async fn a_ranged_header_copy_must_be_the_bound_slice_beyond_its_prefix() {
    let width = 2 * HEAD;
    let data: Vec<u8> = (0..4 * HEAD).map(|i| (i % 251) as u8).collect();
    let mut damaged = data[..width].to_vec();
    damaged[width - 1] ^= 1;
    let checks: Vec<_> = data
        .chunks(width)
        .map(|s| infinidysk_par2::Slice::checksum(width as u64, s).unwrap())
        .collect();
    let proof = Par2Proof {
        set_id: Some([7; 16]),
        file_id: [1; 16],
        file_length: data.len() as u64,
        slice_size: width as u32,
        slice_md5: checks.iter().map(|s| s.md5).collect(),
        slice_crc32: checks.iter().map(|s| s.crc32).collect(),
        file_md5: [0; 16],
        md5_16k: [0; 16],
    };
    let slice = Expect::at(0).slice(&proof).unwrap();
    let size = data.len();
    let server = infinidysk_testkit::LoopbackServer::start([
        infinidysk_testkit::placed("good@loopback", 1, 2, size, 0, &data[..width]),
        infinidysk_testkit::placed("bad@loopback", 1, 2, size, 0, &damaged),
    ])
    .await
    .unwrap();
    let job = check_job(&check_client(&server, 1));
    let hash = infinidysk_par2::hash_16k(&data);
    assert_eq!(hash, infinidysk_par2::hash_16k(&damaged));
    let search = |id, slot| {
        let options = HashMap::from([((size as u64, hash), slot)]);
        articles::search(&job, id, u16::MAX, Expect::header(), options)
    };
    let bound = Some((slice, false));
    let (Some(articles::Sample::Placed(body)), _) = search("good@loopback", bound).await.unwrap()
    else {
        panic!("the bound slice is accepted");
    };
    assert_eq!(body.data.as_ref(), &data[..width]);
    // Without a slice that binds it, the prefix is evidence only.
    assert!(matches!(
        search("bad@loopback", None).await.unwrap(),
        (Some(articles::Sample::Placed(_)), true)
    ));
    // Same prefix and length, but not the slice the prefix binds: neither
    // the copy kept from the other listing nor a fresh read passes.
    assert!(search("bad@loopback", bound).await.unwrap().0.is_none());
    assert_eq!(server.body_commands(), 3);
}

fn sample_output(prefix: &str, count: usize) -> Output {
    Output {
        path: vec!["media.mkv".to_owned()],
        meta: FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: (0..count)
                    .map(|index| Segment {
                        id: format!("{prefix}-{index}@loopback"),
                        size: 1000,
                        ..Segment::default()
                    })
                    .collect(),
                sizes_trusted: true,
                ..Segments::default()
            },
            proof: None,
        }),
        origin: POSTED,
    }
}

#[tokio::test]
async fn a_full_check_fails_at_the_first_missing_video_segment() {
    let server = infinidysk_testkit::LoopbackServer::start([]).await.unwrap();
    let job = check_job(&check_client(&server, 4));
    let output = sample_output("missing", 200);
    let error = check_articles(&job, vec![output], 100).await.unwrap_err();
    assert!(matches!(&error, Error::Missing(_)), "{error}");
    assert_eq!(error.to_string(), missing("media.mkv").to_string());
    let issued = job.progress.issued.load(Ordering::Relaxed);
    assert!(issued > 0 && issued <= 12, "{issued}");
}

#[tokio::test]
async fn a_late_import_gets_a_turn_while_playback_bypasses_the_check_window() {
    use infinidysk_nntp::Workload;
    use infinidysk_testkit::{LoopbackServer, post};

    tokio::time::timeout(Duration::from_secs(10), async {
        let server = LoopbackServer::start(
            post("long", "media.mkv", &[1; 50], 1)
                .into_iter()
                .chain(post("short", "media.mkv", &[2; 1], 1)),
        )
        .await
        .unwrap();
        let client = check_client(&server, 50);
        client.prewarm(50).await;
        let mut holds: Vec<_> = (0..50)
            .map(|i| server.hold_stat(&format!("long-{i}@loopback")))
            .collect();
        let long = check_job(&client);
        let task = tokio::spawn({
            let job = Arc::clone(&long);
            async move { check_articles(&job, vec![sample_output("long", 50)], 100).await }
        });
        for (arrived, _) in &mut holds[..42] {
            arrived.await.unwrap();
        }
        assert_eq!(long.progress.issued.load(Ordering::Relaxed), 42);
        assert_eq!(long.requests.available_permits(), CONCURRENCY);
        assert_eq!(client.background_free_permits(), Some(196 - 42));
        assert!(!long.progress.only_waiting_for_check());
        let short = check_job(&client);
        let mut check = Box::pin(check_articles(&short, vec![sample_output("short", 1)], 100));
        assert!(futures_util::poll!(&mut check).is_pending());
        assert!(short.progress.only_waiting_for_check());
        assert_eq!(short.progress.issued.load(Ordering::Relaxed), 0);
        let body = client
            .body("short-0@loopback", Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!(body.data.as_ref(), &[2]);
        client
            .stat("short-0@loopback", Workload::Health, None)
            .await
            .unwrap();

        // The long job already had one refill queued before the short job.
        let (arrived, release) = holds.remove(42);
        holds.remove(0).1.send(()).unwrap();
        arrived.await.unwrap();
        assert!(futures_util::poll!(&mut check).is_pending());
        holds.remove(0).1.send(()).unwrap();
        assert_eq!(check.await.unwrap().len(), 1);
        assert!(!short.progress.only_waiting_for_check());
        assert!(!task.is_finished());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!long.progress.only_waiting_for_check());
        assert_ne!(client.background_free_permits(), Some(196));
        drop(release);
        drop(holds);
        while client.background_free_permits() != Some(196) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_wide_sample_still_bounds_local_repair_reads() {
    let server = infinidysk_testkit::LoopbackServer::start([]).await.unwrap();
    let client = check_client(&server, 50);
    let gate = Arc::new(Semaphore::new(0));
    client.set_repairs(Box::new({
        let gate = Arc::clone(&gate);
        move |_| {
            let gate = Arc::clone(&gate);
            Some(Box::pin(async move {
                let _permit = gate.acquire().await.unwrap();
                Ok(Some(infinidysk_nntp::Body {
                    provider: None,
                    inferred: None,
                    announced: 1,
                    data: Bytes::from_static(&[1]),
                    offset: 0,
                    file_size: 1,
                    part: None,
                    total: None,
                }))
            }))
        }
    }));
    let job = check_job(&client);
    let mut check = Box::pin(check_articles(
        &job,
        vec![sample_output("repaired", 50)],
        100,
    ));
    assert!(futures_util::poll!(&mut check).is_pending());
    assert_eq!(job.progress.issued.load(Ordering::Relaxed), 42);
    assert!(!job.progress.only_waiting_for_check());
    assert_eq!(job.requests.available_permits(), 0);
    gate.add_permits(1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), check)
            .await
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(job.progress.answered(), 50);
    assert_eq!(server.stat_commands(), 0);
}

#[tokio::test]
async fn import_stat_uses_providers_during_a_repair_storage_outage() {
    use infinidysk_nntp::Error as E;
    use infinidysk_testkit::{LoopbackServer, post};

    let server = LoopbackServer::start(post("present", "f.bin", &[1; 1000], 1000))
        .await
        .unwrap();
    let client = check_client(&server, 4);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async { Err(E::RepairUnavailable) }))
    }));
    let job = check_job(&client);
    check_articles(&job, vec![sample_output("present", 1)], 100)
        .await
        .unwrap();
    assert_eq!(server.stat_commands(), 1);
    assert!(matches!(
        check_articles(&job, vec![sample_output("missing", 1)], 100).await,
        Err(Error::Retry(E::RepairUnavailable))
    ));
}

#[tokio::test]
async fn repair_errors_keep_the_first_sample_error_and_the_retry_policy() {
    use infinidysk_nntp::Error as E;
    let server = infinidysk_testkit::LoopbackServer::start([]).await.unwrap();
    let client = check_client(&server, 50);
    let first = Arc::new(Semaphore::new(0));
    client.set_repairs(Box::new({
        let first = Arc::clone(&first);
        move |key| {
            let wait = Arc::clone(&first);
            let quota = matches!(
                key,
                infinidysk_nntp::RepairKey::Article("sample-1@loopback")
            );
            Some(Box::pin(async move {
                if quota {
                    return Err(E::QuotaExhausted);
                }
                let _permit = wait.acquire().await.unwrap();
                Err(E::DamagedRepair(0))
            }))
        }
    }));
    let job = check_job(&client);
    let mut check = Box::pin(check_articles(&job, vec![sample_output("sample", 2)], 100));
    assert!(futures_util::poll!(&mut check).is_pending());
    assert_eq!(job.progress.answered(), 1);
    first.add_permits(1);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), check)
            .await
            .unwrap(),
        Err(Error::Retry(E::DamagedRepair(0)))
    ));
    assert_eq!(job.progress.answered(), 1 + STAT_ATTEMPTS as u64);
    assert_eq!(server.stat_commands(), 0);
}

#[tokio::test]
async fn key_derivations_wait_for_a_free_slot() {
    let job = Arc::new(Job {
        client: Arc::new(Client::new([])),
        source: None,
        repair: false,
        requests: Semaphore::new(CONCURRENCY),
        progress: Arc::new(Progress::default()),
        verify_article_offsets: false,
        blocklist: Vec::new(),
        bodies: Mutex::default(),
        password: Some("secret".to_owned()),
        keys: Mutex::default(),
        waits: Mutex::default(),
        inspection: None,
    });
    let kdf = Kdf::SevenZip {
        salt: Vec::new(),
        cycles: 0,
    };
    // Other tests share the static semaphore, so wait for every slot, not just the free ones.
    let held = DERIVATIONS
        .acquire_many(u32::try_from(derivation_slots()).unwrap())
        .await
        .unwrap();

    let mut task = tokio::spawn({
        let job = Arc::clone(&job);
        async move { key(&job, "archive.7z", &kdf).await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut task)
            .await
            .is_err(),
        "derived while every slot was taken"
    );

    drop(held);
    let derived = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(derived.is_ok());
}

#[tokio::test]
async fn a_dropped_key_derivation_frees_its_slot() {
    let job = Arc::new(Job {
        client: Arc::new(Client::new([])),
        source: None,
        repair: false,
        requests: Semaphore::new(CONCURRENCY),
        progress: Arc::new(Progress::default()),
        verify_article_offsets: false,
        blocklist: Vec::new(),
        bodies: Mutex::default(),
        password: Some("p".repeat(4096)),
        keys: Mutex::default(),
        waits: Mutex::default(),
        inspection: None,
    });
    // 2^24 rounds over a long password take minutes when nothing stops them.
    let kdf = Kdf::SevenZip {
        salt: Vec::new(),
        cycles: 24,
    };
    let task = tokio::spawn({
        let job = Arc::clone(&job);
        async move { key(&job, "archive.7z", &kdf).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    task.abort();

    let slots = u32::try_from(derivation_slots()).unwrap();
    let all = tokio::time::timeout(Duration::from_secs(10), DERIVATIONS.acquire_many(slots))
        .await
        .expect("the abandoned derivation kept its slot");
    drop(all);
}

#[test]
fn progress_never_goes_back_and_stops_short_of_done() {
    let p = Progress::default();
    p.plan(Step::Headers, 10);
    for _ in 0..5 {
        p.request();
        p.answer();
    }
    assert_eq!(p.snapshot().percent, 50);
    assert_eq!(p.snapshot().eta, None, "too early to guess");
    p.plan(Step::Checking, 15);
    let later = p.snapshot();
    assert_eq!((later.percent, later.step), (50, Step::Checking));
    p.plan(Step::Saving, 0);
    assert_eq!(p.snapshot().percent, 99);
}

#[tokio::test]
async fn names_obfuscated_videos_after_their_folder_or_release() {
    let out = |path: &str| Output {
        path: path.split('/').map(str::to_owned).collect(),
        meta: FileMeta::Multipart(MultipartFile {
            parts: Vec::new(),
            crypt: None,
        }),
        origin: POSTED,
    };
    let mut outputs = vec![
        out("a1b2c3d4e5f6.mkv"),
        out("a1b2c3d4e5f6.en.srt"),
        out("Episode Folder 01/x9y8z7w6.mkv"),
        out("Readable Name.mkv"),
    ];
    outputs.push(out("READABLE Name.mkv"));
    let outputs = name(outputs, "Release", usize::MAX).await;
    let paths: Vec<String> = outputs.iter().map(|o| o.path.join("/")).collect();
    assert_eq!(
        paths,
        [
            "Release.mkv",
            "Release.en.srt",
            "Episode Folder 01/Episode Folder 01.mkv",
            "Readable Name.mkv",
            "READABLE Name (2).mkv"
        ]
    );
    let capped = name(
        vec![out("a1b2c3d4e5f6.en.srt"), out("a1b2c3d4e5f6.mkv")],
        "Release",
        1,
    )
    .await;
    assert_eq!(capped.len(), 1);
    assert_eq!(capped[0].path, ["Release.en.srt"]);
}

#[test]
fn fails_full_discs_only_for_video_arrs() {
    let disc = [Output {
        path: ["Release", "BDMV", "STREAM", "00086.m2ts"]
            .map(str::to_owned)
            .to_vec(),
        meta: FileMeta::Multipart(MultipartFile {
            parts: Vec::new(),
            crypt: None,
        }),
        origin: POSTED,
    }];
    assert!(require(&disc, &[media::Kind::Video], None).is_err());
    assert!(
        require(&disc, &[], None).is_ok(),
        "unowned categories keep it"
    );
    let audiobook = [Output {
        path: ["Release", "book.mp4"].map(str::to_owned).to_vec(),
        ..disc[0].clone()
    }];
    assert!(require(&audiobook, &[media::Kind::Audio], None).is_ok());
}

#[test]
fn a_dropped_file_never_overrides_a_full_disc_rejection() {
    let dropped = || Some(Error::Missing("Release.nfo".to_owned()));
    let disc = [Output {
        path: ["Release", "BDMV", "STREAM", "00086.m2ts"]
            .map(str::to_owned)
            .to_vec(),
        meta: FileMeta::Multipart(MultipartFile {
            parts: Vec::new(),
            crypt: None,
        }),
        origin: POSTED,
    }];
    assert!(matches!(
        require(&disc, &[media::Kind::Video], dropped()),
        Err(Error::Unrepairable(_))
    ));
    let sidecar = [Output {
        path: ["Release", "Release.srt"].map(str::to_owned).to_vec(),
        ..disc[0].clone()
    }];
    assert!(
        matches!(
            require(&sidecar, &[media::Kind::Video], dropped()),
            Err(Error::Missing(_))
        ),
        "the dropped file may be the obfuscated media"
    );
    assert!(matches!(
        require(&[], &[], dropped()),
        Err(Error::Missing(_))
    ));
    let obfuscated = [Output {
        path: ["Release", "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4"]
            .map(str::to_owned)
            .to_vec(),
        ..disc[0].clone()
    }];
    assert!(
        matches!(
            require(&obfuscated, &[media::Kind::Video], None),
            Err(Error::Failed(_))
        ),
        "an unresolved obfuscated name stays eligible for repair"
    );
    assert!(matches!(
        require(&sidecar, &[media::Kind::Video], None),
        Err(Error::Unrepairable(_))
    ));
}

#[tokio::test]
async fn concurrent_reads_are_bounded_ordered_and_stop_when_dropped() {
    use futures_util::StreamExt as _;
    use std::sync::atomic::AtomicUsize;

    struct Drops(Arc<AtomicUsize>);
    impl Drop for Drops {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn gated(
        ahead: bool,
        n: usize,
        started: &Arc<AtomicUsize>,
        dropped: &Arc<AtomicUsize>,
        gate: &Arc<Semaphore>,
    ) -> tokio::task::JoinHandle<Vec<usize>> {
        let futures: Vec<_> = (0..n)
            .map(|i| {
                let (started, gate) = (Arc::clone(started), Arc::clone(gate));
                let dropped = Arc::clone(dropped);
                async move {
                    let _guard = Drops(dropped);
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = gate.acquire().await;
                    i
                }
            })
            .collect();
        if ahead {
            tokio::spawn(articles::read_ahead(futures.into_iter()).collect())
        } else {
            tokio::spawn(join_all(futures))
        }
    }

    async fn until(what: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !what() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("condition reached in time");
    }

    for (ahead, limit) in [(false, WINDOW), (true, CONCURRENCY)] {
        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let task = gated(ahead, 1000, &started, &dropped, &gate);
        until(|| started.load(Ordering::SeqCst) >= limit).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(started.load(Ordering::SeqCst), limit);
        gate.close();
        assert_eq!(task.await.unwrap(), (0..1000).collect::<Vec<_>>());

        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let task = gated(ahead, 1000, &started, &dropped, &gate);
        until(|| started.load(Ordering::SeqCst) >= limit).await;
        task.abort();
        until(|| dropped.load(Ordering::SeqCst) == started.load(Ordering::SeqCst)).await;
    }

    let failing = [async { panic!("a read panicked") }];
    let task = tokio::spawn(articles::read_ahead(failing.into_iter()).count());
    let panic = task.await.unwrap_err().into_panic();
    assert_eq!(panic.downcast_ref(), Some(&"a read panicked"));
}

#[tokio::test]
async fn a_repaired_first_article_leaves_a_repeated_part_to_a_verified_backup() {
    use infinidysk_testkit::{LoopbackServer, omit_ranges, post};

    const PART: usize = 4096;
    let index = include_bytes!("../../../par2/tests/fixtures/set.par2");
    let set = infinidysk_par2::read(index);
    let file = set.files.iter().find(|f| f.length == 100_000).unwrap();
    let data: Vec<u8> = (0..100_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let mut parts = post("a", "a.bin", &data, PART);
    omit_ranges(&mut parts);
    let parity = post("p", "set.par2", index, index.len());
    let listed = |subject: &str, articles: &[infinidysk_testkit::Article]| nzb::File {
        subject: subject.into(),
        date: None,
        segments: articles
            .iter()
            .zip(1..)
            .map(|(a, number)| nzb::Segment {
                id: a.message_id.clone(),
                bytes: u32::try_from(a.wire.len()).unwrap(),
                number,
            })
            .collect(),
        gap: false,
    };
    let nzb = Nzb {
        files: vec![listed("a.bin", &parts), listed("set.par2", &parity)],
        ..Nzb::default()
    };
    // Part one is gone everywhere. The first provider has part two under two IDs.
    let mut served = parts[1..].to_vec();
    served[1].wire.clone_from(&parts[1].wire);
    let first = LoopbackServer::start(served.into_iter().chain(parity))
        .await
        .unwrap();
    let second = LoopbackServer::start([parts[2].clone()]).await.unwrap();
    let client = check_clients(&[&first, &second], 4);
    let head = Bytes::copy_from_slice(&data[..PART]);
    client.set_repairs(Box::new(move |key| {
        if !matches!(key, infinidysk_nntp::RepairKey::Omitted(_)) {
            return None;
        }
        let data = head.clone();
        Some(Box::pin(async move {
            Ok(Some(Body {
                provider: None,
                inferred: None,
                announced: data.len() as u64,
                data,
                offset: 0,
                file_size: 100_000,
                part: None,
                total: None,
            }))
        }))
    }));
    let key = Omitted {
        nzb: BlobId::new(),
        generation: 0,
        set: set.set_id.unwrap(),
        file: file.id,
        file_length: file.length,
        range: ByteRange {
            start: 0,
            end: PART as u64,
        },
    };
    let source = Some((key.nzb, key.generation));
    let rules = Rules::default();
    let job = job(&client, &rules, None, Arc::default(), None, source, true);
    let mut at = Timings::default();
    let (outputs, _) = plan(&job, &nzb, 0, Instant::now(), &mut at, &[key])
        .await
        .unwrap();
    let FileMeta::Nzb(file) = &outputs[0].meta else {
        panic!("a plain file")
    };
    let ids: Vec<_> = file.segments.items.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids[0], "");
    assert_eq!(
        ids[1..],
        parts[1..].iter().map(|a| &a.message_id).collect::<Vec<_>>()
    );
    assert_eq!(second.body_counts()[&parts[2].message_id], 2);
}

#[tokio::test]
async fn a_stream_opening_shrinks_the_window_before_a_free_grant_or_handoff() {
    use std::sync::atomic::AtomicBool;

    let server = infinidysk_testkit::LoopbackServer::start([]).await.unwrap();
    let client = check_client(&server, 50);
    let playing = Arc::new(AtomicBool::new(false));
    client.set_check_streaming({
        let playing = Arc::clone(&playing);
        move || playing.load(Ordering::Relaxed)
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        let checks = client.begin_import_checks();
        let mut slots = Vec::new();
        for _ in 0..16 {
            slots.push(checks.acquire().await);
        }
        // No slot has returned since the sample started. The idle window still has room.
        playing.store(true, Ordering::Relaxed);
        assert!(futures_util::poll!(Box::pin(checks.acquire())).is_pending());
        playing.store(false, Ordering::Relaxed);
        for _ in 16..42 {
            slots.push(checks.acquire().await);
        }
        let mut next = Box::pin(checks.acquire());
        assert!(futures_util::poll!(&mut next).is_pending());
        playing.store(true, Ordering::Relaxed);
        slots.truncate(16);
        assert!(futures_util::poll!(&mut next).is_pending());
        slots.truncate(15);
        slots.push(next.await);
        playing.store(false, Ordering::Relaxed);
        slots.truncate(15);
        for _ in 15..42 {
            slots.push(checks.acquire().await);
        }
        assert!(futures_util::poll!(Box::pin(checks.acquire())).is_pending());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_omitted_range_needs_one_posting_for_its_protected_file() {
    let index = include_bytes!("../../../par2/tests/fixtures/set.par2");
    let set = infinidysk_par2::read(index);
    let file = set.files.iter().find(|f| f.length == 100_000).unwrap();
    let bytes: Vec<u8> = (0..100_000usize)
        .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
        .collect();
    let (_server, job, nzb, _) = plan_posted(
        &[
            ("a.bin".into(), bytes.clone()),
            ("b.bin".into(), bytes),
            ("set.par2".into(), index.to_vec()),
        ],
        20_000,
    )
    .await;
    let key = Omitted {
        nzb: BlobId::new(),
        generation: 0,
        set: set.set_id.unwrap(),
        file: file.id,
        file_length: file.length,
        range: ByteRange {
            start: 40_000,
            end: 60_000,
        },
    };
    // Without the ownership check both complete postings would be accepted.
    let result = plan(
        &job,
        &nzb,
        0,
        Instant::now(),
        &mut Timings::default(),
        &[key],
    )
    .await;
    assert!(
        matches!(result, Err(Error::Missing(reason)) if reason.ends_with("the NZB lacks segments of this file"))
    );
}
