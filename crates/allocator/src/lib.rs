//! Maintenance, startup tuning and introspection for the system allocator. Does not
//! replace the allocator.

/// Whether this target exposes glibc allocator tuning, maintenance and statistics.
pub const SUPPORTED: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

/// glibc `mallopt` defaults validated across arm64, bare-metal `x86_64` and KVM `x86_64`.
///
/// Fixing `mmap_threshold` and `trim_threshold` disables glibc's dynamic threshold ratchet
/// (`mp_.no_dyn_threshold = 1`), keeping normal streaming segments (700 KB–4 MB) in arenas
/// for low page faults while returning spikes above 8 MiB directly via `munmap` and letting
/// `heap_trim` shrink non-main arena tops down to 4 MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub arena_max: i32,
    pub mmap_threshold: i32,
    pub trim_threshold: i32,
}

/// Default glibc startup tuning (`F2`: 8 arenas, 8 MiB mmap threshold, 4 MiB trim threshold).
pub const DEFAULT: Config = Config {
    arena_max: 8,
    mmap_threshold: 8 * 1024 * 1024,
    trim_threshold: 4 * 1024 * 1024,
};

/// Which `mallopt` parameters [`configure`] applied at startup (false when unsupported,
/// overridden by an environment variable, or rejected by glibc).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub arena_max: bool,
    pub mmap_threshold: bool,
    pub trim_threshold: bool,
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EnvOverrides {
    arena_max: bool,
    mmap_threshold: bool,
    trim_threshold: bool,
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn env_overrides(
    tunables: Option<&str>,
    arena_env: bool,
    mmap_env: bool,
    trim_env: bool,
) -> EnvOverrides {
    let has_tunable = |key: &str| {
        tunables.is_some_and(|raw| {
            raw.split(':')
                .filter_map(|entry| entry.split_once('='))
                .any(|(name, value)| name == key && !value.is_empty())
        })
    };
    EnvOverrides {
        arena_max: arena_env || has_tunable("glibc.malloc.arena_max"),
        mmap_threshold: mmap_env || has_tunable("glibc.malloc.mmap_threshold"),
        trim_threshold: trim_env || has_tunable("glibc.malloc.trim_threshold"),
    }
}

/// Applies [`DEFAULT`] glibc `mallopt` tuning before worker threads start, skipping any
/// parameter already set in `GLIBC_TUNABLES` or the legacy `MALLOC_*` environment variables.
///
/// Must be called from `fn main()` before building the Tokio runtime or spawning threads so
/// `M_ARENA_MAX` takes effect before additional arenas are created.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code, reason = "FFI boundary for glibc mallopt")]
pub fn configure() -> Applied {
    // From glibc <malloc.h>.
    const M_TRIM_THRESHOLD: std::ffi::c_int = -1;
    const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
    const M_ARENA_MAX: std::ffi::c_int = -8;

    unsafe extern "C" {
        fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }

    let env_set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let tunables = std::env::var("GLIBC_TUNABLES").ok();
    let overrides = env_overrides(
        tunables.as_deref(),
        env_set("MALLOC_ARENA_MAX"),
        env_set("MALLOC_MMAP_THRESHOLD_"),
        env_set("MALLOC_TRIM_THRESHOLD_"),
    );

    let set = |skip: bool, param: std::ffi::c_int, value: i32| -> bool {
        if skip {
            return false;
        }
        // SAFETY: mallopt takes plain c_int option/value pairs and is safe to call at startup.
        unsafe { mallopt(param, value) != 0 }
    };

    Applied {
        arena_max: set(overrides.arena_max, M_ARENA_MAX, DEFAULT.arena_max),
        mmap_threshold: set(
            overrides.mmap_threshold,
            M_MMAP_THRESHOLD,
            DEFAULT.mmap_threshold,
        ),
        trim_threshold: set(
            overrides.trim_threshold,
            M_TRIM_THRESHOLD,
            DEFAULT.trim_threshold,
        ),
    }
}

/// No allocator tuning is available on this target.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub const fn configure() -> Applied {
    Applied {
        arena_max: false,
        mmap_threshold: false,
        trim_threshold: false,
    }
}

/// Snapshot of glibc allocator state from `mallinfo2`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Bytes allocated by the program across arenas and active `mmap` blocks (`uordblks + hblkhd`).
    pub in_use_bytes: u64,
    /// Bytes glibc obtained from the OS for arenas (`arena`, excludes direct `mmap` blocks).
    pub arena_bytes: u64,
    /// Bytes held in active direct `mmap` regions (`hblkhd`).
    pub mmapped_bytes: u64,
    /// Count of active direct `mmap` regions (`hblks`).
    pub mmapped_blocks: u64,
    /// Free chunks in glibc arena bins and tops (`fordblks`). Includes pages already released
    /// via `MADV_DONTNEED`, so this is not resident RSS. Comparing `RssAnon + VmSwap` against
    /// `in_use_bytes` yields a signed delta that does not, by itself, identify the cause:
    /// positive values mix unreturned heaps, thread stacks and THP inflation, while negative
    /// values occur when allocated buffers reserve virtual capacity whose pages are untouched.
    pub free_bytes: u64,
}

/// Asks glibc to return free pages. True means some memory was released, not how much.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code, reason = "FFI boundary for glibc allocator maintenance")]
#[must_use]
pub fn trim() -> bool {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: malloc_trim is thread-safe, takes a size_t, and has no caller preconditions.
    unsafe { malloc_trim(0) != 0 }
}

/// No allocator operation is available on this target.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[must_use]
pub const fn trim() -> bool {
    false
}

/// Reads glibc allocator counters via `mallinfo2`. Locks each arena while walking its free
/// lists, so callers should run this on a blocking thread rather than an async worker.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code, reason = "FFI boundary for glibc mallinfo2")]
#[must_use]
pub fn stats() -> Option<Stats> {
    #[repr(C)]
    struct Mallinfo2 {
        arena: usize,
        ordblks: usize,
        smblks: usize,
        hblks: usize,
        hblkhd: usize,
        usmblks: usize,
        fsmblks: usize,
        uordblks: usize,
        fordblks: usize,
        keepcost: usize,
    }

    unsafe extern "C" {
        fn mallinfo2() -> Mallinfo2;
    }

    // SAFETY: mallinfo2 is thread-safe (glibc 2.33+) and returns a plain C struct by value.
    let info = unsafe { mallinfo2() };
    let uordblks = info.uordblks as u64;
    let hblkhd = info.hblkhd as u64;
    Some(Stats {
        in_use_bytes: uordblks.saturating_add(hblkhd),
        arena_bytes: info.arena as u64,
        mmapped_bytes: hblkhd,
        mmapped_blocks: info.hblks as u64,
        free_bytes: info.fordblks as u64,
    })
}

/// No allocator statistics are available on this target.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[must_use]
pub const fn stats() -> Option<Stats> {
    None
}

/// Captures glibc's per-arena XML report via `malloc_info(0, stream)`. Locks each arena in
/// turn, so callers should run this on demand on a blocking thread (for example in a support
/// pack), never on a hot path.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code, reason = "FFI boundary for glibc malloc_info")]
#[must_use]
pub fn info_xml() -> Option<String> {
    use std::ffi::{c_char, c_int, c_void};
    use std::ptr;

    unsafe extern "C" {
        fn open_memstream(bufloc: *mut *mut c_char, sizeloc: *mut usize) -> *mut c_void;
        fn malloc_info(options: c_int, stream: *mut c_void) -> c_int;
        fn fclose(stream: *mut c_void) -> c_int;
        fn free(ptr: *mut c_void);
    }

    struct CFree(*mut c_void);
    impl Drop for CFree {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 was allocated by open_memstream and closed before drop.
                unsafe { free(self.0) };
            }
        }
    }

    let mut buf: *mut c_char = ptr::null_mut();
    let mut len: usize = 0;
    // SAFETY: &mut buf and &mut len remain valid until fclose completes.
    let stream = unsafe { open_memstream(&raw mut buf, &raw mut len) };
    if stream.is_null() {
        return None;
    }
    // SAFETY: stream is a valid FILE* from open_memstream; options = 0 is required by glibc.
    let status = unsafe { malloc_info(0, stream) };
    // SAFETY: stream is non-null and closed exactly once, flushing buf and len before use.
    let closed = unsafe { fclose(stream) };
    let _guard = CFree(buf.cast());
    if status != 0 || closed != 0 || buf.is_null() {
        return None;
    }
    // SAFETY: fclose succeeded and buf points to len initialized bytes owned until _guard drops.
    let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// No allocator XML report is available on this target.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[must_use]
pub const fn info_xml() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocator_introspection_matches_target_support() {
        if SUPPORTED {
            let _ = configure();
            let s = stats().expect("glibc target reports mallinfo2 stats");
            assert!(s.in_use_bytes > 0);
            let xml = info_xml().expect("glibc target reports malloc_info XML");
            assert!(xml.contains("<malloc"), "unexpected xml: {xml}");
            assert!(xml.contains("</malloc>"), "truncated xml: {xml}");
        } else {
            assert_eq!(configure(), Applied::default());
            assert_eq!(stats(), None);
            assert_eq!(info_xml(), None);
        }
    }

    #[test]
    fn env_overrides_respect_glibc_tunables_and_legacy_vars() {
        assert_eq!(
            env_overrides(None, false, false, false),
            EnvOverrides::default()
        );
        assert_eq!(
            env_overrides(
                Some("glibc.malloc.arena_max=4:glibc.malloc.trim_threshold=1048576"),
                false,
                false,
                false,
            ),
            EnvOverrides {
                arena_max: true,
                mmap_threshold: false,
                trim_threshold: true,
            }
        );
        assert_eq!(
            env_overrides(Some("glibc.malloc.tcache_count=8"), false, true, false),
            EnvOverrides {
                arena_max: false,
                mmap_threshold: true,
                trim_threshold: false,
            }
        );
        // Empty values in compose templates do not disable defaults.
        assert_eq!(
            env_overrides(Some("glibc.malloc.arena_max=:"), false, false, false),
            EnvOverrides::default()
        );
    }
}
