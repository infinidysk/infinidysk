//! Releases that lack a file or a split part must not import as complete.
use md5::Digest as _;
use tokio::io::AsyncReadExt as _;

use super::{
    JobStatus, Submission, noisy_mkv, open, par2_packet, post_files, published, rar5_set, setup,
    vfs_on,
};

const ARTICLE: usize = 16 << 10;
/// Subjects that do not say what the files are.
const OPAQUE: [&str; 4] = [
    "q0x7k2m9p4w",
    "q1x7k2m9p4w",
    "q2x7k2m9p4w.bin",
    "q3x7k2m9p4w",
];

type File = (&'static str, Vec<u8>);

/// A PAR2 index that describes `files`, and a recovery volume that describes them behind a
/// recovery slice longer than an article.
fn par2(files: &[File]) -> [Vec<u8>; 2] {
    let md5 = |data: &[u8]| <[u8; 16]>::from(md5::Md5::digest(data));
    let bodies: Vec<Vec<u8>> = files
        .iter()
        .map(|(name, data)| {
            let start = infinidysk_par2::hash_16k(data);
            let len = (data.len() as u64).to_le_bytes();
            let id = md5(&[&start[..], &len, name.as_bytes()].concat());
            let mut body = [&id[..], &md5(data), &start, &len, name.as_bytes()].concat();
            body.resize(body.len().next_multiple_of(4), 0);
            body
        })
        .collect();
    let count = u32::try_from(files.len()).unwrap().to_le_bytes();
    let mut main = [&20_000u64.to_le_bytes()[..], &count].concat();
    for body in &bodies {
        main.extend_from_slice(&body[..16]);
    }
    let set = md5(&main);
    let mut index = par2_packet(set, b"PAR 2.0\0Main\0\0\0\0", &main);
    for body in &bodies {
        index.extend(par2_packet(set, b"PAR 2.0\0FileDesc", body));
    }
    let mut volume = par2_packet(set, b"PAR 2.0\0RecvSlic", &vec![7; 20_004]);
    volume.extend_from_slice(&index);
    [index, volume]
}

/// Imports `files` without the first article of each file in `lost`, with repair off and on.
/// `expected` is what it publishes. `None` must fail, or wait for a repair when that is on.
async fn check(label: &str, files: &[File], lost: &[usize], expected: Option<&[File]>) {
    let (xml, mut articles) = post_files(files, ARTICLE);
    articles.retain(|a| {
        !lost
            .iter()
            .any(|i| a.message_id == format!("v{i}-0@loopback"))
    });
    for repair in [false, true] {
        let label = format!("{label}, repair {repair}");
        let (server, queue) = setup(articles.clone()).await;
        if repair {
            queue.enable_par2();
        }
        let db = queue.db();
        let job = Submission {
            file_name: "job.nzb",
            category: "tv",
            priority: 0,
            post_processing: 0,
        };
        let id = queue.enqueue(&job, &xml).await.unwrap();
        assert!(queue.process_next().await, "{label}");
        let history = db.history_entry(id).await.unwrap();
        let waiting = db.par2_pending().await.unwrap();
        let Some(expected) = expected else {
            assert_eq!(waiting, i64::from(repair), "{label}");
            assert_eq!(
                history.map(|h| h.status),
                (!repair).then_some(JobStatus::Failed),
                "{label}"
            );
            continue;
        };
        let history = history.expect("the import ends");
        let message = history.fail_message;
        assert_eq!(history.status, JobStatus::Completed, "{label}: {message:?}");
        assert_eq!(waiting, 0, "{label}");
        let sizes: Vec<_> = expected
            .iter()
            .map(|(name, data)| ((*name).to_owned(), data.len() as u64))
            .collect();
        assert_eq!(published(db).await, sizes, "{label}");
        let vfs = vfs_on(&server, db);
        for (name, data) in expected {
            let path = format!("/content/tv/job/{name}");
            let (_, mut reader) = open(&vfs, &path).await;
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            assert!(bytes == *data, "{label}: wrong bytes in {name}");
        }
    }
}

/// A video and its three parts of two articles each.
fn split() -> (Vec<u8>, [Vec<u8>; 3]) {
    let video = noisy_mkv(1025, 90_000);
    let parts = [0, 1, 2].map(|i| video[i * 30_000..(i + 1) * 30_000].to_vec());
    (video, parts)
}

#[tokio::test]
async fn split_parts_must_be_numbered_without_a_gap_or_a_repeat() {
    let (video, [a, b, c]) = split();
    let named = |n: usize, data: &Vec<u8>| {
        let names = [
            "Clip.A.mkv.000",
            "Clip.A.mkv.001",
            "Clip.A.mkv.002",
            "Clip.A.mkv.003",
        ];
        (names[n], data.clone())
    };
    let whole = [("Clip.A.mkv", video)];
    let all = [named(3, &c), named(1, &a), named(2, &b)];
    check("all parts", &all, &[], Some(&whole)).await;
    let zero = [named(0, &a), named(1, &b), named(2, &c)];
    check("from zero", &zero, &[], Some(&whole)).await;

    check("no middle", &[named(1, &a), named(3, &c)], &[], None).await;
    check("repeat", &[named(1, &a), named(1, &a)], &[], None).await;
    let [index, _] = par2(&all);
    let no_last = [named(1, &a), named(2, &b), ("x.par2", index)];
    check("no last", &no_last, &[], None).await;
}

#[tokio::test]
async fn a_lost_file_fails_the_import_unless_it_is_known_to_be_spare() {
    let (_, [a, b, c]) = split();
    let parts = [
        ("Clip.A.mkv.001", a),
        ("Clip.A.mkv.002", b),
        ("Clip.A.mkv.003", c),
    ];
    let videos = ["Clip.A.mkv", "Clip.B.mkv", "Clip.C.mkv"]
        .into_iter()
        .zip(1025..)
        .map(|(name, seed)| (name, noisy_mkv(seed, 40_000)))
        .collect::<Vec<_>>();
    let volumes = ["a.part1.rar", "a.part2.rar", "a.part3.rar"]
        .into_iter()
        .zip(rar5_set("Clip.A.mkv", &noisy_mkv(1025, 90_000), 3))
        .collect::<Vec<_>>();
    let posted = |files: &[File]| {
        let mut posted: Vec<File> = OPAQUE
            .into_iter()
            .zip(files)
            .map(|(name, (_, data))| (name, data.clone()))
            .collect();
        posted.extend(["x.par2", OPAQUE[3]].into_iter().zip(par2(files)));
        posted
    };
    for (label, files) in [("split", &parts[..]), ("pack", &videos), ("RAR", &volumes)] {
        check(label, &posted(files), &[2], None).await;
    }
    check("recovery volume", &posted(&videos), &[4], Some(&videos)).await;
    let whole = [("Clip.A.mkv", noisy_mkv(1025, 90_000))];
    let mut obfuscated = posted(&volumes);
    obfuscated[3].0 = "q4x7k2m9p4w";
    check("index", &obfuscated, &[3], Some(&whole)).await;
    // A second set protects the same volumes under their posted names.
    let [again, _] = par2(&obfuscated[..3]);
    obfuscated.push(("y.par2", again));
    check("two sets", &obfuscated, &[4], Some(&whole)).await;
    let with_text = [videos[0].clone(), ("Clip.A.srt", vec![7; 20_000])];
    check("subtitle", &posted(&with_text), &[1], Some(&videos[..1])).await;
    // The set also protects a video that this release does not have.
    let [wider, _] = par2(&videos);
    let [video, text] = with_text;
    let named = [video, text, ("x.par2", wider)];
    check("named subtitle", &named, &[1], Some(&videos[..1])).await;

    // Nothing says what the lost file was.
    let bare = [videos[0].clone(), (OPAQUE[2], videos[1].1.clone())];
    check("no PAR2", &bare, &[1], None).await;
    let [mut index, _] = par2(&videos);
    index.truncate(index.len() - 4);
    let cut = [
        videos[0].clone(),
        videos[1].clone(),
        (OPAQUE[2], videos[2].1.clone()),
        ("x.par2", index),
    ];
    check("cut index", &cut, &[2], None).await;
}

#[tokio::test]
async fn a_split_named_by_a_cut_index_needs_a_recovery_volume() {
    let (video, [a, b, c]) = split();
    let parts = [
        ("Clip.A.avi.001", a),
        ("Clip.A.avi.002", b),
        ("Clip.A.avi.003", c),
    ];
    let [mut index, volume] = par2(&parts);
    index.truncate(index.len() - 4);
    // Each part has a name of its own, so only PAR2 joins them.
    let names = ["x.avi.001", "y.avi.002", "z.avi.003"];
    let mut files: Vec<File> = names.into_iter().zip(parts.map(|(_, data)| data)).collect();
    files.push(("x.par2", index));
    check("index only", &files, &[], None).await;
    files.push(("x.vol0+1.par2", volume));
    check("with volume", &files, &[], Some(&[("Clip.A.avi", video)])).await;
}
