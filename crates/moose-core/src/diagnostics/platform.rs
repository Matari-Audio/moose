//! Platform-specific paths, process liveness, host process identity, and OS version capture.
//!
//! All functions in this module are strictly off-audio-thread (cold lifecycle transitions only).

use std::path::PathBuf;
#[cfg(not(miri))]
use std::sync::OnceLock;
#[cfg(not(miri))]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(not(miri))]
const APP_DIR_NAME: &str = "MatariAudio";
#[cfg(not(miri))]
const DIAGNOSTICS_SUBDIR: &str = "diagnostics";

/// Current process ID (`0` under Miri isolation where `getpid` is unavailable).
#[must_use]
pub(crate) fn current_pid() -> u32 {
    #[cfg(miri)]
    {
        0
    }
    #[cfg(not(miri))]
    {
        std::process::id()
    }
}

/// Current wall-clock timestamp in milliseconds since Unix epoch.
#[must_use]
pub(crate) fn now_unix_ms() -> u64 {
    #[cfg(miri)]
    {
        0
    }
    #[cfg(not(miri))]
    {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        u64::try_from(millis).unwrap_or(u64::MAX)
    }
}

/// Sanitize a plugin identifier into a single safe filesystem path component.
///
/// Rejects path separators, traversal sequences, and non-ASCII/control characters.
#[must_use]
pub(crate) fn sanitize_plugin_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.trim().chars().take(64) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "unknown-plugin".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Standard OS root directory for framework diagnostics:
/// `<os-app-data>/MatariAudio/diagnostics`, overrideable via `MOOSE_DIAGNOSTICS_DIR`.
#[must_use]
pub fn default_diagnostics_root() -> PathBuf {
    #[cfg(miri)]
    {
        PathBuf::new()
    }
    #[cfg(not(miri))]
    {
        if let Some(override_dir) =
            std::env::var_os("MOOSE_DIAGNOSTICS_DIR").filter(|v| !v.is_empty())
        {
            return PathBuf::from(override_dir);
        }
        // Test binaries (nextest, or a `cargo test` harness under `target/*/deps/`) keep their
        // fixture reports out of the user's real diagnostics folder.
        if running_under_test_harness() {
            return std::env::temp_dir()
                .join("moose-diagnostics-tests")
                .join(current_pid().to_string());
        }
        app_data_dir(DIAGNOSTICS_SUBDIR)
    }
}

/// This user's own folder for `subdir`, shared by every plugin.
#[cfg(not(miri))]
pub(crate) fn app_data_dir(subdir: &str) -> PathBuf {
    vendor_data_dir(APP_DIR_NAME, subdir)
}

#[cfg(not(miri))]
pub(crate) fn vendor_data_dir(vendor: &str, subdir: &str) -> PathBuf {
    os_app_data_root().join(vendor).join(subdir)
}
#[cfg(miri)]
pub(crate) fn vendor_data_dir(_vendor: &str, _subdir: &str) -> PathBuf {
    PathBuf::new()
}
#[cfg(miri)]
pub(crate) fn app_data_dir(_subdir: &str) -> PathBuf {
    PathBuf::new()
}

/// `true` inside a Rust test harness process: nextest sets `NEXTEST_RUN_ID`, plain
/// `cargo test` runs binaries from `target/<profile>/deps/`, and Forge runs binaries from
/// `<target>/<profile>/build/<crate>/<hash>/out/`. A DAW never matches any of these.
#[cfg(not(miri))]
pub(crate) fn running_under_test_harness() -> bool {
    static UNDER_TEST_DIR: OnceLock<bool> = OnceLock::new();
    if std::env::var_os("NEXTEST_RUN_ID").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    *UNDER_TEST_DIR
        .get_or_init(|| std::env::current_exe().is_ok_and(|exe| is_test_harness_exe_path(&exe)))
}

#[cfg(any(not(miri), test))]
fn is_test_harness_exe_path(exe: &std::path::Path) -> bool {
    let raw = exe.to_string_lossy();
    // Split on both POSIX and Windows separators so layout checks behave identically
    // across platforms (and unit tests can cover all OS path styles on any host).
    let mut parts = raw.split(['/', '\\']).rev();
    if parts.next().is_none_or(str::is_empty) {
        return false;
    }
    let mut dirs = parts.filter(|seg| !seg.is_empty());
    match dirs.next() {
        Some("deps") => true,
        Some("out") => {
            let (Some(hash), Some(_crate_dir), Some("build")) =
                (dirs.next(), dirs.next(), dirs.next())
            else {
                return false;
            };
            hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())
        }
        _ => false,
    }
}

/// Whether a saved report's host process was a Rust test binary, which Cargo names
/// `<crate>-<16 hex digits>`. The report keeps only the process name, not its path.
pub(crate) fn is_test_harness_process_name(host_process: &str) -> bool {
    let stem = host_process.strip_suffix(".exe").unwrap_or(host_process);
    stem.rsplit_once('-').is_some_and(|(name, hash)| {
        !name.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

#[cfg(miri)]
pub(crate) const fn running_under_test_harness() -> bool {
    false
}

/// One-line description of the display stack for hang / input reports, e.g.
/// `display=wayland (WAYLAND_DISPLAY, DISPLAY)`. Reads environment variables only.
#[must_use]
pub(crate) fn display_server() -> String {
    #[cfg(all(unix, not(target_os = "macos"), not(miri)))]
    {
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        let mut present = Vec::new();
        for var in ["WAYLAND_DISPLAY", "DISPLAY"] {
            if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
                present.push(var);
            }
        }
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let session = if session.is_empty() {
            "unknown"
        } else {
            session.as_str()
        };
        format!(
            "display={session} ({}){}",
            present.join(", "),
            if desktop.is_empty() {
                String::new()
            } else {
                format!(" desktop={desktop}")
            }
        )
    }
    #[cfg(not(all(unix, not(target_os = "macos"), not(miri))))]
    {
        format!("display={}", std::env::consts::OS)
    }
}

#[cfg(not(miri))]
fn os_app_data_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local);
        }
        std::env::temp_dir()
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support");
        }
        std::env::temp_dir()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(state);
        }
        if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(cache);
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".local").join("state");
        }
        std::env::temp_dir()
    }
}

/// Basename of the current host executable (e.g. `Bitwig Studio.exe`, `reaper`, `Logic Pro`).
#[must_use]
pub(crate) fn host_process_name() -> String {
    #[cfg(miri)]
    {
        "miri-host".to_owned()
    }
    #[cfg(not(miri))]
    {
        static CACHED: OnceLock<String> = OnceLock::new();
        CACHED
            .get_or_init(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown-host".to_owned())
            })
            .clone()
    }
}

/// Cached OS version and build string (computed once per process).
#[must_use]
pub(crate) fn os_version_string() -> String {
    #[cfg(miri)]
    {
        "miri".to_owned()
    }
    #[cfg(not(miri))]
    {
        static CACHED: OnceLock<String> = OnceLock::new();
        CACHED.get_or_init(query_os_version).clone()
    }
}

#[cfg(all(target_os = "windows", not(miri)))]
fn query_os_version() -> String {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};

    // SAFETY: `OSVERSIONINFOW` is a plain C struct; zeroed initialization followed by
    // setting `dwOSVersionInfoSize` satisfies both `RtlGetVersion` and `GetVersionExW`.
    let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "sizeof(OSVERSIONINFOW) is ~276 bytes, well under u32::MAX"
    )]
    {
        info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    }

    // Prefer `ntdll!RtlGetVersion` so Windows 10/11 reports the real build number even when
    // the host DAW lacks a compatibility manifest.
    let mut got_real = false;
    let ntdll_wide: [u16; 10] = [
        u16::from(b'n'),
        u16::from(b't'),
        u16::from(b'd'),
        u16::from(b'l'),
        u16::from(b'l'),
        u16::from(b'.'),
        u16::from(b'd'),
        u16::from(b'l'),
        u16::from(b'l'),
        0,
    ];
    // SAFETY: `ntdll_wide` is NUL-terminated UTF-16 and `RtlGetVersion` has the documented
    // `extern "system" fn(*mut OSVERSIONINFOW) -> i32` signature exported by `ntdll.dll`.
    unsafe {
        let ntdll = GetModuleHandleW(ntdll_wide.as_ptr());
        if !ntdll.is_null()
            && let Some(proc) = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr().cast())
        {
            let rtl_get_version: unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32 =
                std::mem::transmute(proc);
            if rtl_get_version(&raw mut info) == 0 {
                got_real = true;
            }
        }
        if !got_real && GetVersionExW(&raw mut info) != 0 {
            got_real = true;
        }
    }

    if got_real {
        format!(
            "Windows {}.{}.{}",
            info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
        )
    } else {
        "Windows (unknown build)".to_owned()
    }
}

#[cfg(all(target_os = "macos", not(miri)))]
fn query_os_version() -> String {
    // Read macOS product version & build from SystemVersion.plist without spawning a subprocess.
    if let Ok(plist) = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist") {
        let version = plist_string_value(&plist, "ProductVersion");
        let build = plist_string_value(&plist, "ProductBuildVersion");
        match (version, build) {
            (Some(v), Some(b)) => return format!("macOS {v} ({b})"),
            (Some(v), None) => return format!("macOS {v}"),
            _ => {}
        }
    }
    "macOS (unknown)".to_owned()
}

#[cfg(all(target_os = "macos", not(miri)))]
fn plist_string_value<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("<key>{key}</key>");
    let (_, after_key) = plist.split_once(&needle)?;
    let (_, after_open) = after_key.split_once("<string>")?;
    let (value, _) = after_open.split_once("</string>")?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(all(target_os = "linux", not(miri)))]
fn query_os_version() -> String {
    let pretty = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                line.strip_prefix("PRETTY_NAME=")
                    .map(|val| val.trim().trim_matches('"').to_owned())
            })
        });
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    match (pretty, kernel) {
        (Some(p), Some(k)) => format!("{p} (kernel {k})"),
        (Some(p), None) => p,
        (None, Some(k)) => format!("Linux {k}"),
        (None, None) => "Linux".to_owned(),
    }
}

#[cfg(all(
    not(any(target_os = "windows", target_os = "macos", target_os = "linux")),
    not(miri)
))]
fn query_os_version() -> String {
    std::env::consts::OS.to_owned()
}

/// Cached logical CPU core count (computed once per process; `0` under Miri).
#[must_use]
pub(crate) fn cpu_cores() -> u32 {
    #[cfg(miri)]
    {
        0
    }
    #[cfg(not(miri))]
    {
        static CACHED: OnceLock<u32> = OnceLock::new();
        *CACHED.get_or_init(|| {
            std::thread::available_parallelism()
                .map_or(0, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
        })
    }
}

/// Cached CPU brand/model string (computed once per process; empty under Miri).
#[must_use]
pub(crate) fn cpu_model() -> String {
    #[cfg(miri)]
    {
        String::new()
    }
    #[cfg(not(miri))]
    {
        static CACHED: OnceLock<String> = OnceLock::new();
        CACHED.get_or_init(query_cpu_model).clone()
    }
}

#[cfg(all(not(miri), any(target_arch = "x86", target_arch = "x86_64")))]
fn query_cpu_model() -> String {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::__cpuid;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::__cpuid;

    // `__cpuid` became safe on newer Rust; keep the unsafe block for MSRV 1.92.
    #[allow(unused_unsafe)]
    // SAFETY: CPUID with leaf 0x8000_0000 is unconditionally supported on x86/x86_64
    // targets supported by Rust and has no memory side effects.
    let max_ext = unsafe { __cpuid(0x8000_0000) };
    if max_ext.eax < 0x8000_0004 {
        return String::new();
    }
    let mut bytes = [0u8; 48];
    for (idx, leaf) in [0x8000_0002u32, 0x8000_0003u32, 0x8000_0004u32]
        .into_iter()
        .enumerate()
    {
        #[allow(unused_unsafe)]
        // SAFETY: `max_ext.eax >= 0x8000_0004` guarantees extended brand leaves exist.
        let res = unsafe { __cpuid(leaf) };
        let base = idx * 16;
        bytes[base..base + 4].copy_from_slice(&res.eax.to_le_bytes());
        bytes[base + 4..base + 8].copy_from_slice(&res.ebx.to_le_bytes());
        bytes[base + 8..base + 12].copy_from_slice(&res.ecx.to_le_bytes());
        bytes[base + 12..base + 16].copy_from_slice(&res.edx.to_le_bytes());
    }
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

#[cfg(all(
    not(miri),
    target_os = "linux",
    not(any(target_arch = "x86", target_arch = "x86_64"))
))]
fn query_cpu_model() -> String {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                let (key, val) = line.split_once(':')?;
                let key = key.trim();
                if key.eq_ignore_ascii_case("model name") || key.eq_ignore_ascii_case("model") {
                    let v = val.trim();
                    (!v.is_empty()).then(|| v.to_owned())
                } else {
                    None
                }
            })
        })
        .unwrap_or_default()
}

#[cfg(all(
    not(miri),
    target_os = "macos",
    not(any(target_arch = "x86", target_arch = "x86_64"))
))]
fn query_cpu_model() -> String {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *const std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }

    let mut buf = [0u8; 128];
    let mut len = buf.len();
    // SAFETY: `c"machdep.cpu.brand_string"` is NUL-terminated, `buf` is writable for `len`
    // bytes, and `newp` is null with `newlen = 0` for a read-only sysctl query.
    let rc = unsafe {
        sysctlbyname(
            c"machdep.cpu.brand_string".as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc == 0 && len > 0 {
        let valid = len.min(buf.len());
        let end = buf[..valid].iter().position(|&b| b == 0).unwrap_or(valid);
        let brand = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
        if !brand.is_empty() {
            return brand;
        }
    }
    "Apple Silicon".to_owned()
}

#[cfg(all(
    not(miri),
    not(any(target_arch = "x86", target_arch = "x86_64")),
    not(any(target_os = "linux", target_os = "macos"))
))]
fn query_cpu_model() -> String {
    String::new()
}

/// Cached total physical RAM in MiB (computed once per process; `0` under Miri).
#[must_use]
pub(crate) fn ram_mb() -> u64 {
    #[cfg(miri)]
    {
        0
    }
    #[cfg(not(miri))]
    {
        static CACHED: OnceLock<u64> = OnceLock::new();
        *CACHED.get_or_init(query_ram_mb)
    }
}

#[cfg(all(target_os = "windows", not(miri)))]
fn query_ram_mb() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    // SAFETY: `MEMORYSTATUSEX` is a plain C struct; zero-initializing and setting `dwLength`
    // to `sizeof(MEMORYSTATUSEX)` satisfies the Win32 `GlobalMemoryStatusEx` contract.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "sizeof(MEMORYSTATUSEX) is 64 bytes, well under u32::MAX"
    )]
    {
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    }
    // SAFETY: `status` is valid and `dwLength` is initialized.
    if unsafe { GlobalMemoryStatusEx(&raw mut status) } != 0 {
        status.ullTotalPhys / (1024 * 1024)
    } else {
        0
    }
}

#[cfg(all(target_os = "linux", not(miri)))]
fn query_ram_mb() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                let rest = line.strip_prefix("MemTotal:")?;
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                Some(kb / 1024)
            })
        })
        .unwrap_or(0)
}

#[cfg(all(target_os = "macos", not(miri)))]
fn query_ram_mb() -> u64 {
    unsafe extern "C" {
        fn sysctl(
            name: *mut i32,
            namelen: u32,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *mut std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    const CTL_HW: i32 = 6;
    const HW_MEMSIZE: i32 = 24;
    let mut mib = [CTL_HW, HW_MEMSIZE];
    let mut bytes: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `mib` has 2 elements, `bytes` is a valid writable `u64`, and `newp` is null.
    let rc = unsafe {
        sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut bytes).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 { bytes / (1024 * 1024) } else { 0 }
}

#[cfg(all(
    not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
    not(miri)
))]
fn query_ram_mb() -> u64 {
    0
}

/// Cached OS process creation/start identifier for the current process (`0` if unavailable).
#[must_use]
pub(crate) fn current_process_start_id() -> u64 {
    #[cfg(miri)]
    {
        0
    }
    #[cfg(not(miri))]
    {
        static CACHED: OnceLock<u64> = OnceLock::new();
        *CACHED.get_or_init(|| process_start_time_id(current_pid()))
    }
}

/// OS process creation/start identifier for `pid` (`0` if unavailable or under Miri).
///
/// Used together with `pid` in active session sentinels so a recycled PID belonging to a
/// newer unrelated process is not mistaken for the crashed original process.
#[must_use]
pub(crate) fn process_start_time_id(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    process_start_time_id_os(pid)
}

#[cfg(all(target_os = "linux", not(miri)))]
fn process_start_time_id_os(pid: u32) -> u64 {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0;
    };
    // Skip past the closing `)` of `(comm)` (which may contain spaces or parentheses).
    // The remainder starts at field 3 (`state`), so field 22 (`starttime`) is index 19.
    let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
        return 0;
    };
    after_comm
        .split_whitespace()
        .nth(19)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(all(target_os = "macos", not(miri)))]
fn process_start_time_id_os(pid: u32) -> u64 {
    let Ok(raw_pid) = libc::c_int::try_from(pid) else {
        return 0;
    };
    // SAFETY: `proc_bsdinfo` is a plain C struct; zero-initializing it is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).unwrap_or(0);
    // SAFETY: `info` is writable for `size` bytes and `PROC_PIDTBSDINFO` writes a `proc_bsdinfo`.
    let rc = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if rc == size {
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec)
    } else {
        0
    }
}

#[cfg(all(windows, not(miri)))]
fn process_start_time_id_os(pid: u32) -> u64 {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: `OpenProcess` handle is checked for null and closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return 0;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        );
        let _ = CloseHandle(handle);
        if ok != 0 {
            (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
        } else {
            0
        }
    }
}

#[cfg(any(miri, not(any(target_os = "linux", target_os = "macos", windows))))]
fn process_start_time_id_os(_pid: u32) -> u64 {
    0
}

/// Returns `true` if `pid` currently corresponds to the same live OS process.
///
/// When `expected_start_id` is non-zero (recorded in active sentinels), compares it against
/// the live OS process start time so recycled PIDs are treated as dead and promoted.
/// Conservative on permission errors (`EPERM` -> `true`) so we never falsely promote
/// a still-running peer process's active sentinel.
#[must_use]
pub(crate) fn process_is_alive(pid: u32, expected_start_id: u64) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == current_pid() {
        return expected_start_id == 0 || expected_start_id == current_process_start_id();
    }
    if !process_is_alive_os(pid) {
        return false;
    }
    if expected_start_id != 0 {
        let live_start_id = process_start_time_id(pid);
        if live_start_id != 0 && live_start_id != expected_start_id {
            return false;
        }
    }
    true
}

#[cfg(all(unix, not(miri)))]
fn process_is_alive_os(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill(pid, 0)` delivers no signal and only queries process existence.
    let rc = unsafe { kill(raw_pid, 0) };
    if rc == 0 {
        #[cfg(target_os = "linux")]
        {
            // Treat zombie (`Z`) processes as dead so a reaped-pending child does not block promotion.
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start())
                && after_comm.starts_with('Z')
            {
                return false;
            }
        }
        return true;
    }
    let err = std::io::Error::last_os_error();
    // EPERM (1) means the process exists but belongs to another user; ESRCH (3) means gone.
    err.raw_os_error() != Some(3)
}

#[cfg(all(windows, not(miri)))]
fn process_is_alive_os(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` returns null on failure
    // or a valid handle that we close via `CloseHandle` before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // Access denied implies the process still exists; invalid parameter means it's gone.
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &raw mut exit_code);
        let _ = CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE.cast_unsigned()
    }
}

#[cfg(any(miri, not(any(unix, windows))))]
fn process_is_alive_os(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{is_test_harness_exe_path, is_test_harness_process_name};

    #[test]
    fn saved_reports_tell_test_binaries_from_hosts() {
        for name in [
            "moose_aax-5e7500f5c11444c8",
            "cross_format_contract-326beca6f8fd2d29",
            "moose_core-8595e831f7588db7.exe",
        ] {
            assert!(is_test_harness_process_name(name), "{name}");
        }
        for name in [
            "BitwigPluginHost-X64-AVX2",
            "Bitwig Studio",
            "Studio Pro.exe",
            "python3.14",
            "host-20270102",
            "-5e7500f5c11444c8",
            "",
        ] {
            assert!(!is_test_harness_process_name(name), "{name}");
        }
    }

    #[test]
    fn recognizes_cargo_deps_test_binaries() {
        for path in [
            "/workspace/target/debug/deps/moose_core-8595e831f7588db7",
            "/workspace/target/release/deps/integration_test-0123456789abcdef",
            "target/debug/deps/sample_test",
            r"C:\workspace\target\debug\deps\moose_core-8595e831f7588db7.exe",
            r"\\server\share\target\debug\deps\sample_test-abcdef01.exe",
        ] {
            assert!(
                is_test_harness_exe_path(Path::new(path)),
                "expected match: {path}"
            );
        }
    }

    #[test]
    fn recognizes_forge_build_out_test_binaries() {
        for path in [
            "/t-forge/debug/build/moose-core/8595e831f7588db7/out/moose_core-8595e831f7588db7",
            "/Users/dev/target-forge/debug/build/sample-crate/49efd3cae85a2f42/out/gpu_test-49efd3cae85a2f42",
            "target-forge/release/build/sample-crate/0123456789ABCDEF/out/suite-01234567",
            r"C:\work\target-forge\debug\build\moose-core\8595e831f7588db7\out\moose_core-8595e831f7588db7.exe",
            "/t-forge//debug/build/sample-crate/deadbeef/out/sample_test",
        ] {
            assert!(
                is_test_harness_exe_path(Path::new(path)),
                "expected match: {path}"
            );
        }
    }

    #[test]
    fn rejects_real_binaries_and_non_harness_paths() {
        for path in [
            "/usr/bin/reaper",
            "/usr/bin/deps",
            "/Applications/Bitwig Studio.app/Contents/MacOS/Bitwig Studio",
            r"C:\Program Files\Example DAW\Example DAW.exe",
            "/workspace/target/release/my-plugin",
            "/workspace/target/debug/my-standalone",
            "/workspace/target/debug/build/sample-crate-8595e831f7588db7/out/helper",
            "/workspace/build/sample-crate/release/out/my-app",
            "/workspace/build/sample-crate/v1/out/my-app",
            "/workspace/build/sample-crate/not-hex-hash/out/my-app",
            "/workspace/build/sample-crate/deadbeef/bin/my-app",
            "/workspace/not-build/sample-crate/8595e831f7588db7/out/my-app",
            "/workspace/build//8595e831f7588db7/out/my-app",
            "/workspace/target/debug/deps/",
            "/t-forge/debug/build/moose-core/8595e831f7588db7/out/",
            "/",
            "",
        ] {
            assert!(
                !is_test_harness_exe_path(Path::new(path)),
                "unexpected match: {path}"
            );
        }
    }
}
