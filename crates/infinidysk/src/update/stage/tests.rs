use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode as Status;
use axum::http::header::RETRY_AFTER as RETRY;
use axum::response::{IntoResponse as _, Response as Reply};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use blake2::{Blake2b512, Digest as _};
use ed25519_dalek::{Signer as _, SigningKey};
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::StreamExt as _;
use infinidysk_core::ItemId;

use super::*;

const TAG: &str = "v2.1.0";
const ABOUT: &str =
    r#"{"version":"2.1.0","commit":null,"schema":{"sqlite":7,"postgres":5,"metrics":4},"later":1}"#;

/// A minisign key pair from fixed bytes, so every run signs the same.
struct Signer {
    key: SigningKey,
    id: [u8; 8],
}

impl Signer {
    fn new(seed: u8) -> Self {
        Self {
            key: SigningKey::from_bytes(&[seed; 32]),
            id: [seed; 8],
        }
    }

    fn public(&self) -> PublicKey {
        let mut bytes = b"Ed".to_vec();
        bytes.extend_from_slice(&self.id);
        bytes.extend_from_slice(self.key.verifying_key().as_bytes());
        PublicKey::from_base64(&STANDARD.encode(bytes)).unwrap()
    }

    /// A signature file as `minisign -S -t <comment>` writes it: over the `BLAKE2b` hash.
    fn sign(&self, data: &[u8], comment: &str) -> String {
        self.signature(*b"ED", &Blake2b512::digest(data), comment)
    }

    /// As minisign before 0.10 signed: over the data itself.
    fn sign_legacy(&self, data: &[u8], comment: &str) -> String {
        self.signature(*b"Ed", data, comment)
    }

    fn signature(&self, algorithm: [u8; 2], message: &[u8], comment: &str) -> String {
        let signature = self.key.sign(message).to_bytes();
        let mut first = algorithm.to_vec();
        first.extend_from_slice(&self.id);
        first.extend_from_slice(&signature);
        let mut global = signature.to_vec();
        global.extend_from_slice(comment.as_bytes());
        let global = self.key.sign(&global).to_bytes();
        format!(
            "untrusted comment: signature from a test key\n{}\ntrusted comment: {comment}\n{}\n",
            STANDARD.encode(first),
            STANDARD.encode(global)
        )
    }
}

fn asset() -> String {
    format!("{}.tar.gz", Release::new(TAG).unwrap().name)
}

fn comment() -> String {
    format!("infinidysk {TAG} {}", asset())
}

/// A shell script that answers `version` as the new binary would.
fn script(body: &str) -> Vec<u8> {
    format!("#!/bin/sh\n{body}\n").into_bytes()
}

fn answers() -> Vec<u8> {
    script(&format!("echo '{ABOUT}'"))
}

/// One archive entry: its path, its type and its content.
struct Entry {
    path: String,
    kind: tar::EntryType,
    data: Vec<u8>,
}

fn file(path: &str, data: &[u8]) -> Entry {
    Entry {
        path: path.to_owned(),
        kind: tar::EntryType::Regular,
        data: data.to_vec(),
    }
}

/// The entries of a release archive whose binary is `binary`.
fn release_entries(binary: &[u8]) -> Vec<Entry> {
    let top = Release::new(TAG).unwrap().name;
    vec![
        Entry {
            path: format!("{top}/"),
            kind: tar::EntryType::Directory,
            data: Vec::new(),
        },
        file(&format!("{top}/infinidysk"), binary),
        file(&format!("{top}/LICENSE"), b"MIT\n"),
        file(&format!("{top}/version.txt"), b"2.1.0\n"),
        file(&format!("{top}/commit.txt"), b"0123456789abcdef\n"),
    ]
}

fn pack(entries: &[Entry]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        // Written as bytes: `set_path` refuses the paths some cases need.
        let name = &mut header.as_old_mut().name;
        name[..entry.path.len()].copy_from_slice(entry.path.as_bytes());
        header.set_entry_type(entry.kind);
        header.set_mode(0o644);
        header.set_size(entry.data.len() as u64);
        if entry.kind == tar::EntryType::Symlink {
            header.set_link_name("/etc/passwd").unwrap();
        }
        header.set_cksum();
        tar.append(&header, entry.data.as_slice()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn release_archive() -> Vec<u8> {
    pack(&release_entries(&answers()))
}

/// What the release server does for one path.
#[derive(Clone)]
enum Answer {
    Body(Vec<u8>),
    Status(Status, Option<&'static str>),
    /// The body without its length, so only counting finds its size.
    Unsized(Vec<u8>),
    /// Half the body, then the connection drops.
    Cut(Vec<u8>),
    /// Half the body, then nothing.
    Stall(Vec<u8>),
}

type Assets = Arc<Mutex<HashMap<String, Answer>>>;

async fn serve_asset(State(assets): State<Assets>, UrlPath(path): UrlPath<String>) -> Reply {
    let answer = assets.lock().unwrap().get(&path).cloned();
    let halves = |body: Vec<u8>, then_wait: bool| {
        let half = body[..body.len() / 2].to_vec();
        let rest = async move {
            if then_wait {
                std::future::pending::<()>().await;
            }
            Err::<Vec<u8>, std::io::Error>(std::io::Error::other("the connection drops"))
        };
        let stream = futures_util::stream::once(async move { Ok(half) })
            .chain(futures_util::stream::once(rest));
        Body::from_stream(stream).into_response()
    };
    match answer {
        None => Status::NOT_FOUND.into_response(),
        Some(Answer::Body(body)) => body.into_response(),
        Some(Answer::Status(status, None)) => status.into_response(),
        Some(Answer::Status(status, Some(retry))) => (status, [(RETRY, retry)]).into_response(),
        Some(Answer::Unsized(body)) => {
            let chunk = futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) });
            Body::from_stream(chunk).into_response()
        }
        Some(Answer::Cut(body)) => halves(body, false),
        Some(Answer::Stall(body)) => halves(body, true),
    }
}

/// A release server on loopback and an install folder, both gone when the test ends.
struct Fixture {
    source: Source,
    install: PathBuf,
    assets: Assets,
    signer: Signer,
}

impl Fixture {
    async fn new() -> Self {
        let assets = Assets::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/{*path}", get(serve_asset))
            .with_state(Arc::clone(&assets));
        tokio::spawn(async move { axum::serve(listener, router).await });
        let install = std::env::temp_dir().join(format!("infinidysk-stage-{}", ItemId::new()));
        fs::create_dir_all(&install).unwrap();
        let signer = Signer::new(7);
        let mut source = Source::release();
        source.downloads = format!("http://{addr}");
        source.keys = vec![signer.public()];
        Self {
            source,
            install,
            assets,
            signer,
        }
    }

    fn put(&self, name: &str, answer: Answer) {
        self.assets
            .lock()
            .unwrap()
            .insert(format!("{TAG}/{name}"), answer);
    }

    /// Publishes `archive` with a good signature.
    fn publish(&self, archive: &[u8]) {
        self.put(&asset(), Answer::Body(archive.to_vec()));
        self.sign_with(self.signer.sign(archive, &comment()));
    }

    fn sign_with(&self, signature: String) {
        self.put(
            &format!("{}.minisig", asset()),
            Answer::Body(signature.into_bytes()),
        );
    }

    async fn stage(&self) -> Result<Staged, Error> {
        stage(&self.source, &self.install, TAG, &|_| {}).await
    }

    /// The failure of a release that must not pass, after checking nothing stays behind.
    async fn refused(&self) -> Error {
        let error = self.stage().await.expect_err("the release passed");
        assert!(
            !self.install.join(STAGING).exists(),
            "a refused release left files behind"
        );
        error
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.install);
    }
}

#[tokio::test]
async fn a_signed_release_is_made_ready_beside_the_binary() {
    let fixture = Fixture::new().await;
    fixture.publish(&release_archive());
    let seen = Mutex::new(Vec::new());
    let staged = stage(&fixture.source, &fixture.install, TAG, &|step| {
        seen.lock().unwrap().push(step);
    })
    .await
    .unwrap();

    assert_eq!(staged.dir, fixture.install.join(".update/2.1.0"));
    // The answer of the new binary, with the field this version does not know left out.
    assert_eq!(staged.about.version, "2.1.0");
    assert_eq!(
        staged.about.schema,
        Schema {
            sqlite: 7,
            postgres: 5,
            metrics: 4
        }
    );
    let mut names: Vec<String> = fs::read_dir(&staged.dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["LICENSE", "commit.txt", "infinidysk", "version.txt"]
    );
    assert_eq!(fs::read(staged.dir.join("LICENSE")).unwrap(), b"MIT\n");
    let mode = |name: &str| {
        let path = staged.dir.join(name);
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    };
    assert_eq!(mode("infinidysk") & 0o700, 0o700);
    assert_eq!(mode("LICENSE") & 0o111, 0);
    // Only this user enters the folder, and the downloaded archive is gone.
    let root = fixture.install.join(STAGING);
    assert_eq!(
        fs::metadata(&staged.dir).unwrap().permissions().mode() & 0o077,
        0
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let seen = seen.into_inner().unwrap();
    let size = release_archive().len() as u64;
    let total = Some(size);
    assert_eq!(
        seen.first(),
        Some(&Progress::Downloading { done: 0, total })
    );
    assert!(seen.contains(&Progress::Downloading { done: size, total }));
    assert_eq!(
        seen[seen.len() - 2..],
        [Progress::Verifying, Progress::Checking]
    );
}

#[tokio::test]
async fn an_earlier_download_is_replaced() {
    let fixture = Fixture::new().await;
    fixture.publish(&release_archive());
    let old = fixture.install.join(".update/2.0.5");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("infinidysk"), b"left by an update that never ran").unwrap();
    fixture.stage().await.unwrap();
    assert!(!old.exists());
    // A second run of the same release starts again from nothing.
    fixture.stage().await.unwrap();
}

#[tokio::test]
async fn a_signature_this_binary_cannot_trust_stops_the_update() {
    let archive = release_archive();
    let stranger = Signer::new(9);
    // The same key id as the trusted key, but another key.
    let forger = Signer {
        key: SigningKey::from_bytes(&[9; 32]),
        id: [7; 8],
    };
    let mut changed = archive.clone();
    *changed.last_mut().unwrap() ^= 1;
    let signer = Signer::new(7);
    let cases = [
        (
            "a key this binary does not know",
            archive.clone(),
            stranger.sign(&archive, &comment()),
            Failure::UnknownKey,
        ),
        (
            "another key under the trusted id",
            archive.clone(),
            forger.sign(&archive, &comment()),
            Failure::BadSignature,
        ),
        (
            "an archive that changed after it was signed",
            changed,
            signer.sign(&archive, &comment()),
            Failure::BadSignature,
        ),
        (
            "a signature for another tag",
            archive.clone(),
            signer.sign(&archive, &comment().replace(TAG, "v2.0.9")),
            Failure::WrongRelease,
        ),
        (
            "a signature for another archive of the same tag",
            archive.clone(),
            signer.sign(&archive, &format!("infinidysk {TAG} other.tar.gz")),
            Failure::WrongRelease,
        ),
        (
            "a signature over the file instead of its hash",
            archive.clone(),
            signer.sign_legacy(&archive, &comment()),
            Failure::BadSignature,
        ),
        (
            "a file that is no signature",
            archive.clone(),
            "<html>not found</html>".to_owned(),
            Failure::BadSignature,
        ),
    ];
    for (what, served, signature, failure) in cases {
        let fixture = Fixture::new().await;
        fixture.put(&asset(), Answer::Body(served));
        fixture.sign_with(signature);
        assert_eq!(fixture.refused().await.failure(), failure, "{what}");
    }
}

/// A new key is added in one release and signs the next: a binary that has both keys takes
/// either signature, and a binary from before the new key asks for an update by hand.
#[tokio::test]
async fn a_release_signed_with_a_new_key_needs_a_binary_that_has_it() {
    let (old, new) = (Signer::new(1), Signer::new(2));
    let archive = release_archive();
    let mut fixture = Fixture::new().await;
    fixture.put(&asset(), Answer::Body(archive.clone()));
    fixture.sign_with(new.sign(&archive, &comment()));

    fixture.source.keys = vec![old.public(), new.public()];
    fixture.stage().await.unwrap();
    fixture.source.keys = vec![old.public()];
    assert_eq!(fixture.refused().await.failure(), Failure::UnknownKey);
    fixture.source.keys = Vec::new();
    assert_eq!(fixture.refused().await.failure(), Failure::UnknownKey);
}

#[tokio::test]
async fn an_archive_that_is_not_a_release_stops_the_update() {
    let top = Release::new(TAG).unwrap().name;
    let with = |extra: Entry| {
        let mut entries = release_entries(&answers());
        entries.push(extra);
        entries
    };
    let without = |name: &str| {
        let mut entries = release_entries(&answers());
        entries.retain(|entry| !entry.path.ends_with(name));
        entries
    };
    let mut other_version = without("version.txt");
    other_version.push(file(&format!("{top}/version.txt"), b"2.0.9\n"));
    let mut not_text = without("version.txt");
    not_text.push(file(&format!("{top}/version.txt"), b"2.1.0\xff\n"));
    let mut long_version = without("version.txt");
    long_version.push(file(
        &format!("{top}/version.txt"),
        format!("2.1.0{}\n", " ".repeat(200)).as_bytes(),
    ));
    let mut many = release_entries(&answers());
    many.extend((0..MAX_ENTRIES).map(|n| file(&format!("{top}/later-{n}"), b"")));
    let cases: Vec<(&str, Vec<Entry>, &str)> = vec![
        (
            "a file outside the top folder",
            with(file("infinidysk", b"")),
            "which no release has",
        ),
        (
            "a path that leaves the folder",
            with(file(&format!("{top}/../infinidysk"), b"")),
            "which no release has",
        ),
        (
            "a folder below the top folder",
            with(file(&format!("{top}/bin/infinidysk"), b"")),
            "which no release has",
        ),
        (
            "a link in place of a file",
            with(Entry {
                path: format!("{top}/LICENSE.txt"),
                kind: tar::EntryType::Symlink,
                data: Vec::new(),
            }),
            "which no release has",
        ),
        (
            "a link under the name of a file",
            {
                let mut entries = without("LICENSE");
                entries.push(Entry {
                    path: format!("{top}/LICENSE"),
                    kind: tar::EntryType::Symlink,
                    data: Vec::new(),
                });
                entries
            },
            "which no release has",
        ),
        (
            "the same file twice",
            with(file(&format!("{top}/infinidysk"), b"second")),
            "holds infinidysk twice",
        ),
        (
            "a top folder entry with a body",
            {
                let mut entries = release_entries(&answers());
                entries[0].data = vec![0; 1000];
                entries
            },
            "which no release has",
        ),
        (
            "the top folder twice",
            with(Entry {
                path: format!("{top}/"),
                kind: tar::EntryType::Directory,
                data: Vec::new(),
            }),
            "which no release has",
        ),
        ("a missing file", without("commit.txt"), "has no commit.txt"),
        (
            "the files of another version",
            other_version,
            "holds version 2.0.9, not 2.1.0",
        ),
        (
            "a version file that is not text",
            not_text,
            "version.txt of the archive is not text",
        ),
        (
            "a version file longer than a version",
            long_version,
            "version.txt of the archive is longer than 128 bytes",
        ),
        ("too many entries", many, "more than 64 entries"),
    ];
    for (what, entries, says) in cases {
        let fixture = Fixture::new().await;
        fixture.publish(&pack(&entries));
        let error = fixture.refused().await;
        assert_eq!(error.failure(), Failure::BadArchive, "{what}: {error}");
        assert!(error.to_string().contains(says), "{what}: {error}");
    }

    let fixture = Fixture::new().await;
    fixture.publish(b"this is not gzip");
    let error = fixture.refused().await;
    assert_eq!(error.failure(), Failure::BadArchive, "{error}");

    // A damaged gzip checksum, past the end of the tar entries.
    let mut damaged = release_archive();
    let at = damaged.len() - 8;
    damaged[at] ^= 0xff;
    let fixture = Fixture::new().await;
    fixture.publish(&damaged);
    let error = fixture.refused().await;
    assert_eq!(error.failure(), Failure::BadArchive, "{error}");
    assert!(error.to_string().contains("cannot be read"), "{error}");
}

/// A record that renames or describes the entry after it. The archive library reads such a
/// record into memory whole, before any size check sees it, so a release holds none.
#[tokio::test]
async fn an_archive_with_an_extension_record_stops_the_update() {
    let top = Release::new(TAG).unwrap().name;
    let records = [
        (
            tar::EntryType::GNULongName,
            format!("{top}/infinidysk\0").into_bytes(),
        ),
        (tar::EntryType::GNULongLink, b"nothing\0".to_vec()),
        (
            tar::EntryType::XHeader,
            b"30 mtime=1700000000.000000000\n".to_vec(),
        ),
    ];
    for (kind, data) in records {
        let fixture = Fixture::new().await;
        let mut entries = release_entries(&answers());
        // Before the binary. A reader that follows such records finds a valid release.
        let record = Entry {
            path: "././@LongLink".to_owned(),
            kind,
            data,
        };
        entries.insert(1, record);
        fixture.publish(&pack(&entries));
        let error = fixture.refused().await;
        assert_eq!(error.failure(), Failure::BadArchive, "{kind:?}: {error}");
        assert!(error.to_string().contains("@LongLink"), "{kind:?}: {error}");
    }
}

/// A later release may ship one more file; older installs must still take it.
#[tokio::test]
async fn a_file_no_release_has_yet_is_skipped() {
    let top = Release::new(TAG).unwrap().name;
    let mut entries = release_entries(&answers());
    entries.insert(2, file(&format!("{top}/README.md"), b"later\n"));
    let mut fixture = Fixture::new().await;
    fixture.publish(&pack(&entries));
    let staged = fixture.stage().await.unwrap();
    assert!(!staged.dir.join("README.md").exists());

    // It still counts toward the size of the content: the release files alone fit.
    fixture.source.limits.expanded = answers().len() as u64 + 30;
    let error = fixture.refused().await;
    assert_eq!(error.failure(), Failure::TooLarge, "{error}");
}

#[tokio::test]
async fn an_archive_without_its_folder_entry_is_a_release() {
    let fixture = Fixture::new().await;
    let mut entries = release_entries(&answers());
    entries.remove(0);
    fixture.publish(&pack(&entries));
    fixture.stage().await.unwrap();
}

/// The release workflow packs with this script, so this is the archive users get.
#[tokio::test]
async fn the_archive_the_release_workflow_packs_is_a_release() {
    let tar = std::process::Command::new("tar").arg("--version").output();
    if !tar.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("GNU tar")) {
        eprintln!("skipped: the packing script needs GNU tar");
        return;
    }
    let fixture = Fixture::new().await;
    let folder = fixture.install.join(Release::new(TAG).unwrap().name);
    fs::create_dir(&folder).unwrap();
    for entry in release_entries(&answers()).iter().skip(1) {
        let name = entry.path.rsplit('/').next().unwrap();
        fs::write(folder.join(name), &entry.data).unwrap();
    }
    fs::set_permissions(folder.join(BINARY), fs::Permissions::from_mode(0o755)).unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.github/scripts/pack-archive.sh"
    );
    // With a slash, as a shell completes a folder name: the archive still goes beside it.
    let packed = std::process::Command::new("bash")
        .arg(script)
        .arg(format!("{}/", folder.display()))
        .status()
        .unwrap();
    assert!(packed.success());
    let archive = fs::read(fixture.install.join(asset())).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    fs::remove_file(fixture.install.join(asset())).unwrap();

    fixture.publish(&archive);
    fixture.stage().await.unwrap();
}

/// The release workflow signs with this script, so this is the signature users get.
#[tokio::test]
async fn the_signature_the_release_workflow_makes_is_accepted() {
    let mut fixture = Fixture::new().await;
    let work = fixture.install.join("signing");
    fs::create_dir(&work).unwrap();
    let (public, secret) = (work.join("test.pub"), work.join("test.key"));
    // `-W` makes a key with no password. minisign has it from 0.11 on.
    let made = std::process::Command::new("minisign")
        .args(["-G", "-W", "-p"])
        .arg(&public)
        .arg("-s")
        .arg(&secret)
        .output();
    if !made.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: the signing script needs minisign 0.11 or later");
        return;
    }
    let archive = release_archive();
    fs::write(work.join(asset()), &archive).unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.github/scripts/sign-archives.sh"
    );
    let signed = std::process::Command::new("bash")
        .arg(script)
        .arg(TAG)
        .arg(&work)
        .env("MINISIGN_SECRET_KEY", fs::read_to_string(&secret).unwrap())
        .env_remove("MINISIGN_PASSWORD")
        .status()
        .unwrap();
    assert!(signed.success());
    let signature = fs::read_to_string(work.join(format!("{}.minisig", asset()))).unwrap();
    let key = PublicKey::decode(&fs::read_to_string(&public).unwrap()).unwrap();
    fs::remove_dir_all(&work).unwrap();

    fixture.source.keys = vec![key];
    fixture.put(&asset(), Answer::Body(archive));
    fixture.sign_with(signature);
    fixture.stage().await.unwrap();
}

#[tokio::test]
async fn sizes_past_the_limits_stop_the_update() {
    let archive = release_archive();
    // The archive, by the length the host states and by counting.
    for answer in [
        Answer::Body(archive.clone()),
        Answer::Unsized(archive.clone()),
    ] {
        let mut fixture = Fixture::new().await;
        fixture.publish(&archive);
        fixture.put(&asset(), answer);
        fixture.source.limits.archive = archive.len() as u64 - 1;
        let error = fixture.refused().await;
        assert_eq!(error.failure(), Failure::TooLarge, "{error}");
        assert!(
            error.to_string().starts_with("the archive is larger"),
            "{error}"
        );
    }
    // The files in it.
    let mut fixture = Fixture::new().await;
    fixture.publish(&archive);
    fixture.source.limits.expanded = answers().len() as u64 + 3;
    let error = fixture.refused().await;
    assert_eq!(error.failure(), Failure::TooLarge, "{error}");
    assert!(
        error.to_string().contains("content of the archive"),
        "{error}"
    );
    // The signature file.
    for answer in [
        Answer::Body(vec![b'a'; 5000]),
        Answer::Unsized(vec![b'a'; 5000]),
    ] {
        let fixture = Fixture::new().await;
        fixture.publish(&archive);
        fixture.put(&format!("{}.minisig", asset()), answer);
        let error = fixture.refused().await;
        assert_eq!(error.failure(), Failure::TooLarge, "{error}");
        assert_eq!(error.to_string(), "the signature file is larger than 4 KB");
    }
}

#[tokio::test]
async fn a_download_host_that_does_not_deliver_stops_the_update() {
    let archive = release_archive();
    let cases = [
        ("no archive", None, Failure::NotPublished),
        (
            "too many requests",
            Some(Answer::Status(Status::TOO_MANY_REQUESTS, Some("120"))),
            Failure::RateLimited,
        ),
        (
            "refused",
            Some(Answer::Status(Status::FORBIDDEN, None)),
            Failure::RateLimited,
        ),
        (
            "a server error",
            Some(Answer::Status(Status::BAD_GATEWAY, None)),
            Failure::NoNetwork,
        ),
        (
            "a connection that drops",
            Some(Answer::Cut(archive.clone())),
            Failure::NoNetwork,
        ),
        (
            "a download that stalls",
            Some(Answer::Stall(archive.clone())),
            Failure::NoNetwork,
        ),
    ];
    for (what, answer, failure) in cases {
        let mut fixture = Fixture::new().await;
        fixture.publish(&archive);
        if what == "a download that stalls" {
            fixture.source.limits.download = Duration::from_millis(500);
        }
        match answer {
            Some(answer) => fixture.put(&asset(), answer),
            None => drop(
                fixture
                    .assets
                    .lock()
                    .unwrap()
                    .remove(&format!("{TAG}/{}", asset())),
            ),
        }
        let error = fixture.refused().await;
        assert_eq!(error.failure(), failure, "{what}: {error}");
        if what == "too many requests" {
            assert!(
                error.to_string().ends_with("try again in 120 seconds"),
                "{error}"
            );
        }
    }

    // No signature, and no host at all.
    let mut fixture = Fixture::new().await;
    fixture.put(&asset(), Answer::Body(archive));
    assert_eq!(fixture.refused().await.failure(), Failure::NotPublished);
    fixture.source.downloads = "http://127.0.0.1:1".to_owned();
    let error = fixture.refused().await;
    assert_eq!(error.failure(), Failure::NoNetwork, "{error}");
    assert!(!error.to_string().contains("127.0.0.1"), "{error}");
}

#[tokio::test]
async fn a_dropped_update_leaves_nothing_behind() {
    let archive = release_archive();
    let fixture = Fixture::new().await;
    fixture.publish(&archive);
    fixture.put(&asset(), Answer::Stall(archive));
    let staging = fixture.install.join(STAGING);
    // Boxed, so `drop` ends the future itself.
    let mut update = Box::pin(fixture.stage());
    // Until half the archive is on disk; the host then waits.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !staging.join(asset()).exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the download did not start"
        );
        let _ = tokio::time::timeout(Duration::from_millis(20), &mut update).await;
    }
    drop(update);
    assert!(!staging.exists(), "a dropped update left files behind");
}

/// File work on the blocking pool goes on after `stage` is dropped. What it makes after the
/// drop removed the staging folder goes too.
#[tokio::test]
async fn file_work_that_ends_after_a_drop_leaves_nothing_behind() {
    let fixture = Fixture::new().await;
    let staging = fixture.install.join(STAGING);
    let cleanup = Cleanup::new(staging.clone());
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let dir = staging.join("2.1.0");
    let work = cleanup.blocking(move |_| {
        wait.recv().unwrap();
        fs::create_dir_all(dir).unwrap();
    });
    drop(cleanup);
    go.send(()).unwrap();
    work.await.unwrap();
    assert!(!staging.exists(), "work after a drop left files behind");
}

#[tokio::test]
async fn a_new_binary_that_does_not_answer_stops_the_update() {
    let cases = [
        (
            "it fails",
            script("echo 'cannot start' >&2; exit 3"),
            "cannot start",
        ),
        (
            "it is another version",
            script(&format!("echo '{}'", ABOUT.replace("2.1.0", "2.0.9"))),
            "it says it is version 2.0.9, not 2.1.0",
        ),
        (
            "it says something else",
            script("echo ready"),
            "it did not say which version it is",
        ),
        ("it hangs", script("exec sleep 30"), "it did not answer in"),
        (
            "it writes without end",
            script("exec yes"),
            "it wrote more than 64 KB",
        ),
        (
            "it writes errors without end",
            script("exec yes >&2"),
            "it wrote more than 64 KB",
        ),
        // A binary for another CPU: no program this system can start.
        ("it is no program", vec![0x7f, b'E', b'L', b'F', 0, 0], ""),
    ];
    for (what, binary, says) in cases {
        let mut fixture = Fixture::new().await;
        fixture.publish(&pack(&release_entries(&binary)));
        if what == "it hangs" {
            fixture.source.limits.first_run = Duration::from_millis(500);
        }
        let error = fixture.refused().await;
        assert_eq!(error.failure(), Failure::DoesNotRun, "{what}: {error}");
        assert!(error.to_string().contains(says), "{what}: {error}");
    }
}

#[tokio::test]
async fn an_install_folder_that_cannot_be_written_stops_the_update() {
    let fixture = Fixture::new().await;
    fixture.publish(&release_archive());
    // A file where the staging folder goes: nothing can be created in it.
    fs::File::create(fixture.install.join(STAGING))
        .unwrap()
        .write_all(b"in the way")
        .unwrap();
    let error = fixture.stage().await.expect_err("the release passed");
    assert_eq!(error.failure(), Failure::NotWritable, "{error}");
}

#[test]
fn only_a_version_tag_names_a_release() {
    assert_eq!(Release::new("v2.1.0").unwrap().version, "2.1.0");
    assert!(
        Release::new("v2.1.0")
            .unwrap()
            .name
            .starts_with("infinidysk-v2.1.0-linux-")
    );
    for tag in ["2.1.0", "v2.1", "latest", "v2.1.0/../..", "v", ""] {
        let error = Release::new(tag).expect_err(tag);
        assert_eq!(error.failure(), Failure::NotPublished, "{tag}");
    }
}

#[test]
fn every_committed_release_key_is_a_key() {
    for (name, text) in RELEASE_KEYS {
        assert!(
            PublicKey::decode(text).is_ok(),
            "release-keys/{name} is no minisign public key"
        );
    }
    assert_eq!(release_keys().len(), RELEASE_KEYS.len());
}

#[test]
fn this_binary_says_what_it_is() {
    let about = About::own();
    assert_eq!(about.version, VERSION);
    assert!(about.schema.sqlite > 0);
    assert!(about.schema.postgres > 0);
    assert!(about.schema.metrics > 0);
    let text = serde_json::to_string(&about).unwrap();
    assert_eq!(serde_json::from_str::<About>(&text).unwrap(), about);
}
