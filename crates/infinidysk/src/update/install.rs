//! How this install gets a newer version: by itself, or through something outside it.
//!
//! infinidysk may replace its own binary only when it runs from the extracted release
//! archive. Being able to write the binary proves nothing: a service running as root can
//! write a binary that a package manager or a container image owns.

use std::path::{Path, PathBuf};

use nix::fcntl::{AT_FDCWD, AtFlags};
use nix::unistd::{AccessFlags, faccessat};
use semver::Version;
use serde::Serialize;
use utoipa::ToSchema;

use super::stage::BINARY;
use super::{BUILD, COMMIT};

/// How this install gets a newer version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = UpdateMethod)]
pub enum Method {
    /// infinidysk replaces its own binary from the release archive.
    InApp,
    /// A newer container image.
    Container,
    /// The system package manager.
    Package,
    /// The admin installs the new version.
    Manual,
}

/// Why infinidysk does not update itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = UpdateReason)]
pub enum Reason {
    Container,
    Package,
    /// An edge, nightly or local build, or a build that trusts no release key.
    TestBuild,
    Prerelease,
    /// The binary is not in the folder of an extracted release archive.
    NotArchive,
    NotWritable,
    /// The binary got capabilities from `setcap`; a new file would not have them.
    FileCapabilities,
    /// The newer version is another major version.
    MajorVersion,
}

impl Reason {
    pub const fn method(self) -> Method {
        match self {
            Self::Container => Method::Container,
            Self::Package => Method::Package,
            Self::TestBuild
            | Self::Prerelease
            | Self::NotArchive
            | Self::NotWritable
            | Self::FileCapabilities
            | Self::MajorVersion => Method::Manual,
        }
    }
}

/// What the rules look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// Why this build is not one that updates itself; see [`build_blocked`].
    pub build: Option<Reason>,
    pub version: String,
    pub container_blocks_update: bool,
    /// The running binary, with symlinks resolved; `None` when the system does not tell.
    pub exe: Option<PathBuf>,
    /// `version.txt` beside the binary, when `commit.txt` is there too.
    pub archive_version: Option<String>,
    /// The process may create and replace files in the binary's folder.
    pub writable: bool,
    pub file_capabilities: bool,
}

/// The first rule that stops this install from updating itself; `None` when it may.
pub fn blocked(facts: &Facts) -> Option<Reason> {
    if facts.container_blocks_update {
        return Some(Reason::Container);
    }
    if facts.exe.as_deref().is_some_and(package_owned) {
        return Some(Reason::Package);
    }
    if facts.build.is_some() {
        return facts.build;
    }
    // The swap replaces `<folder>/infinidysk` and starts the binary that runs now, so a
    // renamed binary would start itself again instead of the new version.
    let named = facts
        .exe
        .as_deref()
        .and_then(Path::file_name)
        .is_some_and(|name| name == BINARY);
    if !named || facts.archive_version.as_deref() != Some(&facts.version) {
        return Some(Reason::NotArchive);
    }
    if !facts.writable {
        return Some(Reason::NotWritable);
    }
    facts.file_capabilities.then_some(Reason::FileCapabilities)
}

/// Updates come from the release assets of `latest`, so only a stable release takes them.
/// `release` is a build from a known commit that is no edge or nightly build.
fn build_blocked(release: bool, version: &str) -> Option<Reason> {
    match Version::parse(version) {
        Ok(version) if release => (!version.pre.is_empty()).then_some(Reason::Prerelease),
        _ => Some(Reason::TestBuild),
    }
}

/// Whether `exe` is where a distribution's package manager installs programs. `/usr/local`
/// and `/opt` belong to the admin.
fn package_owned(exe: &Path) -> bool {
    (exe.starts_with("/usr") && !exe.starts_with("/usr/local"))
        || exe.starts_with("/bin")
        || exe.starts_with("/sbin")
}

/// Whether a process got capabilities from its binary's file capabilities: it holds a
/// permitted capability that is not ambient, and it is not root. `status` is
/// `/proc/self/status`. Ambient capabilities come from the supervisor and survive a new
/// binary; file capabilities do not.
fn file_capabilities(status: &str, root: bool) -> bool {
    let mask = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
    };
    match (mask("CapPrm:"), mask("CapAmb:")) {
        (Some(permitted), Some(ambient)) => !root && permitted & !ambient != 0,
        _ => false,
    }
}

/// This install, worked out once at startup.
#[derive(Clone, Debug)]
pub struct Install {
    /// The running binary; `None` when the system does not tell.
    pub exe: Option<PathBuf>,
    pub container: bool,
    blocked: Option<Reason>,
}

impl Install {
    pub async fn detect() -> Self {
        #[cfg(target_os = "linux")]
        let (container, container_blocks_update) = {
            let kind = infinidysk_mount::detect_container().await;
            #[cfg(debug_assertions)]
            let kind = kind.filter(|_| super::hooks::update().is_none());
            container_flags(kind)
        };
        #[cfg(not(target_os = "linux"))]
        let (container, container_blocks_update) = (false, false);

        let facts = facts(container_blocks_update).await;
        Self {
            blocked: blocked(&facts),
            container,
            exe: facts.exe,
        }
    }

    /// Why this install does not update itself to `offered`; `None` when it may.
    /// `offered` is a release tag such as `v2.1.0`.
    pub fn blocked(&self, offered: Option<&str>) -> Option<Reason> {
        self.blocked.or_else(|| {
            let offered = Version::parse(offered?.trim_start_matches('v')).ok()?;
            let current = Version::parse(super::running()).ok()?;
            (offered.major != current.major).then_some(Reason::MajorVersion)
        })
    }

    /// One sentence for the admin: what to do instead.
    pub fn advice(&self, reason: Reason) -> String {
        match reason {
            Reason::Container => "This install runs in a container. Pull the new image and \
                                  recreate the container."
                .to_owned(),
            Reason::Package => "This install belongs to the system package manager. Update it \
                                there."
                .to_owned(),
            Reason::TestBuild => "This is a test build. It does not update itself.".to_owned(),
            Reason::Prerelease => {
                "This is a pre-release build. It does not update itself; update by hand.".to_owned()
            }
            Reason::NotArchive => "infinidysk does not run as the file infinidysk in the folder \
                                   of the release archive. Update by hand."
                .to_owned(),
            Reason::NotWritable => format!(
                "infinidysk cannot write to {}. Give the folder to the user that runs \
                 infinidysk and restart infinidysk, or update by hand.",
                self.folder()
            ),
            Reason::FileCapabilities => "The binary has file capabilities (setcap), which a \
                                         new binary would lose. Update by hand and set them \
                                         again."
                .to_owned(),
            Reason::MajorVersion => "The newer version is a new major version. Read its \
                                     release notes and update by hand."
                .to_owned(),
        }
    }

    fn folder(&self) -> String {
        self.exe
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(|| "its folder".to_owned(), |dir| dir.display().to_string())
    }
}

async fn facts(container_blocks_update: bool) -> Facts {
    let exe = std::env::current_exe().ok();
    let dir = exe.as_deref().and_then(Path::parent);
    let archive_version = match dir {
        Some(dir)
            if tokio::fs::try_exists(dir.join("commit.txt"))
                .await
                .unwrap_or(false) =>
        {
            tokio::fs::read_to_string(dir.join("version.txt"))
                .await
                .ok()
                .map(|version| version.trim().to_owned())
        }
        _ => None,
    };
    // A build that trusts no release key cannot check a release; it is no release itself.
    // After the other build rules, so a pre-release still says it is one.
    let keyless = super::stage::release_keys().is_empty();
    // The tests of the update bring their own key, and they also run in a container.
    #[cfg(debug_assertions)]
    let keyless = keyless && super::hooks::update().is_none();
    let release = COMMIT.is_some() && BUILD.is_none();
    #[cfg(debug_assertions)]
    let release = release || super::hooks::update().is_some();
    let build =
        build_blocked(release, super::running()).or_else(|| keyless.then_some(Reason::TestBuild));
    Facts {
        build,
        version: super::running().to_owned(),
        container_blocks_update,
        // The effective user decides, as it does for the writes themselves.
        writable: dir.is_some_and(|dir| {
            let needed = AccessFlags::W_OK | AccessFlags::X_OK;
            faccessat(AT_FDCWD, dir, needed, AtFlags::AT_EACCESS).is_ok()
        }),
        file_capabilities: match tokio::fs::read_to_string("/proc/self/status").await {
            Ok(status) => file_capabilities(&status, nix::unistd::geteuid().is_root()),
            // No `/proc`: not Linux, where there are no file capabilities to lose.
            Err(_) => false,
        },
        archive_version,
        exe,
    }
}

/// The support pack's container flag and the updater's container block, in that order.
#[cfg(target_os = "linux")]
fn container_flags(kind: Option<infinidysk_mount::Container>) -> (bool, bool) {
    use infinidysk_mount::Container;

    match kind {
        None => (false, false),
        Some(Container::System) => (true, false),
        Some(Container::Kubernetes | Container::Docker | Container::Other) => (true, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive() -> Facts {
        Facts {
            build: None,
            version: "2.1.0".to_owned(),
            container_blocks_update: false,
            exe: Some(PathBuf::from("/opt/infinidysk-v2.1.0-linux-x64/infinidysk")),
            archive_version: Some("2.1.0".to_owned()),
            writable: true,
            file_capabilities: false,
        }
    }

    #[test]
    fn a_stable_release_in_its_archive_folder_updates_itself() {
        assert_eq!(blocked(&archive()), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_system_container_keeps_the_archive_update_rules() {
        use infinidysk_mount::Container;

        assert_eq!(container_flags(None), (false, false));
        let (container, block) = container_flags(Some(Container::System));
        assert!(container);
        let mut facts = archive();
        facts.container_blocks_update = block;
        assert_eq!(blocked(&facts), None);
        facts.writable = false;
        assert_eq!(blocked(&facts), Some(Reason::NotWritable));

        for kind in [Container::Kubernetes, Container::Docker, Container::Other] {
            assert_eq!(container_flags(Some(kind)), (true, true));
        }
    }

    #[test]
    fn each_rule_stops_the_update_with_its_own_reason() {
        type Change = fn(&mut Facts);
        let cases: [(Change, Reason); 9] = [
            (|f| f.container_blocks_update = true, Reason::Container),
            (
                |f| f.exe = Some(PathBuf::from("/usr/bin/infinidysk")),
                Reason::Package,
            ),
            (|f| f.build = Some(Reason::TestBuild), Reason::TestBuild),
            (|f| f.build = Some(Reason::Prerelease), Reason::Prerelease),
            // The binary alone, copied out of the archive folder.
            (|f| f.archive_version = None, Reason::NotArchive),
            // Another version's files beside it.
            (
                |f| f.archive_version = Some("2.0.0".to_owned()),
                Reason::NotArchive,
            ),
            // A renamed binary: the swap replaces `infinidysk`, not this file.
            (
                |f| {
                    f.exe = Some(PathBuf::from(
                        "/opt/infinidysk-v2.1.0-linux-x64/infinidysk-2",
                    ));
                },
                Reason::NotArchive,
            ),
            (|f| f.writable = false, Reason::NotWritable),
            (|f| f.file_capabilities = true, Reason::FileCapabilities),
        ];
        for (change, reason) in cases {
            let mut facts = archive();
            change(&mut facts);
            assert_eq!(blocked(&facts), Some(reason), "{facts:?}");
        }
    }

    #[test]
    fn only_a_stable_release_build_takes_updates() {
        assert_eq!(build_blocked(true, "2.1.0"), None);
        assert_eq!(
            build_blocked(true, "2.1.0-beta.1"),
            Some(Reason::Prerelease)
        );
        // An edge, nightly or local build, whatever version it was cut after.
        assert_eq!(build_blocked(false, "2.1.0"), Some(Reason::TestBuild));
        assert_eq!(
            build_blocked(false, "2.1.0-beta.1"),
            Some(Reason::TestBuild)
        );
        assert_eq!(
            build_blocked(true, "not a version"),
            Some(Reason::TestBuild)
        );
    }

    #[test]
    fn a_container_and_a_package_win_over_what_the_build_is() {
        // A nightly image still updates by pulling an image, and root being able to write
        // `/usr/bin` does not make the binary infinidysk's own.
        let mut facts = archive();
        facts.build = Some(Reason::TestBuild);
        facts.container_blocks_update = true;
        assert_eq!(blocked(&facts), Some(Reason::Container));
        facts.container_blocks_update = false;
        facts.exe = Some(PathBuf::from("/usr/bin/infinidysk"));
        assert_eq!(blocked(&facts), Some(Reason::Package));
    }

    #[test]
    fn only_distribution_folders_are_package_owned() {
        for path in [
            "/usr/bin/infinidysk",
            "/usr/lib/infinidysk/infinidysk",
            "/bin/infinidysk",
        ] {
            assert!(package_owned(Path::new(path)), "{path}");
        }
        for path in [
            "/usr/local/bin/infinidysk",
            "/opt/infinidysk/infinidysk",
            "/home/media/infinidysk/infinidysk",
            "/usrlocal/infinidysk",
        ] {
            assert!(!package_owned(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn file_capabilities_are_permitted_bits_that_are_not_ambient() {
        let status = |permitted: &str, ambient: &str| {
            format!("Name:\tinfinidysk\nCapInh:\t0\nCapPrm:\t{permitted}\nCapAmb:\t{ambient}\n")
        };
        // `setcap cap_net_bind_service=+ep`.
        assert!(file_capabilities(
            &status("0000000000000400", "0000000000000000"),
            false
        ));
        // systemd `AmbientCapabilities=CAP_NET_BIND_SERVICE`: a new binary keeps it.
        assert!(!file_capabilities(
            &status("0000000000000400", "0000000000000400"),
            false
        ));
        assert!(!file_capabilities(
            &status("0000000000000000", "0000000000000000"),
            false
        ));
        // Root holds every capability without any file's help.
        assert!(!file_capabilities(
            &status("000001ffffffffff", "0000000000000000"),
            true
        ));
        assert!(!file_capabilities("Name:\tinfinidysk\n", false));
        assert!(!file_capabilities("CapPrm:\tnot hex\nCapAmb:\t0\n", false));
    }

    #[test]
    fn another_major_version_is_not_installed_in_place() {
        let install = Install {
            exe: None,
            container: false,
            blocked: None,
        };
        let major = Version::parse(crate::update::VERSION).unwrap().major;
        assert_eq!(install.blocked(None), None);
        assert_eq!(install.blocked(Some(&format!("v{major}.999.0"))), None);
        assert_eq!(
            install.blocked(Some(&format!("v{}.0.0", major + 1))),
            Some(Reason::MajorVersion)
        );
        let container = Install {
            blocked: Some(Reason::Container),
            ..install
        };
        assert_eq!(
            container.blocked(Some(&format!("v{}.0.0", major + 1))),
            Some(Reason::Container)
        );
    }
}
