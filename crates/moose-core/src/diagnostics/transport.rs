//! Zero-dependency HTTPS transport, SHA-256 digest, and PII redaction for
//! framework-level crash, freeze, VEH, and GPU diagnostics auto-upload.
//!
//! - Windows: inbox `winhttp.dll` via `windows-sys` (no subprocess, respects system proxy & TLS 1.2+).
//! - Unix (Linux/macOS): inbox `/usr/bin/curl` (falling back to `curl` on `PATH`) with argv-only
//!   execution and JSON on stdin.
//! - Public open-source hygiene: silent unless `MOOSE_DEFAULT_DIAGNOSTICS_ENDPOINT` (compile-time)
//!   or `MOOSE_DIAGNOSTICS_ENDPOINT` (runtime override) is configured to an `https://` URL.
//! - Strictly disabled in tests (`cfg!(any(test, miri))`), debug builds (unless explicitly
//!   permitted), CI/harness environments, and whenever `MOOSE_DIAGNOSTICS_DISABLE` or
//!   `MOOSE_DIAGNOSTICS_UPLOAD_DISABLE` is truthy.

#[cfg(not(miri))]
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
#[cfg(not(miri))]
use std::path::PathBuf;
use std::sync::Mutex;
#[cfg(not(miri))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(miri))]
use std::time::{Duration, SystemTime};

use super::{DiagnosticsReport, ReportKind};

/// Maximum serialized report JSON payload accepted by the server (64 KiB).
pub(crate) const MAX_REPORT_JSON_BYTES: usize = 64 * 1024;

#[cfg(any(not(miri), test))]
const CONFIG_FILENAME: &str = "config.json";
/// Filesystem timestamps modified within this window are re-read to avoid coarse-mtime
/// aliasing when another dylib overwrites `config.json` in the same tick.
#[cfg(not(miri))]
const COARSE_MTIME_WINDOW: Duration = Duration::from_secs(1);

#[cfg(not(miri))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigFileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

#[cfg(not(miri))]
impl ConfigFileStamp {
    fn for_path(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime_sec: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
        })
    }

    fn may_alias_coarse_mtime(&self) -> bool {
        let Some(modified) = self.modified else {
            return true;
        };
        match SystemTime::now().duration_since(modified) {
            Ok(age) => age < COARSE_MTIME_WINDOW,
            // Future mtime (clock skew): re-read rather than trusting stale cache.
            Err(_) => true,
        }
    }
}

#[derive(Clone, Debug)]
struct AutoUploadCacheEntry {
    #[cfg(not(miri))]
    base_dir: PathBuf,
    #[cfg(not(miri))]
    stamp: Option<ConfigFileStamp>,
    enabled: bool,
    /// `true` when `enabled` came from an in-memory fallback (e.g. `MOOSE_DIAGNOSTICS_DISABLE`
    /// or a best-effort `set_auto_upload_enabled` whose disk write failed).
    #[cfg(not(miri))]
    in_memory_override: bool,
}

/// Per-dylib cache of the persisted `config.json` auto-upload preference that automatically
/// invalidates whenever another plugin dylib updates or deletes `config.json`.
pub(crate) struct AutoUploadPrefCache(Mutex<Option<AutoUploadCacheEntry>>);

impl AutoUploadPrefCache {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn set_memory_only(&self, base_dir: &Path, enabled: bool) {
        #[cfg(miri)]
        let _ = base_dir;
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(AutoUploadCacheEntry {
            #[cfg(not(miri))]
            base_dir: base_dir.to_path_buf(),
            #[cfg(not(miri))]
            stamp: ConfigFileStamp::for_path(&base_dir.join(CONFIG_FILENAME)),
            enabled,
            #[cfg(not(miri))]
            in_memory_override: true,
        });
        AUTO_UPLOAD_GENERATION.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn is_enabled_in(&self, base_dir: &Path) -> bool {
        #[cfg(miri)]
        {
            let _ = base_dir;
            let guard = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_ref().is_none_or(|entry| entry.enabled)
        }
        #[cfg(not(miri))]
        {
            let config_path = base_dir.join(CONFIG_FILENAME);
            let current_stamp = ConfigFileStamp::for_path(&config_path);
            {
                let guard = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = guard.as_ref()
                    && entry.base_dir == base_dir
                    && entry.stamp == current_stamp
                {
                    // If the file hasn't changed on disk:
                    // - In-memory overrides stay active until disk changes.
                    // - Absent file (`None`) stays cached as default ON.
                    // - Stable older file (`!may_alias_coarse_mtime`) is a pure `stat` hit.
                    if entry.in_memory_override
                        || current_stamp
                            .as_ref()
                            .is_none_or(|s| !s.may_alias_coarse_mtime())
                    {
                        return entry.enabled;
                    }
                }
            }

            let loaded = load_auto_upload_enabled_in(base_dir);
            let fresh_stamp = ConfigFileStamp::for_path(&config_path);
            self.store_loaded_if_unmodified(base_dir, current_stamp.as_ref(), fresh_stamp, loaded);
            loaded
        }
    }

    #[cfg(not(miri))]
    fn store_loaded_if_unmodified(
        &self,
        base_dir: &Path,
        before_stamp: Option<&ConfigFileStamp>,
        after_stamp: Option<ConfigFileStamp>,
        loaded: bool,
    ) {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if before_stamp == after_stamp.as_ref() {
            *guard = Some(AutoUploadCacheEntry {
                base_dir: base_dir.to_path_buf(),
                stamp: after_stamp,
                enabled: loaded,
                in_memory_override: false,
            });
        } else {
            // `config.json` changed mid-read (TOCTOU): invalidate rather than
            // pairing a potentially stale read with a newer metadata stamp.
            *guard = None;
        }
    }

    pub(crate) fn try_set_enabled_in(&self, base_dir: &Path, enabled: bool) -> std::io::Result<()> {
        #[cfg(miri)]
        {
            self.set_memory_only(base_dir, enabled);
            Ok(())
        }
        #[cfg(not(miri))]
        {
            write_auto_upload_config_in(base_dir, enabled)?;
            // Invalidate rather than stamping `enabled` with a post-write `stat`,
            // so a racing peer dylib's update can never be poisoned with our value.
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            AUTO_UPLOAD_GENERATION.fetch_add(1, Ordering::Release);
            Ok(())
        }
    }

    pub(crate) fn set_enabled_in_best_effort(&self, base_dir: &Path, enabled: bool) {
        if self.try_set_enabled_in(base_dir, enabled).is_err() {
            self.set_memory_only(base_dir, enabled);
        }
    }

    /// Returns `Some(enabled)` only when an explicit in-memory override is currently
    /// active for `base_dir` (and `config.json` on disk has not changed since).
    #[cfg(not(miri))]
    fn memory_override_in(&self, base_dir: &Path) -> Option<bool> {
        let current_stamp = ConfigFileStamp::for_path(&base_dir.join(CONFIG_FILENAME));
        let guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.as_ref()?;
        if entry.in_memory_override && entry.base_dir == base_dir && entry.stamp == current_stamp {
            Some(entry.enabled)
        } else {
            None
        }
    }
}

static AUTO_UPLOAD_CACHE: AutoUploadPrefCache = AutoUploadPrefCache::new();
static AUTO_UPLOAD_GENERATION: AtomicU64 = AtomicU64::new(0);
static UI_HEALTH_CONSENT_EPOCH: AtomicU64 = AtomicU64::new(0);
#[cfg(not(miri))]
static UI_HEALTH_OPT_OUT_WATERMARKS: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
#[cfg(miri)]
static UI_HEALTH_OPT_OUT_WATERMARK_MIRI: AtomicU64 = AtomicU64::new(0);

#[cfg(not(miri))]
fn opt_out_watermarks() -> &'static Mutex<HashMap<PathBuf, u64>> {
    UI_HEALTH_OPT_OUT_WATERMARKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Monotonic generation bumped whenever `auto_upload_enabled` is updated in-process so
/// frame-rate callers (`LiveDiagnosticsSnapshot`) can cache the preference with zero
/// `stat("config.json")` syscalls while reflecting UI toggles immediately.
#[must_use]
pub(crate) fn auto_upload_generation() -> u64 {
    AUTO_UPLOAD_GENERATION.load(Ordering::Acquire)
}

/// Monotonic process-local epoch bumped on every `auto_upload_enabled -> false` opt-out
/// so in-flight `UiHealth` writer jobs and detached uploaders are revoked even across a
/// rapid `opt-out -> re-opt-in` sequence.
#[must_use]
pub(crate) fn ui_health_consent_epoch() -> u64 {
    UI_HEALTH_CONSENT_EPOCH.load(Ordering::Acquire)
}

#[cfg(not(miri))]
fn read_persisted_opt_out_watermark_in(base_dir: &Path) -> u64 {
    let Ok(bytes) = std::fs::read(base_dir.join(CONFIG_FILENAME)) else {
        return 0;
    };
    let Some(fields) = super::json::parse_fields(&bytes) else {
        return 0;
    };
    fields
        .into_iter()
        .find_map(|(k, v)| {
            (k == "ui_health_opt_out_at_ms")
                .then(|| v.as_u64())
                .flatten()
        })
        .unwrap_or(0)
}

/// Returns the latest opt-out timestamp watermark (ms) observed for `base_dir` (from
/// process memory and `config.json`), or `0` if opt-out has never occurred.
#[must_use]
pub(crate) fn ui_health_opt_out_watermark_in(base_dir: &Path) -> u64 {
    #[cfg(miri)]
    {
        let _ = base_dir;
        UI_HEALTH_OPT_OUT_WATERMARK_MIRI.load(Ordering::Acquire)
    }
    #[cfg(not(miri))]
    {
        let mem = opt_out_watermarks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(base_dir)
            .copied()
            .unwrap_or(0);
        mem.max(read_persisted_opt_out_watermark_in(base_dir))
    }
}

/// Returns `true` if a `ui_health_v1` report timestamped at `detected_at_ms` predates or
/// coincides with an opt-out watermark for `base_dir` and must never be persisted or sent.
#[must_use]
pub(crate) fn is_ui_health_stale_for_watermark(base_dir: &Path, detected_at_ms: u64) -> bool {
    let watermark = ui_health_opt_out_watermark_in(base_dir);
    watermark != 0 && detected_at_ms <= watermark
}

fn record_ui_health_opt_out_in(base_dir: &Path, now_ms: u64) -> u64 {
    UI_HEALTH_CONSENT_EPOCH.fetch_add(1, Ordering::AcqRel);
    let pending_max = super::max_pending_ui_health_detected_ms_in_root(base_dir);
    let watermark = ui_health_opt_out_watermark_in(base_dir)
        .max(now_ms)
        .max(pending_max);
    #[cfg(miri)]
    {
        let _ = base_dir;
        UI_HEALTH_OPT_OUT_WATERMARK_MIRI.fetch_max(watermark, Ordering::AcqRel);
    }
    #[cfg(not(miri))]
    {
        let mut map = opt_out_watermarks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map.entry(base_dir.to_path_buf()).or_insert(0);
        *entry = (*entry).max(watermark);
    }
    watermark
}

#[cfg(test)]
pub(crate) fn clear_in_memory_opt_out_watermark_in(base_dir: &Path) {
    #[cfg(miri)]
    {
        let _ = base_dir;
        UI_HEALTH_OPT_OUT_WATERMARK_MIRI.store(0, Ordering::Release);
    }
    #[cfg(not(miri))]
    {
        opt_out_watermarks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(base_dir);
    }
}

#[cfg(any(not(miri), test))]
fn parse_auto_upload_flag(bytes: &[u8]) -> Option<bool> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (_, rest) = text.split_once("\"auto_upload_enabled\"")?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

#[cfg(not(miri))]
fn write_auto_upload_config_in(base_dir: &Path, enabled: bool) -> std::io::Result<()> {
    let watermark = ui_health_opt_out_watermark_in(base_dir);
    let payload = match (enabled, watermark) {
        (true, 0) => "{\"auto_upload_enabled\":true}\n".to_owned(),
        (true, wm) => {
            format!("{{\"auto_upload_enabled\":true,\"ui_health_opt_out_at_ms\":{wm}}}\n")
        }
        (false, 0) => "{\"auto_upload_enabled\":false}\n".to_owned(),
        (false, wm) => {
            format!("{{\"auto_upload_enabled\":false,\"ui_health_opt_out_at_ms\":{wm}}}\n")
        }
    };
    crate::file::write(&base_dir.join(CONFIG_FILENAME), payload.as_bytes())
}

#[cfg(any(not(miri), test))]
pub(crate) fn load_auto_upload_enabled_in(base_dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(base_dir.join(CONFIG_FILENAME)) else {
        // Opt-out: enabled by default until the user explicitly turns it off.
        return true;
    };
    parse_auto_upload_flag(&bytes).unwrap_or(true)
}

/// Fail-closed consent check used exclusively for `ui_health_v1` reports.
///
/// - Missing `config.json` -> `true` (matches existing opt-out default).
/// - Existing `config.json` with valid RFC 8259 JSON object, unique keys, and
///   `"auto_upload_enabled": true` -> `true`.
/// - Existing `config.json` with `"auto_upload_enabled": false`, duplicate keys, missing
///   key, non-bool value, malformed numbers (e.g. leading zeros `01`), trailing commas,
///   trailing garbage, corrupt JSON, or unreadable file -> `false` (fail-closed).
#[cfg(any(not(miri), test))]
pub(crate) fn load_auto_upload_strict_in(base_dir: &Path) -> bool {
    let bytes = match std::fs::read(base_dir.join(CONFIG_FILENAME)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    let Some(fields) = super::json::parse_fields(&bytes) else {
        return false;
    };
    let mut seen_keys = HashSet::with_capacity(fields.len());
    let mut saw_flag = false;
    for (key, value) in fields {
        if !seen_keys.insert(key.clone()) {
            return false;
        }
        match key.as_str() {
            "auto_upload_enabled" => match value.as_bool() {
                Some(true) => saw_flag = true,
                _ => return false,
            },
            "ui_health_opt_out_at_ms" if value.as_u64().is_none() => {
                return false;
            }
            _ => {}
        }
    }
    saw_flag
}

/// Returns whether `ui_health_v1` reporting is permitted by user consent under `base_dir`.
///
/// Unlike [`is_auto_upload_enabled_in`] (which stays fail-open for legacy crash reports),
/// this fails closed whenever `config.json` exists and is unreadable, corrupt, or disables
/// auto-upload.
#[must_use]
pub(crate) fn is_ui_health_consent_allowed_in(base_dir: &Path) -> bool {
    #[cfg(miri)]
    {
        AUTO_UPLOAD_CACHE.is_enabled_in(base_dir)
    }
    #[cfg(not(miri))]
    {
        if let Some(override_enabled) = AUTO_UPLOAD_CACHE.memory_override_in(base_dir) {
            return override_enabled;
        }
        load_auto_upload_strict_in(base_dir)
    }
}

pub(crate) fn is_auto_upload_enabled_in(base_dir: &Path) -> bool {
    AUTO_UPLOAD_CACHE.is_enabled_in(base_dir)
}

fn purge_ui_health_on_opt_out(base_dir: &Path) {
    let _ = super::writer::drop_queued_ui_health(Some(base_dir));
    super::purge_pending_ui_health_in_root(base_dir);
}

#[cfg(test)]
pub(crate) fn try_set_auto_upload_enabled_at_in(
    base_dir: &Path,
    enabled: bool,
    now_ms: u64,
) -> std::io::Result<()> {
    if !enabled {
        let _ = record_ui_health_opt_out_in(base_dir, now_ms);
    }
    let res = AUTO_UPLOAD_CACHE.try_set_enabled_in(base_dir, enabled);
    if !enabled {
        purge_ui_health_on_opt_out(base_dir);
    }
    res
}

#[cfg(test)]
pub(crate) fn try_set_auto_upload_enabled_in(
    base_dir: &Path,
    enabled: bool,
) -> std::io::Result<()> {
    try_set_auto_upload_enabled_at_in(base_dir, enabled, super::platform::now_unix_ms())
}

#[cfg(test)]
pub(crate) fn set_auto_upload_enabled_in(base_dir: &Path, enabled: bool) {
    let _ = try_set_auto_upload_enabled_in(base_dir, enabled);
}

/// Enables or disables automatic diagnostics reporting/upload and atomically persists
/// the choice under [`super::default_diagnostics_root`], returning any filesystem error.
///
/// Defaults to `true` (opt-out) when `config.json` is absent. Disabling bumps the
/// `ui_health_v1` consent epoch, records an opt-out watermark, and immediately drops
/// queued and pending `ui_health_v1` reports so opt-out takes effect immediately.
///
/// # Errors
/// Returns an [`std::io::Error`] if creating the diagnostics directory or atomically
/// writing `config.json` fails.
pub fn try_set_auto_upload_enabled(enabled: bool) -> std::io::Result<()> {
    let root = super::default_diagnostics_root();
    if !enabled {
        let _ = record_ui_health_opt_out_in(&root, super::platform::now_unix_ms());
    }
    if cfg!(miri) || super::diagnostics_disabled() {
        AUTO_UPLOAD_CACHE.set_memory_only(&root, enabled);
        if !enabled {
            purge_ui_health_on_opt_out(&root);
        }
        return Ok(());
    }
    let res = AUTO_UPLOAD_CACHE.try_set_enabled_in(&root, enabled);
    if !enabled {
        purge_ui_health_on_opt_out(&root);
    }
    res
}

/// Enables or disables automatic diagnostics reporting/upload and persists the choice
/// under [`super::default_diagnostics_root`]. Defaults to `true` (opt-out).
///
/// Unlike [`try_set_auto_upload_enabled`], disk write errors fall back to an in-process
/// override rather than returning `Err`. Disabling bumps the `ui_health_v1` consent
/// epoch, records an opt-out watermark, and immediately drops queued and pending
/// `ui_health_v1` reports.
pub fn set_auto_upload_enabled(enabled: bool) {
    let root = super::default_diagnostics_root();
    if !enabled {
        let _ = record_ui_health_opt_out_in(&root, super::platform::now_unix_ms());
    }
    if cfg!(miri) || super::diagnostics_disabled() {
        AUTO_UPLOAD_CACHE.set_memory_only(&root, enabled);
        if !enabled {
            purge_ui_health_on_opt_out(&root);
        }
        return;
    }
    AUTO_UPLOAD_CACHE.set_enabled_in_best_effort(&root, enabled);
    if !enabled {
        purge_ui_health_on_opt_out(&root);
    }
}

/// Returns whether automatic diagnostics reporting/upload is enabled (defaults to `true`).
///
/// Revalidates `config.json` metadata so changes persisted by another plugin dylib in the
/// same host process take effect immediately without restarting the DAW.
#[must_use]
pub fn is_auto_upload_enabled() -> bool {
    is_auto_upload_enabled_in(&super::default_diagnostics_root())
}

/// Backwards-compatible alias for [`is_auto_upload_enabled`].
#[must_use]
pub fn auto_upload_enabled() -> bool {
    is_auto_upload_enabled()
}

/// Resolves the diagnostics upload endpoint, if configured and valid (`https://`).
#[must_use]
pub(crate) fn resolved_endpoint() -> Option<String> {
    #[cfg(not(miri))]
    if let Ok(override_url) = std::env::var("MOOSE_DIAGNOSTICS_ENDPOINT") {
        let trimmed = override_url.trim();
        if !trimmed.is_empty() {
            return is_valid_https_endpoint(trimmed).then(|| trimmed.to_owned());
        }
    }
    let compiled = option_env!("MOOSE_DEFAULT_DIAGNOSTICS_ENDPOINT")
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    is_valid_https_endpoint(compiled).then(|| compiled.to_owned())
}

/// Returns `true` when an effective diagnostics upload endpoint is configured and valid.
#[must_use]
pub(crate) fn endpoint_configured() -> bool {
    #[cfg(not(miri))]
    if let Ok(override_url) = std::env::var("MOOSE_DIAGNOSTICS_ENDPOINT") {
        let trimmed = override_url.trim();
        if !trimmed.is_empty() {
            return is_valid_https_endpoint(trimmed);
        }
    }
    option_env!("MOOSE_DEFAULT_DIAGNOSTICS_ENDPOINT")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(is_valid_https_endpoint)
}

/// Returns `true` when background network upload is permitted in the current process.
#[must_use]
pub(crate) fn auto_upload_allowed() -> bool {
    if cfg!(any(test, miri)) {
        return false;
    }
    if !super::report_allowed() || !background_network_allowed() {
        return false;
    }
    if cfg!(debug_assertions) && !env_is_truthy("MOOSE_DIAGNOSTICS_ALLOW_DEBUG_UPLOAD") {
        return false;
    }
    !env_is_truthy("MOOSE_DIAGNOSTICS_UPLOAD_DISABLE")
}

/// Whether this process may make background requests at all: not a test, CI job or validator.
#[must_use]
pub(crate) fn background_network_allowed() -> bool {
    if cfg!(any(test, miri))
        || super::platform::running_under_test_harness()
        || is_dev_tool_host(&super::platform::host_process_name())
    {
        return false;
    }
    // Never hit the network when running under test harnesses or custom temp dirs.
    for var in [
        "MOOSE_DIAGNOSTICS_DIR",
        "CI",
        "NEXTEST_RUN_ID",
        "CARGO_TARGET_TMPDIR",
    ] {
        if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
            return false;
        }
    }
    true
}

/// Reports produced inside plugin validators and test hosts are developer noise, not user
/// failures: they are neither persisted nor dispatched/uploaded, and any legacy files found on
/// disk are discarded.
#[must_use]
pub(crate) fn is_dev_tool_host(host_process: &str) -> bool {
    let name = host_process
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(host_process)
        .to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(
        stem,
        "clap-validator"
            | "pluginval"
            | "validator"
            | "validator64"
            | "vstvalidator"
            | "vst3-validator"
            | "auval"
            | "auvaltool"
            | "aax-validator"
            | "dsh"
    ) || stem.starts_with("cargo-moose")
        || stem.starts_with("minihost")
}

fn env_is_truthy(key: &str) -> bool {
    std::env::var(key).is_ok_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("0")
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
            && !trimmed.eq_ignore_ascii_case("off")
    })
}

/// Validates that `url` is a well-formed `https://host[/path]` endpoint with no whitespace or
/// control characters.
#[must_use]
pub(crate) fn is_valid_https_endpoint(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty()
        || url.len() > 512
        || url
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'"' || b == b'\'' || b == b'\\')
    {
        return false;
    }
    let host = rest.split('/').next().unwrap_or("");
    let host_only = host.split(':').next().unwrap_or("");
    !host_only.is_empty() && !host_only.contains('@') && host_only.contains('.')
}

/// Strips OS home-directory usernames and email-like tokens from diagnostic strings while
/// preserving crate-relative paths (e.g. `moose-core/src/...`) for debugging.
#[must_use]
pub(crate) fn redact_text(input: &str) -> String {
    let s = redact_home_paths(input);
    redact_emails(&s)
}

/// Stricter redaction for metadata fields carried on `ui_health_v1` reports (`host_name`,
/// `host_process`, `gpu_adapter`, `gpu_driver_version`): removes full URLs, filesystem
/// path tokens (including filenames), home-directory usernames, and emails while keeping
/// plain host/GPU names intact.
#[must_use]
pub(crate) fn redact_ui_health_metadata(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for part in input.split_inclusive(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
    }) {
        let split_at = part
            .rfind(|c: char| {
                !c.is_whitespace() && !matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
            })
            .map_or(0, |pos| {
                pos + part[pos..].chars().next().map_or(0, char::len_utf8)
            });
        let token = &part[..split_at];
        let trailing = &part[split_at..];
        if token.contains("://") {
            out.push_str("<url>");
        } else if token.contains('@') {
            out.push_str("<email>");
        } else if token.contains('/')
            || token.contains('\\')
            || match_home_prefix(token).is_some()
            || (token.len() >= 2
                && token.as_bytes()[0].is_ascii_alphabetic()
                && token.as_bytes()[1] == b':')
        {
            out.push_str("<path>");
        } else if looks_like_serial_key(token) {
            out.push_str("<redacted>");
        } else {
            out.push_str(token);
        }
        out.push_str(trailing);
    }
    redact_text(&out)
}

fn looks_like_serial_key(token: &str) -> bool {
    let mut segments = 0usize;
    let mut numeric_segments = 0usize;
    for seg in token.split('-') {
        if seg.is_empty() {
            return false;
        }
        segments += 1;
        if seg.bytes().any(|b| b.is_ascii_digit()) {
            numeric_segments += 1;
        }
    }
    segments >= 3 && numeric_segments >= 2
}

fn redact_home_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(prefix_len) = match_home_prefix(&input[i..]) {
            let prefix = &input[i..i + prefix_len];
            let sep = if prefix.contains('\\') { b'\\' } else { b'/' };
            out.push_str(prefix);
            i += prefix_len;
            let user_start = i;
            i = scan_home_user_end(bytes, user_start, sep);
            if i > user_start {
                out.push_str("<user>");
            }
            continue;
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Finds the end of the username segment following a home-directory prefix (`/Users/`,
/// `/home/`, `C:\Users\`, `C:/Users/`). When a path separator follows within the segment
/// (e.g. `C:\Users\John Smith\AppData\...` or `/Users/Jane Doe/Library/...`), internal
/// spaces are consumed up to that separator so multi-word usernames are fully redacted.
/// Otherwise (bare home path embedded in prose), scanning stops at whitespace/delimiters.
fn scan_home_user_end(bytes: &[u8], user_start: usize, sep: u8) -> usize {
    const MAX_SPACED_USER_LEN: usize = 64;

    let limit = bytes
        .len()
        .min(user_start.saturating_add(MAX_SPACED_USER_LEN));
    let mut scan = user_start;
    while scan < limit {
        let b = bytes[scan];
        if b == sep || b == b'/' || b == b'\\' {
            if scan > user_start && !bytes[scan - 1].is_ascii_whitespace() {
                return scan;
            }
            break;
        }
        if matches!(
            b,
            b'\n' | b'\r' | b'\t' | b':' | b'"' | b'\'' | b'(' | b')' | b';' | b',' | b'<' | b'>'
        ) {
            break;
        }
        scan += 1;
    }

    let mut i = user_start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/'
            || b == b'\\'
            || b.is_ascii_whitespace()
            || matches!(
                b,
                b':' | b'"' | b'\'' | b'(' | b')' | b';' | b',' | b'<' | b'>'
            )
        {
            break;
        }
        i += 1;
    }
    i
}

fn match_home_prefix(s: &str) -> Option<usize> {
    if s.starts_with("/Users/") {
        return Some("/Users/".len());
    }
    if s.starts_with("/home/") {
        return Some("/home/".len());
    }
    let b = s.as_bytes();
    if b.len() >= 9
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
        && b[3..8].eq_ignore_ascii_case(b"users")
        && (b[8] == b'\\' || b[8] == b'/')
    {
        return Some(9);
    }
    None
}

fn redact_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for part in input.split_inclusive(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
    }) {
        let split_at = part
            .rfind(|c: char| {
                !c.is_whitespace() && !matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
            })
            .map_or(0, |pos| {
                pos + part[pos..].chars().next().map_or(0, char::len_utf8)
            });
        let token = &part[..split_at];
        let trailing = &part[split_at..];
        if looks_like_email(token) {
            out.push_str("<email>");
        } else {
            out.push_str(token);
        }
        out.push_str(trailing);
    }
    out
}

fn looks_like_email(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'))
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

/// Returns a redacted copy of `report` safe to leave the local machine.
#[must_use]
pub(crate) fn redact_report(report: &DiagnosticsReport) -> DiagnosticsReport {
    let mut r = report.clone();
    r.host_name = redact_text(&r.host_name);
    r.host_process = redact_text(&r.host_process);
    r.gpu_adapter = redact_text(&r.gpu_adapter);
    r.gpu_driver_version = redact_text(&r.gpu_driver_version);
    for bc in &mut r.breadcrumbs {
        bc.detail = redact_text(&bc.detail);
    }
    if let Some(p) = &mut r.panic {
        p.location = redact_text(&p.location);
        p.message = redact_text(&p.message);
        p.backtrace = redact_text(&p.backtrace);
    }
    if let Some(nc) = &mut r.native_crash {
        nc.module_name = redact_text(&nc.module_name);
        nc.thread_name = redact_text(&nc.thread_name);
    }
    if let Some(uv) = &mut r.ui_never_visible {
        uv.backend = redact_text(&uv.backend);
        uv.reason = redact_text(&uv.reason);
    }
    if let Some(ge) = &mut r.gpu_error {
        ge.stage = redact_text(&ge.stage);
        ge.api_call = redact_text(&ge.api_call);
        ge.domain = redact_text(&ge.domain);
        ge.pipeline_id = redact_text(&ge.pipeline_id);
        ge.pixel_format = redact_text(&ge.pixel_format);
        ge.action = redact_text(&ge.action);
        ge.message = redact_text(&ge.message);
    }
    for frame in &mut r.hang_frames {
        *frame = redact_text(frame);
    }
    if let Some(uh) = &mut r.ui_health {
        *uh = uh.sanitized();
    }
    if r.kind == ReportKind::UiHealth {
        r.host_name = redact_ui_health_metadata(&r.host_name);
        r.host_process = redact_ui_health_metadata(&r.host_process);
        r.gpu_backend = super::sanitize_ui_health_backend(&r.gpu_backend);
        r.gpu_adapter = redact_ui_health_metadata(&r.gpu_adapter);
        r.gpu_driver_version = redact_ui_health_metadata(&r.gpu_driver_version);
        r.swapchain_mode = super::sanitize_ui_health_mode(&r.swapchain_mode);
        r.pacer_mode = super::sanitize_ui_health_mode(&r.pacer_mode);
        r.last_milestone = super::sanitize_ui_health_stage(&r.last_milestone);
        r.panic = None;
        r.native_crash = None;
        r.gpu_error = None;
        r.ui_never_visible = None;
        r.hang_frames.clear();
        r.recent_frame_ms.clear();
        r.recovered_after_ms = None;
        r.breadcrumbs = super::project_ui_health_breadcrumbs(r.breadcrumbs);
    }
    r
}

/// Builds the `schema: 2` envelope accepted by `/api/support/mui`:
/// `{"schema":2,"report_id":"<sha256(report_json)>","report_json":"<json>"}`.
///
/// Returns `None` if the redacted report exceeds [`MAX_REPORT_JSON_BYTES`] even after trimming
/// the panic backtrace.
#[must_use]
pub(crate) fn build_v2_envelope(report: &DiagnosticsReport) -> Option<(String, String)> {
    let mut redacted = redact_report(report);
    let mut report_json = redacted.to_json();
    if report_json.len() > MAX_REPORT_JSON_BYTES {
        if let Some(p) = &mut redacted.panic {
            let mut end = p.backtrace.len().min(4096);
            while end > 0 && !p.backtrace.is_char_boundary(end) {
                end -= 1;
            }
            p.backtrace.truncate(end);
        }
        report_json = redacted.to_json();
    }
    if report_json.len() > MAX_REPORT_JSON_BYTES {
        return None;
    }
    let report_id = sha256_hex(report_json.as_bytes());
    let mut envelope = String::with_capacity(report_json.len() + 128);
    envelope.push_str(r#"{"schema":2,"report_id":""#);
    envelope.push_str(&report_id);
    envelope.push_str(r#"","report_json":"#);
    push_json_escaped(&mut envelope, &report_json);
    envelope.push('}');
    Some((report_id, envelope))
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase 64-char hex.
#[must_use]
#[expect(
    clippy::many_single_char_names,
    reason = "FIPS 180-4 SHA-256 specification working variables (a..g, h, w)"
)]
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.chunks_exact(64) {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let o = i * 4;
            *slot = u32::from_be_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

/// Posts a JSON body to an `https://` endpoint, returning `true` only on HTTP 2xx.
#[must_use]
pub(crate) fn post_json(url: &str, body: &[u8]) -> bool {
    if !is_valid_https_endpoint(url) || body.len() > 140 * 1024 {
        return false;
    }
    request("POST", url, body, MAX_REPORT_JSON_BYTES)
        .is_some_and(|(status, _)| (200..300).contains(&status))
}

/// Fetches an `https://` URL without following redirects: the HTTP status and a body of at most
/// `max_bytes`. `None` when the server could not be reached or sent more.
#[must_use]
pub(crate) fn get(url: &str, max_bytes: usize) -> Option<(u16, Vec<u8>)> {
    is_valid_https_endpoint(url)
        .then(|| request("GET", url, &[], max_bytes))
        .flatten()
}

/// `/usr/bin/curl` first (never a PATH-hijacked binary on FHS systems); NixOS, Guix and
/// other non-FHS distros only have curl on PATH.
#[cfg(all(unix, not(miri)))]
fn curl_program() -> &'static str {
    if std::path::Path::new("/usr/bin/curl").is_file() {
        "/usr/bin/curl"
    } else {
        "curl"
    }
}

/// Streams an `https://` URL into the file `to`: `Ok` only for a 200 of at most `max_bytes`.
/// Redirects are not followed.
pub(crate) fn download(url: &str, to: &std::path::Path, max_bytes: u64) -> std::io::Result<()> {
    if is_valid_https_endpoint(url) && fetch_file(url, to, max_bytes) == Some(200) {
        return Ok(());
    }
    let _ = std::fs::remove_file(to);
    Err(std::io::Error::other("the download did not complete"))
}

#[cfg(all(unix, not(miri)))]
fn fetch_file(url: &str, to: &std::path::Path, max_bytes: u64) -> Option<u16> {
    use std::process::{Command, Stdio};
    let output = Command::new(curl_program())
        .args(["-q", "--proto", "=https", "--tlsv1.2", "-sS"])
        .args(["--connect-timeout", "10", "--max-time", "1800"])
        // A stalled connection ends after a minute instead of holding the thread.
        .args(["--speed-limit", "1000", "--speed-time", "60"])
        .args(["--max-filesize", &max_bytes.to_string()])
        .args(["-w", "%{http_code}", "-o"])
        .arg(to)
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    // Older curl can't stop an answer that hides its length, so check what arrived too.
    let fits = std::fs::metadata(to).is_ok_and(|file| file.len() <= max_bytes);
    (output.status.success() && fits)
        .then(|| std::str::from_utf8(&output.stdout).ok()?.parse().ok())
        .flatten()
}

#[cfg(target_os = "windows")]
fn fetch_file(url: &str, to: &std::path::Path, max_bytes: u64) -> Option<u16> {
    let mut file = std::fs::File::create(to).ok()?;
    let status = request_into("GET", url, &[], max_bytes, 60_000, &mut file)?;
    file.sync_all().ok()?;
    Some(status)
}

#[cfg(any(miri, not(any(target_os = "windows", unix))))]
fn fetch_file(_url: &str, _to: &std::path::Path, _max_bytes: u64) -> Option<u16> {
    None
}

#[cfg(target_os = "windows")]
fn request(verb: &str, url: &str, body: &[u8], max_bytes: usize) -> Option<(u16, Vec<u8>)> {
    let mut out = Vec::new();
    let status = request_into(verb, url, body, max_bytes as u64, 8_000, &mut out)?;
    Some((status, out))
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn request_into(
    verb: &str,
    url: &str,
    body: &[u8],
    max_bytes: u64,
    receive_ms: i32,
    sink: &mut dyn std::io::Write,
) -> Option<u16> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE,
        WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts,
    };

    let (host, port, path) = split_https_url(url)?;
    let ua = wide("moose-diagnostics/1");
    let host_w = wide(host);
    let verb_w = wide(verb);
    let path_w = wide(path);
    let headers_w = wide("Content-Type: application/json\r\n");

    // SAFETY: WinHTTP handles are checked for null and closed in reverse creation order.
    unsafe {
        let session = WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        );
        if session.is_null() {
            return None;
        }
        let _ = WinHttpSetTimeouts(session, 3_000, 3_000, 5_000, receive_ms);
        let connect = WinHttpConnect(session, host_w.as_ptr(), port, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return None;
        }
        let request = WinHttpOpenRequest(
            connect,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return None;
        }
        let mut disabled = WINHTTP_DISABLE_REDIRECTS;
        let _ = WinHttpSetOption(
            request,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&raw mut disabled).cast(),
            u32::try_from(core::mem::size_of::<u32>()).unwrap_or(4),
        );
        let body_len = u32::try_from(body.len()).unwrap_or(0);
        let hdr_len = u32::try_from(headers_w.len().saturating_sub(1)).unwrap_or(0);
        let sent = WinHttpSendRequest(
            request,
            headers_w.as_ptr(),
            hdr_len,
            body.as_ptr() as *mut core::ffi::c_void,
            body_len,
            body_len,
            0,
        ) != 0;
        let answer = if sent && WinHttpReceiveResponse(request, null_mut()) != 0 {
            let mut status: u32 = 0;
            let mut status_len = u32::try_from(core::mem::size_of::<u32>()).unwrap_or(4);
            let has_status = WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &raw mut status_len,
                null_mut(),
            ) != 0;
            let mut total: u64 = 0;
            let mut chunk = [0u8; 16 * 1024];
            let complete = loop {
                let mut read: u32 = 0;
                let ok = WinHttpReadData(
                    request,
                    chunk.as_mut_ptr().cast(),
                    u32::try_from(chunk.len()).unwrap_or(0),
                    &raw mut read,
                ) != 0;
                total += u64::from(read);
                if !ok || total > max_bytes {
                    break false;
                }
                if read == 0 {
                    break true;
                }
                if sink.write_all(&chunk[..read as usize]).is_err() {
                    break false;
                }
            };
            // A report was delivered once its status arrived, whatever became of the body.
            (has_status && (complete || verb == "POST"))
                .then(|| u16::try_from(status).ok())
                .flatten()
        } else {
            None
        };
        let _ = WinHttpCloseHandle(request);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
        answer
    }
}

#[cfg(target_os = "windows")]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn split_https_url(url: &str) -> Option<(&str, u16, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 443u16),
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port, path))
}

#[cfg(all(unix, not(miri)))]
fn request(verb: &str, url: &str, body: &[u8], max_bytes: usize) -> Option<(u16, Vec<u8>)> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let mut command = Command::new(curl_program());
    // `-q`: a user's ~/.curlrc must not change the request.
    command.args([
        "-q",
        "--proto",
        "=https",
        "--tlsv1.2",
        "--connect-timeout",
        "3",
    ]);
    command.args(["--max-time", "8", "-sS", "-X", verb]);
    // The status follows the body on stdout, as three digits.
    command.args(["-w", "%{http_code}"]);
    if !body.is_empty() {
        command.args([
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ]);
    }
    let mut child = command
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(body).is_ok());
    let limit = max_bytes + 3;
    let mut out = Vec::new();
    let read = child
        .stdout
        .take()
        .is_some_and(|stdout| stdout.take(limit as u64 + 1).read_to_end(&mut out).is_ok());
    if !sent || !read || out.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !child.wait().ok()?.success() {
        return None;
    }
    let digits = out.split_off(out.len().checked_sub(3)?);
    let status = std::str::from_utf8(&digits).ok()?.parse().ok()?;
    Some((status, out))
}

#[cfg(test)]
mod dev_tool_tests {
    #[test]
    fn validators_are_dev_tools_and_daws_are_not() {
        for host in [
            "clap-validator",
            "/usr/bin/pluginval",
            "C:\\x\\VSTValidator.exe",
            "vst3-validator",
            "minihost",
            "minihost-cli",
            "minihost_cpp.exe",
            "minihost_vst3",
            "validator64",
            "auvaltool",
        ] {
            assert!(super::is_dev_tool_host(host), "{host}");
        }
        for host in [
            "reaper",
            "Bitwig Studio",
            "Studio Pro.exe",
            "FL64.exe",
            "Logic Pro X",
        ] {
            assert!(!super::is_dev_tool_host(host), "{host}");
        }
    }
}

#[cfg(all(test, not(miri)))]
mod pref_cache_tests {
    use super::{AutoUploadPrefCache, CONFIG_FILENAME, ConfigFileStamp};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let dir = std::env::temp_dir().join(format!(
                "moose-pref-cache-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn toctou_mismatched_stamp_invalidates_instead_of_poisoning_cache() {
        let tmp = TempDir::new("toctou");
        let cfg_path = tmp.0.join(CONFIG_FILENAME);
        let cache = AutoUploadPrefCache::new();

        // Prime cache with `true` from disk (`len = 29`).
        cache
            .try_set_enabled_in(&tmp.0, true)
            .expect("write initial true");
        assert!(
            cache
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "try_set_enabled_in must invalidate cache to avoid stamping a racing peer write"
        );
        assert!(cache.is_enabled_in(&tmp.0));
        let before_stamp = ConfigFileStamp::for_path(&cfg_path);
        assert!(before_stamp.is_some());

        // Simulate a peer dylib atomically rewriting `config.json` to `false` (`len = 30`)
        // in between our `stat` (`before_stamp`) and post-read `stat` (`after_stamp`).
        super::write_auto_upload_config_in(&tmp.0, false).expect("peer write false");
        let after_stamp = ConfigFileStamp::for_path(&cfg_path);
        assert_ne!(before_stamp, after_stamp);

        // Stale read `true` observed `before_stamp != after_stamp`: must invalidate (`None`),
        // NOT pair `true` with `after_stamp`.
        cache.store_loaded_if_unmodified(&tmp.0, before_stamp.as_ref(), after_stamp, true);
        assert!(
            cache
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "mismatched pre/post stamp must invalidate cache rather than poisoning it"
        );

        // The next query re-reads cleanly and observes the peer's `false`.
        assert!(!cache.is_enabled_in(&tmp.0));
    }
}

#[cfg(any(miri, not(any(target_os = "windows", unix))))]
fn request(_verb: &str, _url: &str, _body: &[u8], _max_bytes: usize) -> Option<(u16, Vec<u8>)> {
    None
}
