#![no_main]

use infinidysk_core::torrent::{Magnet, Manifest, Metainfo, Source};
use libfuzzer_sys::fuzz_target;

/// Everything a magnet link may hold after we wrote it.
fn check_magnet(magnet: &Magnet) {
    let uri = magnet.to_uri();
    let query = uri.strip_prefix("magnet:?xt=urn:btih:").expect("one hash");
    let (hash, rest) = query.split_at(40);
    assert_eq!(hash, magnet.hash.to_string());
    for part in rest.split('&').skip(1) {
        let (key, value) = part.split_once('=').expect("a value");
        assert!(matches!(key, "dn" | "tr"), "unknown parameter {key}");
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)),
            "unescaped value"
        );
    }
    for tracker in &magnet.trackers {
        let (scheme, rest) = tracker.split_once("://").expect("a scheme");
        assert!(matches!(scheme, "udp" | "http" | "https"));
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        assert!(path == "/announce" || (scheme == "udp" && matches!(path, "" | "/")));
        assert!(!host.contains(['/', '?', '#', '@', '%', '\\']) && !host.is_empty());
    }
    assert!(!magnet.lost_trackers || magnet.trackers.is_empty());
    let read = Magnet {
        // The link has no sign of trackers that are not in it.
        lost_trackers: magnet.lost_trackers,
        ..Magnet::parse(&uri).expect("our own link")
    };
    assert!(read == *magnet, "our own link changed the magnet");
}

fn check_metainfo(metainfo: &Metainfo) {
    let name = &metainfo.name;
    assert!(!name.is_empty() && name.len() <= 230 && !name.ends_with(['.', ' ']));
    assert!(!name.contains(['/', '\\', ':']) && !name.contains(char::is_control));

    let mut next = (0, 0);
    assert!(!metainfo.files.is_empty());
    for file in &metainfo.files {
        assert!(file.index >= next.0 && file.offset >= next.1);
        next = (file.index + 1, file.offset + file.size);
        assert_eq!(file.path[0], metainfo.files[0].path[0]);
        for part in &file.path {
            assert!(!matches!(part.as_str(), "" | "." | ".."));
            assert!(!part.contains(['/', '\0']));
            assert!(!part.split('\\').any(|part| part == ".."));
        }
    }

    let clean = metainfo.sanitized();
    if let Some(clean) = &clean {
        let mut again = Metainfo::parse(clean).expect("our own torrent file");
        again.lost_trackers = metainfo.lost_trackers;
        assert!(again == *metainfo, "sanitizing changed the torrent");
    }

    let manifest = metainfo.manifest();
    let stored = manifest.encode().expect("a parsed layout is valid");
    assert!(Manifest::decode(&stored).expect("our own manifest") == manifest);

    let source = Source::from(metainfo);
    let stored = source.encode().expect("a source");
    assert!(Source::decode(&stored).expect("our own source") == source);
    assert_eq!(source.torrent(), clean.as_deref());
    assert_eq!(source.magnet().hash, metainfo.hash);
    check_magnet(source.magnet());
}

fuzz_target!(|data: &[u8]| {
    if let Ok(metainfo) = Metainfo::parse(data) {
        check_metainfo(&metainfo);
    }
    if let Ok(link) = std::str::from_utf8(data)
        && let Ok(magnet) = Magnet::parse(link)
    {
        check_magnet(&magnet);
    }
});
