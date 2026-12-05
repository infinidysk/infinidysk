use std::os::unix::fs::PermissionsExt as _;

use infinidysk_core::ItemId;

use super::super::stage::{About, FILES, Schema};
use super::*;

const FROM: &str = "2.0.0";
const TO: &str = "2.1.0";
/// The mode of the old binary. Without an execute bit, so that "starting" one of these
/// files fails and the test goes on.
const MODE: u32 = 0o640;

/// An install folder with the files of [`FROM`], a staged [`TO`] and a config folder with
/// a database. Each file holds its name and its version, so a binary "is" the version in
/// its content, as a real binary is the version it was built as.
struct Fixture {
    root: PathBuf,
    install: PathBuf,
    config: PathBuf,
    exe: PathBuf,
    database: (u64, Vec<u8>),
}

fn content(name: &str, version: &str) -> String {
    format!("{name} {version}")
}

fn write_release(dir: &Path, version: &str) {
    fs::create_dir_all(dir).unwrap();
    for name in FILES {
        fs::write(dir.join(name), content(name, version)).unwrap();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("infinidysk-swap-{}", ItemId::new()));
        let (install, config) = (root.join("install"), root.join("config"));
        write_release(&install, FROM);
        let exe = install.join(BINARY);
        fs::set_permissions(&exe, fs::Permissions::from_mode(MODE)).unwrap();
        write_release(&install.join(STAGING).join(TO), TO);
        fs::create_dir_all(&config).unwrap();
        let database = config.join("infinidysk.sqlite");
        fs::write(&database, b"every item of the library").unwrap();
        let database = (
            fs::metadata(&database).unwrap().ino(),
            fs::read(&database).unwrap(),
        );
        Self {
            root,
            install,
            config,
            exe,
            database,
        }
    }

    /// The install call: the plan for [`TO`].
    fn plan(&self, rollback: Rollback) -> Marker {
        let staged = Staged {
            dir: self.install.join(STAGING).join(TO),
            about: About {
                version: TO.to_owned(),
                commit: None,
                schema: Schema {
                    sqlite: 1,
                    postgres: 1,
                    metrics: 1,
                },
            },
        };
        plan(&self.config, &self.exe, FROM, &staged, rollback).unwrap()
    }

    fn swap(&self) -> Swapped {
        swap(&self.config, &self.exe, FROM, &|| false)
    }

    /// A start of the binary at the install path, which is version `me`.
    fn start(&self, me: &str) -> Start {
        on_start(&self.config, &self.exe, me)
    }

    fn marker(&self) -> Marker {
        Marker::load(&self.config).unwrap()
    }

    fn set_marker(&self, change: impl FnOnce(&mut Marker)) {
        let mut marker = self.marker();
        change(&mut marker);
        marker.save(&self.config, &mut Steps::default()).unwrap();
    }

    /// The version of the binary `binary`.
    fn version_of(binary: &Path) -> String {
        let text = fs::read_to_string(binary).unwrap();
        text.strip_prefix("infinidysk ").unwrap().to_owned()
    }

    /// Starts the binary at the install path, as a supervisor or an admin would, and
    /// follows every binary one start hands over to, until one serves. A new version
    /// gets ready.
    fn start_until_it_serves(&self) {
        let mut binary = self.exe.clone();
        for _ in 0..6 {
            match on_start(&self.config, &binary, &Self::version_of(&binary)) {
                Start::Serve(_) => return,
                Start::Candidate(guard) => return guard.candidate().ready(),
                Start::Exec(next) => binary = next,
                Start::Broken => panic!("the old files could not be put back"),
            }
        }
        panic!("the starts never ended");
    }

    /// The version whose four files are all in place, with nothing else beside them but
    /// the two folders of the update.
    fn installed(&self) -> String {
        let version = Self::version_of(&self.exe);
        for name in FILES {
            let text = fs::read_to_string(self.install.join(name)).unwrap();
            assert_eq!(text, content(name, &version), "a mixed install");
        }
        for entry in fs::read_dir(&self.install).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let known = FILES.contains(&name.as_str()) || name == STAGING || name == PREVIOUS;
            assert!(known, "{name} was left in the install folder");
        }
        version
    }

    fn kept(&self) -> PathBuf {
        self.install.join(PREVIOUS).join(FROM)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // No step of an update reads, copies or moves the database.
        let database = self.config.join("infinidysk.sqlite");
        if !std::thread::panicking() {
            assert_eq!(fs::metadata(&database).unwrap().ino(), self.database.0);
            assert_eq!(fs::read(&database).unwrap(), self.database.1);
            for entry in fs::read_dir(&self.config).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(name == "infinidysk.sqlite" || name == MARKER, "{name:?}");
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_swap_puts_the_new_files_in_place_and_keeps_the_old_ones() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    assert_eq!(fixture.swap(), Swapped::Start(fixture.exe.clone()));

    assert_eq!(fixture.installed(), TO);
    // The new binary has the mode of the one it replaced, not the mode it was staged with.
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&fixture.exe), MODE);
    for name in FILES {
        let kept = fs::read_to_string(fixture.kept().join(name)).unwrap();
        assert_eq!(kept, content(name, FROM));
    }
    assert_eq!(mode(&fixture.kept().join(BINARY)), MODE);
    let marker = fixture.marker();
    assert_eq!((marker.state, marker.starts), (State::Pending, 0));
    assert_eq!(marker.backup_dir, fixture.kept());
}

#[test]
fn a_new_version_that_gets_ready_stays() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    let Start::Candidate(guard) = fixture.start(TO) else {
        panic!("the new version is no candidate");
    };
    assert_eq!(fixture.marker().starts, 1);
    guard.candidate().ready();
    drop(guard);

    let marker = fixture.marker();
    assert_eq!((marker.state, marker.reason), (State::Updated, None));
    assert_eq!(fixture.installed(), TO);
    // The staged folder is used up; the old files stay until the next update.
    assert!(!fixture.install.join(STAGING).exists());
    assert!(fixture.kept().join(BINARY).exists());
    assert!(matches!(fixture.start(TO), Start::Serve(None)));
    assert_eq!(fixture.marker().state, State::Updated);
}

/// A full config disk when the new version gets ready: `updated` is written once it can be,
/// so the next start does not count this one as failed.
#[test]
fn a_new_version_that_cannot_write_updated_tries_again() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    let Start::Candidate(guard) = fixture.start(TO) else {
        panic!("the new version is no candidate");
    };
    // A folder where the marker is written first: every write fails.
    let blocker = fixture.config.join(format!("{MARKER}.tmp"));
    fs::create_dir(&blocker).unwrap();
    guard.candidate().ready();
    drop(guard);
    assert_eq!(fixture.marker().state, State::Pending);

    fs::remove_dir(&blocker).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fixture.marker().state != State::Updated {
        assert!(
            std::time::Instant::now() < deadline,
            "updated was never written"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(fixture.start(TO), Start::Serve(None)));
}

#[test]
fn a_new_version_that_fails_to_start_brings_the_old_one_back() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    let Start::Candidate(guard) = fixture.start(TO) else {
        panic!("the new version is no candidate");
    };
    // It asks for the old version and moves no file itself.
    guard
        .candidate()
        .failed(Failure::StartFailed, "the settings did not load");
    let marker = fixture.marker();
    assert_eq!(marker.state, State::RollingBack);
    assert_eq!(marker.reason.as_deref(), Some("start_failed"));
    assert_eq!(marker.detail.as_deref(), Some("the settings did not load"));
    assert_eq!(fixture.installed(), TO);

    // The old version, started from the kept files, puts them back and starts itself
    // from the install path.
    let kept = fixture.kept().join(BINARY);
    let Start::Exec(binary) = on_start(&fixture.config, &kept, FROM) else {
        panic!("the old version did not hand over");
    };
    assert_eq!(binary, fixture.exe);
    assert_eq!(fixture.installed(), FROM);
    let marker = fixture.marker();
    assert_eq!(marker.state, State::RolledBack);
    assert_eq!(marker.detail.as_deref(), Some("the settings did not load"));

    // That start reports the update once and removes both folders.
    let Start::Serve(Some(settled)) = fixture.start(FROM) else {
        panic!("the outcome was not reported");
    };
    assert_eq!(settled.reason.as_deref(), Some("start_failed"));
    assert!(!fixture.install.join(STAGING).exists());
    assert!(!fixture.install.join(PREVIOUS).exists());
    assert!(matches!(fixture.start(FROM), Start::Serve(None)));
    assert_eq!(fixture.installed(), FROM);
}

#[test]
fn a_start_that_ends_early_counts_as_failed() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    let Start::Candidate(guard) = fixture.start(TO) else {
        panic!("the new version is no candidate");
    };
    // An error or a panic on the way: nothing called `ready`.
    drop(guard);
    let marker = fixture.marker();
    assert_eq!(marker.state, State::RollingBack);
    assert_eq!(marker.reason.as_deref(), Some("start_failed"));
    fixture.start_until_it_serves();
    assert_eq!(fixture.installed(), FROM);
}

#[test]
fn a_new_version_that_keeps_stopping_is_put_back_without_another_start() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    // A supervisor started it twice, and it died both times without a word.
    fixture.set_marker(|marker| marker.starts = MAX_STARTS);
    let Start::Exec(binary) = fixture.start(TO) else {
        panic!("the third start went on");
    };
    assert_eq!(binary, fixture.kept().join(BINARY));
    let marker = fixture.marker();
    assert_eq!(marker.state, State::RollingBack);
    assert_eq!(marker.reason.as_deref(), Some("start_failed"));
    // Until the old version has put its files back, the new one only hands over.
    let Start::Exec(again) = fixture.start(TO) else {
        panic!("the new version started while it is being undone");
    };
    assert_eq!(again, binary);
    fixture.start_until_it_serves();
    assert_eq!(fixture.installed(), FROM);
}

#[test]
fn a_stop_before_ready_does_not_count_as_a_start() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    for _ in 0..5 {
        let Start::Candidate(guard) = fixture.start(TO) else {
            panic!("a stop that was asked for counted as a failed start");
        };
        guard.candidate().excuse();
        drop(guard);
        let marker = fixture.marker();
        assert_eq!((marker.state, marker.starts), (State::Pending, 0));
    }
    assert_eq!(fixture.installed(), TO);
}

#[test]
fn nothing_goes_back_after_a_schema_change() {
    let fixture = Fixture::new();
    assert_eq!(fixture.plan(Rollback::None).rollback, Rollback::None);
    fixture.swap();
    // However often it starts, the old version could not open the database anymore.
    fixture.set_marker(|marker| marker.starts = 10);
    let Start::Candidate(guard) = fixture.start(TO) else {
        panic!("the new version was put back");
    };
    guard
        .candidate()
        .failed(Failure::StartFailed, "the migration failed");
    drop(guard);
    let marker = fixture.marker();
    assert_eq!((marker.state, marker.reason), (State::Pending, None));
    assert_eq!(fixture.installed(), TO);
    // The kept files are there for the admin to move back by hand.
    assert!(fixture.kept().join(BINARY).exists());
    // A later start that works ends the update.
    fixture.start_until_it_serves();
    assert_eq!(fixture.marker().state, State::Updated);
}

#[test]
fn old_files_put_back_by_hand_end_the_update_as_a_failed_start() {
    for rollback in [Rollback::Files, Rollback::None] {
        let fixture = Fixture::new();
        fixture.plan(rollback);
        fixture.swap();
        // The new version started, and the admin stopped it before it was ready: a hung
        // schema change, say. The stop is excused, so it no longer counts as a start.
        let Start::Candidate(guard) = fixture.start(TO) else {
            panic!("the new version is no candidate");
        };
        guard.candidate().excuse();
        drop(guard);
        assert_eq!(fixture.marker().starts, 0);
        // The admin moved the kept files back, as the warning and the docs say.
        for name in FILES {
            fs::rename(fixture.kept().join(name), fixture.install.join(name)).unwrap();
        }
        fixture.start_until_it_serves();
        let marker = fixture.marker();
        assert_eq!(marker.state, State::RolledBack);
        // Not `interrupted`: that says the new version never ran and nothing changed.
        assert_eq!(marker.reason.as_deref(), Some("start_failed"));
        assert!(marker.detail.unwrap_or_default().contains("by hand"));
        assert_eq!(fixture.installed(), FROM);
        assert!(!marker.backup_dir.exists());
        assert!(!marker.stage_dir.exists());
    }
}

/// The new version gave up and started the kept binary, but `rolling_back` never reached
/// the disk: the kept binary finds `pending`, and nobody put anything back by hand.
#[test]
fn the_kept_binary_that_finds_pending_ends_the_update_as_a_failed_start() {
    // With `started` unwritten too, the write of the start itself failed.
    for started in [true, false] {
        let fixture = Fixture::new();
        fixture.plan(Rollback::Files);
        fixture.swap();
        fixture.set_marker(|marker| {
            marker.starts = u32::from(started);
            marker.started = started;
        });
        let kept = fixture.kept().join(BINARY);
        let Start::Exec(next) = on_start(&fixture.config, &kept, FROM) else {
            panic!("the kept binary did not put its files back");
        };
        assert_eq!(next, fixture.exe);
        let marker = fixture.marker();
        assert_eq!(marker.state, State::RolledBack);
        assert_eq!(marker.reason.as_deref(), Some("start_failed"));
        assert!(!marker.detail.unwrap_or_default().contains("by hand"));
        fixture.start_until_it_serves();
        assert_eq!(fixture.installed(), FROM);
    }
}

#[test]
fn a_stop_signal_before_the_files_change_ends_the_update() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    let swapped = swap(&fixture.config, &fixture.exe, FROM, &|| true);
    assert_eq!(swapped, Swapped::Stop);
    let marker = fixture.marker();
    assert_eq!(marker.state, State::Failed);
    assert_eq!(marker.reason.as_deref(), Some("interrupted"));
    assert_eq!(fixture.installed(), FROM);
    assert!(!fixture.install.join(STAGING).exists());
    assert!(!fixture.install.join(PREVIOUS).exists());
    assert!(matches!(fixture.start(FROM), Start::Serve(None)));
}

#[test]
fn a_plan_that_never_ran_is_dropped_at_the_next_start() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    // The process ended before the swap: a restart won, or the power went.
    let Start::Serve(Some(settled)) = fixture.start(FROM) else {
        panic!("the plan was not dropped");
    };
    assert_eq!(settled.state, State::Failed);
    assert_eq!(settled.reason.as_deref(), Some("interrupted"));
    assert_eq!(fixture.installed(), FROM);
    assert!(!fixture.install.join(STAGING).exists());
    // A plain restart, with no plan, starts the same binary again.
    let fixture = Fixture::new();
    assert_eq!(fixture.swap(), Swapped::Start(fixture.exe.clone()));
    assert_eq!(fixture.installed(), FROM);
}

#[test]
fn a_new_binary_that_cannot_be_started_brings_the_old_one_back() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    assert_eq!(fixture.swap(), Swapped::Start(fixture.exe.clone()));
    assert_eq!(fixture.installed(), TO);
    // The old process could not execute the binary it just put in place.
    let error = io::Error::from(io::ErrorKind::PermissionDenied);
    let Start::Exec(binary) = not_started(&fixture.config, &fixture.exe, FROM, &error) else {
        panic!("the old version did not put its files back");
    };
    assert_eq!(binary, fixture.exe);
    assert_eq!(fixture.installed(), FROM);
    let marker = fixture.marker();
    assert_eq!(marker.state, State::RolledBack);
    assert_eq!(marker.reason.as_deref(), Some("does_not_run"));
    assert!(
        marker
            .detail
            .is_some_and(|detail| detail.starts_with("cannot start the new binary"))
    );
    // Only an update in that state is its business.
    assert!(matches!(
        not_started(&fixture.config, &fixture.exe, FROM, &error),
        Start::Serve(None)
    ));
}

/// The power goes after each step of the swap that changes the disk. Whatever binary is
/// at the install path then starts, and the install ends as all of one version.
#[test]
fn a_power_cut_at_any_step_of_the_swap_leaves_one_whole_version() {
    let mut ended = Vec::new();
    for cut in 0.. {
        let fixture = Fixture::new();
        fixture.plan(Rollback::Files);
        let mut steps = Steps {
            left: Some(cut),
            no_links: false,
        };
        swap_with(&fixture.config, &fixture.exe, FROM, &|| false, &mut steps);
        // The binary at the install path is a whole binary of one of the two versions.
        let found = Fixture::version_of(&fixture.exe);
        assert!(found == FROM || found == TO, "step {cut}: {found}");

        fixture.start_until_it_serves();
        let installed = fixture.installed();
        assert_eq!(
            installed, found,
            "step {cut}: the binary changed after the cut"
        );
        let marker = fixture.marker();
        if installed == TO {
            assert_eq!(marker.state, State::Updated, "step {cut}");
        } else {
            // Before the files changed nothing was installed; after, the old ones came back.
            let undone = matches!(marker.state, State::Failed | State::RolledBack);
            assert!(undone, "step {cut}: {:?}", marker.state);
            assert_eq!(marker.reason.as_deref(), Some("interrupted"), "step {cut}");
        }
        ended.push(installed);
        if steps.left.is_some_and(|left| left > 0) {
            break;
        }
    }
    // Early cuts end as the old version, late cuts as the new one, never back again.
    assert!(ended.len() > 8, "{ended:?}");
    assert_eq!(ended.first().map(String::as_str), Some(FROM));
    assert_eq!(ended.last().map(String::as_str), Some(TO));
    assert!(ended.is_sorted(), "{ended:?}");
}

/// The power goes after each step of putting the old files back. The next starts finish
/// it, whichever binary is at the install path.
#[test]
fn a_power_cut_at_any_step_of_the_way_back_still_ends_with_the_old_version() {
    for cut in 0.. {
        let fixture = Fixture::new();
        fixture.plan(Rollback::Files);
        fixture.swap();
        // The new version asked for the old one.
        fixture.set_marker(|marker| {
            marker.state = State::RollingBack;
            marker.set_failure(Failure::StartFailed, "it did not start");
        });
        let mut steps = Steps {
            left: Some(cut),
            no_links: false,
        };
        let _ = on_start_with(
            &fixture.config,
            &fixture.kept().join(BINARY),
            FROM,
            &mut steps,
        );

        fixture.start_until_it_serves();
        assert_eq!(fixture.installed(), FROM, "step {cut}");
        let marker = fixture.marker();
        assert_eq!(marker.state, State::RolledBack, "step {cut}");
        assert_eq!(marker.detail.as_deref(), Some("it did not start"));
        if steps.left.is_some_and(|left| left > 0) {
            assert!(cut > 8, "the way back has fewer steps than files");
            break;
        }
    }
}

#[test]
fn files_an_earlier_update_kept_are_never_put_back() {
    let fixture = Fixture::new();
    // An update from 1.9.0 once kept these, and a stale folder has this version's name.
    for old in ["1.9.0", FROM] {
        write_release(&fixture.install.join(PREVIOUS).join(old), "1.9.0");
    }
    fixture.plan(Rollback::Files);
    fixture.swap();
    assert!(!fixture.install.join(PREVIOUS).join("1.9.0").exists());
    let Start::Candidate(guard) = fixture.start(TO) else {
        panic!("the new version is no candidate");
    };
    drop(guard);
    fixture.start_until_it_serves();
    assert_eq!(fixture.installed(), FROM);
}

#[test]
fn a_filesystem_without_hard_links_gets_copies() {
    let inode = |path: &Path| fs::metadata(path).unwrap().ino();
    for no_links in [false, true] {
        let fixture = Fixture::new();
        fixture.plan(Rollback::Files);
        let old = inode(&fixture.exe);
        let mut steps = Steps {
            left: None,
            no_links,
        };
        swap_with(&fixture.config, &fixture.exe, FROM, &|| false, &mut steps);
        let kept = fixture.kept().join(BINARY);
        assert_eq!(inode(&kept) != old, no_links);
        assert_eq!(fs::read_to_string(&kept).unwrap(), content(BINARY, FROM));
        assert_eq!(
            fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
            MODE
        );

        fixture.set_marker(|marker| marker.state = State::RollingBack);
        assert!(matches!(
            on_start_with(
                &fixture.config,
                &fixture.kept().join(BINARY),
                FROM,
                &mut steps
            ),
            Start::Exec(_)
        ));
        assert_eq!(fixture.installed(), FROM);
        assert_eq!(
            fs::metadata(&fixture.exe).unwrap().permissions().mode() & 0o777,
            MODE
        );
        // The kept files stay whole until the next start removes them.
        assert_eq!(fs::read_to_string(&kept).unwrap(), content(BINARY, FROM));
    }
}

#[test]
fn a_binary_of_a_third_version_leaves_the_update_alone() {
    let fixture = Fixture::new();
    fixture.plan(Rollback::Files);
    fixture.swap();
    let before = fixture.marker();
    // Someone installed another version by hand.
    assert!(matches!(fixture.start("2.5.0"), Start::Serve(None)));
    assert_eq!(fixture.marker(), before);
    assert!(fixture.kept().join(BINARY).exists());
}

/// The marker names a binary to start and folders to remove. A process acts on it only
/// when its own binary is one of the two the marker is about.
#[test]
fn a_binary_in_another_folder_leaves_the_update_alone() {
    let fixture = Fixture::new();
    let elsewhere = Fixture::new();
    fixture.plan(Rollback::Files);
    let before = fixture.marker();
    assert_eq!(
        swap(&fixture.config, &elsewhere.exe, FROM, &|| false),
        Swapped::Start(elsewhere.exe.clone())
    );
    assert_eq!(fixture.marker(), before);

    fixture.swap();
    for state in [State::Pending, State::RollingBack, State::RolledBack] {
        fixture.set_marker(|marker| marker.state = state);
        let before = fixture.marker();
        for me in [FROM, TO] {
            let start = on_start(&fixture.config, &elsewhere.exe, me);
            assert!(matches!(start, Start::Serve(None)), "{state:?} {me}");
        }
        assert_eq!(fixture.marker(), before);
        assert_eq!(fixture.installed(), TO);
        assert!(fixture.kept().join(BINARY).exists());
    }
    assert_eq!(elsewhere.installed(), FROM);
}

#[test]
fn only_a_marker_of_this_format_inside_the_install_folder_counts() {
    let fixture = Fixture::new();
    let marker = fixture.plan(Rollback::Files);
    let path = fixture.config.join(MARKER);
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

    // A later version may add fields.
    json["checked_by"] = "a later version".into();
    fs::write(&path, json.to_string()).unwrap();
    assert_eq!(Marker::load(&fixture.config), Some(marker));

    let cases = [
        ("format", serde_json::json!(2)),
        ("state", "a state of a later version".into()),
        // The folders are removed later, so they must be the update's own.
        ("stage_dir", fixture.root.display().to_string().into()),
        ("backup_dir", "/".into()),
        ("backup_dir", fixture.install.display().to_string().into()),
        // `..` names the install folder, though its parent looks right.
        (
            "stage_dir",
            fixture
                .install
                .join(STAGING)
                .join("..")
                .display()
                .to_string()
                .into(),
        ),
        (
            "backup_dir",
            fixture
                .install
                .join(PREVIOUS)
                .join("..")
                .display()
                .to_string()
                .into(),
        ),
        (
            "exe",
            fixture.install.join("..").display().to_string().into(),
        ),
    ];
    for (field, value) in cases {
        let mut changed = json.clone();
        changed[field] = value;
        fs::write(&path, changed.to_string()).unwrap();
        assert_eq!(Marker::load(&fixture.config), None, "{field}");
        assert!(matches!(fixture.start(FROM), Start::Serve(None)));
    }
    fs::write(&path, b"{ not json").unwrap();
    assert_eq!(Marker::load(&fixture.config), None);
    fs::remove_file(&path).unwrap();
    assert_eq!(Marker::load(&fixture.config), None);
}

#[test]
fn every_failure_has_the_word_the_api_writes() {
    let all = [
        Failure::NoNetwork,
        Failure::NotPublished,
        Failure::RateLimited,
        Failure::TooLarge,
        Failure::BadSignature,
        Failure::UnknownKey,
        Failure::WrongRelease,
        Failure::BadArchive,
        Failure::DoesNotRun,
        Failure::NotWritable,
        Failure::NoSpace,
        Failure::NoWayBack,
        Failure::Interrupted,
        Failure::SwapFailed,
        Failure::StartFailed,
        Failure::StartTimeout,
    ];
    for failure in all {
        let written = serde_json::to_value(failure).unwrap();
        assert_eq!(written, failure.as_str());
    }
}
