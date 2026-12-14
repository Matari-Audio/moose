//! Framework-level crash, startup-failure, panic, and freeze-kill diagnostics.
//!
//! Covers all four plugin failure modes without interfering with the host DAW or
//! touching real-time audio threads:
//!
//! 1. **Lifecycle breadcrumb trail & unclean-exit freeze sentinel** (`active-<pid>-<inst>.json`):
//!    updated only on cold lifecycle transitions (`plugin_create`, `editor_open_enter`,
//!    `window_create_enter`, `window_create_ok`, `gpu_probe_enter`, `gpu_device_ok`,
//!    `swapchain_attach_enter`, `swapchain_attach_ok`, `first_frame_present_ok`,
//!    `editor_close_ok`, `plugin_destroy_ok`). Cleared on clean `editor_close_ok` and
//!    `plugin_destroy_ok`. If the host freezes and is force-killed (`TerminateProcess` /
//!    `SIGKILL`), the stale sentinel is promoted on the next plugin load into an immutable
//!    `freeze-or-crash-*.json` pending report.
//! 2. **Rust panic capture at FFI boundaries**: `catch_unwind` boundaries record the panic
//!    message, `file:line`, thread name, action, backtrace, and breadcrumbs into an immutable
//!    `panic-*.json` pending report that survives clean host exit.
//! 3. **Scoped Windows VEH capture**: installs a module-scoped Vectored Exception Handler
//!    that verifies `GetModuleHandleExW(FROM_ADDRESS)` matches this plugin DLL before
//!    recording the NTSTATUS code and exact RVA (`fault_address - module_base`) via
//!    zero-allocation Win32 `CreateFileW`/`WriteFile`, and always returns
//!    `EXCEPTION_CONTINUE_SEARCH`.
//! 4. **Transport-agnostic pending report pickup & uploader hook**: plugins call
//!    [`take_pending_crash_reports`] (or register a callback with [`install_report_handler`])
//!    to upload pending reports to any support backend and atomically archive them via
//!    [`PendingCrashReport::mark_submitted`].
//!
//! **Real-time contract:** No function in this module may be called on an audio thread.
//! Audio-thread panics are captured lock-free by [`crate::wrapper::PanicLatch`] and forwarded
//! here only when [`crate::wrapper::PanicLatch::report_with`] runs on a host thread.

mod json;
mod platform;
#[cfg(test)]
mod tests;
pub mod veh;

#[cfg(not(miri))]
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::info::{HostFormat, HostIdentity, PluginInfo};

pub use platform::default_diagnostics_root;

/// Schema version of serialized [`DiagnosticsReport`] documents.
pub const SCHEMA_VERSION: u32 = 1;
/// Maximum number of structured breadcrumbs retained in a session ring buffer.
pub const MAX_BREADCRUMBS: usize = 32;
/// Maximum number of pending crash reports kept on disk per plugin.
pub const MAX_PENDING_REPORTS: usize = 10;
/// Maximum number of archived submitted reports kept under `submitted/` per plugin.
pub const MAX_SUBMITTED_REPORTS: usize = 10;

const MAX_BACKTRACE_CHARS: usize = 16_384;
const MAX_DETAIL_CHARS: usize = 256;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_REPORT_SEQ: AtomicU64 = AtomicU64::new(1);
static BUILD_GIT_SHA: OnceLock<String> = OnceLock::new();

type ReportHandler = Arc<dyn Fn(PendingCrashReport) + Send + Sync + 'static>;
static REPORT_HANDLER: Mutex<Option<ReportHandler>> = Mutex::new(None);
static PROCESS_ACTIVE_SESSION: Mutex<Weak<SessionInner>> = Mutex::new(Weak::new());

thread_local! {
    static THREAD_ACTIVE_SESSION: RefCell<Option<SessionHandle>> = const { RefCell::new(None) };
}

/// Registers the plugin build's git SHA once per process so all reports include it.
pub fn set_build_git_sha(sha: &str) {
    let trimmed = sha.trim();
    if !trimmed.is_empty() {
        let _ = BUILD_GIT_SHA.set(trimmed.to_owned());
    }
}

fn current_git_sha(explicit: &str) -> String {
    if !explicit.trim().is_empty() {
        return explicit.trim().to_owned();
    }
    if let Some(sha) = BUILD_GIT_SHA.get() {
        return sha.clone();
    }
    #[cfg(not(miri))]
    if let Ok(env_sha) = std::env::var("MOOSE_PLUGIN_GIT_SHA")
        && !env_sha.trim().is_empty()
    {
        return env_sha.trim().to_owned();
    }
    String::new()
}

/// Cold lifecycle milestones tracked in the active sentinel and breadcrumb ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Milestone {
    PluginCreate,
    EditorOpenEnter,
    WindowCreateEnter,
    WindowCreateOk,
    GpuProbeEnter,
    GpuDeviceOk,
    SwapchainAttachEnter,
    SwapchainAttachOk,
    FirstFramePresentOk,
    EditorCloseOk,
    PluginDestroyOk,
}

impl Milestone {
    /// Stable wire name for this milestone.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PluginCreate => "plugin_create",
            Self::EditorOpenEnter => "editor_open_enter",
            Self::WindowCreateEnter => "window_create_enter",
            Self::WindowCreateOk => "window_create_ok",
            Self::GpuProbeEnter => "gpu_probe_enter",
            Self::GpuDeviceOk => "gpu_device_ok",
            Self::SwapchainAttachEnter => "swapchain_attach_enter",
            Self::SwapchainAttachOk => "swapchain_attach_ok",
            Self::FirstFramePresentOk => "first_frame_present_ok",
            Self::EditorCloseOk => "editor_close_ok",
            Self::PluginDestroyOk => "plugin_destroy_ok",
        }
    }
}

/// Failure category carried by a [`DiagnosticsReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReportKind {
    /// Active session sentinel left behind by a dead PID (DAW freeze + Force End or hard crash).
    FreezeOrCrash,
    /// Rust panic caught at an FFI or editor boundary.
    Panic,
    /// Native OS exception captured inside this plugin DLL (Windows VEH).
    NativeCrash,
}

impl ReportKind {
    /// Stable wire name for this report kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FreezeOrCrash => "freeze_or_crash",
            Self::Panic => "panic",
            Self::NativeCrash => "native_crash",
        }
    }

    pub(crate) fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "freeze_or_crash" => Some(Self::FreezeOrCrash),
            "panic" => Some(Self::Panic),
            "native_crash" => Some(Self::NativeCrash),
            _ => None,
        }
    }
}

/// One timestamped lifecycle transition recorded in a session's bounded ring buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Breadcrumb {
    pub ts_ms: u64,
    pub milestone: String,
    pub detail: String,
}

/// Structured details for a Rust panic caught at a plugin or editor boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanicDetail {
    pub action: String,
    pub thread: String,
    pub location: String,
    pub message: String,
    pub backtrace: String,
}

/// Structured details for a native crash captured by the scoped Windows VEH.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeCrashDetail {
    pub exception_code: u32,
    pub exception_name: String,
    /// Relative Virtual Address (`fault_address - module_base`) for `.pdb` symbolization.
    pub rva: u64,
    pub module_base: u64,
    pub fault_address: u64,
    pub module_name: String,
}

/// Self-contained, transport-agnostic diagnostic record for a crash, panic, or freeze-kill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticsReport {
    pub schema_version: u32,
    pub kind: ReportKind,
    pub report_id: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_version: String,
    pub git_sha: String,
    pub format: String,
    pub host_name: String,
    pub host_process: String,
    pub pid: u32,
    pub instance_id: u64,
    pub os: String,
    pub os_version: String,
    pub cpu_arch: String,
    pub gpu_backend: String,
    pub gpu_adapter: String,
    pub gpu_driver_version: String,
    pub started_at_ms: u64,
    pub detected_at_ms: u64,
    pub last_milestone: String,
    pub last_milestone_at_ms: u64,
    pub elapsed_since_milestone_ms: u64,
    pub breadcrumbs: Vec<Breadcrumb>,
    pub panic: Option<PanicDetail>,
    pub native_crash: Option<NativeCrashDetail>,
}

/// Alias for [`DiagnosticsReport`] for callers using bundle terminology.
pub type CrashBundle = DiagnosticsReport;

impl DiagnosticsReport {
    /// Serializes this report to compact JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        json::serialize_report(self)
    }

    /// Parses a [`DiagnosticsReport`] from JSON bytes.
    #[must_use]
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        json::parse_report(bytes)
    }
}

/// A persisted crash or freeze report waiting for a plugin's uploader to deliver it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCrashReport {
    pub report: DiagnosticsReport,
    path: PathBuf,
}

impl PendingCrashReport {
    /// On-disk path of this pending report file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Compact JSON payload ready for HTTP upload or local export.
    #[must_use]
    pub fn to_json(&self) -> String {
        self.report.to_json()
    }

    /// Atomically moves this pending report into `submitted/` once uploaded and prunes
    /// older submitted archives to [`MAX_SUBMITTED_REPORTS`].
    ///
    /// # Errors
    /// Returns an I/O error if creating `submitted/` or renaming the report fails.
    pub fn mark_submitted(self) -> std::io::Result<PathBuf> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| std::io::Error::other("pending report has no parent directory"))?;
        let file_name = self
            .path
            .file_name()
            .ok_or_else(|| std::io::Error::other("pending report has no file name"))?;
        let submitted_dir = parent.join("submitted");
        fs::create_dir_all(&submitted_dir)?;
        let dst = submitted_dir.join(file_name);
        fs::rename(&self.path, &dst)?;
        prune_json_files(&submitted_dir, MAX_SUBMITTED_REPORTS, None);
        Ok(dst)
    }

    /// Removes this pending report from disk without submitting it.
    ///
    /// # Errors
    /// Returns an I/O error if removing the file fails (ignoring `NotFound`).
    pub fn discard(self) -> std::io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Identity metadata describing one instantiated plugin session.
#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_version: String,
    pub git_sha: String,
    pub format: HostFormat,
    pub host_name: String,
}

impl SessionInfo {
    /// Builds [`SessionInfo`] from a plugin's static [`PluginInfo`] and wrapper [`HostIdentity`].
    #[must_use]
    pub fn from_plugin_info(info: &PluginInfo, host: &HostIdentity) -> Self {
        let raw_id = if !info.bundle_id.is_empty() {
            info.bundle_id
        } else if !info.clap_id.is_empty() {
            info.clap_id
        } else {
            info.name
        };
        Self {
            plugin_id: platform::sanitize_plugin_id(raw_id),
            plugin_name: info.name.to_owned(),
            plugin_version: info.version.to_owned(),
            git_sha: current_git_sha(""),
            format: host.format,
            host_name: host.name.as_deref().unwrap_or("").to_owned(),
        }
    }
}

const fn format_label(format: HostFormat) -> &'static str {
    match format {
        HostFormat::Clap => "CLAP",
        HostFormat::Vst3 => "VST3",
        HostFormat::Au => "AU",
        HostFormat::Aax => "AAX",
        HostFormat::Lv2 => "LV2",
        HostFormat::Standalone => "Standalone",
    }
}

struct SessionState {
    report: DiagnosticsReport,
    breadcrumbs: VecDeque<Breadcrumb>,
    sentinel_armed: bool,
}

struct SessionInner {
    dir: PathBuf,
    sentinel_path: PathBuf,
    veh_crash_path: PathBuf,
    enabled: bool,
    state: Mutex<SessionState>,
}

/// Cloneable handle to a live diagnostics session (stored by editors to record milestones
/// even when rendering on a dedicated UI thread).
#[derive(Clone)]
pub struct SessionHandle(Arc<SessionInner>);

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("sentinel_path", &self.0.sentinel_path)
            .field("enabled", &self.0.enabled)
            .finish()
    }
}

impl SessionHandle {
    /// Records a cold lifecycle milestone, appending to the bounded breadcrumb ring and
    /// atomically flushing the active session sentinel.
    pub fn record_milestone(&self, milestone: Milestone, detail: &str) {
        self.0.record_milestone(milestone, detail);
    }

    /// Updates the session's active GPU backend, adapter, and driver metadata.
    pub fn record_gpu_info(&self, backend: &str, adapter: &str, driver_version: &str) {
        self.0.record_gpu_info(backend, adapter, driver_version);
    }

    /// Records `editor_close_ok` and clears the active freeze sentinel (clean editor close).
    pub fn record_editor_close_ok(&self) {
        self.0.record_editor_close_ok();
    }

    /// Records a caught Rust panic as an immutable `panic-*.json` pending report.
    pub fn record_panic(&self, action: &str, location: &str, message: &str, backtrace: &str) {
        self.0.record_panic(action, location, message, backtrace);
    }

    /// Returns a snapshot of the session's current [`DiagnosticsReport`] state.
    #[must_use]
    pub fn snapshot(&self) -> DiagnosticsReport {
        self.0.snapshot()
    }
}

impl SessionInner {
    fn record_milestone(&self, milestone: Milestone, detail: &str) {
        let ts_ms = platform::now_unix_ms();
        let detail = truncate_str(detail, MAX_DETAIL_CHARS);
        let (serialized, veh_meta) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms,
                milestone: milestone.as_str().to_owned(),
                detail,
            });
            milestone.as_str().clone_into(&mut st.report.last_milestone);
            st.report.last_milestone_at_ms = ts_ms;
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            st.sentinel_armed = true;
            let body = if self.enabled {
                Some(json::serialize_report(&st.report))
            } else {
                None
            };
            (body, st.report.clone())
        };

        if let Some(body) = serialized {
            let _ = write_atomic(&self.dir, &self.sentinel_path, body.as_bytes());
            self.publish_veh(&veh_meta);
        }
    }

    fn record_gpu_info(&self, backend: &str, adapter: &str, driver_version: &str) {
        let (serialized, veh_meta) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.report.gpu_backend = truncate_str(backend, 64);
            st.report.gpu_adapter = truncate_str(adapter, 128);
            st.report.gpu_driver_version = truncate_str(driver_version, 96);
            let body = if self.enabled && st.sentinel_armed {
                Some(json::serialize_report(&st.report))
            } else {
                None
            };
            (body, st.report.clone())
        };
        if let Some(body) = serialized {
            let _ = write_atomic(&self.dir, &self.sentinel_path, body.as_bytes());
        }
        if self.enabled {
            self.publish_veh(&veh_meta);
        }
    }

    fn record_editor_close_ok(&self) {
        let ts_ms = platform::now_unix_ms();
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms,
                milestone: Milestone::EditorCloseOk.as_str().to_owned(),
                detail: String::new(),
            });
            Milestone::EditorCloseOk
                .as_str()
                .clone_into(&mut st.report.last_milestone);
            st.report.last_milestone_at_ms = ts_ms;
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            st.sentinel_armed = false;
        }
        if self.enabled {
            let _ = fs::remove_file(&self.sentinel_path);
        }
    }

    fn record_panic(&self, action: &str, location: &str, message: &str, backtrace: &str) {
        if !self.enabled {
            return;
        }
        let now_ms = platform::now_unix_ms();
        let seq = NEXT_REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let report = {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut r = st.report.clone();
            r.kind = ReportKind::Panic;
            r.report_id = format!("panic-{now_ms}-{}-{}-{seq}", r.pid, r.instance_id);
            r.detected_at_ms = now_ms;
            r.elapsed_since_milestone_ms = now_ms.saturating_sub(r.last_milestone_at_ms);
            r.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            r.panic = Some(PanicDetail {
                action: truncate_str(action, 128),
                thread: truncate_str(&thread_name, 128),
                location: truncate_str(location, 256),
                message: truncate_str(message, 1024),
                backtrace: truncate_str(backtrace, MAX_BACKTRACE_CHARS),
            });
            r
        };
        let filename = format!("{}.json", report.report_id);
        let dst = self.dir.join(filename);
        let body = json::serialize_report(&report);
        if write_atomic(&self.dir, &dst, body.as_bytes()).is_ok() {
            prune_pending_reports(&self.dir);
        }
    }

    fn clear_on_destroy(&self) {
        let ts_ms = platform::now_unix_ms();
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms,
                milestone: Milestone::PluginDestroyOk.as_str().to_owned(),
                detail: String::new(),
            });
            Milestone::PluginDestroyOk
                .as_str()
                .clone_into(&mut st.report.last_milestone);
            st.report.last_milestone_at_ms = ts_ms;
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            st.sentinel_armed = false;
        }
        if self.enabled {
            let _ = fs::remove_file(&self.sentinel_path);
        }
    }

    fn snapshot(&self) -> DiagnosticsReport {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.report.clone()
    }

    fn publish_veh(&self, report: &DiagnosticsReport) {
        let meta = veh::VehMetadataSnapshot {
            plugin_id: &report.plugin_id,
            plugin_name: &report.plugin_name,
            plugin_version: &report.plugin_version,
            git_sha: &report.git_sha,
            format: &report.format,
            host_name: &report.host_name,
            host_process: &report.host_process,
            pid: report.pid,
            instance_id: report.instance_id,
            os: &report.os,
            os_version: &report.os_version,
            cpu_arch: &report.cpu_arch,
            gpu_backend: &report.gpu_backend,
            gpu_adapter: &report.gpu_adapter,
            gpu_driver_version: &report.gpu_driver_version,
            last_milestone: &report.last_milestone,
            last_milestone_at_ms: report.last_milestone_at_ms,
            started_at_ms: report.started_at_ms,
            module_name: "",
        };
        veh::publish_veh_snapshot(&self.veh_crash_path, &meta);
    }
}

/// RAII guard owning one plugin instance's active freeze sentinel and VEH registration.
///
/// Dropping this guard records `plugin_destroy_ok` and removes `active-<pid>-<inst>.json`.
/// If the host process freezes and is force-killed before drop, the active sentinel stays
/// on disk and is promoted to a [`PendingCrashReport`] on the next startup.
pub struct SessionGuard {
    inner: Arc<SessionInner>,
}

impl std::fmt::Debug for SessionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionGuard")
            .field("sentinel_path", &self.inner.sentinel_path)
            .field("enabled", &self.inner.enabled)
            .finish()
    }
}

impl SessionGuard {
    /// Starts a diagnostics session under [`default_diagnostics_root`].
    ///
    /// Disk persistence is skipped if `MOOSE_DIAGNOSTICS_DISABLE` is set to a truthy value
    /// or under Miri.
    #[must_use]
    pub fn begin(info: SessionInfo) -> Self {
        let enabled = !diagnostics_disabled();
        Self::begin_with_mode(&default_diagnostics_root(), info, enabled)
    }

    /// Starts a diagnostics session rooted at `base_dir` (for deterministic tests or custom paths).
    #[must_use]
    pub fn begin_in(base_dir: &Path, info: SessionInfo) -> Self {
        Self::begin_with_mode(base_dir, info, true)
    }

    fn begin_with_mode(base_dir: &Path, info: SessionInfo, enabled: bool) -> Self {
        let pid = platform::current_pid();
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let now_ms = platform::now_unix_ms();
        let plugin_id = platform::sanitize_plugin_id(&info.plugin_id);
        let dir = base_dir.join(&plugin_id);
        let sentinel_path = dir.join(format!("active-{pid}-{instance_id}.json"));
        let veh_crash_path = dir.join(format!("native-crash-{now_ms}-{pid}-{instance_id}.json"));

        let initial_crumb = Breadcrumb {
            ts_ms: now_ms,
            milestone: Milestone::PluginCreate.as_str().to_owned(),
            detail: String::new(),
        };
        let mut breadcrumbs = VecDeque::with_capacity(MAX_BREADCRUMBS);
        breadcrumbs.push_back(initial_crumb.clone());

        let report = DiagnosticsReport {
            schema_version: SCHEMA_VERSION,
            kind: ReportKind::FreezeOrCrash,
            report_id: format!("active-{pid}-{instance_id}"),
            plugin_id,
            plugin_name: info.plugin_name,
            plugin_version: info.plugin_version,
            git_sha: current_git_sha(&info.git_sha),
            format: format_label(info.format).to_owned(),
            host_name: info.host_name,
            host_process: platform::host_process_name(),
            pid,
            instance_id,
            os: std::env::consts::OS.to_owned(),
            os_version: platform::os_version_string(),
            cpu_arch: std::env::consts::ARCH.to_owned(),
            gpu_backend: String::new(),
            gpu_adapter: String::new(),
            gpu_driver_version: String::new(),
            started_at_ms: now_ms,
            detected_at_ms: 0,
            last_milestone: Milestone::PluginCreate.as_str().to_owned(),
            last_milestone_at_ms: now_ms,
            elapsed_since_milestone_ms: 0,
            breadcrumbs: vec![initial_crumb],
            panic: None,
            native_crash: None,
        };

        let inner = Arc::new(SessionInner {
            dir,
            sentinel_path,
            veh_crash_path,
            enabled,
            state: Mutex::new(SessionState {
                report: report.clone(),
                breadcrumbs,
                sentinel_armed: enabled,
            }),
        });

        if enabled {
            let body = json::serialize_report(&report);
            let _ = write_atomic(&inner.dir, &inner.sentinel_path, body.as_bytes());
            veh::acquire_veh();
            inner.publish_veh(&report);
        }

        *PROCESS_ACTIVE_SESSION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&inner);

        Self { inner }
    }

    /// Returns a cloneable [`SessionHandle`] referring to this session.
    #[must_use]
    pub fn handle(&self) -> SessionHandle {
        SessionHandle(Arc::clone(&self.inner))
    }

    /// Records a cold lifecycle milestone on this session.
    pub fn milestone(&self, milestone: Milestone, detail: &str) {
        self.inner.record_milestone(milestone, detail);
    }

    /// Updates GPU backend, adapter, and driver version on this session.
    pub fn set_gpu_info(&self, backend: &str, adapter: &str, driver_version: &str) {
        self.inner.record_gpu_info(backend, adapter, driver_version);
    }

    /// Records `editor_close_ok` and clears the active freeze sentinel.
    pub fn record_editor_close_ok(&self) {
        self.inner.record_editor_close_ok();
    }

    /// Records a caught Rust panic for this session.
    pub fn record_panic(&self, action: &str, location: &str, message: &str, backtrace: &str) {
        self.inner
            .record_panic(action, location, message, backtrace);
    }

    /// Returns the on-disk path of this session's active sentinel file.
    #[must_use]
    pub fn sentinel_path(&self) -> &Path {
        &self.inner.sentinel_path
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.inner.clear_on_destroy();
        if self.inner.enabled {
            veh::release_veh();
        }
    }
}

/// Runs `f` with `session` bound as the thread-local active diagnostics session.
///
/// Format wrappers bind their instance's session around `editor.open` and `editor.close`
/// so editor/GPU crates (such as `moose-morf`) automatically attribute milestones to the
/// right plugin instance without changing the `Editor` trait signature.
pub fn with_active_session<R>(session: &SessionHandle, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<SessionHandle>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            THREAD_ACTIVE_SESSION.with(|slot| {
                *slot.borrow_mut() = prev;
            });
        }
    }
    let prev = THREAD_ACTIVE_SESSION.with(|slot| slot.borrow_mut().replace(session.clone()));
    let _restore = Restore(prev);
    f()
}

/// Returns the thread-local active session, falling back to the process's most recently
/// created live session (if any).
#[must_use]
pub fn current_session() -> Option<SessionHandle> {
    if let Some(handle) = THREAD_ACTIVE_SESSION.with(|slot| slot.borrow().clone()) {
        return Some(handle);
    }
    PROCESS_ACTIVE_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade()
        .map(SessionHandle)
}

/// Records a lifecycle milestone against the currently active session (no-op if none).
pub fn record_milestone(milestone: Milestone, detail: &str) {
    if let Some(session) = current_session() {
        session.record_milestone(milestone, detail);
    }
}

/// Records GPU backend, adapter name, and driver version against the currently active session.
pub fn record_gpu_info(backend: &str, adapter: &str, driver_version: &str) {
    if let Some(session) = current_session() {
        session.record_gpu_info(backend, adapter, driver_version);
    }
}

/// Records a caught Rust panic against the currently active session (no-op if none).
///
/// Must only be called off the audio thread (cold FFI / main / UI thread boundaries).
pub fn record_caught_panic(action: &str, location: &str, message: &str, backtrace: &str) {
    #[cfg(miri)]
    {
        let _ = (action, location, message, backtrace);
    }
    #[cfg(not(miri))]
    if let Some(session) = current_session() {
        session.record_panic(action, location, message, backtrace);
    }
}

/// Executes `body` under [`std::panic::catch_unwind`], recording any panic (message,
/// location, thread name, backtrace, and active breadcrumbs) to the active diagnostics
/// session before returning `fallback`.
///
/// Cold / non-audio boundaries only.
pub fn capture_panic_boundary<R>(action: &str, fallback: R, body: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => {
            #[cfg(miri)]
            {
                let _ = (action, payload);
            }
            #[cfg(not(miri))]
            {
                let msg = extract_panic_payload(&payload);
                let bt = format!("{}", Backtrace::force_capture());
                let location = extract_location_from_backtrace(&bt);
                record_caught_panic(action, &location, msg, &bt);
            }
            fallback
        }
    }
}

/// Registers a global transport-agnostic handler invoked by [`dispatch_pending_crash_reports`].
pub fn install_report_handler(handler: impl Fn(PendingCrashReport) + Send + Sync + 'static) {
    *REPORT_HANDLER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(handler));
}

/// Scans the default diagnostics directory for `plugin_id`, promotes any stale dead-PID
/// active sentinels into immutable `freeze-or-crash-*.json` reports, enforces the bounded
/// retention limit ([`MAX_PENDING_REPORTS`]), and returns all pending reports.
#[must_use]
pub fn take_pending_crash_reports(plugin_id: &str) -> Vec<PendingCrashReport> {
    take_pending_crash_reports_in(&default_diagnostics_root(), plugin_id)
}

/// Same as [`take_pending_crash_reports`], operating inside `base_dir`.
#[must_use]
pub fn take_pending_crash_reports_in(base_dir: &Path, plugin_id: &str) -> Vec<PendingCrashReport> {
    let dir = base_dir.join(platform::sanitize_plugin_id(plugin_id));
    promote_stale_sentinels(&dir);
    prune_pending_reports(&dir);
    load_pending_reports(&dir)
}

/// Scans and passes every pending report for `plugin_id` to the callback installed via
/// [`install_report_handler`]. Returns the number of reports dispatched.
#[must_use]
pub fn dispatch_pending_crash_reports(plugin_id: &str) -> usize {
    dispatch_pending_crash_reports_in(&default_diagnostics_root(), plugin_id)
}

/// Same as [`dispatch_pending_crash_reports`], operating inside `base_dir`.
#[must_use]
pub fn dispatch_pending_crash_reports_in(base_dir: &Path, plugin_id: &str) -> usize {
    let handler = REPORT_HANDLER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(handler) = handler else {
        return 0;
    };
    let reports = take_pending_crash_reports_in(base_dir, plugin_id);
    let count = reports.len();
    for report in reports {
        handler(report);
    }
    count
}

fn has_json_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn promote_stale_sentinels(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now_ms = platform::now_unix_ms();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("active-") || !has_json_extension(name) {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Some(mut report) = json::parse_report(&bytes) else {
            // Corrupt/truncated sentinel: discard so it never blocks future startups.
            let _ = fs::remove_file(&path);
            continue;
        };
        if platform::process_is_alive(report.pid) {
            continue;
        }
        report.kind = ReportKind::FreezeOrCrash;
        report.detected_at_ms = now_ms.max(report.last_milestone_at_ms);
        report.elapsed_since_milestone_ms = report
            .detected_at_ms
            .saturating_sub(report.last_milestone_at_ms);
        report.report_id = format!(
            "freeze-or-crash-{}-{}-{}",
            report.detected_at_ms, report.pid, report.instance_id
        );
        let dst = dir.join(format!("{}.json", report.report_id));
        let body = json::serialize_report(&report);
        if write_atomic(dir, &dst, body.as_bytes()).is_ok() {
            let _ = fs::remove_file(&path);
        }
    }
}

fn is_pending_report_filename(name: &str) -> bool {
    has_json_extension(name)
        && (name.starts_with("freeze-or-crash-")
            || name.starts_with("panic-")
            || name.starts_with("native-crash-"))
}

fn load_pending_reports(dir: &Path) -> Vec<PendingCrashReport> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_pending_report_filename(name) {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Some(report) = json::parse_report(&bytes) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        out.push(PendingCrashReport { report, path });
    }
    // Newest first, deterministic tie-breaker on report_id.
    out.sort_by(|a, b| {
        b.report
            .detected_at_ms
            .cmp(&a.report.detected_at_ms)
            .then_with(|| a.report.report_id.cmp(&b.report.report_id))
    });
    out
}

fn prune_pending_reports(dir: &Path) {
    prune_json_files(dir, MAX_PENDING_REPORTS, Some(is_pending_report_filename));
}

fn prune_json_files(dir: &Path, max_keep: usize, filter: Option<fn(&str) -> bool>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(u128, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !has_json_extension(name) {
            continue;
        }
        if let Some(pred) = filter
            && !pred(name)
        {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        files.push((mtime, name.to_owned(), path));
    }
    if files.len() <= max_keep {
        return;
    }
    // Sort newest first; remove everything past `max_keep`.
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, old_path) in files.into_iter().skip(max_keep) {
        let _ = fs::remove_file(old_path);
    }
}

fn write_atomic(dir: &Path, dst: &Path, bytes: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{seq}", platform::current_pid()));
    fs::write(&tmp, bytes)?;
    match fs::rename(&tmp, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let _ = fs::remove_file(&tmp);
            // Windows AV scanners can transiently block rename-over-existing; fall back to direct write.
            fs::write(dst, bytes).map_err(|_| rename_err)
        }
    }
}

fn truncate_str(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn diagnostics_disabled() -> bool {
    if cfg!(miri) {
        return true;
    }
    let Some(raw) = std::env::var_os("MOOSE_DIAGNOSTICS_DISABLE") else {
        return false;
    };
    let Some(s) = raw.to_str() else {
        return !raw.is_empty();
    };
    let trimmed = s.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("0")
        && !trimmed.eq_ignore_ascii_case("false")
        && !trimmed.eq_ignore_ascii_case("no")
        && !trimmed.eq_ignore_ascii_case("off")
}

#[cfg(not(miri))]
fn extract_panic_payload(payload: &Box<dyn std::any::Any + Send>) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

#[cfg(not(miri))]
fn extract_location_from_backtrace(bt: &str) -> String {
    for line in bt.lines() {
        let trimmed = line.trim();
        if let Some(at) = trimmed.strip_prefix("at ")
            && !at.contains("std::panicking")
            && !at.contains("core::panicking")
            && !at.contains("diagnostics/mod.rs")
        {
            return at.to_owned();
        }
    }
    "unknown".to_owned()
}
