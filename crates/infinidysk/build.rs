//! Makes sure `ui/dist` holds a page to embed: the web UI build, else a placeholder.

use std::error::Error;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::{env, fs};

const PLACEHOLDER: &str = "<!doctype html><title>infinidysk</title>\
<p>This build has no web UI. Run <code>npm ci &amp;&amp; npm run build</code> in <code>ui/</code> \
and rebuild.</p>\n";

fn main() -> Result<(), Box<dyn Error>> {
    // Without the cfg Tokio emits no task data and console-subscriber panics at start.
    if env::var_os("CARGO_FEATURE_TOKIO_CONSOLE").is_some()
        && env::var_os("CARGO_CFG_TOKIO_UNSTABLE").is_none()
    {
        return Err("the `tokio-console` feature needs RUSTFLAGS=\"--cfg tokio_unstable\"".into());
    }
    let dist = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../ui/dist");
    // ponytail: writes into the gitignored source tree so the embed path stays fixed; a Vite
    // build replaces the placeholder. Watching a missing path would rerun this every build.
    fs::create_dir_all(&dist)?;
    let index = dist.join("index.html");
    if !index.is_file() {
        fs::write(index, PLACEHOLDER)?;
    }
    println!("cargo::rerun-if-changed={}", dist.display());
    release_keys()?;
    println!("cargo::rerun-if-env-changed=INFINIDYSK_COMMIT");
    if let Ok(commit) = env::var("INFINIDYSK_COMMIT")
        && !commit.is_empty()
        && !(commit.len() == 40
            && commit
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    {
        return Err(format!("INFINIDYSK_COMMIT must be a full commit hash, not {commit:?}").into());
    }
    println!("cargo::rerun-if-env-changed=INFINIDYSK_BUILD");
    if let Ok(build) = env::var("INFINIDYSK_BUILD")
        && !build.is_empty()
        && !is_build_name(&build)
    {
        return Err(
            format!("INFINIDYSK_BUILD must look like edge-20261203.1530, not {build:?}").into(),
        );
    }
    Ok(())
}

/// Lists every `release-keys/*.pub` file of the repository for `update/stage.rs` to embed:
/// the keys this binary trusts for its own updates. No file means no key. The folder is in
/// the repository, so a build that cannot read it fails instead of shipping without keys.
fn release_keys() -> Result<(), Box<dyn Error>> {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../release-keys");
    println!("cargo::rerun-if-changed={}", dir.display());
    let mut keys = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))? {
        keys.push(entry?.path());
    }
    keys.retain(|path| path.extension().is_some_and(|extension| extension == "pub"));
    if keys.is_empty() && env::var("INFINIDYSK_COMMIT").is_ok_and(|commit| !commit.is_empty()) {
        println!("cargo::warning=release-keys/ holds no key; this build never updates itself");
    }
    keys.sort();
    let mut list = String::from("&[\n");
    for key in keys {
        let key = key.canonicalize()?;
        // As text, so `{:?}` writes them as Rust string literals.
        let (Some(name), Some(path)) =
            (key.file_name().and_then(|name| name.to_str()), key.to_str())
        else {
            return Err(format!("{} is not a UTF-8 path", key.display()).into());
        };
        writeln!(list, "    ({name:?}, include_str!({path:?})),")?;
    }
    list.push(']');
    fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("release_keys.rs"),
        list,
    )?;
    Ok(())
}

/// `<channel>-<YYYYMMDD>.<HHMM>`, with a lowercase channel; the UI shows the part before `-`.
fn is_build_name(build: &str) -> bool {
    let Some((channel, stamp)) = build.split_once('-') else {
        return false;
    };
    let Some((date, time)) = stamp.split_once('.') else {
        return false;
    };
    !channel.is_empty()
        && channel.bytes().all(|b| b.is_ascii_lowercase())
        && date.len() == 8
        && time.len() == 4
        && date.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit())
}
