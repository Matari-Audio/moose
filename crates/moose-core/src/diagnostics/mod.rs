//! Framework-level crash, startup-failure, panic, and freeze-kill diagnostics.
//!
//! Covers all four plugin failure modes without interfering with the host DAW or
//! touching real-time audio threads:
//!
//! 1. **Lifecycle breadcrumb trail & unclean-exit freeze sentinel** (`active-<pid>-<inst>.json`):
//!    updated only on cold lifecycle transitions (`plugin_create`, `audio_process_enter`,
//!    `audio_process_ok`, `editor_open_enter`, `window_create_enter`, `window_create_ok`,
//!    `gpu_probe_enter`, `gpu_device_ok`, `swapchain_attach_enter`, `swapchain_attach_ok`,
//!    `first_frame_present_ok`, `editor_close_ok`, `plugin_destroy_ok`). Cleared once the
//!    first audio block succeeds (`audio_process_ok`, when no editor open is in flight) and
//!    on clean `first_frame_present_ok`, `editor_close_ok`, and `plugin_destroy_ok`. If the
//!    host freezes and is force-killed (`TerminateProcess` / `SIGKILL`), the stale sentinel
//!    is promoted on the next plugin load into an immutable `freeze-or-crash-*.json` pending
//!    report.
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

pub(crate) mod json;
pub(crate) mod platform;
pub mod ring;
pub mod sysinfo;
#[cfg(test)]
mod tests;
pub(crate) mod transport;
pub mod veh;
mod watchdog;
mod writer;

#[cfg(not(miri))]
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::info::{HostFormat, HostIdentity, PluginInfo};

pub use platform::default_diagnostics_root;
pub use ring::{
    AudioPerfSummary, AudioPerfTracker, DspPerfSnapshot, LiveAudioPerf, block_budget_us,
};
pub use transport::{
    auto_upload_enabled, is_auto_upload_enabled, set_auto_upload_enabled,
    try_set_auto_upload_enabled,
};
pub(crate) use watchdog::enter_host_callback_probe;
pub use watchdog::{
    AUDIO_HANG_MS, HOST_CALLBACK_HANG_MS, HangProbe, HangScope, OFFLINE_AUDIO_HANG_MS,
    RECENT_FRAME_RING_LEN, StageScope, SuspendScope, UI_HANG_MS, WatchdogStage,
};

/// Schema version of serialized [`DiagnosticsReport`] documents.
pub const SCHEMA_VERSION: u32 = 1;
/// Maximum number of structured breadcrumbs retained in a session ring buffer.
pub const MAX_BREADCRUMBS: usize = 32;
/// Maximum number of pending crash reports kept on disk per plugin.
pub const MAX_PENDING_REPORTS: usize = 10;
/// Maximum number of archived submitted reports kept under `submitted/` per plugin.
pub const MAX_SUBMITTED_REPORTS: usize = 10;

/// Maximum length in bytes of closed `ui_health_v1` ASCII tokens (`reason`, `stage`,
/// `evidence_class`).
pub const UI_HEALTH_TOKEN_MAX_LEN: usize = 64;
/// Upper bound enforced on [`UiHealthRecord::suppressed_count`] across construction,
/// serialization, and deserialization.
pub const MAX_UI_HEALTH_SUPPRESSED_COUNT: u32 = 1_000_000_000;
/// Fixed number of frame-stall histogram bins carried by [`UiHealthRecord::stall_bins`]:
/// `<=8, 16, 33, 50, 100, 250, 500, 1000, 2000, 5000, >5000 ms`.
pub const UI_HEALTH_STALL_BIN_COUNT: usize = 11;
/// Per-process cooldown window (10 minutes) per `(plugin_id, detector, reason, window_role)`.
pub const UI_HEALTH_COOLDOWN_MS: u64 = 10 * 60 * 1_000;
/// Rolling window (30 minutes) for the per-session `ui_health_v1` emission cap.
pub const UI_HEALTH_SESSION_WINDOW_MS: u64 = 30 * 60 * 1_000;
/// Maximum `ui_health_v1` reports emitted per session within [`UI_HEALTH_SESSION_WINDOW_MS`].
pub const UI_HEALTH_SESSION_CAP: usize = 3;
/// Rolling window (1 hour) for the per-process `ui_health_v1` emission cap.
pub const UI_HEALTH_PROCESS_WINDOW_MS: u64 = 60 * 60 * 1_000;
/// Maximum `ui_health_v1` reports emitted per process within [`UI_HEALTH_PROCESS_WINDOW_MS`].
pub const UI_HEALTH_PROCESS_CAP: usize = 6;

const UI_HEALTH_TOKEN_FALLBACK: &str = "unspecified";
const UI_HEALTH_STAGE_PREFIX: &str = "ui.health.";
const UI_HEALTH_STAGE_FALLBACK: &str = "ui.health.unspecified";
/// Hard cap on distinct `ui_health_v1` cooldown keys remembered in process memory.
const MAX_UI_HEALTH_COOLDOWN_KEYS: usize = 256;

const MAX_BACKTRACE_CHARS: usize = 16_384;
const MAX_DETAIL_CHARS: usize = 256;
/// Hard cap on distinct `(kind, plugin, dedup)` keys remembered in memory.
const MAX_EMITTED_INCIDENT_KEYS: usize = 256;
/// Maximum non-fatal incident reports emitted per session within one burst window.
const MAX_INCIDENTS_PER_SESSION_BURST: u32 = 16;
/// Rolling burst window for per-session non-fatal incident rate limiting.
const INCIDENT_BURST_WINDOW_MS: u64 = 10_000;

/// Maximum distinct `(action, location)` caught panics persisted per session.
const MAX_CAUGHT_PANICS_PER_SESSION: usize = 8;
/// Maximum distinct `(stage, code)` GPU errors persisted per plugin per process.
const MAX_GPU_ERRORS_PER_PLUGIN: usize = 8;
/// Process uptime threshold (ms) below which an uncorroborated stale sentinel is classified
/// as `"short_lived"` (typical of DAW plugin scanners or brief startup probes).
pub const SHORT_LIVED_UPTIME_MS: u64 = 5_000;

/// Stable wire values for [`DiagnosticsReport::exit_class`].
pub const EXIT_CLASS_CLEAN: &str = "clean";
pub const EXIT_CLASS_NATIVE_CRASH: &str = "native_crash";
pub const EXIT_CLASS_SHORT_LIVED: &str = "short_lived";
pub const EXIT_CLASS_UNKNOWN: &str = "unknown";

/// Bounded timeout used on `SessionGuard::drop` when an armed sentinel must be cleared.
const DESTROY_SENTINEL_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_REPORT_SEQ: AtomicU64 = AtomicU64::new(1);
static SUPPRESSED_INCIDENTS: AtomicU64 = AtomicU64::new(0);
static BUILD_GIT_SHA: OnceLock<String> = OnceLock::new();
static BUILD_MONOREPO_SHA: OnceLock<String> = OnceLock::new();

type ReportHandler = Arc<dyn Fn(PendingCrashReport) + Send + Sync + 'static>;
static REPORT_HANDLER: Mutex<Option<ReportHandler>> = Mutex::new(None);
static PROCESS_ACTIVE_SESSION: Mutex<Weak<SessionInner>> = Mutex::new(Weak::new());
static LIVE_SESSIONS: Mutex<Vec<Weak<SessionInner>>> = Mutex::new(Vec::new());
static IN_FLIGHT_REPORTS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
type GpuIncidentKey = (String, i64);
type GpuIncidentMap = HashMap<String, HashSet<GpuIncidentKey>>;
static EMITTED_GPU_INCIDENTS: OnceLock<Mutex<GpuIncidentMap>> = OnceLock::new();
static AUTO_DISPATCHED_PLUGINS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// `(kind, plugin, stage)` keys already reported this process (hang / error).
static EMITTED_INCIDENTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static UI_HEALTH_LIMITER: OnceLock<Arc<Mutex<UiHealthProcessLimiter>>> = OnceLock::new();

fn global_ui_health_limiter() -> &'static Arc<Mutex<UiHealthProcessLimiter>> {
    UI_HEALTH_LIMITER.get_or_init(|| Arc::new(Mutex::new(UiHealthProcessLimiter::default())))
}

/// An editor open at least this long with zero pointer events counts as "input never arrived".
const DEAD_EDITOR_MIN_OPEN_MS: u64 = 4_000;
/// Two dead editor visits within this window emit a `repeated_idle_visit` breadcrumb.
const DEAD_EDITOR_WINDOW_MS: u64 = 120_000;

fn in_flight_reports() -> &'static Mutex<HashSet<PathBuf>> {
    IN_FLIGHT_REPORTS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn emitted_gpu_incidents() -> &'static Mutex<HashMap<String, HashSet<(String, i64)>>> {
    EMITTED_GPU_INCIDENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn auto_dispatched_plugins() -> &'static Mutex<HashSet<String>> {
    AUTO_DISPATCHED_PLUGINS.get_or_init(|| Mutex::new(HashSet::new()))
}

thread_local! {
    static THREAD_ACTIVE_SESSION: RefCell<Option<SessionHandle>> = const { RefCell::new(None) };
}

fn compiled_git_sha() -> &'static str {
    if let Some(sha) = option_env!("MOOSE_PLUGIN_GIT_SHA")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return sha;
    }
    option_env!("MOOSE_BUILD_GIT_SHA")
        .map(str::trim)
        .unwrap_or("")
}

fn compiled_monorepo_sha() -> &'static str {
    if let Some(sha) = option_env!("MOOSE_BUILD_MONOREPO_SHA")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return sha;
    }
    option_env!("MATARI_MONOREPO_SHA")
        .map(str::trim)
        .unwrap_or("")
}

/// Registers the monorepo build git SHA once per process so reports preserve it alongside
/// `git_sha` when built from a monorepo checkout.
pub fn set_build_monorepo_sha(sha: &str) {
    let trimmed = sha.trim();
    if trimmed.is_empty() {
        return;
    }
    let _ = BUILD_MONOREPO_SHA.set(trimmed.to_owned());
    if let Some(session) = current_session() {
        session.0.backfill_monorepo_sha(trimmed);
    }
}

fn current_monorepo_sha() -> String {
    if let Some(sha) = BUILD_MONOREPO_SHA.get() {
        return sha.clone();
    }
    #[cfg(not(miri))]
    for key in ["MOOSE_MONOREPO_SHA", "MATARI_MONOREPO_SHA"] {
        if let Ok(env_sha) = std::env::var(key)
            && !env_sha.trim().is_empty()
        {
            return env_sha.trim().to_owned();
        }
    }
    let compiled = compiled_monorepo_sha();
    if !compiled.is_empty() {
        return compiled.to_owned();
    }
    String::new()
}

/// Registers the plugin build's git SHA once per process so all reports include it.
///
/// Safe to call either before or after [`SessionGuard::begin`]: if a session is already
/// active without an explicit `SessionInfo::git_sha` override, its metadata is backfilled.
pub fn set_build_git_sha(sha: &str) {
    let trimmed = sha.trim();
    if trimmed.is_empty() {
        return;
    }
    let _ = BUILD_GIT_SHA.set(trimmed.to_owned());
    if let Some(session) = current_session() {
        session.0.backfill_git_sha(trimmed);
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
    let compiled = compiled_git_sha();
    if !compiled.is_empty() {
        return compiled.to_owned();
    }
    String::new()
}

/// Cold lifecycle milestones tracked in the active sentinel and breadcrumb ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Milestone {
    PluginCreate,
    AudioProcessEnter,
    AudioProcessOk,
    EditorOpenEnter,
    WindowCreateEnter,
    WindowCreateOk,
    GpuProbeEnter,
    GpuDeviceOk,
    SwapchainAttachEnter,
    SwapchainAttachOk,
    /// First editor frame was submitted/encoded (does NOT disarm the crash sentinel).
    FirstFrameSubmitted,
    /// First editor frame actually presented visibly (`Shown` or CPU present; disarms sentinel).
    FirstFramePresentOk,
    RepeatedIdleVisit,
    EditorCloseOk,
    PluginDestroyOk,
}

impl Milestone {
    /// Stable wire name for this milestone.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PluginCreate => "plugin_create",
            Self::AudioProcessEnter => "audio_process_enter",
            Self::AudioProcessOk => "audio_process_ok",
            Self::EditorOpenEnter => "editor_open_enter",
            Self::WindowCreateEnter => "window_create_enter",
            Self::WindowCreateOk => "window_create_ok",
            Self::GpuProbeEnter => "gpu_probe_enter",
            Self::GpuDeviceOk => "gpu_device_ok",
            Self::SwapchainAttachEnter => "swapchain_attach_enter",
            Self::SwapchainAttachOk => "swapchain_attach_ok",
            Self::FirstFrameSubmitted => "first_frame_submitted",
            Self::FirstFramePresentOk => "first_frame_present_ok",
            Self::RepeatedIdleVisit => "repeated_idle_visit",
            Self::EditorCloseOk => "editor_close_ok",
            Self::PluginDestroyOk => "plugin_destroy_ok",
        }
    }

    pub(crate) fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "plugin_create" => Some(Self::PluginCreate),
            "audio_process_enter" => Some(Self::AudioProcessEnter),
            "audio_process_ok" => Some(Self::AudioProcessOk),
            "editor_open_enter" => Some(Self::EditorOpenEnter),
            "window_create_enter" => Some(Self::WindowCreateEnter),
            "window_create_ok" => Some(Self::WindowCreateOk),
            "gpu_probe_enter" => Some(Self::GpuProbeEnter),
            "gpu_device_ok" => Some(Self::GpuDeviceOk),
            "swapchain_attach_enter" => Some(Self::SwapchainAttachEnter),
            "swapchain_attach_ok" => Some(Self::SwapchainAttachOk),
            "first_frame_submitted" => Some(Self::FirstFrameSubmitted),
            "first_frame_present_ok" => Some(Self::FirstFramePresentOk),
            "repeated_idle_visit" => Some(Self::RepeatedIdleVisit),
            "editor_close_ok" => Some(Self::EditorCloseOk),
            "plugin_destroy_ok" => Some(Self::PluginDestroyOk),
            _ => None,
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
    /// Non-fatal GPU probe, swapchain attach, or hardware-present failure causing fallback.
    GpuFailure,
    /// Our own code stopped making progress inside a probed scope (UI frame, audio block,
    /// host callback) for longer than its threshold. Reported live, during the stall.
    Hang,
    /// A recoverable framework or plugin error reported through [`record_error`].
    Error,
    /// Editor stayed open without ever presenting a visible (`Shown`) frame.
    UiNeverVisible,
    /// Stale dead-PID sentinel without a corroborating native crash, panic, or watchdog hang
    /// (e.g. short-lived host scanner or abrupt host exit).
    UncleanExit,
    /// Allow-listed, privacy-minimized UI health telemetry (`ui_health_v1`).
    UiHealth,
}

impl ReportKind {
    /// Stable wire name for this report kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FreezeOrCrash => "freeze_or_crash",
            Self::Panic => "panic",
            Self::NativeCrash => "native_crash",
            Self::GpuFailure => "gpu_failure",
            Self::Hang => "hang",
            Self::Error => "error",
            Self::UiNeverVisible => "ui_never_visible",
            Self::UncleanExit => "unclean_exit",
            Self::UiHealth => "ui_health",
        }
    }

    pub(crate) fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "freeze_or_crash" => Some(Self::FreezeOrCrash),
            "panic" => Some(Self::Panic),
            "native_crash" => Some(Self::NativeCrash),
            "gpu_failure" => Some(Self::GpuFailure),
            "hang" => Some(Self::Hang),
            "error" => Some(Self::Error),
            "ui_never_visible" => Some(Self::UiNeverVisible),
            "unclean_exit" => Some(Self::UncleanExit),
            "ui_health" => Some(Self::UiHealth),
            _ => None,
        }
    }
}

/// Closed detector taxonomy carried by [`UiHealthRecord::detector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UiHealthDetector {
    /// Primary pointer clicks hit UI chrome without producing any action acknowledgment.
    DeadClick,
    /// Pointer hover events arrive without window activation or clickable focus transition.
    HoverWithoutActivation,
    /// Repeated focus requests are rejected by the host or windowing system.
    FocusRequestRejectedLoop,
    /// Committed text edit state failed to persist across editor updates.
    TextEditLost,
    /// Clipboard or native file dialog operation failed silently without completion.
    ClipboardOrDialogSilentFailure,
    /// Popup or modal surface opened outside reachable bounds or could not receive input.
    PopupOrModalUnreachable,
    /// Visible editor stopped receiving host input events while frames continued.
    InputEventStarvation,
    /// Pointer or touch cancel state remained stuck across subsequent input attempts.
    TouchOrPointerCancelStuck,
    /// Active editor surface remained stuck at a zero or unusable tiny viewport size.
    StuckZeroOrTinyViewport,
    /// Presented frames remained blank or monochrome while UI content was expected.
    SilentBlankOrMonochromeFrame,
    /// Glyph atlas remained empty while text primitives were queued for rendering.
    GlyphAtlasEmptyWhileTextPresent,
    /// Graphics pipeline compilation or command replay failed during UI rendering.
    PipelineOrReplayFailure,
    /// Main/UI thread frame pacing experienced sustained stalls.
    MainThreadFrameStall,
}

impl UiHealthDetector {
    /// Stable `snake_case` wire identifier for this detector.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeadClick => "dead_click",
            Self::HoverWithoutActivation => "hover_without_activation",
            Self::FocusRequestRejectedLoop => "focus_request_rejected_loop",
            Self::TextEditLost => "text_edit_lost",
            Self::ClipboardOrDialogSilentFailure => "clipboard_or_dialog_silent_failure",
            Self::PopupOrModalUnreachable => "popup_or_modal_unreachable",
            Self::InputEventStarvation => "input_event_starvation",
            Self::TouchOrPointerCancelStuck => "touch_or_pointer_cancel_stuck",
            Self::StuckZeroOrTinyViewport => "stuck_zero_or_tiny_viewport",
            Self::SilentBlankOrMonochromeFrame => "silent_blank_or_monochrome_frame",
            Self::GlyphAtlasEmptyWhileTextPresent => "glyph_atlas_empty_while_text_present",
            Self::PipelineOrReplayFailure => "pipeline_or_replay_failure",
            Self::MainThreadFrameStall => "main_thread_frame_stall",
        }
    }

    /// Parses a `snake_case` wire identifier back into a [`UiHealthDetector`].
    #[must_use]
    #[expect(
        clippy::should_implement_trait,
        reason = "matches ReportKind::from_str Option API"
    )]
    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "dead_click" => Some(Self::DeadClick),
            "hover_without_activation" => Some(Self::HoverWithoutActivation),
            "focus_request_rejected_loop" => Some(Self::FocusRequestRejectedLoop),
            "text_edit_lost" => Some(Self::TextEditLost),
            "clipboard_or_dialog_silent_failure" => Some(Self::ClipboardOrDialogSilentFailure),
            "popup_or_modal_unreachable" => Some(Self::PopupOrModalUnreachable),
            "input_event_starvation" => Some(Self::InputEventStarvation),
            "touch_or_pointer_cancel_stuck" => Some(Self::TouchOrPointerCancelStuck),
            "stuck_zero_or_tiny_viewport" => Some(Self::StuckZeroOrTinyViewport),
            "silent_blank_or_monochrome_frame" => Some(Self::SilentBlankOrMonochromeFrame),
            "glyph_atlas_empty_while_text_present" => Some(Self::GlyphAtlasEmptyWhileTextPresent),
            "pipeline_or_replay_failure" => Some(Self::PipelineOrReplayFailure),
            "main_thread_frame_stall" => Some(Self::MainThreadFrameStall),
            _ => None,
        }
    }
}

impl std::fmt::Display for UiHealthDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Closed window-role taxonomy carried by [`UiHealthRecord::window_role`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UiWindowRole {
    /// Primary plugin editor window.
    Main,
    /// Settings or preferences window/panel.
    Settings,
    /// About or version information window.
    About,
    /// Diagnostics inspection window.
    Diagnostics,
    /// License or activation window.
    License,
    /// Floating popup, menu, or modal window.
    Popup,
    /// Unclassified or unknown window role.
    #[default]
    Unknown,
}

impl UiWindowRole {
    /// Stable `snake_case` wire identifier for this window role.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Settings => "settings",
            Self::About => "about",
            Self::Diagnostics => "diagnostics",
            Self::License => "license",
            Self::Popup => "popup",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a `snake_case` wire identifier back into a [`UiWindowRole`].
    #[must_use]
    #[expect(
        clippy::should_implement_trait,
        reason = "matches ReportKind::from_str Option API"
    )]
    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "main" => Some(Self::Main),
            "settings" => Some(Self::Settings),
            "about" => Some(Self::About),
            "diagnostics" => Some(Self::Diagnostics),
            "license" => Some(Self::License),
            "popup" => Some(Self::Popup),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

impl std::fmt::Display for UiWindowRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Closed surface hosting route taxonomy carried by [`UiHealthRecord::route`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UiSurfaceRoute {
    /// Directly embedded inside the host DAW view hierarchy.
    Embedded,
    /// Hosted in a plugin-owned native child or floating window.
    NativeChild,
    /// Standalone desktop application window.
    Standalone,
    /// Unclassified or unknown hosting route.
    #[default]
    Unknown,
}

impl UiSurfaceRoute {
    /// Stable `snake_case` wire identifier for this surface route.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::NativeChild => "native_child",
            Self::Standalone => "standalone",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a `snake_case` wire identifier back into a [`UiSurfaceRoute`].
    #[must_use]
    #[expect(
        clippy::should_implement_trait,
        reason = "matches ReportKind::from_str Option API"
    )]
    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "embedded" => Some(Self::Embedded),
            "native_child" => Some(Self::NativeChild),
            "standalone" => Some(Self::Standalone),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

impl std::fmt::Display for UiSurfaceRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome returned by [`SessionHandle::record_ui_health`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UiHealthOutcome {
    /// Report was accepted and enqueued for persistence and delivery.
    Reported,
    /// Suppressed because auto-upload is opted out, `config.json` is corrupt/unreadable,
    /// diagnostics are disabled, or the host is a dev-tool/test harness.
    SuppressedOptOut,
    /// Suppressed by the per-process 10-minute cooldown for
    /// `(plugin_id, detector, reason, window_role)`.
    SuppressedCooldown,
    /// Suppressed by the per-session (3 / 30 min) or per-process (6 / hour) cap.
    SuppressedCap,
    /// Rejected by the background writer queue (e.g., queue at or above 75% capacity,
    /// reserving slots for crash/hang reports). Cooldown and cap latches are not consumed.
    QueueRejected,
}

/// Allow-listed, privacy-minimized `ui_health_v1` payload persisted inside
/// [`DiagnosticsReport::ui_health`].
///
/// Contains strictly closed enums, numeric counters, fixed-size arrays, and bounded
/// sanitized ASCII tokens (`<= 64` bytes, `[a-z0-9._-]`) — never arbitrary user text,
/// widget IDs, keystrokes, clipboard data, filesystem paths, or URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiHealthRecord {
    pub detector: UiHealthDetector,
    pub reason: String,
    pub stage: String,
    pub evidence_class: String,
    pub window_role: UiWindowRole,
    pub route: UiSurfaceRoute,
    pub window_ordinal: u16,
    pub surface_epoch: u32,
    pub eligible_elapsed_ms: u64,
    pub recovered: bool,
    pub suppressed_count: u32,
    pub attempt_occlusion_bits: u32,
    pub snapshot_occlusion_bits: u32,
    pub expected_size: [u32; 2],
    pub actual_size: [u32; 2],
    pub primary_downs: u32,
    pub primary_hits: u32,
    pub action_acks: u32,
    pub frame_submits: u32,
    pub frame_completions: u32,
    /// Fixed frame-stall histogram bins:
    /// `<=8, 16, 33, 50, 100, 250, 500, 1000, 2000, 5000, >5000 ms`.
    pub stall_bins: [u32; UI_HEALTH_STALL_BIN_COUNT],
}

impl Default for UiHealthRecord {
    fn default() -> Self {
        Self::new(UiHealthDetector::DeadClick)
    }
}

impl UiHealthRecord {
    /// Creates a zero-initialized [`UiHealthRecord`] for `detector` with safe fallback tokens.
    #[must_use]
    pub fn new(detector: UiHealthDetector) -> Self {
        Self {
            detector,
            reason: UI_HEALTH_TOKEN_FALLBACK.to_owned(),
            stage: UI_HEALTH_STAGE_FALLBACK.to_owned(),
            evidence_class: UI_HEALTH_TOKEN_FALLBACK.to_owned(),
            window_role: UiWindowRole::Unknown,
            route: UiSurfaceRoute::Unknown,
            window_ordinal: 0,
            surface_epoch: 0,
            eligible_elapsed_ms: 0,
            recovered: false,
            suppressed_count: 0,
            attempt_occlusion_bits: 0,
            snapshot_occlusion_bits: 0,
            expected_size: [0, 0],
            actual_size: [0, 0],
            primary_downs: 0,
            primary_hits: 0,
            action_acks: 0,
            frame_submits: 0,
            frame_completions: 0,
            stall_bins: [0; UI_HEALTH_STALL_BIN_COUNT],
        }
    }

    /// Returns a copy of this record with `reason` and `evidence_class` validated through
    /// [`sanitize_ui_health_token`], `stage` validated through [`sanitize_ui_health_stage`],
    /// and `suppressed_count` clamped to [`MAX_UI_HEALTH_SUPPRESSED_COUNT`].
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let mut copy = self.clone();
        copy.reason = sanitize_ui_health_token(&copy.reason);
        copy.stage = sanitize_ui_health_stage(&copy.stage);
        copy.evidence_class = sanitize_ui_health_token(&copy.evidence_class);
        copy.suppressed_count = copy.suppressed_count.min(MAX_UI_HEALTH_SUPPRESSED_COUNT);
        copy
    }
}

/// Validates a closed `ui_health_v1` lower `snake_case` token (`reason`, `evidence_class`):
/// `^[a-z][a-z0-9_]{0,63}$` (no dots, hyphens, leading digits, uppercase, paths, URLs,
/// emails, or opaque hex tokens). Invalid values fall back to `"unspecified"`.
#[must_use]
pub fn sanitize_ui_health_token(raw: &str) -> String {
    if is_safe_ui_health_token(raw) {
        raw.to_owned()
    } else {
        UI_HEALTH_TOKEN_FALLBACK.to_owned()
    }
}

/// Validates a closed `ui_health_v1` stage identifier (`^ui\.health\.[a-z0-9_.-]{1,54}$`,
/// no `".."`, total `<= 64` bytes). Invalid or unprefixed values fall back to
/// `"ui.health.unspecified"`.
#[must_use]
pub fn sanitize_ui_health_stage(raw: &str) -> String {
    if is_safe_ui_health_stage(raw) {
        raw.to_owned()
    } else {
        UI_HEALTH_STAGE_FALLBACK.to_owned()
    }
}

fn is_opaque_hex_run(seg: &str) -> bool {
    seg.len() >= 8
        && seg
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        && seg.bytes().filter(u8::is_ascii_digit).count() >= 2
}

fn is_safe_ui_health_token(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > UI_HEALTH_TOKEN_MAX_LEN {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
    {
        return false;
    }
    // Reject opaque hex tokens/hashes (e.g. `deadbeef1234`).
    !raw.split('_').any(is_opaque_hex_run)
}

fn is_safe_ui_health_stage(raw: &str) -> bool {
    if raw.len() > UI_HEALTH_TOKEN_MAX_LEN || raw.contains("..") {
        return false;
    }
    let Some(suffix) = raw.strip_prefix(UI_HEALTH_STAGE_PREFIX) else {
        return false;
    };
    let bytes = suffix.as_bytes();
    if bytes.is_empty() || bytes.len() > UI_HEALTH_TOKEN_MAX_LEN - UI_HEALTH_STAGE_PREFIX.len() {
        return false;
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let is_punct = |b: u8| matches!(b, b'.' | b'_' | b'-');
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    let mut prev_punct = false;
    for &b in bytes {
        if is_alnum(b) {
            prev_punct = false;
        } else if is_punct(b) {
            if prev_punct {
                return false;
            }
            prev_punct = true;
        } else {
            return false;
        }
    }
    // Reject hyphenated serial/UUID shapes (e.g. `ui.health.mtr-1234-5678-abcd`).
    let mut hyphen_segments = 0usize;
    let mut numeric_hyphen_segments = 0usize;
    for seg in suffix.split('-') {
        hyphen_segments += 1;
        if seg.bytes().any(|b| b.is_ascii_digit()) {
            numeric_hyphen_segments += 1;
        }
    }
    if hyphen_segments >= 3 && numeric_hyphen_segments >= 2 {
        return false;
    }
    !suffix.split(['.', '_', '-']).any(is_opaque_hex_run)
}

/// Projects `gpu_backend` onto the closed `ui_health_v1` backend vocabulary:
/// `{metal, vulkan, d3d11, cpu, software, headless, unknown}`.
pub(crate) fn sanitize_ui_health_backend(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "metal" => "metal",
        "vulkan" => "vulkan",
        "d3d11" | "dx11" | "direct3d11" => "d3d11",
        "cpu" => "cpu",
        "software" | "sw" => "software",
        "headless" => "headless",
        _ => "unknown",
    }
    .to_owned()
}

/// Projects `swapchain_mode` / `pacer_mode` onto a strict lowercase `snake_case` token
/// (empty preserved as `""`; arbitrary/sensitive strings collapse to `"unknown"`).
pub(crate) fn sanitize_ui_health_mode(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_safe_ui_health_token(&lower) {
        lower
    } else {
        "unknown".to_owned()
    }
}

pub(crate) fn project_ui_health_breadcrumbs(
    breadcrumbs: impl IntoIterator<Item = Breadcrumb>,
) -> Vec<Breadcrumb> {
    breadcrumbs
        .into_iter()
        .filter(|bc| Milestone::from_str(&bc.milestone).is_some())
        .map(|bc| Breadcrumb {
            ts_ms: bc.ts_ms,
            milestone: bc.milestone,
            detail: String::new(),
        })
        .take(MAX_BREADCRUMBS)
        .collect()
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

/// Structured details for a native crash captured by the scoped OS crash handler
/// (Windows VEH or Unix synchronous-fault signal handler).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeCrashDetail {
    pub exception_code: u32,
    pub exception_name: String,
    /// Relative Virtual Address (`fault_address - module_base`) for symbolization.
    pub rva: u64,
    pub module_base: u64,
    pub fault_address: u64,
    pub module_name: String,
    /// OS thread name at crash time (empty when unnamed or unavailable).
    pub thread_name: String,
    /// High address of the faulting thread's stack (`0` when unavailable).
    pub stack_base: u64,
    /// Low address of the faulting thread's stack (`0` when unavailable).
    pub stack_limit: u64,
    /// Faulting stack pointer (`rsp` on x86_64, `sp` on aarch64, `esp` on x86; `0` when unavailable).
    pub rsp: u64,
    /// Bounded list of heuristic in-module return-address candidate RVAs scanned from the
    /// faulting thread's stack (filtered to executable code sections; not a full DWARF/SEH
    /// unwind backtrace).
    pub caller_rvas: Vec<u64>,
}

/// Borrowed payload passed to [`record_ui_never_visible`] when an editor opens but never
/// reaches a visible (`Shown`) frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiNeverVisibleDetail<'a> {
    pub open_ms: u64,
    pub shown_frames: u32,
    pub busy_frames: u32,
    pub hidden_frames: u32,
    pub retry_frames: u32,
    pub view_hidden: bool,
    pub has_window: bool,
    pub occlusion_bits: u64,
    pub view_w: u32,
    pub view_h: u32,
    pub layer_w: u32,
    pub layer_h: u32,
    pub drawable_w: u32,
    pub drawable_h: u32,
    pub scale_pct: u32,
    pub backend: &'a str,
    pub reason: &'a str,
}

/// Owned [`UiNeverVisibleDetail`] persisted inside [`DiagnosticsReport::ui_never_visible`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiNeverVisibleRecord {
    pub open_ms: u64,
    pub shown_frames: u32,
    pub busy_frames: u32,
    pub hidden_frames: u32,
    pub retry_frames: u32,
    pub view_hidden: bool,
    pub has_window: bool,
    pub occlusion_bits: u64,
    pub view_w: u32,
    pub view_h: u32,
    pub layer_w: u32,
    pub layer_h: u32,
    pub drawable_w: u32,
    pub drawable_h: u32,
    pub scale_pct: u32,
    pub backend: String,
    pub reason: String,
}

/// Borrowed structured GPU failure metadata passed to [`record_gpu_error`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuErrorDetail<'a> {
    pub stage: &'a str,
    pub api_call: &'a str,
    pub domain: &'a str,
    pub code: i64,
    pub pipeline_id: &'a str,
    pub pixel_format: &'a str,
    pub prims: u32,
    pub draws: u32,
    pub atlas_size: [u32; 2],
    pub upload_bytes: u64,
    pub staging_capacity: u64,
    pub attempt: u32,
    pub action: &'a str,
    pub message: &'a str,
}

/// Owned structured GPU error persisted inside [`DiagnosticsReport::gpu_error`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuErrorRecord {
    pub stage: String,
    pub api_call: String,
    pub domain: String,
    pub code: i64,
    pub pipeline_id: String,
    pub pixel_format: String,
    pub prims: u32,
    pub draws: u32,
    pub atlas_size: [u32; 2],
    pub upload_bytes: u64,
    pub staging_capacity: u64,
    pub attempt: u32,
    pub action: String,
    pub message: String,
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
    /// Optional monorepo commit SHA (`""` when unset; omitted from JSON when empty).
    pub monorepo_sha: String,
    pub format: String,
    pub host_name: String,
    pub host_process: String,
    pub pid: u32,
    /// OS process creation/start identifier used to detect PID reuse (`0` if unavailable).
    pub process_start_id: u64,
    pub instance_id: u64,
    pub os: String,
    pub os_version: String,
    pub cpu_arch: String,
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub ram_mb: u64,
    pub gpu_backend: String,
    pub gpu_adapter: String,
    pub gpu_driver_version: String,
    pub gpu_vram_mb: u64,
    pub gpu_shared_mem_mb: u64,
    pub gpu_vendor_id: u32,
    pub gpu_device_id: u32,
    pub swapchain_mode: String,
    pub display_hz: u32,
    pub display_scale_pct: u32,
    pub pacer_mode: String,
    pub started_at_ms: u64,
    pub detected_at_ms: u64,
    pub last_milestone: String,
    pub last_milestone_at_ms: u64,
    pub elapsed_since_milestone_ms: u64,
    /// Exit classification (`"clean"`, `"native_crash"`, `"short_lived"`, `"unknown"`, or `""`).
    pub exit_class: String,
    /// Observed process uptime in milliseconds at last milestone or promotion (`0` when unset).
    pub process_uptime_ms: u64,
    /// Total completed audio blocks observed for this instance (`0` when unset).
    pub blocks_done: u64,
    /// Number of times audio processing activation was entered for this instance.
    pub set_processing_count: u64,
    /// Matched `native-crash-*.json` report ID when `exit_class == "native_crash"`.
    pub native_report_id: String,
    pub breadcrumbs: Vec<Breadcrumb>,
    pub panic: Option<PanicDetail>,
    pub native_crash: Option<NativeCrashDetail>,
    pub audio_perf: Option<AudioPerfSummary>,
    pub ui_never_visible: Option<UiNeverVisibleRecord>,
    pub gpu_error: Option<GpuErrorRecord>,
    /// Allow-listed `ui_health_v1` payload (serialized as `"ui_health_v1"`, omitted when `None`).
    pub ui_health: Option<UiHealthRecord>,
    /// Last up to 16 completed frame/scope durations (ms) preceding a hang report.
    pub recent_frame_ms: Vec<u32>,
    /// Best-effort stalled-thread stack frames (`module+0xRVA`) captured on hang.
    pub hang_frames: Vec<String>,
    /// Duration (ms) after which a stalled probe later recovered, if observed.
    pub recovered_after_ms: Option<u64>,
}

/// TTL for caching on-disk pending/submitted report counts inside [`SessionInner`] so
/// UI views polling [`live_snapshot`] at frame rate never hit `read_dir` every frame.
#[cfg(not(miri))]
const REPORT_COUNT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// Point-in-time snapshot of a running plugin session's live diagnostics state for
/// framework-wide Diagnostics UIs and support clipboard export.
///
/// Cold UI/host-thread path only; never construct or read on audio threads.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveDiagnosticsSnapshot {
    // Identity & system
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_version: String,
    pub git_sha: String,
    pub monorepo_sha: String,
    pub format: String,
    pub host_name: String,
    pub host_process: String,
    pub os: String,
    pub os_version: String,
    pub cpu_arch: String,
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub ram_mb: u64,
    // Graphics & display
    pub gpu_backend: String,
    pub gpu_adapter: String,
    pub gpu_driver_version: String,
    pub gpu_vram_mb: u64,
    pub swapchain_mode: String,
    pub display_hz: u32,
    pub display_scale_pct: u32,
    pub pacer_mode: String,
    pub last_milestone: String,
    pub gpu_error: Option<GpuErrorRecord>,
    pub ui_never_visible: Option<UiNeverVisibleRecord>,
    // Audio & perf
    pub blocks_done: u64,
    pub set_processing_count: u64,
    pub audio_perf: Option<LiveAudioPerf>,
    // Storage & upload health
    pub auto_upload_enabled: bool,
    pub endpoint_configured: bool,
    pub log_dir: PathBuf,
    pub pending_reports: usize,
    pub submitted_reports: usize,
    // Recent milestones in chronological order (oldest first, newest last, capped at MAX_BREADCRUMBS)
    pub breadcrumbs: Vec<Breadcrumb>,
}

impl LiveDiagnosticsSnapshot {
    /// Formats a concise, human-readable, PII-redacted plain-text diagnostics report
    /// suitable for clipboard export ("Copy Diagnostics").
    ///
    /// Home-directory usernames and email-like tokens are redacted via
    /// `transport::redact_text` across host, GPU, log directory, error, and breadcrumb
    /// fields so pasted support summaries do not leak local usernames.
    #[must_use]
    pub fn format_summary(&self) -> String {
        let mut out = String::with_capacity(1024);
        self.write_identity_and_audio_summary(&mut out);
        self.write_graphics_summary(&mut out);
        self.write_warnings_and_storage_summary(&mut out);
        out
    }

    fn write_identity_and_audio_summary(&self, out: &mut String) {
        use std::fmt::Write as _;

        let _ = write!(
            out,
            "Plugin: {} {} ({})",
            non_empty_or(&self.plugin_name, "unknown"),
            non_empty_or(&self.plugin_version, "0.0.0"),
            non_empty_or(&self.plugin_id, "unknown"),
        );
        if !self.git_sha.is_empty() || !self.monorepo_sha.is_empty() {
            let _ = write!(out, " [");
            if !self.git_sha.is_empty() {
                let _ = write!(out, "sha {}", self.git_sha);
            }
            if !self.monorepo_sha.is_empty() {
                if !self.git_sha.is_empty() {
                    let _ = write!(out, " / ");
                }
                let _ = write!(out, "mono {}", self.monorepo_sha);
            }
            let _ = write!(out, "]");
        }
        let _ = writeln!(out);

        let host_name = transport::redact_text(&self.host_name);
        let host_process = transport::redact_text(&self.host_process);
        let host_label = non_empty_or(&host_name, "unknown");
        let format_label = non_empty_or(&self.format, "unknown");
        let _ = write!(out, "Host: {host_label} ({format_label})");
        if !host_process.is_empty() {
            let _ = write!(out, " · {host_process}");
        }
        let _ = writeln!(out);

        let os_label = non_empty_or(&self.os, "unknown");
        let _ = write!(out, "System: {os_label}");
        if !self.os_version.is_empty() {
            let _ = write!(out, " {}", self.os_version);
        }
        if !self.cpu_arch.is_empty() {
            let _ = write!(out, " · {}", self.cpu_arch);
        }
        if !self.cpu_model.is_empty() {
            let _ = write!(out, " · {}", self.cpu_model);
        }
        if self.cpu_cores > 0 {
            let _ = write!(out, " ({} cores)", self.cpu_cores);
        }
        if self.ram_mb > 0 {
            let _ = write!(out, " · {} MB RAM", self.ram_mb);
        }
        let _ = writeln!(out);

        let _ = write!(
            out,
            "Audio: blocks={}, activations={}",
            self.blocks_done, self.set_processing_count
        );
        if let Some(perf) = &self.audio_perf {
            if perf.sample_rate_hz > 0 {
                let _ = write!(out, ", {} Hz", perf.sample_rate_hz);
            }
            if perf.max_block_size > 0 {
                let _ = write!(out, ", max_block={}", perf.max_block_size);
            }
            let _ = write!(
                out,
                ", cpu={:.1}%, peak={:.1}%, xruns={}, overruns={}",
                perf.cpu_pct, perf.peak_pct, perf.xruns, perf.summary.deadline_overruns
            );
        }
        let _ = writeln!(out);
    }

    fn write_graphics_summary(&self, out: &mut String) {
        use std::fmt::Write as _;

        let gpu_adapter = transport::redact_text(&self.gpu_adapter);
        let gpu_driver = transport::redact_text(&self.gpu_driver_version);
        if self.gpu_backend.is_empty()
            && gpu_adapter.is_empty()
            && gpu_driver.is_empty()
            && self.gpu_vram_mb == 0
        {
            let _ = writeln!(out, "Graphics: unavailable");
        } else {
            let _ = write!(
                out,
                "Graphics: {}",
                non_empty_or(&self.gpu_backend, "unknown")
            );
            if !gpu_adapter.is_empty() {
                let _ = write!(out, " · {gpu_adapter}");
            }
            if !gpu_driver.is_empty() || self.gpu_vram_mb > 0 {
                let _ = write!(out, " (");
                if !gpu_driver.is_empty() {
                    let _ = write!(out, "driver {gpu_driver}");
                }
                if self.gpu_vram_mb > 0 {
                    if !gpu_driver.is_empty() {
                        let _ = write!(out, ", ");
                    }
                    let _ = write!(out, "{} MB VRAM", self.gpu_vram_mb);
                }
                let _ = write!(out, ")");
            }
            let _ = writeln!(out);
        }

        let mut display_parts: Vec<String> = Vec::with_capacity(4);
        if !self.swapchain_mode.is_empty() {
            display_parts.push(self.swapchain_mode.clone());
        }
        if self.display_hz > 0 {
            display_parts.push(format!("{} Hz", self.display_hz));
        }
        if self.display_scale_pct > 0 {
            display_parts.push(format!("{}%", self.display_scale_pct));
        }
        if !self.pacer_mode.is_empty() {
            display_parts.push(format!("pacer={}", self.pacer_mode));
        }
        if display_parts.is_empty() {
            let _ = writeln!(out, "Display: unknown");
        } else {
            let _ = writeln!(out, "Display: {}", display_parts.join(" · "));
        }

        let _ = writeln!(
            out,
            "Last Milestone: {}",
            non_empty_or(&self.last_milestone, "none")
        );
    }

    fn write_warnings_and_storage_summary(&self, out: &mut String) {
        use std::fmt::Write as _;

        if let Some(err) = &self.gpu_error {
            let stage = transport::redact_text(&err.stage);
            let api_call = transport::redact_text(&err.api_call);
            let domain = transport::redact_text(&err.domain);
            let action = transport::redact_text(&err.action);
            let message = transport::redact_text(&err.message);
            let _ = write!(out, "GPU Error: stage={}", non_empty_or(&stage, "unknown"));
            if !api_call.is_empty() {
                let _ = write!(out, " api={api_call}");
            }
            if !domain.is_empty() {
                let _ = write!(out, " domain={domain}");
            }
            if err.code != 0 {
                let _ = write!(out, " code={}", err.code);
            }
            if !action.is_empty() {
                let _ = write!(out, " action={action}");
            }
            if !message.is_empty() {
                let _ = write!(out, " msg={message}");
            }
            let _ = writeln!(out);
        }

        if let Some(uv) = &self.ui_never_visible {
            let backend = transport::redact_text(&uv.backend);
            let reason = transport::redact_text(&uv.reason);
            let _ = writeln!(
                out,
                "UI Visibility Warning: backend={} reason={} open_ms={} shown={} busy={} hidden={} retry={} view={}x{} drawable={}x{} scale={}%",
                non_empty_or(&backend, "unknown"),
                non_empty_or(&reason, "unknown"),
                uv.open_ms,
                uv.shown_frames,
                uv.busy_frames,
                uv.hidden_frames,
                uv.retry_frames,
                uv.view_w,
                uv.view_h,
                uv.drawable_w,
                uv.drawable_h,
                uv.scale_pct,
            );
        }

        let _ = writeln!(
            out,
            "Diagnostics: auto_upload={}, endpoint={}, pending={}, submitted={}",
            if self.auto_upload_enabled {
                "on"
            } else {
                "off"
            },
            if self.endpoint_configured {
                "configured"
            } else {
                "unconfigured"
            },
            self.pending_reports,
            self.submitted_reports,
        );
        let log_dir_redacted = transport::redact_text(&self.log_dir.to_string_lossy());
        let _ = writeln!(out, "Log Dir: {log_dir_redacted}");

        if self.breadcrumbs.is_empty() {
            let _ = writeln!(out, "Breadcrumbs: none");
        } else {
            let _ = writeln!(out, "Breadcrumbs ({}):", self.breadcrumbs.len());
            for bc in &self.breadcrumbs {
                if bc.detail.is_empty() {
                    let _ = writeln!(out, "  - {}", bc.milestone);
                } else {
                    let detail = transport::redact_text(&bc.detail);
                    let _ = writeln!(out, "  - {} ({detail})", bc.milestone);
                }
            }
        }
    }
}

#[inline]
fn non_empty_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() { fallback } else { value }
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

#[derive(Debug)]
struct InFlightLease(PathBuf);

impl InFlightLease {
    fn try_acquire(path: &Path) -> Option<Arc<Self>> {
        let mut in_flight = in_flight_reports()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !in_flight.insert(path.to_path_buf()) {
            return None;
        }
        Some(Arc::new(Self(path.to_path_buf())))
    }
}

impl Drop for InFlightLease {
    fn drop(&mut self) {
        in_flight_reports()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// A persisted crash or freeze report waiting for a plugin's uploader to deliver it.
#[derive(Clone, Debug)]
pub struct PendingCrashReport {
    pub report: DiagnosticsReport,
    path: PathBuf,
    _lease: Arc<InFlightLease>,
}

impl PartialEq for PendingCrashReport {
    fn eq(&self, other: &Self) -> bool {
        self.report == other.report && self.path == other.path
    }
}

impl Eq for PendingCrashReport {}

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

const fn format_detail(format: HostFormat) -> &'static str {
    match format {
        HostFormat::Clap => "clap",
        HostFormat::Vst3 => "vst3",
        HostFormat::Au => "au",
        HostFormat::Aax => "aax",
        HostFormat::Lv2 => "lv2",
        HostFormat::Standalone => "standalone",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioSentinel {
    /// `AudioProcessEnter` has not yet armed the sentinel.
    Idle,
    /// `AudioProcessEnter` armed the sentinel; awaiting `AudioProcessOk` or editor/destroy disarm.
    Armed,
    /// First audio activation has already been handled or disarmed; do not re-arm on reactivation.
    Done,
}

const AUDIO_SENTINEL_IDLE: u8 = 0;
const AUDIO_SENTINEL_ARMED: u8 = 1;
const AUDIO_SENTINEL_DONE: u8 = 2;

const AUDIO_DESIRED_IDLE: u8 = 0;
const AUDIO_DESIRED_ARMED: u8 = 1;

impl AudioSentinel {
    #[inline]
    const fn as_u8(self) -> u8 {
        match self {
            Self::Idle => AUDIO_SENTINEL_IDLE,
            Self::Armed => AUDIO_SENTINEL_ARMED,
            Self::Done => AUDIO_SENTINEL_DONE,
        }
    }
}

type UiHealthCooldownKey = (String, UiHealthDetector, String, UiWindowRole);

#[derive(Clone, Copy, Debug)]
struct UiHealthCooldownEntry {
    last_reported_ms: u64,
    suppressed_count: u32,
}

#[derive(Default)]
pub(crate) struct UiHealthProcessLimiter {
    cooldowns: HashMap<UiHealthCooldownKey, UiHealthCooldownEntry>,
    process_emitted_ms: VecDeque<u64>,
}

struct SessionState {
    report: DiagnosticsReport,
    breadcrumbs: VecDeque<Breadcrumb>,
    audio_sentinel: AudioSentinel,
    editor_armed: bool,
    destroyed: bool,
    incident_window_start_ms: u64,
    incident_window_count: u32,
    emitted_panics: HashSet<(String, String)>,
    ui_never_visible_emitted: bool,
    last_gpu_error: Option<GpuErrorRecord>,
    last_ui_never_visible: Option<UiNeverVisibleRecord>,
    ui_health_emitted_ms: VecDeque<u64>,
}

#[derive(Default)]
struct ReportCountCache {
    #[cfg(not(miri))]
    refreshed_at: Option<std::time::Instant>,
    pref_initialized: bool,
    auto_upload_gen: u64,
    auto_upload_enabled: bool,
    pending: usize,
    submitted: usize,
    #[cfg(test)]
    scan_count: u64,
    #[cfg(test)]
    pref_reads: u64,
}

impl SessionState {
    #[inline]
    const fn sentinel_armed(&self) -> bool {
        matches!(self.audio_sentinel, AudioSentinel::Armed) || self.editor_armed
    }

    #[inline]
    fn disarm_audio(&mut self) {
        if self.audio_sentinel == AudioSentinel::Armed {
            self.audio_sentinel = AudioSentinel::Done;
        }
    }

    fn allow_non_fatal_incident(&mut self, now_ms: u64) -> bool {
        if now_ms.saturating_sub(self.incident_window_start_ms) >= INCIDENT_BURST_WINDOW_MS {
            self.incident_window_start_ms = now_ms;
            self.incident_window_count = 0;
        }
        if self.incident_window_count >= MAX_INCIDENTS_PER_SESSION_BURST {
            SUPPRESSED_INCIDENTS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.incident_window_count = self.incident_window_count.saturating_add(1);
        true
    }
}

enum SentinelOp {
    None,
    Write(String),
    Remove,
}

struct SessionInner {
    base_dir: PathBuf,
    dir: PathBuf,
    sentinel_path: PathBuf,
    veh_crash_path: PathBuf,
    host_process: String,
    audio_enter_detail: &'static str,
    allow_test_harness: bool,
    enabled: bool,
    last_idle_visit_ms: AtomicU64,
    audio_sentinel_fast: AtomicU8,
    audio_desired: AtomicU8,
    set_processing_count: AtomicU64,
    host_callback_probe: OnceLock<HangProbe>,
    audio_perf: Mutex<Option<Arc<AudioPerfTracker>>>,
    report_counts: Mutex<ReportCountCache>,
    ui_health_limiter: Arc<Mutex<UiHealthProcessLimiter>>,
    #[cfg(test)]
    test_writer: Option<Arc<writer::AsyncDiagWriter>>,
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
    /// The plugin's sanitized id and its version, as recorded when the session began.
    #[must_use]
    pub fn plugin_identity(&self) -> (String, String) {
        let state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            state.report.plugin_id.clone(),
            state.report.plugin_version.clone(),
        )
    }

    /// Records a cold lifecycle milestone, appending to the bounded breadcrumb ring and
    /// atomically flushing the active session sentinel.
    pub fn record_milestone(&self, milestone: Milestone, detail: &str) {
        if milestone == Milestone::AudioProcessEnter {
            self.0.set_processing_count.fetch_add(1, Ordering::Relaxed);
            self.0
                .audio_desired
                .store(AUDIO_DESIRED_ARMED, Ordering::Release);
        }
        self.0.record_milestone(milestone, detail);
    }

    /// Audio-thread safe: requests arming the `AudioProcessEnter` freeze sentinel
    /// without allocating or acquiring locks.
    #[inline]
    pub fn request_arm_audio_process(&self) {
        self.0.request_arm_audio_process();
    }

    /// Audio-thread safe: requests disarming a pending `AudioProcessEnter` sentinel
    /// without allocating or acquiring locks.
    #[inline]
    pub fn request_disarm_audio_process(&self) {
        self.0.request_disarm_audio_process();
    }

    /// Cold-path (main thread): disarms an armed `AudioProcessEnter` sentinel when audio
    /// processing stops or deactivates before any audio block has completed, returning
    /// the audio sentinel to `Idle` so a later start can still catch genuine crashes.
    pub fn disarm_audio_process(&self) {
        self.0.disarm_audio_process();
    }

    /// Updates the session's active GPU backend, adapter, and driver metadata.
    pub fn record_gpu_info(&self, backend: &str, adapter: &str, driver_version: &str) {
        self.0.record_gpu_info(backend, adapter, driver_version);
    }

    /// Updates the session's GPU VRAM, shared memory, and PCI vendor/device IDs.
    pub fn record_gpu_details(
        &self,
        vram_mb: u64,
        shared_mem_mb: u64,
        vendor_id: u32,
        device_id: u32,
    ) {
        self.0
            .record_gpu_details(vram_mb, shared_mem_mb, vendor_id, device_id);
    }

    /// Updates the session's swapchain presentation mode, monitor refresh rate, and DPI scale.
    pub fn record_display_info(
        &self,
        swapchain_mode: &str,
        display_hz: u32,
        display_scale_pct: u32,
    ) {
        self.0
            .record_display_info(swapchain_mode, display_hz, display_scale_pct);
    }

    /// Updates the session's active frame pacer mode (e.g. `"DwmVBlank"` or `"SetTimer10ms"`).
    pub fn record_pacer_mode(&self, mode: &str) {
        self.0.record_pacer_mode(mode);
    }

    /// Records `editor_close_ok` and clears the active freeze sentinel (clean editor close).
    pub fn record_editor_close_ok(&self) {
        self.0.record_editor_close_ok();
    }

    /// Records a caught Rust panic as an immutable `panic-*.json` pending report
    /// (deduplicated once per `(action, location)` per session, capped at 8).
    pub fn record_panic(&self, action: &str, location: &str, message: &str, backtrace: &str) {
        self.0.record_panic(action, location, message, backtrace);
    }

    /// Records a `ui_never_visible` report once per session when an editor opens without
    /// ever presenting a visible (`Shown`) frame.
    pub fn record_ui_never_visible(&self, detail: &UiNeverVisibleDetail<'_>) {
        self.0.record_ui_never_visible(detail);
    }

    /// Records a structured GPU error as a `gpu-failure-*.json` pending report
    /// (deduplicated per `(plugin, stage, code)`, capped at 8 distinct errors per plugin).
    pub fn record_gpu_error(&self, detail: &GpuErrorDetail<'_>) {
        self.0.record_gpu_error(detail);
    }

    /// Records a non-fatal GPU failure (probe, swapchain attach, device-lost, or CPU fallback)
    /// as an immutable `gpu-failure-*.json` pending report (backwards-compatible wrapper over
    /// [`Self::record_gpu_error`], deduplicated per `(plugin, stage, code=0)`).
    pub fn record_gpu_failure(&self, stage: &str, detail: &str) {
        self.0.record_gpu_failure(stage, detail);
    }

    /// Notes that the editor draws without a GPU. Adds a breadcrumb, never a report.
    pub fn record_software_render(&self, reason: &str, detail: &str) {
        self.0.record_software_render(reason, detail);
    }

    /// Records a recoverable error as an `error-*.json` report, uploaded live
    /// (rate-limited once per `(plugin, stage)` per process).
    pub fn record_error(&self, stage: &str, detail: &str) {
        self.0
            .record_incident(ReportKind::Error, "error", stage, detail, stage, None, None);
    }

    /// Records a privacy-minimized, allow-listed `ui_health_v1` diagnostic report owned by
    /// this session.
    ///
    /// Enforces fail-closed consent (`config.json` opt-out or corrupt config suppresses
    /// without consuming rate limits), a 10-minute per-process cooldown per
    /// `(plugin_id, detector, reason, window_role)`, a 3-per-30-minute per-session cap, a
    /// 6-per-hour per-process cap, and crash-reserved writer queue acknowledgment (cooldown
    /// and cap latches are committed only after confirmed enqueue).
    ///
    /// Cold UI/host-thread path only; never call on audio threads.
    #[must_use]
    pub fn record_ui_health(&self, record: UiHealthRecord) -> UiHealthOutcome {
        let watermark = transport::ui_health_opt_out_watermark_in(&self.0.base_dir);
        let now_ms = platform::now_unix_ms().max(watermark.saturating_add(1));
        self.0.record_ui_health_at(record, now_ms)
    }

    /// Deterministic-clock entry point for testing `ui_health_v1` cooldowns and rolling caps.
    #[cfg(test)]
    pub(crate) fn record_ui_health_at(
        &self,
        record: UiHealthRecord,
        now_ms: u64,
    ) -> UiHealthOutcome {
        self.0.record_ui_health_at(record, now_ms)
    }

    /// Records how one editor visit went. Call once when the editor closes, with how long it
    /// was open and how many pointer events (move, button, wheel) reached it. Two visits in a
    /// row on the same instance of at least 4 s with zero pointer events record a
    /// [`Milestone::RepeatedIdleVisit`] breadcrumb.
    pub fn record_editor_visit(&self, open_ms: u64, pointer_events: u64) {
        if pointer_events > 0 || open_ms < DEAD_EDITOR_MIN_OPEN_MS {
            self.0.last_idle_visit_ms.store(0, Ordering::Relaxed);
            return;
        }
        let now = platform::now_unix_ms();
        let prev = self.0.last_idle_visit_ms.swap(now, Ordering::Relaxed);
        if prev != 0 && now.saturating_sub(prev) <= DEAD_EDITOR_WINDOW_MS {
            let detail = format!(
                "editor open {open_ms} ms twice in a row with no pointer input; {}",
                platform::display_server()
            );
            self.0
                .record_milestone(Milestone::RepeatedIdleVisit, &detail);
        }
    }

    /// Returns this session's lazily created `host.callback` probe, bound directly to this
    /// session via `Weak<SessionInner>` (zero reference cycle).
    pub(crate) fn host_callback_probe(&self) -> &HangProbe {
        self.0.host_callback_probe.get_or_init(|| {
            HangProbe::new_for_session("host.callback", HOST_CALLBACK_HANG_MS, self)
        })
    }

    /// Attaches an instance's wait-free [`AudioPerfTracker`] to this session so diagnostic
    /// snapshots and reports include callback deadline overruns and host xruns. Cold path only.
    pub fn attach_audio_perf(&self, tracker: Arc<AudioPerfTracker>) {
        *self
            .0
            .audio_perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tracker);
    }

    /// Captures a point-in-time [`DspPerfSnapshot`] from the attached [`AudioPerfTracker`],
    /// if one has been bound to this session.
    #[must_use]
    pub fn dsp_perf_snapshot(&self) -> Option<DspPerfSnapshot> {
        self.0
            .audio_perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|t| t.snapshot())
    }

    /// Returns a snapshot of the session's current [`DiagnosticsReport`] state.
    #[must_use]
    pub fn snapshot(&self) -> DiagnosticsReport {
        self.0.snapshot()
    }

    /// Captures a point-in-time [`LiveDiagnosticsSnapshot`] of this session's runtime state,
    /// using a 2-second TTL cache for on-disk pending/submitted report counts.
    ///
    /// Cold UI/host-thread path only; never call on audio threads.
    #[must_use]
    pub fn live_snapshot(&self) -> LiveDiagnosticsSnapshot {
        self.0.live_snapshot()
    }

    #[cfg(test)]
    pub(crate) fn report_count_scans(&self) -> u64 {
        self.0
            .report_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scan_count
    }

    #[cfg(test)]
    pub(crate) fn auto_upload_pref_reads(&self) -> u64 {
        self.0
            .report_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pref_reads
    }
}

impl SessionInner {
    fn current_audio_perf_summary(&self) -> Option<AudioPerfSummary> {
        self.audio_perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|t| t.summary())
    }

    fn current_live_audio_perf(&self) -> Option<LiveAudioPerf> {
        self.audio_perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|t| t.live_audio_perf())
    }

    /// Returns `(auto_upload_enabled, pending_reports, submitted_reports)` using a 2-second
    /// TTL cache (plus atomic generation invalidation on in-process `set_auto_upload_enabled`)
    /// so frame-rate UI snapshots perform zero `read_dir` and zero `stat("config.json")`
    /// syscalls. Cold UI/host-thread path only; never call on audio threads.
    fn cached_fs_state(&self) -> (bool, usize, usize) {
        let pref_gen = transport::auto_upload_generation();
        #[cfg(miri)]
        {
            let mut cache = self
                .report_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !cache.pref_initialized || cache.auto_upload_gen != pref_gen {
                cache.auto_upload_enabled = transport::is_auto_upload_enabled_in(&self.base_dir);
                cache.auto_upload_gen = pref_gen;
                cache.pref_initialized = true;
                #[cfg(test)]
                {
                    cache.pref_reads = cache.pref_reads.saturating_add(1);
                }
            }
            (cache.auto_upload_enabled, cache.pending, cache.submitted)
        }
        #[cfg(not(miri))]
        {
            let now = std::time::Instant::now();
            let (need_counts, need_pref, cached_pref, cached_counts) = {
                let cache = self
                    .report_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let counts_fresh = cache
                    .refreshed_at
                    .is_some_and(|ts| now.saturating_duration_since(ts) < REPORT_COUNT_CACHE_TTL);
                let pref_fresh =
                    counts_fresh && cache.pref_initialized && cache.auto_upload_gen == pref_gen;
                if counts_fresh && pref_fresh {
                    return (cache.auto_upload_enabled, cache.pending, cache.submitted);
                }
                (
                    !counts_fresh,
                    !pref_fresh,
                    cache.auto_upload_enabled,
                    (cache.pending, cache.submitted),
                )
            };

            let auto_upload = if need_pref {
                transport::is_auto_upload_enabled_in(&self.base_dir)
            } else {
                cached_pref
            };
            let (pending, submitted) = if need_counts {
                count_reports_in_dir(&self.dir)
            } else {
                cached_counts
            };

            let mut cache = self
                .report_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if need_counts {
                cache.refreshed_at = Some(std::time::Instant::now());
                cache.pending = pending;
                cache.submitted = submitted;
                #[cfg(test)]
                {
                    cache.scan_count = cache.scan_count.saturating_add(1);
                }
            }
            if need_pref {
                cache.pref_initialized = true;
                cache.auto_upload_gen = pref_gen;
                cache.auto_upload_enabled = auto_upload;
                #[cfg(test)]
                {
                    cache.pref_reads = cache.pref_reads.saturating_add(1);
                }
            }
            (auto_upload, pending, submitted)
        }
    }

    /// Cold UI/host-thread path only; never call on audio threads.
    fn live_snapshot(&self) -> LiveDiagnosticsSnapshot {
        let audio_perf = self.current_live_audio_perf();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let (auto_upload_enabled, pending_reports, submitted_reports) = self.cached_fs_state();
        let endpoint_configured = transport::endpoint_configured();
        let log_dir = self.dir.clone();

        let (report, breadcrumbs, gpu_error, ui_never_visible) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::refresh_git_sha_if_default(&mut st.report);
            (
                st.report.clone(),
                st.breadcrumbs.iter().cloned().collect(),
                st.last_gpu_error.clone(),
                st.last_ui_never_visible.clone(),
            )
        };

        LiveDiagnosticsSnapshot {
            plugin_id: report.plugin_id,
            plugin_name: report.plugin_name,
            plugin_version: report.plugin_version,
            git_sha: report.git_sha,
            monorepo_sha: report.monorepo_sha,
            format: report.format,
            host_name: report.host_name,
            host_process: report.host_process,
            os: report.os,
            os_version: report.os_version,
            cpu_arch: report.cpu_arch,
            cpu_model: report.cpu_model,
            cpu_cores: report.cpu_cores,
            ram_mb: report.ram_mb,
            gpu_backend: report.gpu_backend,
            gpu_adapter: report.gpu_adapter,
            gpu_driver_version: report.gpu_driver_version,
            gpu_vram_mb: report.gpu_vram_mb,
            swapchain_mode: report.swapchain_mode,
            display_hz: report.display_hz,
            display_scale_pct: report.display_scale_pct,
            pacer_mode: report.pacer_mode,
            last_milestone: report.last_milestone,
            gpu_error,
            ui_never_visible,
            blocks_done,
            set_processing_count,
            audio_perf,
            auto_upload_enabled,
            endpoint_configured,
            log_dir,
            pending_reports,
            submitted_reports,
            breadcrumbs,
        }
    }

    fn completed_blocks(&self) -> u64 {
        self.audio_perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, |t| t.completed_block_count())
    }

    /// Cold watchdog check: returns `true` when the attached [`AudioPerfTracker`] has a
    /// completed first audio block waiting to disarm the startup sentinel. Uses `try_lock`
    /// so it never blocks while holding the watchdog registry mutex.
    pub(crate) fn has_pending_audio_ok(&self) -> bool {
        self.audio_perf
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|t| t.has_pending_first_block_ok()))
            .unwrap_or(false)
    }

    /// Cold watchdog helper: atomically consumes the pending first-block-ok signal (`1 -> 2`).
    pub(crate) fn take_pending_audio_ok(&self) -> bool {
        self.audio_perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|t| t.take_pending_first_block_ok())
    }

    /// Fast caller-thread gate with zero filesystem syscalls (`stat`/`read`).
    /// The background writer thread re-checks `config.json` opt-out before writing.
    fn capture_allowed_fast(&self) -> bool {
        self.enabled
            && !diagnostics_disabled()
            && !transport::is_dev_tool_host(&self.host_process)
            && (self.allow_test_harness || !platform::running_under_test_harness())
    }

    fn capture_allowed(&self) -> bool {
        self.enabled
            && report_allowed_for_host_in(
                &self.base_dir,
                &self.host_process,
                self.allow_test_harness,
            )
    }

    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "uses SessionInner::test_writer under cfg(test)"
        )
    )]
    fn submit_io_job(&self, job: writer::DiagIoJob) -> writer::SubmitOutcome {
        #[cfg(test)]
        if let Some(ref custom_writer) = self.test_writer {
            return custom_writer.submit(job);
        }
        writer::submit(job)
    }

    fn enqueue_sentinel_write(&self, body: String) {
        let _ = self.submit_io_job(writer::DiagIoJob::WriteSentinel {
            base_dir: self.base_dir.clone(),
            path: self.sentinel_path.clone(),
            body: body.into_bytes(),
            host_process: self.host_process.clone(),
            allow_test_harness: self.allow_test_harness,
        });
    }

    fn enqueue_sentinel_remove(&self) {
        let _ = self.submit_io_job(writer::DiagIoJob::RemoveSentinel {
            path: self.sentinel_path.clone(),
        });
    }

    fn enqueue_report_write(
        &self,
        dst: PathBuf,
        report: DiagnosticsReport,
        body: String,
    ) -> writer::SubmitOutcome {
        self.enqueue_report_write_with_epoch(dst, report, body, 0)
    }

    fn enqueue_report_write_with_epoch(
        &self,
        dst: PathBuf,
        report: DiagnosticsReport,
        body: String,
        consent_epoch: u64,
    ) -> writer::SubmitOutcome {
        self.submit_io_job(writer::DiagIoJob::WriteReport {
            base_dir: self.base_dir.clone(),
            dir: self.dir.clone(),
            path: dst,
            body: body.into_bytes(),
            report: Box::new(report),
            allow_test_harness: self.allow_test_harness,
            consent_epoch,
        })
    }

    fn record_ui_health_at(&self, mut record: UiHealthRecord, now_ms: u64) -> UiHealthOutcome {
        let consent_epoch = transport::ui_health_consent_epoch();
        if !self.enabled
            || !ui_health_allowed_for_host_in(
                &self.base_dir,
                &self.host_process,
                self.allow_test_harness,
            )
            || transport::is_ui_health_stale_for_watermark(&self.base_dir, now_ms)
        {
            return UiHealthOutcome::SuppressedOptOut;
        }

        record.reason = sanitize_ui_health_token(&record.reason);
        record.stage = sanitize_ui_health_stage(&record.stage);
        record.evidence_class = sanitize_ui_health_token(&record.evidence_class);
        record.suppressed_count = record.suppressed_count.min(MAX_UI_HEALTH_SUPPRESSED_COUNT);
        let mut clean_record = record;
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let seq = NEXT_REPORT_SEQ.fetch_add(1, Ordering::Relaxed);

        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut limiter = self
            .ui_health_limiter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let key: UiHealthCooldownKey = (
            st.report.plugin_id.clone(),
            clean_record.detector,
            clean_record.reason.clone(),
            clean_record.window_role,
        );

        let pending_suppressed = if let Some(entry) = limiter.cooldowns.get_mut(&key) {
            if now_ms.saturating_sub(entry.last_reported_ms) < UI_HEALTH_COOLDOWN_MS {
                entry.suppressed_count = entry
                    .suppressed_count
                    .saturating_add(1)
                    .min(MAX_UI_HEALTH_SUPPRESSED_COUNT);
                return UiHealthOutcome::SuppressedCooldown;
            }
            entry.suppressed_count
        } else {
            0
        };

        while st
            .ui_health_emitted_ms
            .front()
            .is_some_and(|&ts| now_ms.saturating_sub(ts) >= UI_HEALTH_SESSION_WINDOW_MS)
        {
            st.ui_health_emitted_ms.pop_front();
        }
        if st.ui_health_emitted_ms.len() >= UI_HEALTH_SESSION_CAP {
            return UiHealthOutcome::SuppressedCap;
        }

        while limiter
            .process_emitted_ms
            .front()
            .is_some_and(|&ts| now_ms.saturating_sub(ts) >= UI_HEALTH_PROCESS_WINDOW_MS)
        {
            limiter.process_emitted_ms.pop_front();
        }
        if limiter.process_emitted_ms.len() >= UI_HEALTH_PROCESS_CAP {
            return UiHealthOutcome::SuppressedCap;
        }

        clean_record.suppressed_count = clean_record
            .suppressed_count
            .saturating_add(pending_suppressed)
            .min(MAX_UI_HEALTH_SUPPRESSED_COUNT);

        // Revalidate consent epoch before enqueueing so a concurrent opt-out cannot slip through.
        if transport::ui_health_consent_epoch() != consent_epoch {
            return UiHealthOutcome::SuppressedOptOut;
        }

        Self::refresh_git_sha_if_default(&mut st.report);
        let mut report = st.report.clone();
        report.kind = ReportKind::UiHealth;
        report.report_id = format!(
            "ui-health-{now_ms}-{}-{}-{seq}",
            report.pid, report.instance_id
        );
        report.host_name = transport::redact_ui_health_metadata(&report.host_name);
        report.host_process = transport::redact_ui_health_metadata(&report.host_process);
        report.gpu_backend = sanitize_ui_health_backend(&report.gpu_backend);
        report.gpu_adapter = transport::redact_ui_health_metadata(&report.gpu_adapter);
        report.gpu_driver_version =
            transport::redact_ui_health_metadata(&report.gpu_driver_version);
        report.swapchain_mode = sanitize_ui_health_mode(&report.swapchain_mode);
        report.pacer_mode = sanitize_ui_health_mode(&report.pacer_mode);
        report.detected_at_ms = now_ms;
        report.process_uptime_ms = now_ms.saturating_sub(report.started_at_ms);
        report.blocks_done = blocks_done;
        report.set_processing_count = set_processing_count;
        report.last_milestone = format!("ui.health.{}", clean_record.detector.as_str());
        report.last_milestone_at_ms = now_ms;
        report.elapsed_since_milestone_ms = 0;
        report.exit_class.clear();
        report.native_report_id.clear();
        report.breadcrumbs = project_ui_health_breadcrumbs(st.breadcrumbs.iter().cloned());
        report.panic = None;
        report.native_crash = None;
        report.audio_perf = None;
        report.ui_never_visible = None;
        report.gpu_error = None;
        report.ui_health = Some(clean_record);
        report.recent_frame_ms.clear();
        report.hang_frames.clear();
        report.recovered_after_ms = None;

        let dst = self.dir.join(format!("{}.json", report.report_id));
        let body = json::serialize_report(&report);
        let outcome = self.enqueue_report_write_with_epoch(dst, report, body, consent_epoch);
        if !outcome.is_accepted() {
            return UiHealthOutcome::QueueRejected;
        }

        // Commit cooldown and rolling cap latches strictly after confirmed enqueue.
        if !limiter.cooldowns.contains_key(&key)
            && limiter.cooldowns.len() >= MAX_UI_HEALTH_COOLDOWN_KEYS
        {
            limiter
                .cooldowns
                .retain(|_, e| now_ms.saturating_sub(e.last_reported_ms) < UI_HEALTH_COOLDOWN_MS);
            if limiter.cooldowns.len() >= MAX_UI_HEALTH_COOLDOWN_KEYS
                && let Some(oldest_key) = limiter
                    .cooldowns
                    .iter()
                    .min_by_key(|(_, e)| e.last_reported_ms)
                    .map(|(k, _)| k.clone())
            {
                limiter.cooldowns.remove(&oldest_key);
            }
        }
        limiter.cooldowns.insert(
            key,
            UiHealthCooldownEntry {
                last_reported_ms: now_ms,
                suppressed_count: 0,
            },
        );
        limiter.process_emitted_ms.push_back(now_ms);
        st.ui_health_emitted_ms.push_back(now_ms);
        UiHealthOutcome::Reported
    }

    /// Checks dedup membership, global key cap, and per-session burst limit *before*
    /// inserting `key`, so burst-suppressed incidents are never permanently blacklisted.
    fn try_reserve_incident(
        set: &Mutex<HashSet<String>>,
        key: String,
        st: &mut SessionState,
        now_ms: u64,
    ) -> bool {
        let mut guard = set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.contains(&key) {
            return false;
        }
        if guard.len() >= MAX_EMITTED_INCIDENT_KEYS {
            SUPPRESSED_INCIDENTS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if !st.allow_non_fatal_incident(now_ms) {
            return false;
        }
        guard.insert(key)
    }

    fn backfill_git_sha(&self, sha: &str) {
        let capture = self.capture_allowed_fast();
        let compiled = compiled_git_sha();
        let (serialized, veh_meta) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.report.git_sha == sha {
                return;
            }
            if !st.report.git_sha.is_empty() && st.report.git_sha != compiled {
                return;
            }
            sha.clone_into(&mut st.report.git_sha);
            let body = if capture && st.sentinel_armed() {
                Some(json::serialize_report(&st.report))
            } else {
                None
            };
            (body, st.report.clone())
        };
        if let Some(body) = serialized {
            self.enqueue_sentinel_write(body);
        }
        if capture {
            self.publish_veh(&veh_meta);
        }
    }

    fn try_reserve_gpu_error(
        plugin_id: &str,
        stage: &str,
        code: i64,
        st: &mut SessionState,
        now_ms: u64,
    ) -> bool {
        let mut guard = emitted_gpu_incidents()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (stage.to_owned(), code);
        if let Some(seen) = guard.get(plugin_id)
            && (seen.contains(&key) || seen.len() >= MAX_GPU_ERRORS_PER_PLUGIN)
        {
            if seen.len() >= MAX_GPU_ERRORS_PER_PLUGIN && !seen.contains(&key) {
                SUPPRESSED_INCIDENTS.fetch_add(1, Ordering::Relaxed);
            }
            return false;
        }
        if !guard.contains_key(plugin_id) && guard.len() >= MAX_EMITTED_INCIDENT_KEYS {
            SUPPRESSED_INCIDENTS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if !st.allow_non_fatal_incident(now_ms) {
            return false;
        }
        guard.entry(plugin_id.to_owned()).or_default().insert(key)
    }

    fn backfill_monorepo_sha(&self, sha: &str) {
        let capture = self.capture_allowed_fast();
        let compiled = compiled_monorepo_sha();
        let serialized = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.report.monorepo_sha == sha {
                return;
            }
            if !st.report.monorepo_sha.is_empty() && st.report.monorepo_sha != compiled {
                return;
            }
            sha.clone_into(&mut st.report.monorepo_sha);
            if capture && st.sentinel_armed() {
                Some(json::serialize_report(&st.report))
            } else {
                None
            }
        };
        if let Some(body) = serialized {
            self.enqueue_sentinel_write(body);
        }
    }

    fn refresh_git_sha_if_default(report: &mut DiagnosticsReport) {
        if let Some(sha) = BUILD_GIT_SHA.get() {
            let compiled = compiled_git_sha();
            if report.git_sha.is_empty() || report.git_sha == compiled {
                sha.clone_into(&mut report.git_sha);
            }
        }
        if let Some(mono) = BUILD_MONOREPO_SHA.get() {
            let compiled = compiled_monorepo_sha();
            if report.monorepo_sha.is_empty() || report.monorepo_sha == compiled {
                mono.clone_into(&mut report.monorepo_sha);
            }
        }
    }

    fn record_milestone(&self, milestone: Milestone, detail: &str) {
        if milestone == Milestone::AudioProcessEnter
            && self.audio_sentinel_fast.load(Ordering::Acquire) != AUDIO_SENTINEL_IDLE
        {
            return;
        }
        let capture = self.capture_allowed_fast();
        let ts_ms = platform::now_unix_ms();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let detail = truncate_str(detail, MAX_DETAIL_CHARS);
        let veh_meta = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::refresh_git_sha_if_default(&mut st.report);
            // Ignore duplicate, cancelled, or out-of-order `AudioProcessEnter` before
            // mutating breadcrumbs or `last_milestone` so it can never clobber
            // `audio_process_ok`, an active editor milestone, or a concurrent disarm.
            if milestone == Milestone::AudioProcessEnter
                && (st.audio_sentinel != AudioSentinel::Idle
                    || self.audio_desired.load(Ordering::Acquire) != AUDIO_DESIRED_ARMED)
            {
                return;
            }
            st.report.blocks_done = blocks_done;
            st.report.set_processing_count = set_processing_count;
            st.report.process_uptime_ms = ts_ms.saturating_sub(st.report.started_at_ms);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms,
                milestone: milestone.as_str().to_owned(),
                detail,
            });
            // Keep an active editor-startup milestone intact when audio enters or completes
            // concurrently during editor open.
            let preserve_editor_milestone = matches!(
                milestone,
                Milestone::AudioProcessEnter | Milestone::AudioProcessOk
            ) && st.editor_armed;
            if !preserve_editor_milestone {
                milestone.as_str().clone_into(&mut st.report.last_milestone);
                st.report.last_milestone_at_ms = ts_ms;
            }
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();

            let op = match milestone {
                Milestone::FirstFramePresentOk
                | Milestone::EditorCloseOk
                | Milestone::PluginDestroyOk => {
                    st.disarm_audio();
                    st.editor_armed = false;
                    if milestone == Milestone::PluginDestroyOk {
                        st.destroyed = true;
                    }
                    if self.enabled {
                        SentinelOp::Remove
                    } else {
                        SentinelOp::None
                    }
                }
                Milestone::AudioProcessEnter => {
                    // Arm at most once per session (`Idle` was checked above).
                    if !st.destroyed && capture {
                        st.audio_sentinel = AudioSentinel::Armed;
                        SentinelOp::Write(json::serialize_report(&st.report))
                    } else {
                        st.audio_sentinel = AudioSentinel::Done;
                        SentinelOp::None
                    }
                }
                Milestone::AudioProcessOk => {
                    let was_armed = st.sentinel_armed();
                    st.audio_sentinel = AudioSentinel::Done;
                    if st.editor_armed {
                        // Editor open is still in flight; keep the sentinel armed for it and
                        // flush the `audio_process_ok` breadcrumb.
                        if capture {
                            SentinelOp::Write(json::serialize_report(&st.report))
                        } else {
                            SentinelOp::None
                        }
                    } else if was_armed && self.enabled {
                        SentinelOp::Remove
                    } else {
                        SentinelOp::None
                    }
                }
                Milestone::EditorOpenEnter => {
                    if !st.destroyed && capture {
                        st.editor_armed = true;
                        SentinelOp::Write(json::serialize_report(&st.report))
                    } else {
                        SentinelOp::None
                    }
                }
                _ => {
                    if capture && st.sentinel_armed() {
                        SentinelOp::Write(json::serialize_report(&st.report))
                    } else {
                        SentinelOp::None
                    }
                }
            };
            // Enqueue the sentinel mutation while holding `st` (leaf writer lock)
            // BEFORE publishing `audio_sentinel_fast` so no concurrent caller can
            // observe the updated fast state before the writer job is queued.
            match op {
                SentinelOp::Write(body) => {
                    self.enqueue_sentinel_write(body);
                }
                SentinelOp::Remove => {
                    self.enqueue_sentinel_remove();
                }
                SentinelOp::None => {}
            }
            self.audio_sentinel_fast
                .store(st.audio_sentinel.as_u8(), Ordering::Release);
            st.report.clone()
        };

        if capture {
            self.publish_veh(&veh_meta);
        }
    }

    #[inline]
    fn request_arm_audio_process(&self) {
        self.set_processing_count.fetch_add(1, Ordering::Relaxed);
        let state = self.audio_sentinel_fast.load(Ordering::Acquire);
        if state == AUDIO_SENTINEL_DONE {
            return;
        }
        let prev = self
            .audio_desired
            .swap(AUDIO_DESIRED_ARMED, Ordering::AcqRel);
        if prev != AUDIO_DESIRED_ARMED || state != AUDIO_SENTINEL_ARMED {
            watchdog::wake_now();
        }
    }

    #[inline]
    fn request_disarm_audio_process(&self) {
        let prev = self
            .audio_desired
            .swap(AUDIO_DESIRED_IDLE, Ordering::AcqRel);
        let state = self.audio_sentinel_fast.load(Ordering::Acquire);
        if state == AUDIO_SENTINEL_DONE {
            return;
        }
        if prev != AUDIO_DESIRED_IDLE || state == AUDIO_SENTINEL_ARMED {
            watchdog::wake_now();
        }
    }

    #[inline]
    fn needs_audio_reconcile(&self) -> bool {
        let state = self.audio_sentinel_fast.load(Ordering::Acquire);
        if state == AUDIO_SENTINEL_DONE {
            return false;
        }
        let desired = self.audio_desired.load(Ordering::Acquire);
        (desired == AUDIO_DESIRED_ARMED && state == AUDIO_SENTINEL_IDLE)
            || (desired == AUDIO_DESIRED_IDLE && state == AUDIO_SENTINEL_ARMED)
    }

    fn reconcile_audio_sentinel(&self) {
        for _ in 0..4 {
            let state = self.audio_sentinel_fast.load(Ordering::Acquire);
            if state == AUDIO_SENTINEL_DONE {
                return;
            }
            let desired = self.audio_desired.load(Ordering::Acquire);
            if desired == AUDIO_DESIRED_ARMED && state == AUDIO_SENTINEL_IDLE {
                self.record_milestone(Milestone::AudioProcessEnter, self.audio_enter_detail);
            } else if desired == AUDIO_DESIRED_IDLE && state == AUDIO_SENTINEL_ARMED {
                self.disarm_audio_process_inner(false);
            } else {
                return;
            }
        }
    }

    fn disarm_audio_process(&self) {
        // Clear any pending audio-thread arm request first, then serialize
        // against `self.state` if an arm was pending so an in-flight watchdog
        // reconcile cannot land a write after deactivate returns.
        let prev = self
            .audio_desired
            .swap(AUDIO_DESIRED_IDLE, Ordering::AcqRel);
        self.disarm_audio_process_inner(prev != AUDIO_DESIRED_IDLE);
    }

    fn disarm_audio_process_inner(&self, force_lock: bool) {
        if !force_lock && self.audio_sentinel_fast.load(Ordering::Acquire) != AUDIO_SENTINEL_ARMED {
            return;
        }
        let capture = self.capture_allowed_fast();
        let veh_meta = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.audio_sentinel != AudioSentinel::Armed {
                return;
            }
            st.audio_sentinel = AudioSentinel::Idle;
            if !st.editor_armed && st.report.last_milestone == Milestone::AudioProcessEnter.as_str()
            {
                let prev = st
                    .breadcrumbs
                    .iter()
                    .rev()
                    .find(|b| b.milestone != Milestone::AudioProcessEnter.as_str())
                    .map(|b| (b.milestone.clone(), b.ts_ms));
                if let Some((milestone, ts_ms)) = prev {
                    st.report.last_milestone = milestone;
                    st.report.last_milestone_at_ms = ts_ms;
                } else {
                    Milestone::PluginCreate
                        .as_str()
                        .clone_into(&mut st.report.last_milestone);
                    st.report.last_milestone_at_ms = st.report.started_at_ms;
                }
            }
            if !st.editor_armed && self.enabled {
                self.enqueue_sentinel_remove();
            }
            self.audio_sentinel_fast
                .store(AUDIO_SENTINEL_IDLE, Ordering::Release);
            st.report.clone()
        };
        if capture {
            self.publish_veh(&veh_meta);
        }
    }

    fn record_gpu_info(&self, backend: &str, adapter: &str, driver_version: &str) {
        let capture = self.capture_allowed_fast();
        let (serialized, veh_meta) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.report.gpu_backend = truncate_str(backend, 64);
            st.report.gpu_adapter = truncate_str(adapter, 128);
            st.report.gpu_driver_version = truncate_str(driver_version, 96);
            let body = if capture && st.sentinel_armed() {
                Some(json::serialize_report(&st.report))
            } else {
                None
            };
            (body, st.report.clone())
        };
        if let Some(body) = serialized {
            self.enqueue_sentinel_write(body);
        }
        if capture {
            self.publish_veh(&veh_meta);
        }
    }

    fn update_metadata_and_flush(&self, mutate: impl FnOnce(&mut DiagnosticsReport)) {
        let capture = self.capture_allowed_fast();
        let serialized = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mutate(&mut st.report);
            if capture && st.sentinel_armed() {
                Some(json::serialize_report(&st.report))
            } else {
                None
            }
        };
        if let Some(body) = serialized {
            self.enqueue_sentinel_write(body);
        }
    }

    fn record_gpu_details(&self, vram_mb: u64, shared_mem_mb: u64, vendor_id: u32, device_id: u32) {
        self.update_metadata_and_flush(|report| {
            report.gpu_vram_mb = vram_mb;
            report.gpu_shared_mem_mb = shared_mem_mb;
            report.gpu_vendor_id = vendor_id;
            report.gpu_device_id = device_id;
        });
    }

    fn record_display_info(&self, swapchain_mode: &str, display_hz: u32, display_scale_pct: u32) {
        let mode = truncate_str(swapchain_mode, 64);
        self.update_metadata_and_flush(|report| {
            report.swapchain_mode = mode;
            report.display_hz = display_hz;
            report.display_scale_pct = display_scale_pct;
        });
    }

    fn record_pacer_mode(&self, mode: &str) {
        let mode = truncate_str(mode, 64);
        self.update_metadata_and_flush(|report| {
            report.pacer_mode = mode;
        });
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
            st.disarm_audio();
            self.audio_sentinel_fast
                .store(st.audio_sentinel.as_u8(), Ordering::Release);
            st.editor_armed = false;
        }
        if self.enabled {
            self.enqueue_sentinel_remove();
        }
    }

    fn record_panic(&self, action: &str, location: &str, message: &str, backtrace: &str) {
        if !self.capture_allowed() {
            return;
        }
        let now_ms = platform::now_unix_ms();
        let seq = NEXT_REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let action_clean = truncate_str(action, 128);
        let location_clean = truncate_str(&transport::redact_text(location), 256);
        let audio_perf = self.current_audio_perf_summary();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let report = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let dedup_key = (action_clean.clone(), location_clean.clone());
            if st.emitted_panics.contains(&dedup_key) {
                return;
            }
            if st.emitted_panics.len() >= MAX_CAUGHT_PANICS_PER_SESSION {
                SUPPRESSED_INCIDENTS.fetch_add(1, Ordering::Relaxed);
                return;
            }
            st.emitted_panics.insert(dedup_key);
            Self::refresh_git_sha_if_default(&mut st.report);
            let mut r = st.report.clone();
            r.kind = ReportKind::Panic;
            r.report_id = format!("panic-{now_ms}-{}-{}-{seq}", r.pid, r.instance_id);
            r.detected_at_ms = now_ms;
            r.process_uptime_ms = now_ms.saturating_sub(r.started_at_ms);
            r.blocks_done = blocks_done;
            r.set_processing_count = set_processing_count;
            r.elapsed_since_milestone_ms = now_ms.saturating_sub(r.last_milestone_at_ms);
            r.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            r.audio_perf = audio_perf;
            r.panic = Some(PanicDetail {
                action: action_clean,
                thread: truncate_str(&thread_name, 128),
                location: location_clean,
                message: truncate_str(&transport::redact_text(message), 1024),
                backtrace: truncate_str(&transport::redact_text(backtrace), MAX_BACKTRACE_CHARS),
            });
            r
        };
        let filename = format!("{}.json", report.report_id);
        let dst = self.dir.join(filename);
        let body = json::serialize_report(&report);
        if write_unsynced(&dst, body.as_bytes()).is_ok() {
            prune_pending_reports(&self.dir);
        }
    }

    fn record_ui_never_visible(&self, detail: &UiNeverVisibleDetail<'_>) {
        let capture = self.capture_allowed_fast();
        let now_ms = platform::now_unix_ms();
        let seq = NEXT_REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        let backend_clean = truncate_str(&transport::redact_text(detail.backend), 64);
        let reason_clean = truncate_str(&transport::redact_text(detail.reason), MAX_DETAIL_CHARS);
        let crumb_detail = truncate_str(
            &format!(
                "open_ms={} shown={} busy={} hidden={} retry={} view={}x{} layer={}x{} drawable={}x{} scale={} view_hidden={} has_window={} occ=0x{:x} backend={} reason={}",
                detail.open_ms,
                detail.shown_frames,
                detail.busy_frames,
                detail.hidden_frames,
                detail.retry_frames,
                detail.view_w,
                detail.view_h,
                detail.layer_w,
                detail.layer_h,
                detail.drawable_w,
                detail.drawable_h,
                detail.scale_pct,
                detail.view_hidden,
                detail.has_window,
                detail.occlusion_bits,
                backend_clean,
                reason_clean,
            ),
            MAX_DETAIL_CHARS,
        );
        let record = UiNeverVisibleRecord {
            open_ms: detail.open_ms,
            shown_frames: detail.shown_frames,
            busy_frames: detail.busy_frames,
            hidden_frames: detail.hidden_frames,
            retry_frames: detail.retry_frames,
            view_hidden: detail.view_hidden,
            has_window: detail.has_window,
            occlusion_bits: detail.occlusion_bits,
            view_w: detail.view_w,
            view_h: detail.view_h,
            layer_w: detail.layer_w,
            layer_h: detail.layer_h,
            drawable_w: detail.drawable_w,
            drawable_h: detail.drawable_h,
            scale_pct: detail.scale_pct,
            backend: backend_clean,
            reason: reason_clean,
        };
        let audio_perf = self.current_audio_perf_summary();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let report = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.last_ui_never_visible.is_none() {
                st.last_ui_never_visible = Some(record.clone());
            }
            if !capture || st.ui_never_visible_emitted {
                return;
            }
            st.ui_never_visible_emitted = true;
            Self::refresh_git_sha_if_default(&mut st.report);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms: now_ms,
                milestone: "ui.never_visible".to_owned(),
                detail: crumb_detail,
            });
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            let mut r = st.report.clone();
            r.kind = ReportKind::UiNeverVisible;
            r.report_id = format!(
                "ui-never-visible-{now_ms}-{}-{}-{seq}",
                r.pid, r.instance_id
            );
            r.detected_at_ms = now_ms;
            r.process_uptime_ms = now_ms.saturating_sub(r.started_at_ms);
            r.blocks_done = blocks_done;
            r.set_processing_count = set_processing_count;
            "ui.never_visible".clone_into(&mut r.last_milestone);
            r.last_milestone_at_ms = now_ms;
            r.elapsed_since_milestone_ms = 0;
            r.audio_perf = audio_perf;
            r.ui_never_visible = Some(record);
            r
        };
        let dst = self.dir.join(format!("{}.json", report.report_id));
        let body = json::serialize_report(&report);
        let _ = self.enqueue_report_write(dst, report, body);
    }

    fn record_gpu_error(&self, detail: &GpuErrorDetail<'_>) {
        self.record_gpu_error_impl(detail, true);
    }

    fn record_gpu_failure(&self, stage: &str, detail: &str) {
        let structured = GpuErrorDetail {
            stage,
            message: detail,
            ..Default::default()
        };
        self.record_gpu_error_impl(&structured, false);
    }

    fn record_gpu_error_impl(&self, detail: &GpuErrorDetail<'_>, include_structured: bool) {
        let capture = self.capture_allowed_fast();
        let stage_clean = truncate_str(detail.stage, 64);
        let msg_clean = truncate_str(&transport::redact_text(detail.message), MAX_DETAIL_CHARS);
        let crumb_detail = if include_structured
            && (!detail.api_call.is_empty()
                || !detail.domain.is_empty()
                || detail.code != 0
                || !detail.action.is_empty())
        {
            let mut summary = String::new();
            if !detail.api_call.is_empty() {
                summary.push_str(&truncate_str(&transport::redact_text(detail.api_call), 48));
            }
            if !detail.domain.is_empty() {
                if !summary.is_empty() {
                    summary.push(' ');
                }
                summary.push_str(&truncate_str(&transport::redact_text(detail.domain), 48));
            }
            if detail.code != 0 {
                if !summary.is_empty() {
                    summary.push(' ');
                }
                let _ =
                    std::fmt::Write::write_fmt(&mut summary, format_args!("code={}", detail.code));
            }
            if !detail.action.is_empty() {
                if !summary.is_empty() {
                    summary.push(' ');
                }
                summary.push_str("action=");
                summary.push_str(&truncate_str(&transport::redact_text(detail.action), 32));
            }
            if !msg_clean.is_empty() {
                if !summary.is_empty() {
                    summary.push_str(": ");
                }
                summary.push_str(&msg_clean);
            }
            truncate_str(&summary, MAX_DETAIL_CHARS)
        } else {
            msg_clean.clone()
        };
        let structured_record = include_structured.then(|| GpuErrorRecord {
            stage: stage_clean.clone(),
            api_call: truncate_str(&transport::redact_text(detail.api_call), 64),
            domain: truncate_str(&transport::redact_text(detail.domain), 64),
            code: detail.code,
            pipeline_id: truncate_str(&transport::redact_text(detail.pipeline_id), 64),
            pixel_format: truncate_str(&transport::redact_text(detail.pixel_format), 64),
            prims: detail.prims,
            draws: detail.draws,
            atlas_size: detail.atlas_size,
            upload_bytes: detail.upload_bytes,
            staging_capacity: detail.staging_capacity,
            attempt: detail.attempt,
            action: truncate_str(&transport::redact_text(detail.action), 64),
            message: msg_clean.clone(),
        });
        let minimal_record = (!include_structured).then(|| GpuErrorRecord {
            stage: stage_clean.clone(),
            message: msg_clean,
            ..Default::default()
        });
        let now_ms = platform::now_unix_ms();
        let seq = NEXT_REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let report = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref rec) = structured_record {
                st.last_gpu_error = Some(rec.clone());
            } else if let Some(ref min_rec) = minimal_record {
                // Keep non-structured failures (`record_gpu_failure`) visible in live
                // diagnostics without clobbering a richer structured error (domain/code/api).
                let has_rich = st.last_gpu_error.as_ref().is_some_and(|existing| {
                    !existing.api_call.is_empty()
                        || !existing.domain.is_empty()
                        || existing.code != 0
                        || !existing.action.is_empty()
                });
                if !has_rich {
                    st.last_gpu_error = Some(min_rec.clone());
                }
            }
            if !capture {
                return;
            }
            Self::refresh_git_sha_if_default(&mut st.report);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms: now_ms,
                milestone: format!("gpu_failure:{stage_clean}"),
                detail: crumb_detail,
            });
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            let plugin_id = st.report.plugin_id.clone();
            if !Self::try_reserve_gpu_error(&plugin_id, &stage_clean, detail.code, &mut st, now_ms)
            {
                return;
            }
            let mut r = st.report.clone();
            r.kind = ReportKind::GpuFailure;
            r.report_id = format!("gpu-failure-{now_ms}-{}-{}-{seq}", r.pid, r.instance_id);
            r.detected_at_ms = now_ms;
            r.process_uptime_ms = now_ms.saturating_sub(r.started_at_ms);
            r.blocks_done = blocks_done;
            r.set_processing_count = set_processing_count;
            r.last_milestone = format!("gpu_failure:{stage_clean}");
            r.last_milestone_at_ms = now_ms;
            r.elapsed_since_milestone_ms = 0;
            r.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            r.gpu_error = structured_record;
            r
        };
        let dst = self.dir.join(format!("{}.json", report.report_id));
        let body = json::serialize_report(&report);
        let _ = self.enqueue_report_write(dst, report, body);
    }

    /// Drawing without a GPU is a state, not a fault: it only adds context to a later report.
    /// The GPU errors that lead here have their own [`ReportKind::GpuFailure`] report.
    fn record_software_render(&self, reason: &str, detail: &str) {
        if !self.capture_allowed_fast() {
            return;
        }
        let crumb = Breadcrumb {
            ts_ms: platform::now_unix_ms(),
            milestone: format!("software_render:{}", truncate_str(reason, 64)),
            detail: truncate_str(&transport::redact_text(detail), MAX_DETAIL_CHARS),
        };
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
            st.breadcrumbs.pop_front();
        }
        st.breadcrumbs.push_back(crumb);
        st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
    }

    /// Writes one immutable `<prefix>-*.json` report of `kind` and uploads it live, at most
    /// once per `(kind, plugin, dedup)` per process. The stage becomes the report's last
    /// milestone (`<kind>:<stage>`) so the server groups by it. When `sentinel_milestone` is
    /// `Some`, the breadcrumb and active sentinel record that finer-grained label (e.g.
    /// `hang:<stage>:<substage>`) while the incident report keeps `<kind>:<stage>`.
    #[allow(clippy::too_many_arguments)]
    fn record_incident(
        &self,
        kind: ReportKind,
        prefix: &str,
        stage: &str,
        detail: &str,
        dedup: &str,
        sentinel_milestone: Option<&str>,
        hang_extra: Option<(&[u32], &[String])>,
    ) {
        if !self.capture_allowed_fast() {
            return;
        }
        let stage_clean = truncate_str(stage, 64);
        let detail_clean = truncate_str(&transport::redact_text(detail), MAX_DETAIL_CHARS);
        let label = format!("{}:{stage_clean}", kind.as_str());
        let crumb_label = sentinel_milestone.map_or_else(
            || label.clone(),
            |s| format!("{}:{}", kind.as_str(), truncate_str(s, 64)),
        );
        let now_ms = platform::now_unix_ms();
        let seq = NEXT_REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        let audio_perf = self.current_audio_perf_summary();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let (sentinel_body, veh_meta, report) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::refresh_git_sha_if_default(&mut st.report);
            st.report.blocks_done = blocks_done;
            st.report.set_processing_count = set_processing_count;
            st.report.process_uptime_ms = now_ms.saturating_sub(st.report.started_at_ms);
            let elapsed_since_prev = now_ms.saturating_sub(st.report.last_milestone_at_ms);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms: now_ms,
                milestone: crumb_label.clone(),
                detail: detail_clean,
            });
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            let link_sentinel = sentinel_milestone.is_some();
            if link_sentinel {
                crumb_label.clone_into(&mut st.report.last_milestone);
                st.report.last_milestone_at_ms = now_ms;
            }
            // Update an armed sentinel (even when process-wide dedupe suppresses a duplicate
            // hang report) so a force-kill on this instance carries the hang stage.
            let sentinel_body = if link_sentinel && st.sentinel_armed() {
                Some(json::serialize_report(&st.report))
            } else {
                None
            };
            let veh_meta = link_sentinel.then(|| st.report.clone());
            let key = format!("{}\n{}\n{}", kind.as_str(), st.report.plugin_id, dedup);
            let emitted = EMITTED_INCIDENTS.get_or_init(|| Mutex::new(HashSet::new()));
            let report = if Self::try_reserve_incident(emitted, key, &mut st, now_ms) {
                let mut r = st.report.clone();
                r.kind = kind;
                r.report_id = format!("{prefix}-{now_ms}-{}-{}-{seq}", r.pid, r.instance_id);
                r.detected_at_ms = now_ms;
                r.process_uptime_ms = now_ms.saturating_sub(r.started_at_ms);
                r.blocks_done = blocks_done;
                r.set_processing_count = set_processing_count;
                r.elapsed_since_milestone_ms = elapsed_since_prev;
                r.last_milestone = label;
                r.last_milestone_at_ms = now_ms;
                r.audio_perf = audio_perf;
                if let Some((recent_ms, frames)) = hang_extra {
                    r.recent_frame_ms = recent_ms
                        .iter()
                        .copied()
                        .take(watchdog::RECENT_FRAME_RING_LEN)
                        .collect();
                    r.hang_frames = frames
                        .iter()
                        .take(veh::MAX_CALLER_RVAS)
                        .map(|f| truncate_str(&transport::redact_text(f), 128))
                        .collect();
                }
                Some(r)
            } else {
                None
            };
            (sentinel_body, veh_meta, report)
        };
        if let Some(body) = sentinel_body {
            self.enqueue_sentinel_write(body);
        }
        if let Some(meta) = veh_meta {
            self.publish_veh(&meta);
        }
        if let Some(report) = report {
            let dst = self.dir.join(format!("{}.json", report.report_id));
            let body = json::serialize_report(&report);
            let _ = self.enqueue_report_write(dst, report, body);
        }
    }

    fn record_hang_recovery(&self, stage: &str, recovered_after_ms: u64) {
        if !self.capture_allowed_fast() {
            return;
        }
        let now_ms = platform::now_unix_ms();
        let stage_clean = truncate_str(stage, 64);
        let serialized = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.breadcrumbs.len() >= MAX_BREADCRUMBS {
                st.breadcrumbs.pop_front();
            }
            st.breadcrumbs.push_back(Breadcrumb {
                ts_ms: now_ms,
                milestone: format!("hang_recovered:{stage_clean}"),
                detail: format!("recovered_after_ms={recovered_after_ms}"),
            });
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            st.report.recovered_after_ms = Some(recovered_after_ms);
            if st.sentinel_armed() {
                Some(json::serialize_report(&st.report))
            } else {
                None
            }
        };
        if let Some(body) = serialized {
            self.enqueue_sentinel_write(body);
        }
    }

    fn clear_on_destroy(&self) {
        let ts_ms = platform::now_unix_ms();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let was_armed = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let armed = st.sentinel_armed();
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
            st.report.process_uptime_ms = ts_ms.saturating_sub(st.report.started_at_ms);
            st.report.blocks_done = blocks_done;
            st.report.set_processing_count = set_processing_count;
            EXIT_CLASS_CLEAN.clone_into(&mut st.report.exit_class);
            st.report.breadcrumbs = st.breadcrumbs.iter().cloned().collect();
            st.disarm_audio();
            self.audio_desired
                .store(AUDIO_DESIRED_IDLE, Ordering::Release);
            self.audio_sentinel_fast
                .store(st.audio_sentinel.as_u8(), Ordering::Release);
            st.editor_armed = false;
            st.destroyed = true;
            armed
        };
        if self.enabled {
            self.enqueue_sentinel_remove();
            if was_armed {
                let _ = writer::flush(DESTROY_SENTINEL_FLUSH_TIMEOUT);
            }
        }
    }

    fn snapshot(&self) -> DiagnosticsReport {
        let audio_perf = self.current_audio_perf_summary();
        let blocks_done = self.completed_blocks();
        let set_processing_count = self.set_processing_count.load(Ordering::Relaxed);
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::refresh_git_sha_if_default(&mut st.report);
        st.report.audio_perf = audio_perf;
        st.report.blocks_done = blocks_done;
        st.report.set_processing_count = set_processing_count;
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
            process_start_id: report.process_start_id,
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
    /// Disk persistence is skipped whenever `report_allowed` is `false` (dev-tool host,
    /// test harness, `MOOSE_DIAGNOSTICS_DISABLE`, user opt-out, or Miri).
    #[must_use]
    pub fn begin(info: SessionInfo) -> Self {
        let root = default_diagnostics_root();
        let host_process = platform::host_process_name();
        let enabled = report_allowed_for_host_in(&root, &host_process, false);
        Self::begin_with_mode(&root, info, host_process, enabled, false)
    }

    /// Starts a diagnostics session rooted at `base_dir` (for deterministic tests or custom paths).
    #[must_use]
    pub fn begin_in(base_dir: &Path, info: SessionInfo) -> Self {
        let host_process = platform::host_process_name();
        let enabled = report_allowed_for_host_in(base_dir, &host_process, true);
        Self::begin_with_mode(base_dir, info, host_process, enabled, true)
    }

    #[cfg(test)]
    pub(crate) fn begin_in_for_host(
        base_dir: &Path,
        info: SessionInfo,
        host_process: &str,
    ) -> Self {
        let enabled = report_allowed_for_host_in(base_dir, host_process, true);
        Self::begin_with_mode(base_dir, info, host_process.to_owned(), enabled, true)
    }

    #[cfg(test)]
    pub(crate) fn begin_in_isolated(
        base_dir: &Path,
        info: SessionInfo,
        test_writer: Option<Arc<writer::AsyncDiagWriter>>,
        ui_health_limiter: Arc<Mutex<UiHealthProcessLimiter>>,
    ) -> Self {
        let host_process = platform::host_process_name();
        let enabled = report_allowed_for_host_in(base_dir, &host_process, true);
        Self::begin_with_deps(
            base_dir,
            info,
            host_process,
            enabled,
            true,
            ui_health_limiter,
            test_writer,
        )
    }

    fn begin_with_mode(
        base_dir: &Path,
        info: SessionInfo,
        host_process: String,
        enabled: bool,
        allow_test_harness: bool,
    ) -> Self {
        Self::begin_with_deps(
            base_dir,
            info,
            host_process,
            enabled,
            allow_test_harness,
            Arc::clone(global_ui_health_limiter()),
            #[cfg(test)]
            None,
        )
    }

    fn begin_with_deps(
        base_dir: &Path,
        info: SessionInfo,
        host_process: String,
        enabled: bool,
        allow_test_harness: bool,
        ui_health_limiter: Arc<Mutex<UiHealthProcessLimiter>>,
        #[cfg(test)] test_writer: Option<Arc<writer::AsyncDiagWriter>>,
    ) -> Self {
        let pid = platform::current_pid();
        let process_start_id = platform::current_process_start_id();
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
            monorepo_sha: truncate_str(&current_monorepo_sha(), 64),
            format: format_label(info.format).to_owned(),
            host_name: info.host_name,
            host_process: host_process.clone(),
            pid,
            process_start_id,
            instance_id,
            os: std::env::consts::OS.to_owned(),
            os_version: platform::os_version_string(),
            cpu_arch: std::env::consts::ARCH.to_owned(),
            cpu_model: truncate_str(&platform::cpu_model(), 128),
            cpu_cores: platform::cpu_cores(),
            ram_mb: platform::ram_mb(),
            gpu_backend: String::new(),
            gpu_adapter: String::new(),
            gpu_driver_version: String::new(),
            gpu_vram_mb: 0,
            gpu_shared_mem_mb: 0,
            gpu_vendor_id: 0,
            gpu_device_id: 0,
            swapchain_mode: String::new(),
            display_hz: 0,
            display_scale_pct: 0,
            pacer_mode: String::new(),
            started_at_ms: now_ms,
            detected_at_ms: 0,
            last_milestone: Milestone::PluginCreate.as_str().to_owned(),
            last_milestone_at_ms: now_ms,
            elapsed_since_milestone_ms: 0,
            exit_class: String::new(),
            process_uptime_ms: 0,
            blocks_done: 0,
            set_processing_count: 0,
            native_report_id: String::new(),
            breadcrumbs: vec![initial_crumb],
            panic: None,
            native_crash: None,
            audio_perf: None,
            ui_never_visible: None,
            gpu_error: None,
            ui_health: None,
            recent_frame_ms: Vec::new(),
            hang_frames: Vec::new(),
            recovered_after_ms: None,
        };

        // Do NOT arm or write the freeze sentinel on bare `plugin_create`: DAW scanners
        // and headless unloads otherwise flood `freeze_or_crash (plugin_create)` reports.
        // The sentinel arms on `EditorOpenEnter` or `AudioProcessEnter`.
        let inner = Arc::new(SessionInner {
            base_dir: base_dir.to_path_buf(),
            dir,
            sentinel_path,
            veh_crash_path,
            host_process,
            audio_enter_detail: format_detail(info.format),
            allow_test_harness,
            enabled,
            last_idle_visit_ms: AtomicU64::new(0),
            audio_sentinel_fast: AtomicU8::new(AUDIO_SENTINEL_IDLE),
            audio_desired: AtomicU8::new(AUDIO_DESIRED_IDLE),
            set_processing_count: AtomicU64::new(0),
            host_callback_probe: OnceLock::new(),
            audio_perf: Mutex::new(None),
            report_counts: Mutex::new(ReportCountCache::default()),
            ui_health_limiter,
            #[cfg(test)]
            test_writer,
            state: Mutex::new(SessionState {
                report: report.clone(),
                breadcrumbs,
                audio_sentinel: AudioSentinel::Idle,
                editor_armed: false,
                destroyed: false,
                incident_window_start_ms: now_ms,
                incident_window_count: 0,
                emitted_panics: HashSet::new(),
                ui_never_visible_emitted: false,
                last_gpu_error: None,
                last_ui_never_visible: None,
                ui_health_emitted_ms: VecDeque::new(),
            }),
        });

        if enabled {
            // Ensure the plugin dir exists so POSIX/VEH crash handlers (which cannot call
            // mkdir) can still write `native-crash-*.json` on faults during plugin_create.
            let _ = fs::create_dir_all(&inner.dir);
            veh::acquire_veh();
            inner.publish_veh(&report);
            watchdog::ensure_thread();
        }

        {
            let mut live = LIVE_SESSIONS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            live.retain(|w| w.strong_count() > 0);
            live.push(Arc::downgrade(&inner));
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
        if milestone == Milestone::AudioProcessEnter {
            self.inner
                .set_processing_count
                .fetch_add(1, Ordering::Relaxed);
            self.inner
                .audio_desired
                .store(AUDIO_DESIRED_ARMED, Ordering::Release);
        }
        self.inner.record_milestone(milestone, detail);
    }

    /// Audio-thread safe: requests arming the `AudioProcessEnter` freeze sentinel
    /// without allocating or acquiring locks.
    #[inline]
    pub fn request_arm_audio_process(&self) {
        self.inner.request_arm_audio_process();
    }

    /// Audio-thread safe: requests disarming a pending `AudioProcessEnter` sentinel
    /// without allocating or acquiring locks.
    #[inline]
    pub fn request_disarm_audio_process(&self) {
        self.inner.request_disarm_audio_process();
    }

    /// Cold-path (main thread): disarms a pending `AudioProcessEnter` sentinel when
    /// audio processing stops or deactivates before any audio block has completed,
    /// returning the audio sentinel to `Idle` so a later start can still catch genuine
    /// first-block crashes.
    pub fn disarm_audio_process(&self) {
        self.inner.disarm_audio_process();
    }

    /// Updates GPU backend, adapter, and driver version on this session.
    pub fn set_gpu_info(&self, backend: &str, adapter: &str, driver_version: &str) {
        self.inner.record_gpu_info(backend, adapter, driver_version);
    }

    /// Updates GPU VRAM, shared memory, and PCI vendor/device IDs on this session.
    pub fn record_gpu_details(
        &self,
        vram_mb: u64,
        shared_mem_mb: u64,
        vendor_id: u32,
        device_id: u32,
    ) {
        self.inner
            .record_gpu_details(vram_mb, shared_mem_mb, vendor_id, device_id);
    }

    /// Updates swapchain presentation mode, monitor refresh rate, and DPI scale on this session.
    pub fn record_display_info(
        &self,
        swapchain_mode: &str,
        display_hz: u32,
        display_scale_pct: u32,
    ) {
        self.inner
            .record_display_info(swapchain_mode, display_hz, display_scale_pct);
    }

    /// Updates the active frame pacer mode on this session.
    pub fn record_pacer_mode(&self, mode: &str) {
        self.inner.record_pacer_mode(mode);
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

    /// Records a `ui_never_visible` report once for this session.
    pub fn record_ui_never_visible(&self, detail: &UiNeverVisibleDetail<'_>) {
        self.inner.record_ui_never_visible(detail);
    }

    /// Records a structured GPU error for this session (deduped per `(stage, code)`, cap 8).
    pub fn record_gpu_error(&self, detail: &GpuErrorDetail<'_>) {
        self.inner.record_gpu_error(detail);
    }

    /// Records a non-fatal GPU failure for this session (backwards-compatible wrapper over
    /// [`Self::record_gpu_error`]).
    pub fn record_gpu_failure(&self, stage: &str, detail: &str) {
        self.inner.record_gpu_failure(stage, detail);
    }

    /// Notes that the editor draws without a GPU. Adds a breadcrumb, never a report.
    pub fn record_software_render(&self, reason: &str, detail: &str) {
        self.inner.record_software_render(reason, detail);
    }

    /// Returns the on-disk path of this session's active sentinel file.
    #[must_use]
    pub fn sentinel_path(&self) -> &Path {
        &self.inner.sentinel_path
    }

    /// Returns the sanitized plugin identifier recorded by this session (falling back
    /// `bundle_id -> clap_id -> name` just like [`SessionInfo::from_plugin_info`]).
    #[must_use]
    pub fn plugin_id(&self) -> String {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .report
            .plugin_id
            .clone()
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

/// Returns only the calling thread's TLS active session (never `PROCESS_ACTIVE_SESSION`).
pub(crate) fn tls_active_session() -> Option<SessionHandle> {
    THREAD_ACTIVE_SESSION.with(|slot| slot.borrow().clone())
}

/// Returns the thread-local active session, falling back to the process's most recently
/// created live session (if any).
#[must_use]
pub fn current_session() -> Option<SessionHandle> {
    if let Some(handle) = tls_active_session() {
        return Some(handle);
    }
    PROCESS_ACTIVE_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade()
        .map(SessionHandle)
}

/// Captures a [`LiveDiagnosticsSnapshot`] for the currently active session, if any.
///
/// Cold UI/host-thread path only; never call on audio threads.
#[must_use]
pub fn live_snapshot() -> Option<LiveDiagnosticsSnapshot> {
    current_session().map(|session| session.live_snapshot())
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

/// Records GPU VRAM, shared memory, and PCI vendor/device IDs against the currently active
/// session (no-op if none).
pub fn record_gpu_details(vram_mb: u64, shared_mem_mb: u64, vendor_id: u32, device_id: u32) {
    if let Some(session) = current_session() {
        session.record_gpu_details(vram_mb, shared_mem_mb, vendor_id, device_id);
    }
}

/// Records swapchain presentation mode, monitor refresh rate, and DPI scale against the
/// currently active session (no-op if none).
pub fn record_display_info(swapchain_mode: &str, display_hz: u32, display_scale_pct: u32) {
    if let Some(session) = current_session() {
        session.record_display_info(swapchain_mode, display_hz, display_scale_pct);
    }
}

/// Records the active frame pacer mode against the currently active session (no-op if none).
pub fn record_pacer_mode(mode: &str) {
    if let Some(session) = current_session() {
        session.record_pacer_mode(mode);
    }
}

/// Records a `ui_never_visible` report once per session against the currently active session
/// (no-op if none) when an editor opens without ever presenting a visible (`Shown`) frame.
pub fn record_ui_never_visible(detail: &UiNeverVisibleDetail<'_>) {
    #[cfg(miri)]
    {
        let _ = detail;
    }
    #[cfg(not(miri))]
    if let Some(session) = current_session() {
        session.record_ui_never_visible(detail);
    }
}

/// Records a structured GPU error against the currently active session (no-op if none;
/// deduplicated per `(plugin, stage, code)` with a cap of 8 distinct errors per plugin).
pub fn record_gpu_error(detail: &GpuErrorDetail<'_>) {
    #[cfg(miri)]
    {
        let _ = detail;
    }
    #[cfg(not(miri))]
    if let Some(session) = current_session() {
        session.record_gpu_error(detail);
    }
}

/// Records a non-fatal GPU failure (probe, swapchain attach, device-lost, or CPU fallback)
/// against the currently active session (no-op if none; backwards-compatible wrapper over
/// [`record_gpu_error`]).
pub fn record_gpu_failure(stage: &str, detail: &str) {
    #[cfg(miri)]
    {
        let _ = (stage, detail);
    }
    #[cfg(not(miri))]
    if let Some(session) = current_session() {
        session.record_gpu_failure(stage, detail);
    }
}

/// Notes on the currently active session (no-op if none) that the editor draws without a GPU.
/// Adds a breadcrumb, never a report.
pub fn record_software_render(reason: &str, detail: &str) {
    #[cfg(miri)]
    {
        let _ = (reason, detail);
    }
    #[cfg(not(miri))]
    if let Some(session) = current_session() {
        session.record_software_render(reason, detail);
    }
}

/// Records a recoverable framework or plugin error against the currently active session
/// (no-op if none; rate-limited once per `(plugin, stage)` per process).
///
/// Use for failures the user notices but that do not crash: a preset or sample that fails
/// to load, a state blob that cannot be parsed, a device that cannot be opened. `stage` is a
/// short stable dotted label (`state.load`, `sample.decode`); `detail` is free text (home
/// paths and emails are redacted). Cold path only, never the audio thread.
pub fn record_error(stage: &str, detail: &str) {
    #[cfg(miri)]
    {
        let _ = (stage, detail);
    }
    #[cfg(not(miri))]
    if let Some(session) = current_session() {
        session.record_error(stage, detail);
    }
}

/// Called by the watchdog thread strictly against the stalled probe's owning session.
pub(crate) fn record_hang(
    session: &SessionHandle,
    stage: &str,
    substage: Option<&str>,
    stalled_ms: u64,
    recent_frame_ms: &[u32],
    hang_frames: &[String],
) {
    let (sentinel_stage, detail, dedup) = match substage {
        Some(sub) if !sub.is_empty() => (
            format!("{stage}:{sub}"),
            format!(
                "no progress for {stalled_ms} ms inside {stage} (substage={sub}); {}",
                platform::display_server()
            ),
            format!("{stage}:{sub}"),
        ),
        _ => (
            stage.to_owned(),
            format!(
                "no progress for {stalled_ms} ms inside {stage}; {}",
                platform::display_server()
            ),
            stage.to_owned(),
        ),
    };
    session.0.record_incident(
        ReportKind::Hang,
        "hang",
        stage,
        &detail,
        &dedup,
        Some(&sentinel_stage),
        Some((recent_frame_ms, hang_frames)),
    );
}

/// Called by the watchdog thread when a stalled probe subsequently exits its scope and
/// recovers. Emits a single bounded `hang_recovered:<stage>` breadcrumb and records
/// `recovered_after_ms` on the session.
pub(crate) fn record_hang_recovery(session: &SessionHandle, stage: &str, recovered_after_ms: u64) {
    session.0.record_hang_recovery(stage, recovered_after_ms);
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
    capture_panic_boundary_with(action, fallback, body, |_| {})
}

/// Executes `body` under a silenced [`std::panic::catch_unwind`] boundary so the global panic
/// hook captures the real source location (`file:line:col`) without double-reporting.
///
/// If `body` panics, invokes `on_panic(msg)` and records the panic once against the active
/// diagnostics session before returning `fallback`. Cold / non-audio boundaries only.
pub fn capture_panic_boundary_with<R>(
    action: &str,
    fallback: R,
    body: impl FnOnce() -> R,
    on_panic: impl FnOnce(&str),
) -> R {
    // Ensure the silencing panic hook is installed on cold paths (e.g. factory COM methods
    // invoked before any plugin instance creates a `PanicLatch`) so panics are reported once
    // with their real `file:line:col` location instead of double-reporting via the global hook.
    crate::wrapper::quiet_panic_hook::install();
    // Silenced: this boundary records the panic itself, so the global hook must not.
    match crate::wrapper::quiet_panic_hook::silenced(|| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(body))
    }) {
        Ok(value) => value,
        Err(payload) => {
            let msg = extract_panic_payload(&payload);
            on_panic(msg);
            #[cfg(miri)]
            {
                let _ = action;
            }
            #[cfg(not(miri))]
            {
                let bt = format!("{}", Backtrace::force_capture());
                let location = crate::wrapper::quiet_panic_hook::with_location(|loc| {
                    let trimmed = loc.trim();
                    trimmed.strip_prefix("at ").unwrap_or(trimmed).to_owned()
                });
                let location = if location.is_empty() {
                    extract_location_from_backtrace(&bt)
                } else {
                    location
                };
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

/// Serializes cold audio-sentinel drain passes (`watchdog::run` and `flush_diagnostics`)
/// so a `flush_diagnostics()` caller never returns before a concurrent watchdog pass that
/// already claimed a pending transition (`audio_desired` or `first_block_ok`) has finished
/// submitting the resulting sentinel write/remove job to the async writer.
///
/// Cold path only — real-time audio threads never acquire this lock.
static AUDIO_DRAIN_LOCK: Mutex<()> = Mutex::new(());

/// Cold pass: reconciles every live session whose audio thread published a lock-free
/// `request_arm_audio_process` or `request_disarm_audio_process` transition.
fn drain_audio_sentinel_transitions() {
    let pending: Vec<Arc<SessionInner>> = {
        let mut live = LIVE_SESSIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        live.retain(|w| {
            let Some(inner) = w.upgrade() else {
                return false;
            };
            if inner.needs_audio_reconcile() {
                out.push(inner);
            }
            true
        });
        out
    };
    for session in pending {
        session.reconcile_audio_sentinel();
    }
}

/// Cold pass: drains both audio-sentinel arm/disarm requests and first-block-ok completions
/// under `AUDIO_DRAIN_LOCK` so all resulting writer jobs are enqueued before returning.
pub(crate) fn drain_audio_lifecycle_transitions() {
    let _guard = AUDIO_DRAIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    drain_audio_sentinel_transitions();
    watchdog::drain_audio_process_ok();
}

/// Flushes pending audio-sentinel transitions and queued non-fatal diagnostic writes on
/// the background writer thread up to a bounded timeout. Returns `true` if all queued
/// jobs finished before timing out.
#[must_use]
pub fn flush_diagnostics() -> bool {
    drain_audio_lifecycle_transitions();
    writer::flush(writer::DEFAULT_FLUSH_TIMEOUT)
}

/// Same as [`take_pending_crash_reports`], operating inside `base_dir`.
#[must_use]
pub fn take_pending_crash_reports_in(base_dir: &Path, plugin_id: &str) -> Vec<PendingCrashReport> {
    let _ = flush_diagnostics();
    let dir = base_dir.join(platform::sanitize_plugin_id(plugin_id));
    if !transport::is_ui_health_consent_allowed_in(base_dir) {
        purge_pending_ui_health_in_dir(&dir);
    }
    promote_stale_sentinels(&dir);
    // Purge corrupt and dev-tool/validator reports BEFORE retention pruning so they can
    // never evict older real user reports under MAX_PENDING_REPORTS.
    purge_invalid_or_dev_tool_reports(&dir);
    prune_pending_reports(&dir);
    load_pending_reports(base_dir, &dir)
}

/// Scans and passes every pending report for `plugin_id` to the callback installed via
/// [`install_report_handler`]. Returns the number of reports dispatched.
#[must_use]
pub fn dispatch_pending_crash_reports(plugin_id: &str) -> usize {
    if !report_allowed() {
        return 0;
    }
    dispatch_pending_crash_reports_in(&default_diagnostics_root(), plugin_id)
}

/// Same as [`dispatch_pending_crash_reports`], operating inside `base_dir`.
#[must_use]
pub fn dispatch_pending_crash_reports_in(base_dir: &Path, plugin_id: &str) -> usize {
    let host_process = platform::host_process_name();
    if !report_allowed_for_host_in(base_dir, &host_process, true) {
        let dir = base_dir.join(platform::sanitize_plugin_id(plugin_id));
        purge_pending_ui_health_in_dir(&dir);
        return 0;
    }
    let handler = REPORT_HANDLER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(handler) = handler else {
        return 0;
    };
    let batch_epoch = transport::ui_health_consent_epoch();
    let reports = take_pending_crash_reports_in(base_dir, plugin_id);
    let mut count = 0usize;
    for report in reports {
        if report.report.kind == ReportKind::UiHealth
            && (transport::ui_health_consent_epoch() != batch_epoch
                || !ui_health_allowed_for_host_in(base_dir, &report.report.host_process, true)
                || transport::is_ui_health_stale_for_watermark(
                    base_dir,
                    report.report.detected_at_ms,
                ))
        {
            let _ = report.discard();
            continue;
        }
        handler(report);
        count += 1;
    }
    count
}

fn max_pending_ui_health_detected_ms_in_dir(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut max_ms = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if has_json_extension(name)
            && name.starts_with("ui-health-")
            && let Ok(bytes) = fs::read(&path)
            && let Some(report) = json::parse_report(&bytes)
        {
            max_ms = max_ms.max(report.detected_at_ms);
        }
    }
    max_ms
}

pub(crate) fn max_pending_ui_health_detected_ms_in_root(base_dir: &Path) -> u64 {
    let mut max_ms = max_pending_ui_health_detected_ms_in_dir(base_dir);
    let Ok(entries) = fs::read_dir(base_dir) else {
        return max_ms;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            max_ms = max_ms.max(max_pending_ui_health_detected_ms_in_dir(&path));
        }
    }
    max_ms
}

pub(crate) fn purge_pending_ui_health_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if has_json_extension(name) && name.starts_with("ui-health-") {
            let _ = fs::remove_file(&path);
        }
    }
}

pub(crate) fn purge_pending_ui_health_in_root(base_dir: &Path) {
    purge_pending_ui_health_in_dir(base_dir);
    let Ok(entries) = fs::read_dir(base_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            purge_pending_ui_health_in_dir(&path);
        }
    }
}

fn purge_invalid_or_dev_tool_reports(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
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
        if transport::is_dev_tool_host(&report.host_process) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn has_json_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

#[cfg(not(miri))]
fn count_reports_in_dir(dir: &Path) -> (usize, usize) {
    let pending = fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| {
                let is_file = entry.file_type().map_or(true, |ft| !ft.is_dir());
                is_file
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(is_pending_report_filename)
            })
            .count()
    });
    let submitted = fs::read_dir(dir.join("submitted")).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| {
                let is_file = entry.file_type().map_or(true, |ft| !ft.is_dir());
                is_file && entry.file_name().to_str().is_some_and(has_json_extension)
            })
            .count()
    });
    (pending, submitted)
}

fn promote_stale_sentinels(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    let now_ms = platform::now_unix_ms();

    // First pass: index corroborating native crash and panic reports by `(pid, process_start_id)`
    // so promoted sentinels are accurately classified instead of crying wolf on host scanners.
    let mut native_by_pid_start: HashMap<(u32, u64), String> = HashMap::new();
    let mut native_by_pid_started: HashMap<(u32, u64), String> = HashMap::new();
    let mut panic_by_pid_start: HashSet<(u32, u64)> = HashSet::new();
    let mut panic_by_pid_started: HashSet<(u32, u64)> = HashSet::new();

    for path in &paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !has_json_extension(name) {
            continue;
        }
        let is_native = name.starts_with("native-crash-");
        let is_panic = name.starts_with("panic-");
        if !is_native && !is_panic {
            continue;
        }
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let Some(rep) = json::parse_report(&bytes) else {
            continue;
        };
        if is_native {
            if rep.process_start_id != 0 {
                native_by_pid_start
                    .entry((rep.pid, rep.process_start_id))
                    .or_insert_with(|| rep.report_id.clone());
            }
            if rep.started_at_ms != 0 {
                native_by_pid_started
                    .entry((rep.pid, rep.started_at_ms))
                    .or_insert(rep.report_id);
            }
        } else {
            if rep.process_start_id != 0 {
                panic_by_pid_start.insert((rep.pid, rep.process_start_id));
            }
            if rep.started_at_ms != 0 {
                panic_by_pid_started.insert((rep.pid, rep.started_at_ms));
            }
        }
    }

    for path in paths {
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
        if transport::is_dev_tool_host(&report.host_process) {
            let _ = fs::remove_file(&path);
            continue;
        }
        if platform::process_is_alive(report.pid, report.process_start_id) {
            continue;
        }
        // The process ended while nothing of ours was running: a scanner or the user closed it.
        // Crashes in our own code have a native crash report, so this file says nothing.
        // `first_frame_submitted` intentionally keeps the editor-startup sentinel armed until
        // `first_frame_present_ok`, so it must be preserved and promoted just like `*_enter`.
        let is_editor_startup = report.last_milestone == Milestone::EditorOpenEnter.as_str()
            || report.last_milestone == Milestone::WindowCreateEnter.as_str()
            || report.last_milestone == Milestone::GpuProbeEnter.as_str()
            || report.last_milestone == Milestone::SwapchainAttachEnter.as_str()
            || report.last_milestone == Milestone::FirstFrameSubmitted.as_str();
        if !(report.last_milestone.ends_with("_enter")
            || report.last_milestone == Milestone::FirstFrameSubmitted.as_str()
            || report.last_milestone.starts_with("hang:"))
        {
            let _ = fs::remove_file(&path);
            continue;
        }

        let observed_uptime = report.process_uptime_ms.max(
            report
                .last_milestone_at_ms
                .saturating_sub(report.started_at_ms),
        );
        report.process_uptime_ms = observed_uptime;
        report.detected_at_ms = now_ms.max(report.last_milestone_at_ms);
        report.elapsed_since_milestone_ms = report
            .detected_at_ms
            .saturating_sub(report.last_milestone_at_ms);

        let matched_native = if report.process_start_id != 0 {
            native_by_pid_start
                .get(&(report.pid, report.process_start_id))
                .or_else(|| {
                    (report.started_at_ms != 0)
                        .then(|| native_by_pid_started.get(&(report.pid, report.started_at_ms)))
                        .flatten()
                })
        } else if report.started_at_ms != 0 {
            native_by_pid_started.get(&(report.pid, report.started_at_ms))
        } else {
            None
        };

        let matched_panic = (report.process_start_id != 0
            && panic_by_pid_start.contains(&(report.pid, report.process_start_id)))
            || (report.started_at_ms != 0
                && panic_by_pid_started.contains(&(report.pid, report.started_at_ms)));

        let prefix = if let Some(native_id) = matched_native {
            EXIT_CLASS_NATIVE_CRASH.clone_into(&mut report.exit_class);
            native_id.clone_into(&mut report.native_report_id);
            report.kind = ReportKind::FreezeOrCrash;
            "freeze-or-crash"
        } else if report.last_milestone.starts_with("hang:") || matched_panic || is_editor_startup {
            // Editor startup freezes (`editor_open_enter` / `window_create_enter` /
            // `gpu_probe_enter` / `swapchain_attach_enter` / `first_frame_submitted`) stop
            // advancing `process_uptime_ms` at the milestone; never demote them to
            // `unclean_exit` / `short_lived`.
            EXIT_CLASS_UNKNOWN.clone_into(&mut report.exit_class);
            report.kind = ReportKind::FreezeOrCrash;
            "freeze-or-crash"
        } else if observed_uptime < SHORT_LIVED_UPTIME_MS {
            EXIT_CLASS_SHORT_LIVED.clone_into(&mut report.exit_class);
            report.kind = ReportKind::UncleanExit;
            "unclean-exit"
        } else {
            EXIT_CLASS_UNKNOWN.clone_into(&mut report.exit_class);
            report.kind = ReportKind::UncleanExit;
            "unclean-exit"
        };

        report.report_id = format!(
            "{prefix}-{}-{}-{}",
            report.detected_at_ms, report.pid, report.instance_id
        );
        let dst = dir.join(format!("{}.json", report.report_id));
        let body = json::serialize_report(&report);
        if write_unsynced(&dst, body.as_bytes()).is_ok() {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Single centralized gate governing whether diagnostics persistence, handler dispatch,
/// or upload are permitted for `host_process`.
pub(crate) fn report_allowed_eval(
    host_process: &str,
    diag_disabled: bool,
    under_test_harness: bool,
    auto_upload_on: bool,
) -> bool {
    !diag_disabled
        && !transport::is_dev_tool_host(host_process)
        && !under_test_harness
        && auto_upload_on
}

pub(crate) fn report_allowed_for_host_in(
    base_dir: &Path,
    host_process: &str,
    allow_test_harness: bool,
) -> bool {
    let under_test = !allow_test_harness && platform::running_under_test_harness();
    report_allowed_eval(
        host_process,
        diagnostics_disabled(),
        under_test,
        transport::is_auto_upload_enabled_in(base_dir),
    )
}

pub(crate) fn ui_health_allowed_for_host_in(
    base_dir: &Path,
    host_process: &str,
    allow_test_harness: bool,
) -> bool {
    let under_test = !allow_test_harness && platform::running_under_test_harness();
    report_allowed_eval(
        host_process,
        diagnostics_disabled(),
        under_test,
        transport::is_ui_health_consent_allowed_in(base_dir),
    )
}

pub(crate) fn report_allowed_for_host(host_process: &str, allow_test_harness: bool) -> bool {
    report_allowed_for_host_in(
        &default_diagnostics_root(),
        host_process,
        allow_test_harness,
    )
}

pub(crate) fn report_allowed() -> bool {
    report_allowed_for_host(&platform::host_process_name(), false)
}

/// Dispatches any pending crash, freeze, VEH, or GPU-failure reports for `plugin_id` at most
/// once per process.
///
/// Enforces `report_allowed` before invoking either a custom [`install_report_handler`]
/// callback or background HTTPS upload. Legacy validator/dev-tool reports found on disk are
/// discarded so they never evict real user reports under [`MAX_PENDING_REPORTS`].
///
/// Must only be called off the audio thread (e.g. right after `Plugin::create_for`).
pub fn auto_dispatch_pending_reports(plugin_id: &str) {
    let host_process = platform::host_process_name();
    auto_dispatch_pending_reports_impl(
        &default_diagnostics_root(),
        plugin_id,
        &host_process,
        false,
        true,
    );
}

fn auto_dispatch_pending_reports_impl(
    base_dir: &Path,
    plugin_id: &str,
    host_process: &str,
    allow_test_harness: bool,
    dedupe_once: bool,
) {
    if !report_allowed_for_host_in(base_dir, host_process, allow_test_harness) {
        let dir = base_dir.join(platform::sanitize_plugin_id(plugin_id));
        purge_pending_ui_health_in_dir(&dir);
        return;
    }

    if dedupe_once {
        let key = platform::sanitize_plugin_id(plugin_id);
        let mut dispatched = auto_dispatched_plugins()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !dispatched.insert(key) {
            return;
        }
    }

    let has_custom = REPORT_HANDLER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some();
    if has_custom {
        let _ = dispatch_pending_crash_reports_in(base_dir, plugin_id);
        return;
    }

    if !transport::auto_upload_allowed() {
        return;
    }
    let Some(endpoint) = transport::resolved_endpoint() else {
        return;
    };
    let batch_epoch = transport::ui_health_consent_epoch();
    let pending = take_pending_crash_reports_in(base_dir, plugin_id);
    if pending.is_empty() {
        return;
    }

    let upload_base_dir = base_dir.to_path_buf();
    // Pin the loaded plugin DLL/SO before spawning a detached background uploader so a DAW
    // scanner calling FreeLibrary/dlclose cannot unmap code while the thread is in flight.
    crate::tasks::pin_module_for_shared_workers();
    let _ = std::thread::Builder::new()
        .name("moose-diag-upload".into())
        .spawn(move || {
            for item in pending {
                let _ = upload_pending_report_item(
                    &upload_base_dir,
                    item,
                    allow_test_harness,
                    batch_epoch,
                    || {},
                    |body| transport::post_json(&endpoint, body),
                );
            }
        });
}

fn upload_pending_report_item(
    base_dir: &Path,
    item: PendingCrashReport,
    allow_test_harness: bool,
    consent_epoch: u64,
    after_envelope: impl FnOnce(),
    send: impl FnOnce(&[u8]) -> bool,
) -> bool {
    if transport::is_dev_tool_host(&item.report.host_process) {
        let _ = item.discard();
        return false;
    }
    let Some((_id, envelope)) = transport::build_v2_envelope(&item.report) else {
        return false;
    };
    after_envelope();
    // Final consent/epoch/watermark gate immediately before transport dispatch so any
    // opt-out racing with envelope construction cancels the upload and discards the file.
    if item.report.kind == ReportKind::UiHealth
        && (consent_epoch != transport::ui_health_consent_epoch()
            || !ui_health_allowed_for_host_in(
                base_dir,
                &item.report.host_process,
                allow_test_harness,
            )
            || transport::is_ui_health_stale_for_watermark(base_dir, item.report.detected_at_ms))
    {
        let _ = item.discard();
        return false;
    }
    if send(envelope.as_bytes()) {
        let _ = item.mark_submitted();
        true
    } else {
        false
    }
}

fn dispatch_live_report(
    base_dir: &Path,
    path: &Path,
    report: &DiagnosticsReport,
    allow_test_harness: bool,
    consent_epoch: u64,
) {
    dispatch_live_report_inner(
        base_dir,
        path,
        report,
        allow_test_harness,
        false,
        consent_epoch,
    );
}

fn dispatch_live_report_inner(
    base_dir: &Path,
    path: &Path,
    report: &DiagnosticsReport,
    allow_test_harness: bool,
    allow_handler_in_test: bool,
    consent_epoch: u64,
) {
    // Enforce the centralized gate BEFORE reading REPORT_HANDLER so dev-tool hosts,
    // test harnesses, and opted-out users never fire custom handlers or uploads.
    if report.kind == ReportKind::UiHealth {
        if consent_epoch != transport::ui_health_consent_epoch()
            || !ui_health_allowed_for_host_in(base_dir, &report.host_process, allow_test_harness)
            || transport::is_ui_health_stale_for_watermark(base_dir, report.detected_at_ms)
        {
            let _ = fs::remove_file(path);
            return;
        }
    } else if !report_allowed_for_host_in(base_dir, &report.host_process, allow_test_harness) {
        return;
    }
    if cfg!(miri) || (cfg!(test) && !allow_handler_in_test) {
        return;
    }

    let custom_handler = REPORT_HANDLER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(handler) = custom_handler {
        let Some(lease) = InFlightLease::try_acquire(path) else {
            return;
        };
        if report.kind == ReportKind::UiHealth
            && (consent_epoch != transport::ui_health_consent_epoch()
                || !ui_health_allowed_for_host_in(
                    base_dir,
                    &report.host_process,
                    allow_test_harness,
                )
                || transport::is_ui_health_stale_for_watermark(base_dir, report.detected_at_ms))
        {
            let _ = fs::remove_file(path);
            return;
        }
        handler(PendingCrashReport {
            report: report.clone(),
            path: path.to_path_buf(),
            _lease: lease,
        });
        return;
    }

    if cfg!(test) || !transport::auto_upload_allowed() {
        return;
    }
    let Some(endpoint) = transport::resolved_endpoint() else {
        return;
    };
    let Some(lease) = InFlightLease::try_acquire(path) else {
        return;
    };
    let item = PendingCrashReport {
        report: report.clone(),
        path: path.to_path_buf(),
        _lease: lease,
    };
    let upload_base_dir = base_dir.to_path_buf();

    // Pin the loaded plugin DLL/SO before spawning a detached background uploader so a DAW
    // scanner calling FreeLibrary/dlclose cannot unmap code while the thread is in flight.
    crate::tasks::pin_module_for_shared_workers();
    let _ = std::thread::Builder::new()
        .name("moose-diag-live".into())
        .spawn(move || {
            let _ = upload_pending_report_item(
                &upload_base_dir,
                item,
                allow_test_harness,
                consent_epoch,
                || {},
                |body| transport::post_json(&endpoint, body),
            );
        });
}

fn is_pending_report_filename(name: &str) -> bool {
    has_json_extension(name)
        && (name.starts_with("freeze-or-crash-")
            || name.starts_with("unclean-exit-")
            || name.starts_with("ui-never-visible-")
            || name.starts_with("ui-health-")
            || name.starts_with("panic-")
            || name.starts_with("native-crash-")
            || name.starts_with("gpu-failure-")
            || name.starts_with("software-render-")
            || name.starts_with("hang-")
            || name.starts_with("error-"))
}

fn load_pending_reports(base_dir: &Path, dir: &Path) -> Vec<PendingCrashReport> {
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
        let Some(lease) = InFlightLease::try_acquire(&path) else {
            continue;
        };
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Some(report) = json::parse_report(&bytes) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        if transport::is_dev_tool_host(&report.host_process) {
            let _ = fs::remove_file(&path);
            continue;
        }
        if report.kind == ReportKind::UiHealth
            && (!transport::is_ui_health_consent_allowed_in(base_dir)
                || transport::is_ui_health_stale_for_watermark(base_dir, report.detected_at_ms))
        {
            let _ = fs::remove_file(&path);
            continue;
        }
        out.push(PendingCrashReport {
            report,
            path,
            _lease: lease,
        });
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
    // Keep non-`ui-health` crash/hang/error reports ahead of `ui-health-*` files during
    // retention pruning so UI health telemetry never evicts crash evidence on disk.
    files.sort_by(|a, b| {
        let a_health = a.1.starts_with("ui-health-");
        let b_health = b.1.starts_with("ui-health-");
        a_health
            .cmp(&b_health)
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| b.1.cmp(&a.1))
    });
    for (_, _, old_path) in files.into_iter().skip(max_keep) {
        let _ = fs::remove_file(old_path);
    }
}

/// Not synced: a report must outlive this process, not the machine, and a
/// closing session waits only briefly for its sentinel.
pub(crate) fn write_unsynced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let options = crate::file::Options {
        no_sync: true,
        ..Default::default()
    };
    crate::file::write_with(path, options, |file| std::io::Write::write_all(file, bytes))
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
