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
        os_app_data_root()
            .join(APP_DIR_NAME)
            .join(DIAGNOSTICS_SUBDIR)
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

/// Returns `true` if `pid` currently corresponds to a live OS process.
///
/// Conservative on permission errors (`EPERM` -> `true`) so we never falsely promote
/// a still-running peer process's active sentinel.
#[must_use]
pub(crate) fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == current_pid() {
        return true;
    }
    process_is_alive_os(pid)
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
