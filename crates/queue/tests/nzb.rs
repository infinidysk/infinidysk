#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::io::Write;

use infinidysk_queue::nzb::{Error, MAX_NZB, Segment, decompress, parse};

const NZB: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE nzb PUBLIC "-//newzBin//DTD NZB 1.1//EN" "http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd">
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <head>
    <meta type="password">p&amp;w</meta>
    <meta type="tag">a</meta>
    <meta type="tag">b</meta>
    <meta type="empty"></meta>
  </head>
  <file poster="x" date="1700000000" subject="[1/2] - &quot;video.mkv&quot; yEnc (1/4)">
    <groups><group>alt.binaries.test</group></groups>
    <segments>
      <segment bytes="300" number="3"> &lt;c@x&gt; </segment>
      <segment bytes="100" number="1">a@x</segment>
      <segment bytes="999" number="1">dup@x</segment>
      <segment bytes="0" number="2">zero@x</segment>
      <segment bytes="9000000" number="4">huge@x</segment>
      <segment number="5">nobytes@x</segment>
      <segment bytes="10" number="six">nan@x</segment>
      <segment bytes="10" number="7"><![CDATA[<g@x>]]></segment>
      <segment bytes="10" number="8">   </segment>
    </segments>
  </file>
  <file subject="" date="bad"><segments><segment bytes="0" number="1">z@x</segment></segments></file>
  <file subject="" date="bad"><segments><segment bytes="5" number="1">y@x</segment></segments></file>
</nzb>"#;

#[test]
fn accepts_what_sabnzbd_accepts() {
    let nzb = parse(NZB.as_bytes()).unwrap();
    assert_eq!(nzb.meta("password").collect::<Vec<_>>(), ["p&w"]);
    assert_eq!(nzb.meta("tag").collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(nzb.meta("empty").count(), 0);

    let [video, unknown] = &nzb.files[..] else {
        panic!("{:?}", nzb.files)
    };
    assert_eq!(
        (video.name(), video.date),
        ("video.mkv", Some(1_700_000_000))
    );
    let seg = |id: &str, bytes, number, disputed| Segment {
        id: id.to_owned(),
        bytes,
        number,
        disputed,
    };
    assert_eq!(
        video.segments,
        [
            seg("a@x", 100, 1, true),
            seg("c@x", 300, 3, false),
            seg("g@x", 10, 7, false)
        ]
    );
    assert_eq!(video.bytes(), 410);
    assert!(video.gap && !unknown.gap);
    assert_eq!(
        (unknown.subject.as_str(), unknown.date, unknown.bytes()),
        ("unknown", None, 5)
    );
}

#[test]
fn only_a_different_valid_id_disputes_a_number_and_the_first_id_still_wins() {
    let clean = NZB.replace("dup@x", " &lt;a@x&gt; ");
    let invalid = NZB.replace(r#"bytes="999""#, r#"bytes="0""#);
    let first = parse(NZB.as_bytes()).unwrap();
    for xml in [clean, invalid] {
        let other = parse(xml.as_bytes()).unwrap();
        assert!(!other.files[0].segments[0].disputed);
        assert_eq!(first.content_hash(), other.content_hash());
        assert_eq!(first.files[0].bytes(), other.files[0].bytes());
    }
}

#[test]
fn reads_gzip_and_latin1_and_rejects_empty_or_broken() {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(NZB.as_bytes()).unwrap();
    let gz = gz.finish().unwrap();
    assert_eq!(parse(&decompress(&gz).unwrap()).unwrap().files.len(), 2);

    let latin1 = b"<nzb><file subject=\"caf\xe9.mkv\"><segments><segment bytes=\"1\" number=\"1\">a@x</segment></segments></file></nzb>";
    assert_eq!(parse(latin1).unwrap().files[0].name(), "caf\u{e9}.mkv");

    assert!(matches!(
        parse(b"<nzb><file subject=\"a\"/></nzb>"),
        Err(Error::Empty)
    ));
    assert!(matches!(parse(b"<nzb><file></nzb>"), Err(Error::Xml(_))));
}

#[test]
fn extreme_part_numbers_keep_their_order_without_overflowing_gap_detection() {
    let xml = format!(
        "<nzb><file subject=\"a.bin\"><segments>\
        <segment bytes=\"1\" number=\"{}\">a@x</segment>\
        <segment bytes=\"1\" number=\"{}\">b@x</segment>\
        </segments></file></nzb>",
        i64::MIN,
        i64::MAX
    );
    let nzb = parse(xml.as_bytes()).unwrap();
    assert!(nzb.files[0].gap);
    assert_eq!(
        nzb.files[0]
            .segments
            .iter()
            .map(|s| s.number)
            .collect::<Vec<_>>(),
        [i64::MIN, i64::MAX]
    );
}

/// Local sanity check: `INFINIDYSK_SAMPLE_NZBS=scrap/samplenzb cargo test -p infinidysk-queue -- --ignored`.
#[test]
#[ignore = "needs local sample NZBs"]
fn sample_nzbs_parse() {
    let dir = std::env::var("INFINIDYSK_SAMPLE_NZBS").expect("INFINIDYSK_SAMPLE_NZBS is set");
    for (i, entry) in std::fs::read_dir(dir).unwrap().enumerate() {
        let raw = std::fs::read(entry.unwrap().path()).unwrap();
        // Prints counts only: sample names and subjects contain media titles.
        match decompress(&raw).and_then(|xml| parse(&xml)) {
            Ok(nzb) => {
                let segments: usize = nzb.files.iter().map(|f| f.segments.len()).sum();
                println!("#{i}: {} files, {segments} segments", nzb.files.len());
            }
            Err(e) => println!("#{i}: {e}"),
        }
    }
}

fn bzip2(data: &[u8]) -> Vec<u8> {
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz.write_all(data).unwrap();
    bz.finish().unwrap()
}

/// A one-file NZB after `prolog`, its subject given as bytes in the document's encoding.
fn one_file(prolog: &str, subject: &[u8]) -> Vec<u8> {
    [
        prolog.as_bytes(),
        b"<nzb><file subject=\"",
        subject,
        b"\"><segments><segment bytes=\"1\" number=\"1\">a@x</segment></segments></file></nzb>",
    ]
    .concat()
}

fn subject(xml: &[u8]) -> String {
    parse(xml).unwrap().files.remove(0).subject
}

#[test]
fn reads_bzip2_including_concatenated_streams() {
    let bz = bzip2(NZB.as_bytes());
    assert_eq!(decompress(&bz).unwrap(), NZB.as_bytes());

    let (head, tail) = NZB.as_bytes().split_at(NZB.len() / 2);
    let streams = [bzip2(head), bzip2(tail)].concat();
    assert_eq!(decompress(&streams).unwrap(), NZB.as_bytes());

    assert!(matches!(
        decompress(&bz[..bz.len() / 2]),
        Err(Error::Decompress(_))
    ));
}

#[test]
fn bzip2_output_is_capped() {
    // Concatenated copies of one stream: past the cap without compressing 256 MB.
    let megabyte = bzip2(&vec![b' '; 1_000_000]);
    let bomb = megabyte.repeat(usize::try_from(MAX_NZB / 1_000_000).unwrap() + 1);
    assert!(matches!(decompress(&bomb), Err(Error::TooLarge)));
}

#[test]
fn reads_utf16_with_and_without_a_byte_order_mark() {
    let name = "caf\u{e9} \u{4e2d} \u{1f600}.mkv";
    for prolog in [
        "",
        r#"<?xml version="1.0" encoding="UTF-16"?>"#,
        // Leading whitespace with no declaration: the zero bytes still name the order.
        "\n",
        " \r\n\t",
    ] {
        let units: Vec<u16> = String::from_utf8(one_file(prolog, name.as_bytes()))
            .unwrap()
            .encode_utf16()
            .collect();
        let le: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        let be: Vec<u8> = units.iter().flat_map(|u| u.to_be_bytes()).collect();
        for (bom, body) in [([0xff, 0xfe], &le), ([0xfe, 0xff], &be)] {
            assert_eq!(subject(&[&bom[..], body].concat()), name);
            assert_eq!(subject(body), name);
        }
    }
}

#[test]
fn honours_a_declared_encoding() {
    for (label, bytes, name) in [
        (
            "windows-1251",
            &b"\xf4\xe0\xe9\xeb"[..],
            "\u{444}\u{430}\u{439}\u{43b}",
        ),
        ("Shift_JIS", b"\x93\xfa\x96\x7b", "\u{65e5}\u{672c}"),
        ("windows-1252", b"\x80", "\u{20ac}"),
        // Latin-1 proper, even for bytes that also happen to be valid UTF-8.
        ("ISO-8859-1", b"\xc3\xa9\x80", "\u{c3}\u{a9}\u{80}"),
    ] {
        let prolog = format!("<?xml version=\"1.0\" encoding=\"{label}\"?>\n");
        assert_eq!(subject(&one_file(&prolog, bytes)), name, "{label}");
    }
}

/// Expected text is what Python 3.14's `xml.etree.ElementTree` (SABnzbd's parser) reads
/// for the same bytes under every label in the row.
#[test]
fn declared_labels_read_as_sabnzbd_reads_them() {
    let rows: [(&[&str], &[u8], &str); 10] = [
        (
            &[
                "latin-1",
                "Latin-1",
                "latin1",
                "latin_1",
                "latin",
                "l1",
                "L1",
                "iso-8859-1",
                "ISO-8859-1",
                "iso8859-1",
                "iso_8859-1",
                "iso_8859_1",
                "ISO_8859-1",
                "iso-ir-100",
                "cp819",
                "ibm819",
                "csISOLatin1",
            ],
            b"\xc3\xa9\x80\x9d",
            "\u{c3}\u{a9}\u{80}\u{9d}",
        ),
        (
            &["cp1252", "windows-1252", "Windows_1252"],
            b"\xc3\xa9\x80",
            "\u{c3}\u{a9}\u{20ac}",
        ),
        (
            &["iso-8859-15", "iso8859_15", "latin9", "l9"],
            b"\xc3\xa9\xa4",
            "\u{c3}\u{a9}\u{20ac}",
        ),
        (
            &["iso-8859-2", "iso8859_2", "latin2", "l2"],
            b"\xc3\xa9",
            "\u{102}\u{160}",
        ),
        (
            &["iso-8859-9", "latin5", "l5"],
            b"\xc3\xa9\x80\xd0",
            "\u{c3}\u{a9}\u{80}\u{11e}",
        ),
        (
            &["windows-1251", "windows_1251", "cp1251"],
            b"\xc3\xa9",
            "\u{413}\u{a9}",
        ),
        (&["koi8-r", "koi8_r"], b"\xc3\xa9", "\u{446}\u{2558}"),
        (
            &["tis-620", "thai", "iso-8859-11"],
            b"\x80\xa1",
            "\u{80}\u{e01}",
        ),
        (&["cp874", "windows-874"], b"\x80\xa1", "\u{20ac}\u{e01}"),
        (&["mac-roman", "macintosh"], b"\xc3\xa9", "\u{221a}\u{a9}"),
    ];
    for (labels, bytes, name) in rows {
        for label in labels {
            let prolog = format!("<?xml version=\"1.0\" encoding=\"{label}\"?>\n");
            assert_eq!(subject(&one_file(&prolog, bytes)), name, "{label}");
        }
    }
}

#[test]
fn every_latin1_spelling_gives_the_same_password() {
    // Python reads C3 A9 as two Latin-1 characters under both labels.
    for label in ["iso-8859-1", "latin-1"] {
        let xml = NZB
            .replacen("utf-8", label, 1)
            .replacen("p&amp;w", "p\u{c3}\u{a9}", 1);
        let xml: Vec<u8> = xml.chars().map(|c| u8::try_from(c).unwrap()).collect();
        let nzb = parse(&xml).unwrap();
        assert_eq!(
            nzb.meta("password").collect::<Vec<_>>(),
            ["p\u{c3}\u{a9}"],
            "{label}"
        );
    }
}

#[test]
fn what_cannot_be_decoded_as_declared_is_read_as_utf8_or_latin1() {
    for label in [
        "utf-8",
        "us-ascii",
        "ASCII",
        "utf-16",
        "no-such-encoding",
        "Shift_JIS",
    ] {
        let prolog = format!("<?xml version=\"1.0\" encoding=\"{label}\"?>\n");
        // 0xE9 before a quote is neither UTF-8 nor Shift_JIS.
        assert_eq!(
            subject(&one_file(&prolog, b"caf\xe9")),
            "caf\u{e9}",
            "{label}"
        );
        if label != "Shift_JIS" {
            let utf8 = "caf\u{e9}";
            assert_eq!(
                subject(&one_file(&prolog, utf8.as_bytes())),
                utf8,
                "{label}"
            );
        }
    }
}

/// Expected text is what Python 3.14's `xml.etree.ElementTree` reads for the same bytes.
#[test]
fn a_utf8_byte_order_mark_does_not_outrank_the_declaration() {
    let bom = "\u{feff}";
    let declared = format!("{bom}<?xml version=\"1.0\" encoding=\"windows-1251\"?>");
    // Valid UTF-8 is still read as windows-1251.
    assert_eq!(
        subject(&one_file(&declared, "caf\u{e9}".as_bytes())),
        "caf\u{413}\u{a9}"
    );
    // Byte CF is П in windows-1251, not Ï as in Latin-1.
    let xml = NZB.replacen("utf-8", "windows-1251", 1);
    let (head, tail) = xml.split_once("p&amp;w").unwrap();
    let xml = [bom.as_bytes(), head.as_bytes(), b"p\xcf", tail.as_bytes()].concat();
    let nzb = parse(&xml).unwrap();
    assert_eq!(nzb.meta("password").collect::<Vec<_>>(), ["p\u{41f}"]);

    // Without a declaration the mark means UTF-8, and undecodable bytes fall back to Latin-1.
    for prolog in [bom.to_owned(), format!("{bom}<?xml version=\"1.0\"?>")] {
        let utf8 = "caf\u{e9}";
        assert_eq!(subject(&one_file(&prolog, utf8.as_bytes())), utf8);
        assert_eq!(subject(&one_file(&prolog, b"caf\xe9")), "caf\u{e9}");
    }
}

#[test]
fn only_the_declaration_that_opens_the_document_counts() {
    // Far enough apart that a streaming decoder would have moved past its first buffer.
    let gap = " ".repeat(20_000);
    let later = r#"<?xml version="1.0" encoding="koi8-r"?>"#;
    let first = r#"<?xml version="1.0" encoding="windows-1251"?>"#;
    let xml = one_file(&format!("{first}{gap}{later}"), b"\xf4");
    assert_eq!(subject(&xml), "\u{444}");

    let plain = r#"<?xml version="1.0"?>"#;
    let xml = one_file(&format!("{plain}{gap}{later}"), b"\xf4");
    assert_eq!(subject(&xml), "\u{f4}");
}
