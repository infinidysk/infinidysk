//! Optional maintenance and introspection for the system allocator. Does not replace the allocator.

/// Whether this target exposes glibc allocator maintenance and statistics.
pub const SUPPORTED: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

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
            let s = stats().expect("glibc target reports mallinfo2 stats");
            assert!(s.in_use_bytes > 0);
            let xml = info_xml().expect("glibc target reports malloc_info XML");
            assert!(xml.contains("<malloc"), "unexpected xml: {xml}");
            assert!(xml.contains("</malloc>"), "truncated xml: {xml}");
        } else {
            assert_eq!(stats(), None);
            assert_eq!(info_xml(), None);
        }
    }
}
