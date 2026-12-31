#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use infinidysk_import::decypharr::{Error, FolderNaming, Skip, survey, survey_with_library_dirs};
use sha2::{Digest as _, Sha256};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "infinidysk-decypharr-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_dir(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/decypharr")
        .join(version)
}

/// Captures relative path -> SHA-256 for every file under `root` to verify zero mutation.
fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, [u8; 32]> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, [u8; 32]>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                walk(base, &path, out);
            } else {
                let data = fs::read(&path).unwrap();
                let digest: [u8; 32] = Sha256::digest(&data).into();
                out.insert(path.strip_prefix(base).unwrap().to_path_buf(), digest);
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[tokio::test]
async fn golden_v25_and_v272_fixtures_survey_identically_and_never_mutate_source() {
    for version in ["v25", "v272"] {
        let dir = fixture_dir(version);
        let before = snapshot_tree(&dir);

        let report = survey(&dir, |_| {}).await.unwrap();
        let after = snapshot_tree(&dir);
        assert_eq!(before, after, "{version} fixture was mutated by survey");

        assert_eq!(report.entries_db_version, 5, "{version}");
        assert_eq!(report.items_db_version, 5, "{version}");
        assert_eq!(report.queue_db_version, Some(5), "{version}");
        assert_eq!(report.mount_dir, "/mnt/decypharr", "{version}");
        assert_eq!(report.mount_type, "dfs", "{version}");
        assert_eq!(report.folder_naming, FolderNaming::Filename, "{version}");
        assert_eq!(report.default_download_action, "symlink", "{version}");
        assert_eq!(
            report.url_base.trim_end_matches('/'),
            "/decypharr",
            "{version}"
        );
        assert!(!report.strm_enabled, "{version}");
        assert_eq!(report.debrid_accounts, 1, "{version}");
        // The debrid entry names no item, so Decypharr cannot serve it either.
        assert!(!report.needs_source_mount(), "{version}");
        assert_eq!(report.direct_mount_problem(), None, "{version}");

        assert_eq!(report.entries_total, 9, "{version}");
        assert_eq!(report.entries_nzb, 8, "{version}");
        assert_eq!(report.entries_non_nzb, 1, "{version}");
        assert_eq!(report.entries_bad, 1, "{version}");
        assert_eq!(
            report.entries_by_action.get("symlink"),
            Some(&7),
            "{version}"
        );
        assert_eq!(
            report.entries_by_action.get("download"),
            Some(&1),
            "{version}"
        );

        assert_eq!(report.visible_files_nzb, 9, "{version}");
        assert_eq!(report.visible_files_non_nzb, 2, "{version}");
        assert_eq!(report.visible_files_deleted, 1, "{version}");
        assert_eq!(report.folder_name_mismatches, 0, "{version}");

        assert_eq!(report.meta_v2_files, 9, "{version}");
        assert_eq!(report.meta_legacy_files, 0, "{version}");
        assert_eq!(report.unmatched_meta_files, 1, "{version}");
        assert_eq!(report.meta_bad_jobs, 1, "{version}");
        assert_eq!(report.queue_active_nzbs, 1, "{version}");
        assert_eq!(report.queue_failed_nzbs, 0, "{version}");
        assert_eq!(report.staged_nzb_files, 1, "{version}");

        // nzo-2 multi-volume RAR (24_365)
        assert_eq!(report.offline_untrusted_tail, 1, "{version}");
        assert_eq!(report.offline_untrusted_tail_bytes, 24_365, "{version}");
        // nzo-1 (20_380, 1 probe) + nzo-6/8.mkv (6_096, 2 probes)
        // + nzo-3 estimated plain (10_200, 3 probes) + nzo-4 repeated msg-id (3_500, 1 probe)
        // + nzo-5 encrypted stored RAR (4_096, 1 probe)
        assert_eq!(report.needs_probe, 5, "{version}");
        assert_eq!(report.needs_probe_bytes, 44_272, "{version}");
        assert_eq!(report.estimated_probes, 8, "{version}");

        assert_eq!(report.importable_files(), 6, "{version}");
        assert_eq!(report.importable_bytes(), 68_637, "{version}");

        assert_eq!(
            report.skipped.get(&Skip::CompressedArchive),
            Some(&1),
            "{version}"
        );
        assert_eq!(report.skipped.get(&Skip::Encrypted), None, "{version}");
        assert_eq!(
            report.skipped.get(&Skip::LocalDownload),
            Some(&1),
            "{version}"
        );
        assert_eq!(
            report.skipped.get(&Skip::IncompleteJob),
            Some(&1),
            "{version}"
        );
        assert_eq!(report.skipped_bytes, 12_288, "{version}");
        assert!(
            report.failures.is_empty(),
            "{version}: {:?}",
            report.failures
        );

        assert_eq!(report.providers.total, 2, "{version}");
        assert_eq!(report.providers.primaries, 1, "{version}");
        assert_eq!(report.providers.backups, 1, "{version}");
        assert_eq!(report.providers.catalog_matched, 1, "{version}");
        assert_eq!(
            report.providers.custom_with_catalog_backbone, 1,
            "{version}"
        );
        assert_eq!(report.arrs.matched, 1, "{version}");
        assert_eq!(report.arrs.prowlarr_skipped, 1, "{version}");

        // Rendered text never leaks placeholder secrets or binary size units.
        let rendered = report.to_string();
        for forbidden in [
            "placeholder-pass-1",
            "placeholder-pass-2",
            "placeholder-sonarr-token",
            "placeholder-debrid-key",
            "placeholder-session-secret",
            "placeholder-strm-secret",
            "MiB",
            "GiB",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "{version} leaked {forbidden}"
            );
        }
        assert!(rendered.contains("68.6 KB"), "{rendered}");
    }
}

#[tokio::test]
async fn library_scan_distinguishes_an_unknown_mount_from_the_filesystem_root() {
    let tmp = TempDir::new();
    let source = tmp.path().join("source");
    copy_dir_recursive(&fixture_dir("v272"), &source);
    let lib = tmp.path().join("library");
    fs::create_dir(&lib).unwrap();
    symlink("/__all__/100/1.mkv", lib.join("1.mkv")).unwrap();

    let config = source.join("config.json");
    fs::write(&config, "{}").unwrap();
    let report = survey_with_library_dirs(&source, std::slice::from_ref(&lib), |_| {})
        .await
        .unwrap();
    assert!(report.library_links.is_none());
    assert!(report.to_string().contains("library links: unavailable"));

    fs::write(&config, r#"{"mount":{"mount_path":"/"}}"#).unwrap();
    let report = survey_with_library_dirs(&source, &[lib], |_| {})
        .await
        .unwrap();
    let links = report.library_links.unwrap();
    assert_eq!(links.matched_all_links, 1);
    assert_eq!(links.matched_files, 1);
}

#[tokio::test]
async fn library_dir_scan_matches_importable_links_and_isolates_debrid_and_dir_symlinks() {
    let tmp = TempDir::new();
    let lib = tmp.path().join("library");
    let show_dir = lib.join("shows");
    fs::create_dir_all(&show_dir).unwrap();

    // Outside directory pointed to by a directory symlink; must never be walked.
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    symlink(
        "/mnt/decypharr/__all__/100/1.mkv",
        outside.join("escaped.mkv"),
    )
    .unwrap();
    symlink(&outside, lib.join("linked-dir")).unwrap();

    // Importable __all__ links (two distinct symlinks to the same file must both count,
    // while matched_files stays deduplicated).
    symlink("/mnt/decypharr/__all__/100/1.mkv", show_dir.join("ep1.mkv")).unwrap();
    symlink(
        "/mnt/decypharr/__all__/100/1.mkv",
        show_dir.join("ep1-copy.mkv"),
    )
    .unwrap();
    // Importable nzbs/ link (relative, using backslash-welded filename).
    let canonical_show = fs::canonicalize(&show_dir).unwrap();
    let depth = canonical_show.components().count();
    let mut rel = PathBuf::new();
    for _ in 0..depth {
        rel.push("..");
    }
    rel.push(r"mnt/decypharr/nzbs/101/sub\2.mkv");
    symlink(&rel, show_dir.join("ep2.mkv")).unwrap();

    // Debrid-owned file in mixed folder 105 -> must count as other_mount_links, not matched.
    symlink(
        "/mnt/decypharr/__all__/105/shared.mkv",
        show_dir.join("debrid.mkv"),
    )
    .unwrap();
    // Skipped compressed 7z file -> other_mount_links, not matched.
    symlink(
        "/mnt/decypharr/__all__/104/5.mkv",
        show_dir.join("compressed.mkv"),
    )
    .unwrap();
    // Unrelated symlink outside /mnt/decypharr -> ignored.
    symlink("/other/disk/file.mkv", show_dir.join("unrelated.mkv")).unwrap();

    // Symlinked intermediate `alias -> real/lib` with `alias/../other` must resolve via
    // filesystem semantics rather than lexical `..` stripping.
    let real_parent = tmp.path().join("real");
    let real_lib = real_parent.join("lib");
    let real_other = real_parent.join("other");
    fs::create_dir_all(&real_lib).unwrap();
    fs::create_dir_all(&real_other).unwrap();
    symlink(&real_lib, tmp.path().join("alias")).unwrap();
    symlink(
        "/mnt/decypharr/__all__/105/8.mkv",
        real_other.join("ep8.mkv"),
    )
    .unwrap();
    let alias_other = tmp.path().join("alias").join("..").join("other");

    let missing = tmp.path().join("does-not-exist");
    // Pass `lib` as a relative path AND overlap it with `show_dir` to ensure directory
    // deduplication prevents double-counting links across overlapping roots.
    let cwd = std::env::current_dir().unwrap();
    let root_alias = tmp.path().join("library-alias");
    symlink(&lib, &root_alias).unwrap();
    let rel_lib = relative_path(&cwd, &root_alias);
    assert!(rel_lib.is_relative(), "{}", rel_lib.display());

    let report = survey_with_library_dirs(
        &fixture_dir("v272"),
        &[rel_lib, show_dir, alias_other, missing],
        |_| {},
    )
    .await
    .unwrap();
    let links = report.library_links.expect("library_links populated");
    assert_eq!(links.roots_scanned, 3);
    assert_eq!(links.roots_unreadable, 1);
    assert_eq!(links.matched_all_links, 3);
    assert_eq!(links.matched_nzbs_links, 1);
    assert_eq!(links.matched_files, 3);
    assert_eq!(links.other_mount_links, 2);
}

fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from_parts: Vec<_> = from.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let common = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from_parts.len() {
        out.push("..");
    }
    for part in &to_parts[common..] {
        out.push(part);
    }
    out
}

#[tokio::test]
async fn hostile_and_corrupt_inputs_fail_safely_or_isolate_per_job() {
    let base = fixture_dir("v272");

    // 1. Corrupt byte in entries.db invalidates the whole survey.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        let db = tmp.path().join("db/entries.db");
        let mut bytes = fs::read(&db).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        fs::write(&db, bytes).unwrap();
        let err = survey(tmp.path(), |_| {}).await.unwrap_err();
        assert!(
            matches!(
                err,
                Error::Database {
                    name: "entries",
                    ..
                }
            ),
            "{err}"
        );
    }

    // 2. Torn tail in items.db invalidates the whole survey.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        let db = tmp.path().join("db/items.db");
        let mut bytes = fs::read(&db).unwrap();
        bytes.extend_from_slice(&[1, 2, 3, 4, 5]);
        fs::write(&db, bytes).unwrap();
        let err = survey(tmp.path(), |_| {}).await.unwrap_err();
        assert!(
            matches!(err, Error::Database { name: "items", .. }),
            "{err}"
        );
    }

    // 3. Pending compaction artifact beside entries.db stops the survey.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        fs::write(tmp.path().join("db/entries.db.compact.tmp"), b"tmp").unwrap();
        let err = survey(tmp.path(), |_| {}).await.unwrap_err();
        assert!(
            matches!(err, Error::PendingCompaction { name: "entries" }),
            "{err}"
        );
    }

    // 4. Corrupt v2 .meta isolates to that job while other jobs succeed.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        fs::write(
            tmp.path().join("usenet/meta/nzo-1.meta"),
            [0xB1, 0x05, 0x00, 0x00],
        )
        .unwrap();
        let report = survey(tmp.path(), |_| {}).await.unwrap();
        assert_eq!(report.needs_probe, 4);
        assert_eq!(report.failures.values().sum::<u64>(), 1);
    }

    // 5. Legacy non-0xB1 .meta is reported as Skip::LegacyMetaFormat without blocking others.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        fs::write(tmp.path().join("usenet/meta/nzo-1.meta"), b"\x0a\x05nzo-1").unwrap();
        let report = survey(tmp.path(), |_| {}).await.unwrap();
        assert_eq!(report.meta_legacy_files, 1);
        assert_eq!(report.skipped.get(&Skip::LegacyMetaFormat), Some(&1));
        assert_eq!(report.needs_probe, 4);
    }

    // 5b. Empty 0-byte .meta is reported as unreadable/corrupt, never as legacy.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        fs::write(tmp.path().join("usenet/meta/nzo-1.meta"), b"").unwrap();
        let report = survey(tmp.path(), |_| {}).await.unwrap();
        assert_eq!(report.meta_legacy_files, 0);
        assert_eq!(report.meta_unreadable_files, 1);
        assert!(!report.skipped.contains_key(&Skip::LegacyMetaFormat));
        assert_eq!(report.failures.get("empty .meta file"), Some(&1));
        assert_eq!(report.needs_probe, 4);
    }

    // 6. Symlinked config.json, intermediate usenet/, or .meta inside source dir is never followed.
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        let real_cfg = tmp.path().join("real-config.json");
        fs::rename(tmp.path().join("config.json"), &real_cfg).unwrap();
        symlink(&real_cfg, tmp.path().join("config.json")).unwrap();
        let err = survey(tmp.path(), |_| {}).await.unwrap_err();
        assert!(matches!(err, Error::Config), "{err}");
    }
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        let real_usenet = tmp.path().join("data-usenet");
        fs::rename(tmp.path().join("usenet"), &real_usenet).unwrap();
        symlink(&real_usenet, tmp.path().join("usenet")).unwrap();
        let err = survey(tmp.path(), |_| {}).await.unwrap_err();
        assert!(matches!(err, Error::Io { .. }), "{err}");
    }
    {
        let tmp = TempDir::new();
        copy_dir_recursive(&base, tmp.path());
        let real_meta = tmp.path().join("usenet/meta/nzo-1.real");
        fs::rename(tmp.path().join("usenet/meta/nzo-1.meta"), &real_meta).unwrap();
        symlink(&real_meta, tmp.path().join("usenet/meta/nzo-1.meta")).unwrap();
        let report = survey(tmp.path(), |_| {}).await.unwrap();
        assert_eq!(report.needs_probe, 4);
        assert_eq!(report.failures.get("unreadable .meta file"), Some(&1));
    }
}

#[tokio::test]
async fn resume_allows_remount_and_password_rotation_but_rechecks_planned_metadata() {
    use infinidysk_import::decypharr::prepare;

    let source = fixture_dir("v272");
    let original = prepare(&source, |_| {}).await.unwrap();
    let copy = TempDir::new();
    copy_dir_recursive(&source, copy.path());
    let config = copy.path().join("config.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value["usenet"]["providers"][0]["password"] = "rotated".into();
    fs::write(config, serde_json::to_vec(&value).unwrap()).unwrap();
    fs::write(copy.path().join("db/queue.db"), b"truncated").unwrap();
    assert!(matches!(
        survey(copy.path(), |_| {}).await,
        Err(Error::Database { name: "queue", .. })
    ));
    let install = prepare(copy.path(), |_| {}).await.unwrap();
    assert_eq!(
        install.survey.importable_files(),
        original.survey.importable_files()
    );
    assert!(
        install
            .survey
            .to_string()
            .contains("queue.db not inspected")
    );
    assert_eq!(original.source_id, install.source_id);

    let meta = copy.path().join("usenet/meta/nzo-1.meta");
    let mut bytes = fs::read(&meta).unwrap();
    bytes.pop();
    fs::write(meta, bytes).unwrap();
    let changed = prepare(copy.path(), |_| {}).await.unwrap();
    assert_ne!(changed.source_id, install.source_id);
    let db = infinidysk_db::Db::connect("sqlite::memory:").await.unwrap();
    let client = infinidysk_nntp::Client::new([]);
    assert!(matches!(
        install.apply(&db, &client, |_| {}).await,
        Err(Error::Changed)
    ));
    assert!(!db.has_legacy_paths().await.unwrap());
}

#[tokio::test]
async fn signed_streams_use_entry_file_ids_and_resume_without_storing_credentials() {
    use infinidysk_import::decypharr::prepare;
    let copy = TempDir::new();
    let source = fixture_dir("v272");
    for sub in ["db", "usenet/meta"] {
        fs::create_dir_all(copy.path().join(sub)).unwrap();
    }
    for file in ["db/entries.db", "db/items.db", "usenet/meta/nzo-2.meta"] {
        fs::copy(source.join(file), copy.path().join(file)).unwrap();
    }
    let mut cfg: serde_json::Value =
        serde_json::from_slice(&fs::read(source.join("config.json")).unwrap()).unwrap();
    cfg["strm"]["enabled"] = true.into();
    cfg["strm"]["path"] = "/export".into();
    fs::write(
        copy.path().join("config.json"),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    let before = snapshot_tree(copy.path());
    let install = prepare(copy.path(), |_| {}).await.unwrap();
    let db = infinidysk_db::Db::connect("sqlite::memory:").await.unwrap();
    let client = infinidysk_nntp::Client::new([]);
    let result = install.apply(&db, &client, |_| {}).await.unwrap();
    assert_eq!(result.files, 1);
    for _ in 0..2 {
        assert_eq!(install.install_streams(&db).await.unwrap(), 1);
        let streams = db.decypharr_streams().await.unwrap();
        assert_eq!(streams.len(), 1);
        let (id, verifier, item) = &streams[0];
        assert!(id.starts_with("nzo-2/"));
        let sig = install.config().stream_signature(id).unwrap();
        assert_ne!(verifier, &sig);
        assert_eq!(verifier.len(), 64);
        assert_eq!(*item, db.legacy_path_entries().await.unwrap()[0].1);
        assert_eq!(
            install.config().stream_prefix().as_deref(),
            Some("/decypharr")
        );
    }
    assert_eq!(before, snapshot_tree(copy.path()));
}

#[tokio::test]
async fn encrypted_rar5_import_persists_plaintext_length_and_encryption() {
    let source = TempDir::new();
    let root = source.path();
    fs::create_dir_all(root.join("db")).unwrap();
    fs::create_dir_all(root.join("usenet/meta")).unwrap();
    fs::copy(
        fixture_dir("v272").join("config.json"),
        root.join("config.json"),
    )
    .unwrap();
    for (from, to) in [
        ("13.entries.db", "db/entries.db"),
        ("13.items.db", "db/items.db"),
        ("13.meta", "usenet/meta/13.meta"),
    ] {
        fs::copy(fixture_dir("playback").join(from), root.join(to)).unwrap();
    }
    let install = infinidysk_import::decypharr::prepare(root, |_| {})
        .await
        .unwrap();
    assert_eq!(install.survey.importable_files(), 1, "{}", install.survey);
    let db = infinidysk_db::Db::connect("sqlite::memory:").await.unwrap();
    let client = infinidysk_nntp::Client::new([]);
    let result = install.apply(&db, &client, |_| {}).await.unwrap();
    assert_eq!(result.files, 1);
    let id = db.legacy_path("__all__/13/1.mkv").await.unwrap().unwrap();
    let item = db.item(id).await.unwrap().unwrap();
    assert!(item.encrypted);
    assert_eq!(item.size, Some(1310));
    let bytes = db.blob(item.meta_blob.unwrap()).await.unwrap().unwrap();
    let meta = infinidysk_core::blob::decode_meta(&bytes).unwrap();
    assert!(meta.encrypted());
    assert_eq!(meta.size(), 1310);
}
