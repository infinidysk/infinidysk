//! The library walk the jobs share: what the library's symlinks and STRM files lead to.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use infinidysk_core::ItemId;
use percent_encoding::percent_decode_str;
use tokio_util::sync::CancellationToken;

use super::{Maintenance, Stop};
use crate::config::Settings;
use crate::handoff::MAX_STRM_BYTES;
use crate::library;

impl Maintenance {
    /// Walks the library folders for pointers; with `include_handoff` also the STRM
    /// folder, which is otherwise skipped even inside a library folder.
    pub(super) async fn read_library(
        &self,
        settings: &Settings,
        include_handoff: bool,
        cancel: &CancellationToken,
    ) -> Result<Pointers, Stop> {
        let roots: Vec<PathBuf> = settings
            .imports
            .library_dirs
            .iter()
            .map(|d| PathBuf::from(&d.path))
            .collect();
        let mut skip = vec![
            (PathBuf::from(&settings.mount.dir), "the mount"),
            (PathBuf::from(&self.parts.mount_dir), "the mount"),
        ];
        let strm_dir = if include_handoff {
            PathBuf::from(&settings.imports.strm_dir)
        } else {
            skip.push((PathBuf::from(&settings.imports.strm_dir), "the STRM folder"));
            PathBuf::new()
        };
        let required = cancel
            .run_until_cancelled(self.parts.library.reserved_roots(settings))
            .await
            .ok_or(Stop::Cancelled)?
            .map_err(Stop::Reason)?;
        let resolver = library::PointerResolver::load(&self.parts.db, settings)
            .await
            .map_err(Stop::Reason)?;
        let (cancel, live) = (cancel.clone(), Arc::clone(&self.parts.live));
        tokio::task::spawn_blocking(move || {
            read_folders(
                &roots,
                &required,
                &strm_dir,
                &skip,
                &resolver,
                &cancel,
                &|n| {
                    live.done(n);
                },
            )
        })
        .await
        .map_err(|e| Stop::Reason(format!("reading the library folders failed: {e}")))?
    }
}

/// What the library's symlinks and STRM files lead to.
#[derive(Default)]
pub struct Pointers {
    /// Nonempty folders the walk actually entered, in their configured spelling.
    pub(super) populated: HashSet<PathBuf>,
    /// A missing target may be an offline directory. Only claims below the
    /// link need protection, not a file previously at the link itself.
    pub(super) unresolved: HashSet<PathBuf>,
    /// Ids a pointer names; `true` when one pointer file named only this entry.
    ids: HashMap<ItemId, bool>,
    /// `/content` paths; a file under one is kept. `true` as for `ids`.
    paths: HashMap<String, bool>,
    /// The entries of each pointer file that named several (an ambiguous altmount STRM,
    /// or an altmount symlink whose target is also under `/content/`). Every entry is
    /// protected, but each file counts at most once toward [`Self::len`].
    groups: HashSet<Vec<Entry>>,
}

/// One thing a pointer file names.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Entry {
    Id(ItemId),
    Path(String),
}

impl Pointers {
    /// Records one STRM URL. Its query and fragment are cut off before the path is
    /// decoded, so an encoded `#` stays part of a name.
    #[cfg(test)]
    fn add_url(&mut self, url: &str) {
        self.add_strm(Vec::new(), url);
    }

    /// Records one symlink target, as it is: `#` and `?` are part of a name.
    #[cfg(test)]
    fn add_path(&mut self, target: &str) {
        self.add_link(None, target);
    }

    /// Records one symlink: the item its altmount target maps to, if any, and what the
    /// target names.
    fn add_link(&mut self, altmount_id: Option<ItemId>, target: &str) {
        let mut found: Vec<Entry> = altmount_id.into_iter().map(Entry::Id).collect();
        path_entries(target, &mut found);
        self.add(found);
    }

    /// Records one STRM file: its altmount candidate ids and what its URL names.
    fn add_strm(&mut self, altmount_ids: Vec<ItemId>, url: &str) {
        let mut found: Vec<Entry> = altmount_ids.into_iter().map(Entry::Id).collect();
        let path = url.split(['?', '#']).next().unwrap_or_default();
        path_entries(&percent_decode_str(path).decode_utf8_lossy(), &mut found);
        self.add(found);
    }

    /// Protects every entry one pointer file names. A file naming one entry is evidence
    /// for that entry; a file naming several is kept as a group, so the count does not
    /// depend on the order the walk meets the files in.
    fn add(&mut self, mut found: Vec<Entry>) {
        found.sort();
        found.dedup();
        if let [only] = found.as_slice() {
            match only.clone() {
                Entry::Id(id) => *self.ids.entry(id).or_default() = true,
                Entry::Path(path) => *self.paths.entry(path).or_default() = true,
            }
            return;
        }
        for entry in &found {
            match entry {
                Entry::Id(id) => {
                    self.ids.entry(*id).or_default();
                }
                Entry::Path(path) => {
                    self.paths.entry(path.clone()).or_default();
                }
            }
        }
        if found.len() > 1 {
            self.groups.insert(found);
        }
    }

    /// How many distinct pointers the walk saw: each entry a file named alone, plus each
    /// group of entries none of which another file named alone.
    pub(super) fn len(&self) -> usize {
        let alone = |entry: &Entry| match entry {
            Entry::Id(id) => self.ids.get(id).copied().unwrap_or(false),
            Entry::Path(path) => self.paths.get(path).copied().unwrap_or(false),
        };
        self.ids.values().filter(|alone| **alone).count()
            + self.paths.values().filter(|alone| **alone).count()
            + self
                .groups
                .iter()
                .filter(|group| !group.iter().any(alone))
                .count()
    }

    pub fn keep(&self, id: ItemId, path: &str) -> bool {
        if self.ids.contains_key(&id) {
            return true;
        }
        let mut path = path;
        loop {
            if self.paths.contains_key(path) {
                return true;
            }
            match path.rfind('/') {
                Some(at) if at > 0 => path = &path[..at],
                _ => return false,
            }
        }
    }
}

/// What a symlink target or decoded STRM path names: an id under `/.ids/`, and paths
/// under `/content/` or `/completed-symlinks/`.
fn path_entries(target: &str, out: &mut Vec<Entry>) {
    if let Some((_, rest)) = target.rsplit_once("/.ids/")
        && let Some(name) = Path::new(rest).file_stem().and_then(|name| name.to_str())
        && let Ok(id) = name.parse()
    {
        out.push(Entry::Id(id));
    }
    for root in ["/content/", "/completed-symlinks/"] {
        for (at, _) in target.match_indices(root) {
            let rest = target[at + root.len()..].trim_end_matches('/');
            if !rest.is_empty() {
                out.push(Entry::Path(format!("/content/{rest}")));
            }
        }
    }
}

/// Walks the library folders and the STRM folder for pointers, not entering the `skip`
/// folders, each with what it is. Stops on any read error, an empty or missing library
/// folder, or one inside a `skip` folder.
fn read_folders(
    roots: &[PathBuf],
    required: &[PathBuf],
    strm_dir: &Path,
    skip: &[(PathBuf, &str)],
    resolver: &library::PointerResolver,
    cancel: &CancellationToken,
    tick: &dyn Fn(u64),
) -> Result<Pointers, Stop> {
    let mount_paths: Vec<(PathBuf, &str)> = skip
        .iter()
        .filter(|(m, _)| !m.as_os_str().is_empty())
        .flat_map(|(m, what)| {
            [fs::canonicalize(m).ok(), Some(m.clone())]
                .into_iter()
                .flatten()
                .map(move |m| (m, *what))
        })
        .collect();
    let mut walk = Walk {
        required,
        skip: mount_paths
            .iter()
            .filter_map(|(m, _)| fs::metadata(m).ok())
            .map(|m| (m.dev(), m.ino()))
            .collect(),
        pointers: Pointers::default(),
        resolver,
        seen: 0,
        cancel,
        tick,
    };
    for root in roots {
        let shown = root.display();
        let unreadable = |e: io::Error| Stop::Reason(format!("library folder {shown}: {e}"));
        let resolved = fs::canonicalize(root).map_err(unreadable)?;
        if let Some((_, what)) = mount_paths.iter().find(|(m, _)| resolved.starts_with(m)) {
            return Err(Stop::Reason(format!(
                "library folder {shown} is inside {what}"
            )));
        }
        if fs::read_dir(&resolved)
            .map_err(unreadable)?
            .next()
            .is_none()
        {
            return Err(Stop::Reason(format!("library folder {shown} is empty")));
        }
        // Walk the configured spelling, so relative links resolve as the sweep does.
        walk.dir(root)?;
    }
    if let Some(root) = required
        .iter()
        .find(|root| !walk.pointers.populated.contains(*root))
    {
        return Err(Stop::Reason(format!(
            "HolyArrs library folder {} is empty or was skipped",
            root.display()
        )));
    }
    if strm_dir.is_dir() && !roots.iter().any(|r| strm_dir.starts_with(r)) {
        walk.dir(strm_dir)?;
    }
    Ok(walk.pointers)
}

struct Walk<'a> {
    required: &'a [PathBuf],
    /// `(device, inode)` of folders not to enter.
    skip: Vec<(u64, u64)>,
    pointers: Pointers,
    resolver: &'a library::PointerResolver,
    seen: u64,
    cancel: &'a CancellationToken,
    tick: &'a dyn Fn(u64),
}

impl Walk<'_> {
    fn dir(&mut self, dir: &Path) -> Result<(), Stop> {
        if self.cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        let failed = |e: io::Error, path: &Path| {
            Stop::Reason(format!("could not read {}: {e}", path.display()))
        };
        let before = self.seen;
        for entry in fs::read_dir(dir).map_err(|e| failed(e, dir))? {
            let path = entry.map_err(|e| failed(e, dir))?.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| failed(e, &path))?;
            self.seen += 1;
            if self.seen.is_multiple_of(1000) {
                (self.tick)(self.seen);
            }
            if meta.is_symlink() {
                let target = fs::read_link(&path).map_err(|e| failed(e, &path))?;
                let resolved = self
                    .resolver
                    .resolve_link(&path, &target.to_string_lossy())
                    .map_err(|e| failed(e, &path))?;
                if self.required.iter().any(|root| dir.starts_with(root))
                    && !resolved.to_str().is_some_and(|target| {
                        target
                            .rfind("/.ids/")
                            .is_some_and(|at| ItemId::from_ids_path(&target[at + 1..]).is_some())
                    })
                {
                    match fs::metadata(&path) {
                        Ok(meta) if meta.is_dir() => {
                            return Err(Stop::Reason(format!(
                                "directory symlink in a HolyArrs folder: {}",
                                path.display()
                            )));
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            self.pointers.unresolved.insert(path);
                        }
                        Err(e) => return Err(failed(e, &path)),
                        _ => {}
                    }
                }
                let imported = self.resolver.imported_link(&resolved);
                self.pointers
                    .add_link(imported, &resolved.to_string_lossy());
            } else if meta.is_dir() {
                if !self.skip.contains(&(meta.dev(), meta.ino())) {
                    self.dir(&path)?;
                } else if self.required.iter().any(|root| dir.starts_with(root)) {
                    return Err(Stop::Reason(format!(
                        "skipped a folder under a HolyArrs root: {}",
                        path.display()
                    )));
                }
            } else if meta.is_file()
                && meta.len() <= MAX_STRM_BYTES
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
            {
                let bytes = fs::read(&path).map_err(|e| failed(e, &path))?;
                let url = String::from_utf8_lossy(&bytes);
                self.pointers
                    .add_strm(self.resolver.altmount_strm(&url), url.trim());
            }
        }
        if self.seen > before {
            self.pointers.populated.insert(dir.to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use uuid::Uuid;

    use super::*;

    #[test]
    fn unread_walk_skips_handoffs_but_keeps_library_pointers() {
        let root = std::env::temp_dir().join(format!("infinidysk-unread-{}", Uuid::new_v4()));
        let (library, handoff) = (root.join("library"), root.join("library/handoff"));
        fs::create_dir_all(library.join("show")).unwrap();
        fs::create_dir_all(&handoff).unwrap();
        let member = ItemId(Uuid::new_v4());
        let strm = format!("https://h/view/.ids/a/b/c/d/e/{}.strm", member.0);
        fs::write(handoff.join("a.strm"), &strm).unwrap();
        let path = "/content/movies/job/a.mkv";
        let cancel = CancellationToken::new();
        let resolver = library::PointerResolver::default();
        // As remove unread downloads reads: the handoff folder is skipped, even nested.
        let unread = || {
            read_folders(
                std::slice::from_ref(&library),
                &[],
                Path::new(""),
                &[(handoff.clone(), "the STRM folder")],
                &resolver,
                &cancel,
                &|_| {},
            )
        };
        let Ok(found) = unread() else {
            panic!("walk stopped")
        };
        assert!(!found.keep(member, path), "a handoff does not protect");
        // As remove unlinked files reads, it does.
        let Ok(all) = read_folders(
            std::slice::from_ref(&library),
            &[],
            &handoff,
            &[],
            &resolver,
            &cancel,
            &|_| {},
        ) else {
            panic!("walk stopped")
        };
        assert!(all.keep(member, path));
        // A library STRM to the same file protects it.
        fs::write(library.join("show/a.strm"), &strm).unwrap();
        let Ok(found) = unread() else {
            panic!("walk stopped")
        };
        assert!(found.keep(member, path));
        // A library folder reached through the STRM folder is refused, named as such.
        let into = root.join("into");
        symlink(&handoff, &into).unwrap();
        let refused = read_folders(
            &[into],
            &[],
            Path::new(""),
            &[(handoff.clone(), "the STRM folder")],
            &resolver,
            &cancel,
            &|_| {},
        );
        let Err(Stop::Reason(why)) = refused else {
            panic!("walked a library folder inside the STRM folder")
        };
        assert!(why.ends_with("is inside the STRM folder"), "{why}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn library_pointers_keep_their_files() {
        let item = ItemId(Uuid::new_v4());
        for suffix in ["", ".mkv", ".strm?k=1", ".mkv#fragment"] {
            let mut pointers = Pointers::default();
            pointers.add_url(&format!("https://h/view/.ids/a/b/c/d/e/{}{suffix}", item.0));
            assert!(pointers.keep(item, "/content/job/file.mkv"), "{suffix}");
        }
        // A `#` in a name: literal in a symlink, encoded in a STRM URL.
        let member = "/content/tv/Show #1/x.mkv";
        let mut linked = Pointers::default();
        linked.add_path("/mnt/x/content/tv/Show #1");
        let mut streamed = Pointers::default();
        streamed.add_url("https://h/view/content/tv/Show%20%231/x.mkv?k=1#t=10");
        for pointers in [linked, streamed] {
            assert!(pointers.keep(ItemId(Uuid::nil()), member));
            assert!(!pointers.keep(ItemId(Uuid::nil()), "/content/tv/Show /x.mkv"));
        }
        let root = std::env::temp_dir().join(format!("infinidysk-maint-{}", Uuid::new_v4()));
        let (library, mount) = (root.join("library"), root.join("library/mount"));
        fs::create_dir_all(library.join("show")).unwrap();
        fs::create_dir_all(&mount).unwrap();
        let (linked, streamed, inside) = (
            ItemId(Uuid::new_v4()),
            ItemId(Uuid::new_v4()),
            ItemId(Uuid::new_v4()),
        );
        symlink(
            format!("/mnt/x/.ids/a/b/c/d/e/{}.mkv", linked.0),
            library.join("show/a.mkv"),
        )
        .unwrap();
        symlink(
            "../../mnt/x/completed-symlinks/tv/job",
            library.join("show/b"),
        )
        .unwrap();
        fs::write(
            library.join("show/c.STRM"),
            format!("https://h/view/.ids/a/b/c/d/e/{}.strm?k=1", streamed.0),
        )
        .unwrap();
        fs::write(
            library.join("show/d.strm"),
            "https://h/view/content/movies/My%20Job/f.mkv",
        )
        .unwrap();
        symlink("/mnt/x/content/other", library.join("e")).unwrap();
        // The mount is skipped even inside a library folder.
        symlink(format!("/mnt/x/.ids/{}", inside.0), mount.join("f")).unwrap();

        let cancel = CancellationToken::new();
        let resolver = library::PointerResolver::default();
        // A populated parent does not prove its nested mounts are visible.
        let nested = library.join("nested");
        fs::create_dir(&nested).unwrap();
        let covered = |required: &Path| {
            read_folders(
                std::slice::from_ref(&library),
                &[required.to_path_buf()],
                Path::new(""),
                &[(mount.clone(), "the mount")],
                &resolver,
                &cancel,
                &|_| {},
            )
            .is_ok()
        };
        assert!(!covered(&nested));
        assert!(!covered(&mount));
        fs::write(nested.join("a.mkv"), []).unwrap();
        assert!(covered(&nested));
        fs::remove_file(nested.join("a.mkv")).unwrap();
        fs::remove_dir(&nested).unwrap();
        symlink(library.join("show"), &nested).unwrap();
        assert!(!covered(&nested));
        let read = |roots: &[PathBuf]| {
            read_folders(
                roots,
                &[],
                Path::new(""),
                &[(mount.clone(), "the mount")],
                &resolver,
                &cancel,
                &|_| {},
            )
        };
        let Ok(found) = read(std::slice::from_ref(&library)) else {
            panic!("walk stopped")
        };
        assert!(!found.populated.contains(&nested));
        assert!(found.populated.contains(&library.join("show")));
        fs::remove_file(nested).unwrap();
        assert!(found.keep(linked, "/content/a/x.mkv"));
        assert!(found.keep(streamed, "/content/b/x.mkv"));
        assert!(found.keep(ItemId(Uuid::nil()), "/content/tv/job/x.mkv"));
        assert!(found.keep(ItemId(Uuid::nil()), "/content/movies/My Job/f.mkv"));
        assert!(!found.keep(inside, "/content/tv/jobs/x.mkv"));
        assert!(!found.keep(ItemId(Uuid::nil()), "/content/movies/My Job/g.mkv"));

        fs::create_dir(root.join("empty")).unwrap();
        assert!(matches!(read(&[root.join("empty")]), Err(Stop::Reason(r)) if r.contains("empty")));
        assert!(matches!(
            read(&[root.join("missing")]),
            Err(Stop::Reason(_))
        ));
        assert!(
            matches!(read(std::slice::from_ref(&mount)), Err(Stop::Reason(r)) if r.contains("mount"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn active_altmount_pointers_protect_items_from_unlinked_cleanup() {
        use infinidysk_core::ItemKind;
        use infinidysk_db::{Db, HealthStatus, Item};

        let root =
            std::env::temp_dir().join(format!("infinidysk-altmount-maint-{}", Uuid::new_v4()));
        // The library and the saved mount share an alias; the walk must keep its spelling.
        let volume = root.join("volume");
        fs::create_dir_all(volume.join("library/100")).unwrap();
        let alias = root.join("alias");
        symlink(&volume, &alias).unwrap();
        let library = alias.join("library");
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let link_item = Item::child(&content, "1.mkv", ItemKind::NzbFile).unwrap();
        let strm_item = Item::child(&content, "2.mkv", ItemKind::NzbFile).unwrap();
        db.import_items_with_legacy_paths(
            &[
                (link_item.clone(), HealthStatus::default()),
                (strm_item.clone(), HealthStatus::default()),
            ],
            &[],
            &[
                ("complete/movies/100/1.mkv".to_owned(), link_item.id),
                ("complete/movies/100/2.mkv".to_owned(), strm_item.id),
            ],
        )
        .await
        .unwrap();

        let download_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let verifier = infinidysk_webdav::altmount_download_key_verifier(download_key);
        let paths_json = serde_json::to_string(&crate::upgrade::AltmountPaths {
            mount_dir: alias.join("old").display().to_string(),
            uses: 0,
            last_used_ms: None,
        })
        .unwrap();
        let strm_json = serde_json::to_string(&crate::upgrade::AltmountStrm {
            version: crate::upgrade::ALTMOUNT_STRM_VERSION,
            origin: "http://altmount:8080".to_owned(),
            decypharr_export: None,
            key_hashes: vec![verifier],
            uses: 0,
            last_used_ms: None,
        })
        .unwrap();
        db.write_config(
            &[
                (crate::upgrade::ALTMOUNT_PATHS_KEY, &paths_json),
                (crate::upgrade::ALTMOUNT_STRM_KEY, &strm_json),
            ],
            &[],
        )
        .await
        .unwrap();

        symlink(
            "../../old/complete/movies/100/1.mkv",
            library.join("100/1.mkv"),
        )
        .unwrap();
        fs::write(
            library.join("100/2.strm"),
            format!("http://altmount:8080/api/files/stream?path=/complete/movies/100/2.mkv&download_key={download_key}"),
        )
        .unwrap();

        let resolver = library::PointerResolver::load(&db, &Settings::default())
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let Ok(found) = read_folders(
            std::slice::from_ref(&library),
            &[],
            Path::new(""),
            &[],
            &resolver,
            &cancel,
            &|_| {},
        ) else {
            panic!("walk stopped");
        };
        assert!(found.keep(link_item.id, &link_item.path));
        assert!(found.keep(strm_item.id, &strm_item.path));
        assert!(!found.keep(ItemId::new(), "/content/other/3.mkv"));

        // An ambiguous altmount STRM (even under a `/content/` proxy prefix) protects every
        // candidate but counts as one pointer.
        let mut p = Pointers::default();
        let (a, b) = (ItemId::new(), ItemId::new());
        p.add_strm(
            vec![a, b],
            "http://altmount:8080/content/proxy/api/files/stream?path=complete/movies/a+b.mkv&download_key=k",
        );
        assert!(p.keep(a, "/content/a.mkv"));
        assert!(p.keep(b, "/content/b.mkv"));
        assert_eq!(p.len(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_pointer_count_does_not_depend_on_walk_order() {
        let ids: Vec<ItemId> = (0..5).map(|_| ItemId::new()).collect();
        let links = |p: &mut Pointers| {
            for id in &ids {
                p.add_path(&format!("/mnt/x/.ids/a/b/c/d/e/{}.mkv", id.0));
            }
        };
        let ambiguous = "http://h/api/files/stream?path=a&download_key=k";
        let mut strm_first = Pointers::default();
        strm_first.add_strm(vec![ids[0], ids[1]], ambiguous);
        links(&mut strm_first);
        let mut links_first = Pointers::default();
        links(&mut links_first);
        links_first.add_strm(vec![ids[0], ids[1]], ambiguous);
        assert_eq!(strm_first.len(), 5);
        assert_eq!(links_first.len(), 5);

        // An altmount symlink that maps to an id and also names a `/content/` path is
        // one pointer, and both entries stay protected.
        let mut p = Pointers::default();
        let item = ItemId::new();
        p.add_link(Some(item), "/old/mount/content/movies/a.mkv");
        assert_eq!(p.len(), 1);
        assert!(p.keep(item, "/content/other.mkv"));
        assert!(p.keep(ItemId::new(), "/content/movies/a.mkv"));
    }
}
