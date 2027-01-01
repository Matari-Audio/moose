//! Hang watchdog: one cold background thread that notices when plugin code stops making
//! progress inside a probed scope (UI frame, audio block, host callback).
//!
//! A [`HangProbe`] is wait-free atomics. Entering a scope bumps a sequence counter and a depth
//! counter; leaving drops the depth. No clock read, lock, or allocation happens on the
//! probed thread, so probes are safe on the audio thread.
//!
//! The watchdog wakes every [`TICK_MS`]. A probe counts as stalled while its depth is
//! non-zero, it is not suspended, and its sequence has not moved since the previous tick.
//! Once a probe has been stalled for its threshold, one `hang` report is written and uploaded
//! against that probe's own bound session while the stall is still going on, so the report
//! exists even if the user then force-quits the host.
//!
//! Only stalls *inside our own code* are reported. A host that stops calling us (busy
//! project load, modal host dialog, minimised window) leaves depth at zero and never fires.
//! Synchronous modal OS dialogs invoked by plugin code (for example file pickers) can hold a
//! [`SuspendScope`] from [`HangProbe::suspend`] to pause hang counting until they return.

use super::lock_recover;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Process-unique non-zero thread token on non-Windows/Miri targets so `0 -> 1` owner-thread
/// scoping is exercised identically across all platforms and unit tests.
#[cfg(not(all(target_os = "windows", not(miri))))]
fn current_thread_token() -> u64 {
    static NEXT_TID: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TID: u64 = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    }
    TID.with(|id| *id)
}

/// Watchdog poll interval.
const TICK_MS: u64 = 500;
/// A tick that arrives this late means the machine slept or the process was stopped
/// (debugger, `SIGSTOP`); stall counters reset instead of firing.
const SUSPEND_GAP_MS: u64 = 2_500;

/// Stall threshold for UI frame / event handling.
pub const UI_HANG_MS: u64 = 5_000;
/// Stall threshold for one realtime audio block or latched audio-adjacent callback.
pub const AUDIO_HANG_MS: u64 = 3_000;
/// Stall threshold for one offline audio block (freewheeling render).
pub const OFFLINE_AUDIO_HANG_MS: u64 = 60_000;
/// Stall threshold for host main-thread callbacks (state load/save, activation).
pub const HOST_CALLBACK_HANG_MS: u64 = 10_000;

/// Maximum nested sub-stage tags retained per probe.
const STAGE_STACK_CAP: usize = 4;
/// Number of recent completed frame/scope durations retained per probe (lock-free atomic ring).
pub const RECENT_FRAME_RING_LEN: usize = 16;

/// Sentinel stored in `ProbeInner::stage_stack` when an external caller enters a
/// custom `&'static str` label that is not a predefined [`WatchdogStage`].
const CUSTOM_STAGE_ID: u16 = u16::MAX;
/// Sentinel used if the custom label slot was contended on the probed thread.
const CUSTOM_STAGE_FALLBACK_ID: u16 = u16::MAX - 1;

/// Predefined static watchdog sub-stage identifiers (`O(1)` lookup, zero runtime interning).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
#[non_exhaustive]
pub enum WatchdogStage {
    AudioProcess = 1,
    AudioStateApply = 2,
    AudioMidi = 3,
    AudioDsp = 4,
    AudioFft = 5,
    UiFrame = 6,
    UiLayout = 7,
    UiRender = 8,
    UiPresent = 9,
    HostCallback = 10,
    HostActivate = 11,
    HostStateLoad = 12,
    HostStateSave = 13,
    PresetDialog = 14,
    OsFilePicker = 15,
    UiEvents = 16,
    GpuAttach = 17,
    GpuFrame = 18,
    NextDrawable = 19,
    WaitCompleted = 20,
    ShaderCompile = 21,
    PsoCreate = 22,
    Present = 23,
    Map = 24,
    FenceWait = 25,
}

const WATCHDOG_STAGE_TABLE: [(WatchdogStage, &str); 25] = [
    (WatchdogStage::AudioProcess, "audio.process"),
    (WatchdogStage::AudioStateApply, "audio.state_apply"),
    (WatchdogStage::AudioMidi, "audio.midi"),
    (WatchdogStage::AudioDsp, "audio.dsp"),
    (WatchdogStage::AudioFft, "audio.fft"),
    (WatchdogStage::UiFrame, "ui.frame"),
    (WatchdogStage::UiLayout, "ui.layout"),
    (WatchdogStage::UiRender, "ui.render"),
    (WatchdogStage::UiPresent, "ui.present"),
    (WatchdogStage::HostCallback, "host.callback"),
    (WatchdogStage::HostActivate, "host.activate"),
    (WatchdogStage::HostStateLoad, "host.state_load"),
    (WatchdogStage::HostStateSave, "host.state_save"),
    (WatchdogStage::PresetDialog, "preset.dialog"),
    (WatchdogStage::OsFilePicker, "os.file_picker"),
    (WatchdogStage::UiEvents, "ui.events"),
    (WatchdogStage::GpuAttach, "gpu.attach"),
    (WatchdogStage::GpuFrame, "gpu.frame"),
    (WatchdogStage::NextDrawable, "gpu.next_drawable"),
    (WatchdogStage::WaitCompleted, "gpu.wait_completed"),
    (WatchdogStage::ShaderCompile, "gpu.shader_compile"),
    (WatchdogStage::PsoCreate, "gpu.pso_create"),
    (WatchdogStage::Present, "gpu.present"),
    (WatchdogStage::Map, "gpu.map"),
    (WatchdogStage::FenceWait, "gpu.fence_wait"),
];

impl WatchdogStage {
    /// Static human-readable label for this predefined stage.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        WATCHDOG_STAGE_TABLE[(self as usize) - 1].1
    }

    /// Resolves a numeric static stage ID back to its [`WatchdogStage`].
    #[must_use]
    pub const fn from_id(id: u16) -> Option<Self> {
        let Some(idx) = id.checked_sub(1) else {
            return None;
        };
        if (idx as usize) < WATCHDOG_STAGE_TABLE.len() {
            Some(WATCHDOG_STAGE_TABLE[idx as usize].0)
        } else {
            None
        }
    }

    /// Maps a known framework stage label to its static [`WatchdogStage`] ID.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        WATCHDOG_STAGE_TABLE
            .iter()
            .find_map(|&(stage, name)| (name == label).then_some(stage))
    }
}

pub(crate) struct ProbeInner {
    stage: &'static str,
    is_audio: bool,
    threshold_ms: u64,
    depth: AtomicU32,
    seq: AtomicU64,
    reported: AtomicBool,
    /// Set to `true` while a fired hang is still stalled; cleared once recovery is observed.
    hang_active: AtomicBool,
    /// Set wait-free by `HangScope::drop` when a previously stalled probe exits its scope.
    recovered_flag: AtomicBool,
    /// Ensures at most one recovery follow-up breadcrumb is emitted per hang incident.
    recovery_emitted: AtomicBool,
    suspended: AtomicU32,
    stage_depth: AtomicU32,
    stage_stack: [AtomicU16; STAGE_STACK_CAP],
    custom_stages: Mutex<[&'static str; STAGE_STACK_CAP]>,
    /// Lock-free atomic ring of the last 16 frame/scope durations in milliseconds.
    frame_durations_ms: [AtomicU32; RECENT_FRAME_RING_LEN],
    frame_duration_cursor: AtomicU64,
    /// Thread ID that transitioned this non-audio probe from depth `0 -> 1` (never overwritten
    /// on nested/concurrent `1 -> 2` enters). On Windows this is `GetCurrentThreadId()`; on
    /// other targets it is a process-unique monotonic thread token for cross-platform testing.
    owner_tid: AtomicU64,
    #[cfg(all(target_os = "windows", not(miri)))]
    owner_thread: Mutex<Option<super::veh::OwnedThreadHandle>>,
    #[cfg(test)]
    capture_attempts: AtomicU32,
    session: Mutex<Option<Weak<super::SessionInner>>>,
}

/// Cheap, cloneable stall probe. See the module docs.
#[derive(Clone)]
pub struct HangProbe(Arc<ProbeInner>);

impl std::fmt::Debug for HangProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HangProbe")
            .field("stage", &self.0.stage)
            .field("threshold_ms", &self.0.threshold_ms)
            .finish_non_exhaustive()
    }
}

/// RAII scope returned by [`HangProbe::enter`].
#[must_use = "the probe only covers the scope while this guard is alive"]
pub struct HangScope<'a> {
    inner: &'a ProbeInner,
    started_at: Option<Instant>,
}

impl Drop for HangScope<'_> {
    #[inline]
    fn drop(&mut self) {
        super::veh::leave_plugin_call();
        if let Some(started) = self.started_at {
            let ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            self.inner.push_frame_duration_ms(ms);
        }
        let prev = self.inner.depth.fetch_sub(1, Ordering::Release);
        if prev == 1 && self.inner.hang_active.load(Ordering::Acquire) {
            self.inner.recovered_flag.store(true, Ordering::Release);
            wake_now();
        }
    }
}

/// RAII scope returned by [`enter_host_callback_probe`].
#[must_use = "the probe only covers the scope while this guard is alive"]
pub(crate) struct HostCallbackScope(Arc<ProbeInner>);

impl Drop for HostCallbackScope {
    #[inline]
    fn drop(&mut self) {
        super::veh::leave_plugin_call();
        let prev = self.0.depth.fetch_sub(1, Ordering::Release);
        if prev == 1 && self.0.hang_active.load(Ordering::Acquire) {
            self.0.recovered_flag.store(true, Ordering::Release);
            wake_now();
        }
    }
}

/// RAII sub-stage guard returned by [`HangProbe::enter_stage`].
#[must_use = "the sub-stage tag only remains active while this guard is alive"]
pub struct StageScope<'a> {
    inner: &'a ProbeInner,
    slot: usize,
}

impl Drop for StageScope<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.slot < STAGE_STACK_CAP {
            self.inner.stage_stack[self.slot].store(0, Ordering::Release);
        }
        self.inner.stage_depth.fetch_sub(1, Ordering::Release);
    }
}

/// RAII suspension guard returned by [`HangProbe::suspend`].
#[must_use = "hang counting is only suspended while this guard is alive"]
pub struct SuspendScope<'a>(&'a ProbeInner);

impl Drop for SuspendScope<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.suspended.fetch_sub(1, Ordering::Release);
    }
}

impl HangProbe {
    /// Creates and registers a probe. Cold path: call on a host or UI thread, never on the
    /// audio thread (it allocates and may spawn the watchdog thread).
    ///
    /// Automatically binds to the calling thread's TLS active session (via
    /// `with_active_session`) when present — never to `PROCESS_ACTIVE_SESSION`. Call
    /// [`Self::bind_session`] to attach or override ownership explicitly.
    #[must_use]
    pub fn new(stage: &'static str, threshold_ms: u64) -> Self {
        let tls = super::tls_active_session().map(|s| Arc::downgrade(&s.0));
        Self::create(stage, threshold_ms, tls)
    }

    fn new_unbound(stage: &'static str, threshold_ms: u64) -> Self {
        Self::create(stage, threshold_ms, None)
    }

    /// Creates and registers a probe bound directly to `session`.
    /// Cold path: call on a host or UI thread, never on the audio thread.
    #[must_use]
    pub fn new_for_session(
        stage: &'static str,
        threshold_ms: u64,
        session: &super::SessionHandle,
    ) -> Self {
        Self::create(stage, threshold_ms, Some(Arc::downgrade(&session.0)))
    }

    fn create(
        stage: &'static str,
        threshold_ms: u64,
        session: Option<Weak<super::SessionInner>>,
    ) -> Self {
        let is_audio = stage.starts_with("audio.");
        let inner = Arc::new(ProbeInner {
            stage,
            is_audio,
            threshold_ms: threshold_ms.max(TICK_MS * 2),
            depth: AtomicU32::new(0),
            seq: AtomicU64::new(0),
            reported: AtomicBool::new(false),
            hang_active: AtomicBool::new(false),
            recovered_flag: AtomicBool::new(false),
            recovery_emitted: AtomicBool::new(false),
            suspended: AtomicU32::new(0),
            stage_depth: AtomicU32::new(0),
            stage_stack: [const { AtomicU16::new(0) }; STAGE_STACK_CAP],
            custom_stages: Mutex::new([""; STAGE_STACK_CAP]),
            frame_durations_ms: [const { AtomicU32::new(0) }; RECENT_FRAME_RING_LEN],
            frame_duration_cursor: AtomicU64::new(0),
            owner_tid: AtomicU64::new(0),
            #[cfg(all(target_os = "windows", not(miri)))]
            owner_thread: Mutex::new(None),
            #[cfg(test)]
            capture_attempts: AtomicU32::new(0),
            session: Mutex::new(session),
        });
        register(&inner);
        Self(inner)
    }

    /// Returns this probe's explicitly bound session (never falling back to
    /// `PROCESS_ACTIVE_SESSION`).
    #[cfg(not(miri))]
    pub(crate) fn bound_session(&self) -> Option<super::SessionHandle> {
        lock_recover(&self.0.session)
            .as_ref()
            .and_then(Weak::upgrade)
            .map(super::SessionHandle)
    }

    /// Enters this probe and returns an owned RAII guard (used by
    /// [`enter_host_callback_probe`] for per-instance and thread-local fallback probes).
    #[inline]
    fn enter_owned(&self) -> HostCallbackScope {
        self.0.seq.fetch_add(1, Ordering::Relaxed);
        let prev_depth = self.0.depth.fetch_add(1, Ordering::AcqRel);
        if prev_depth == 0 {
            self.0.capture_owner_thread_if_non_audio();
        }
        super::veh::enter_plugin_call();
        HostCallbackScope(Arc::clone(&self.0))
    }

    /// Binds (or rebinds) this probe to its owning diagnostics session. Cold path only.
    pub fn bind_session(&self, session: &super::SessionHandle) {
        *lock_recover(&self.0.session) = Some(Arc::downgrade(&session.0));
    }

    /// Explicitly registers the calling thread as this probe's active UI/host thread for
    /// Windows stalled-thread stack capture when the probe is idle (depth 0). No-op on audio
    /// probes, non-Windows platforms, or while another scope is already active.
    pub fn register_current_thread(&self) {
        if self.0.depth.load(Ordering::Acquire) == 0 {
            self.0.capture_owner_thread_if_non_audio();
        }
    }

    /// Records a completed frame/scope duration (ms) in this probe's lock-free 16-entry ring.
    /// Wait-free; zero allocations, zero locks.
    #[inline]
    pub fn record_frame_duration_ms(&self, duration_ms: u32) {
        self.0.push_frame_duration_ms(duration_ms);
    }

    /// Records a completed frame/scope [`Duration`] in this probe's lock-free 16-entry ring.
    /// Wait-free; zero allocations, zero locks.
    #[inline]
    pub fn record_frame_duration(&self, duration: Duration) {
        let ms = u32::try_from(duration.as_millis()).unwrap_or(u32::MAX);
        self.0.push_frame_duration_ms(ms);
    }

    /// Returns up to the last 16 recorded frame/scope durations (ms), oldest to newest.
    #[must_use]
    pub fn recent_frame_durations_ms(&self) -> Vec<u32> {
        self.0.recent_frame_durations_ms()
    }

    /// Marks the start of a probed scope. Wait-free on audio probes; non-audio probes also
    /// record elapsed frame time into the lock-free 16-entry ring on drop and cache their OS
    /// thread handle on Windows for stalled-thread stack capture.
    #[inline]
    pub fn enter(&self) -> HangScope<'_> {
        self.0.seq.fetch_add(1, Ordering::Relaxed);
        let prev_depth = self.0.depth.fetch_add(1, Ordering::AcqRel);
        if prev_depth == 0 {
            self.0.capture_owner_thread_if_non_audio();
        }
        let started_at = if !self.0.is_audio && prev_depth == 0 {
            Some(Instant::now())
        } else {
            None
        };
        super::veh::enter_plugin_call();
        HangScope {
            inner: &self.0,
            started_at,
        }
    }

    /// Pushes a predefined static [`WatchdogStage`] ID onto this probe's atomic stack.
    /// Wait-free, `O(1)`, zero allocations; safe on the audio thread.
    #[inline]
    pub fn enter_static_stage(&self, stage: WatchdogStage) -> StageScope<'_> {
        let slot = usize::try_from(self.0.stage_depth.fetch_add(1, Ordering::AcqRel))
            .unwrap_or(usize::MAX);
        if slot < STAGE_STACK_CAP {
            self.0.stage_stack[slot].store(stage as u16, Ordering::Release);
        }
        self.0.seq.fetch_add(1, Ordering::Relaxed);
        StageScope {
            inner: &self.0,
            slot,
        }
    }

    /// Pushes a lightweight sub-stage tag onto this probe's atomic stack. Wait-free; safe
    /// on the audio thread. Known framework labels map directly to static [`WatchdogStage`]
    /// IDs with zero interning; custom `&'static str` labels use a safe non-blocking slot.
    #[inline]
    pub fn enter_stage(&self, substage: &'static str) -> StageScope<'_> {
        if let Some(known) = WatchdogStage::from_label(substage) {
            return self.enter_static_stage(known);
        }
        let slot = usize::try_from(self.0.stage_depth.fetch_add(1, Ordering::AcqRel))
            .unwrap_or(usize::MAX);
        if slot < STAGE_STACK_CAP && !substage.is_empty() {
            let id = if let Ok(mut custom) = self.0.custom_stages.try_lock() {
                custom[slot] = substage;
                CUSTOM_STAGE_ID
            } else {
                CUSTOM_STAGE_FALLBACK_ID
            };
            self.0.stage_stack[slot].store(id, Ordering::Release);
        }
        self.0.seq.fetch_add(1, Ordering::Relaxed);
        StageScope {
            inner: &self.0,
            slot,
        }
    }

    /// Suspends hang counting while the returned guard is alive (for example around
    /// synchronous modal OS dialogs such as file pickers). Wait-free.
    #[inline]
    pub fn suspend(&self) -> SuspendScope<'_> {
        self.0.suspended.fetch_add(1, Ordering::Acquire);
        self.0.seq.fetch_add(1, Ordering::Relaxed);
        SuspendScope(&self.0)
    }

    /// Marks forward progress inside a long but healthy scope (for example once per
    /// loaded file in a loop), so it does not count as a stall.
    #[inline]
    pub fn progress(&self) {
        self.0.seq.fetch_add(1, Ordering::Relaxed);
    }

    /// Stage label used in reports (for example `ui.frame`).
    #[must_use]
    pub fn stage(&self) -> &'static str {
        self.0.stage
    }

    /// Active sub-stage label from the top of the atomic stage stack, if any.
    #[must_use]
    pub fn current_substage(&self) -> Option<&'static str> {
        self.0.current_substage()
    }

    #[cfg(test)]
    pub(crate) fn owner_tid(&self) -> u64 {
        self.0.owner_tid.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn capture_attempts(&self) -> u32 {
        self.0.capture_attempts.load(Ordering::Acquire)
    }
}

impl ProbeInner {
    #[inline]
    fn push_frame_duration_ms(&self, duration_ms: u32) {
        let idx = usize::try_from(self.frame_duration_cursor.fetch_add(1, Ordering::Relaxed))
            .unwrap_or(0)
            % RECENT_FRAME_RING_LEN;
        self.frame_durations_ms[idx].store(duration_ms, Ordering::Relaxed);
    }

    fn recent_frame_durations_ms(&self) -> Vec<u32> {
        let cursor = self.frame_duration_cursor.load(Ordering::Relaxed);
        let count = usize::try_from(cursor.min(RECENT_FRAME_RING_LEN as u64)).unwrap_or(0);
        if count == 0 {
            return Vec::new();
        }
        let start = cursor.saturating_sub(count as u64);
        let mut out = Vec::with_capacity(count);
        for step in 0..count as u64 {
            let slot =
                usize::try_from((start + step) % (RECENT_FRAME_RING_LEN as u64)).unwrap_or(0);
            out.push(self.frame_durations_ms[slot].load(Ordering::Relaxed));
        }
        out
    }

    #[inline]
    fn capture_owner_thread_if_non_audio(&self) {
        if self.is_audio {
            return;
        }
        #[cfg(all(target_os = "windows", not(miri)))]
        {
            let tid = u64::from(super::veh::OwnedThreadHandle::current_tid());
            if tid == 0 || self.owner_tid.load(Ordering::Relaxed) == tid {
                return;
            }
            let (opened_tid, handle) = super::veh::OwnedThreadHandle::open_current();
            if let Some(handle) = handle {
                // Swap under the lock and drop any superseded handle AFTER releasing the lock.
                let old = {
                    let mut slot = lock_recover(&self.owner_thread);
                    self.owner_tid
                        .store(u64::from(opened_tid), Ordering::Release);
                    slot.replace(handle)
                };
                drop(old);
            }
        }
        #[cfg(not(all(target_os = "windows", not(miri))))]
        {
            let tid = current_thread_token();
            if self.owner_tid.load(Ordering::Relaxed) != tid {
                self.owner_tid.store(tid, Ordering::Release);
            }
        }
    }

    fn capture_stalled_frames(&self) -> Vec<String> {
        if self.is_audio
            || self.depth.load(Ordering::Acquire) == 0
            || self.bound_session().is_none()
        {
            return Vec::new();
        }
        #[cfg(test)]
        self.capture_attempts.fetch_add(1, Ordering::Relaxed);
        #[cfg(all(target_os = "windows", not(miri)))]
        {
            // A thread that suspends itself never runs again.
            if self.owner_tid.load(Ordering::Acquire)
                == u64::from(super::veh::OwnedThreadHandle::current_tid())
            {
                return Vec::new();
            }
            let guard = lock_recover(&self.owner_thread);
            let Some(handle) = guard.as_ref() else {
                return Vec::new();
            };
            super::veh::capture_stalled_thread_frames(handle)
        }
        #[cfg(not(all(target_os = "windows", not(miri))))]
        {
            Vec::new()
        }
    }

    fn current_substage(&self) -> Option<&'static str> {
        let depth = usize::try_from(self.stage_depth.load(Ordering::Acquire))
            .unwrap_or(0)
            .min(STAGE_STACK_CAP);
        for slot in (0..depth).rev() {
            let id = self.stage_stack[slot].load(Ordering::Acquire);
            if id == 0 {
                continue;
            }
            if let Some(stage) = WatchdogStage::from_id(id) {
                return Some(stage.as_str());
            }
            if id == CUSTOM_STAGE_ID {
                let label = lock_recover(&self.custom_stages)[slot];
                if !label.is_empty() {
                    return Some(label);
                }
            }
            if id == CUSTOM_STAGE_FALLBACK_ID {
                return Some("custom");
            }
        }
        None
    }

    fn bound_session(&self) -> Option<super::SessionHandle> {
        lock_recover(&self.session)
            .as_ref()
            .and_then(Weak::upgrade)
            .map(super::SessionHandle)
    }
}

pub(crate) struct FiredHang {
    pub(crate) session: Option<super::SessionHandle>,
    pub(crate) stage: &'static str,
    pub(crate) substage: Option<&'static str>,
    pub(crate) stalled_ms: u64,
    pub(crate) recent_frame_ms: Vec<u32>,
    pub(crate) hang_frames: Vec<String>,
}

pub(crate) struct RecoveredHang {
    pub(crate) session: Option<super::SessionHandle>,
    pub(crate) stage: &'static str,
    pub(crate) recovered_after_ms: u64,
}

struct Tracked {
    probe: Weak<ProbeInner>,
    last_seq: u64,
    stalled_ms: u64,
}

fn registry() -> &'static Mutex<Vec<Tracked>> {
    static REGISTRY: OnceLock<Mutex<Vec<Tracked>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn register(probe: &Arc<ProbeInner>) {
    lock_recover(registry()).push(Tracked {
        probe: Arc::downgrade(probe),
        last_seq: probe.seq.load(Ordering::Relaxed),
        stalled_ms: 0,
    });
    ensure_thread();
}

static WATCHDOG_THREAD: OnceLock<std::thread::Thread> = OnceLock::new();

pub(crate) fn ensure_thread() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    // Unit tests (and miri) drive `scan` by hand; a live thread would race them for the
    // one report, and miri flags a thread still running at exit.
    if cfg!(any(test, miri)) {
        return;
    }
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // The thread outlives every instance; pin our module so a host `dlclose` /
    // `FreeLibrary` cannot unmap the code it runs.
    crate::tasks::pin_module_for_shared_workers();
    match std::thread::Builder::new()
        .name("moose-diag-watchdog".into())
        .spawn(run)
    {
        Ok(handle) => {
            let thread = handle.thread().clone();
            let _ = WATCHDOG_THREAD.set(thread.clone());
            // Wake once after publishing the handle so any arm/disarm requested
            // during thread startup is drained without waiting a full tick.
            thread.unpark();
        }
        Err(_) => {
            STARTED.store(false, Ordering::Release);
        }
    }
}

/// Lock-free, zero-allocation wakeup for the background watchdog thread.
/// Safe to call from real-time audio threads.
#[inline]
pub(crate) fn wake_now() {
    if let Some(thread) = WATCHDOG_THREAD.get() {
        thread.unpark();
    }
}

fn run() {
    let mut last_scan = Instant::now();
    loop {
        let remaining = Duration::from_millis(TICK_MS).saturating_sub(last_scan.elapsed());
        if !remaining.is_zero() {
            std::thread::park_timeout(remaining);
        }
        super::drain_audio_lifecycle_transitions();
        #[cfg(not(miri))]
        super::withdraw_handled_crash_candidates();
        super::delivery::tick();
        super::refresh_crash_consent();
        let now = Instant::now();
        let gap_ms = u64::try_from(now.duration_since(last_scan).as_millis()).unwrap_or(u64::MAX);
        if gap_ms >= TICK_MS {
            last_scan = now;
            let suspended = gap_ms >= SUSPEND_GAP_MS;
            let (fired, recovered) = scan_entries_with_recovery(gap_ms.min(TICK_MS * 2), suspended);
            dispatch_fired(fired);
            dispatch_recovered(recovered);
        }
    }
}

/// Cold watchdog pass: disarms any session sentinel whose first audio block has completed
/// cleanly (signaled wait-free from the audio thread via [`super::AudioPerfTracker`]).
pub(crate) fn drain_audio_process_ok() {
    let sessions: Vec<super::SessionHandle> = {
        let reg = lock_recover(registry());
        reg.iter()
            .filter_map(|t| t.probe.upgrade())
            .filter_map(|p| {
                let session = p.bound_session()?;
                session.0.has_pending_audio_ok().then_some(session)
            })
            .collect()
    };
    for session in sessions {
        if session.0.take_pending_audio_ok() {
            session.record_milestone(super::Milestone::AudioProcessOk, "first-block");
        }
    }
}

/// Dispatches fired hang entries strictly to each probe's own bound session.
/// Unbound probes (or probes whose session has already been destroyed) are dropped rather
/// than misattributed to an unrelated instance.
pub(crate) fn dispatch_fired(fired: Vec<FiredHang>) {
    for hang in fired {
        let Some(session) = hang.session else {
            continue;
        };
        super::record_hang(
            &session,
            hang.stage,
            hang.substage,
            hang.stalled_ms,
            &hang.recent_frame_ms,
            &hang.hang_frames,
        );
    }
}

pub(crate) fn dispatch_recovered(recovered: Vec<RecoveredHang>) {
    for rec in recovered {
        let Some(session) = rec.session else {
            continue;
        };
        super::record_hang_recovery(&session, rec.stage, rec.recovered_after_ms);
    }
}

/// One watchdog pass returning full hang descriptors including per-probe session ownership,
/// active sub-stage tags, recent frame timings, and Windows stalled-thread stack frames.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn scan_entries(elapsed_ms: u64, suspended: bool) -> Vec<FiredHang> {
    scan_entries_with_recovery(elapsed_ms, suspended).0
}

/// One watchdog pass returning both newly fired hangs and bounded recovery follow-ups.
pub(crate) fn scan_entries_with_recovery(
    elapsed_ms: u64,
    suspended: bool,
) -> (Vec<FiredHang>, Vec<RecoveredHang>) {
    let mut fired = Vec::new();
    let mut recovered = Vec::new();
    // Collect probes that just crossed their hang threshold so we capture their stalled-thread
    // stack frames AFTER dropping `REGISTRY` (never holding the global registry mutex across
    // `SuspendThread` / `GetThreadContext`).
    let mut newly_stalled: Vec<(Arc<ProbeInner>, u64)> = Vec::new();
    {
        let mut reg = lock_recover(registry());
        reg.retain_mut(|t| {
            let Some(p) = t.probe.upgrade() else {
                return false;
            };
            let seq = p.seq.load(Ordering::Relaxed);
            let busy = p.depth.load(Ordering::Acquire) > 0;
            let paused = p.suspended.load(Ordering::Acquire) > 0;
            let was_active_hang = p.hang_active.load(Ordering::Acquire);
            let signalled_recovered = p.recovered_flag.swap(false, Ordering::AcqRel);

            if suspended {
                t.stalled_ms = 0;
            } else if !busy || paused || seq != t.last_seq {
                if was_active_hang && (signalled_recovered || !busy || seq != t.last_seq) {
                    p.hang_active.store(false, Ordering::Release);
                    // The next stall is a new incident.
                    p.reported.store(false, Ordering::Release);
                    if !p.recovery_emitted.swap(true, Ordering::AcqRel) {
                        recovered.push(RecoveredHang {
                            session: p.bound_session(),
                            stage: p.stage,
                            recovered_after_ms: t.stalled_ms.max(p.threshold_ms),
                        });
                    }
                }
                t.stalled_ms = 0;
            } else {
                t.stalled_ms = t.stalled_ms.saturating_add(elapsed_ms);
                if t.stalled_ms >= p.threshold_ms && !p.reported.swap(true, Ordering::AcqRel) {
                    p.hang_active.store(true, Ordering::Release);
                    p.recovery_emitted.store(false, Ordering::Release);
                    newly_stalled.push((Arc::clone(&p), t.stalled_ms));
                }
            }
            t.last_seq = seq;
            true
        });
    }

    for (p, stalled_ms) in newly_stalled {
        let session = p.bound_session();
        let recent_frame_ms = p.recent_frame_durations_ms();
        let hang_frames = if session.is_some() {
            p.capture_stalled_frames()
        } else {
            Vec::new()
        };
        fired.push(FiredHang {
            session,
            stage: p.stage,
            substage: p.current_substage(),
            stalled_ms,
            recent_frame_ms,
            hang_frames,
        });
    }
    (fired, recovered)
}

/// One watchdog pass returning `(stage, stalled_ms)` pairs. Split out for unit tests.
#[cfg(test)]
pub(crate) fn scan(elapsed_ms: u64, suspended: bool) -> Vec<(&'static str, u64)> {
    scan_entries(elapsed_ms, suspended)
        .into_iter()
        .map(|h| (h.stage, h.stalled_ms))
        .collect()
}

/// Enters the calling thread's active session's own `host.callback` probe (isolated per
/// plugin instance so concurrent callbacks never reset each other's stall timer or steal
/// attribution). Falls back to a `thread_local!` unbound probe only when no session is active
/// on TLS (e.g. unowned factory callbacks before instance creation).
pub(crate) fn enter_host_callback_probe() -> HostCallbackScope {
    if let Some(session) = super::tls_active_session() {
        return session.host_callback_probe().enter_owned();
    }
    thread_local! {
        static UNOWNED_CALLBACK_PROBE: HangProbe =
            HangProbe::new_unbound("host.callback", HOST_CALLBACK_HANG_MS);
    }
    UNOWNED_CALLBACK_PROBE.with(HangProbe::enter_owned)
}

/// Process-global serializer for tests that drive the shared watchdog registry.
#[cfg(test)]
pub(crate) fn scan_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_busy_probe_fires_once_and_idle_or_progressing_probes_never_fire() {
        let _guard = scan_lock();
        let stuck = HangProbe::new("test.stuck", 1_000);
        let idle = HangProbe::new("test.idle", 1_000);
        let moving = HangProbe::new("test.moving", 1_000);
        let _held = stuck.enter();
        let _moving_scope = moving.enter();
        let _ = idle.stage();

        let mut fired = Vec::new();
        for _ in 0..8 {
            moving.progress();
            fired.extend(scan(TICK_MS, false));
        }
        let stages: Vec<_> = fired.iter().map(|(s, _)| *s).collect();
        assert_eq!(stages.iter().filter(|s| **s == "test.stuck").count(), 1);
        assert!(!stages.contains(&"test.idle"));
        assert!(!stages.contains(&"test.moving"));

        // The registry is process-global, so the suspend case runs in the same test
        // (parallel tests calling `scan` would advance each other's stall counters).
        let probe = HangProbe::new("test.suspend", 1_000);
        let _held = probe.enter();
        let threshold_ticks = 1_000 / TICK_MS;
        for _ in 0..threshold_ticks - 1 {
            assert!(
                !scan(TICK_MS, false)
                    .iter()
                    .any(|(s, _)| *s == "test.suspend")
            );
        }
        let _ = scan(TICK_MS, true);
        for _ in 0..threshold_ticks - 1 {
            assert!(
                !scan(TICK_MS, false)
                    .iter()
                    .any(|(s, _)| *s == "test.suspend")
            );
        }
        assert!(
            scan(TICK_MS, false)
                .iter()
                .any(|(s, _)| *s == "test.suspend")
        );

        // `probe.suspend()` pauses hang counting (e.g. modal file picker), and nested
        // `probe.enter_stage(...)` tags attach the active sub-stage to fired hangs.
        let modal = HangProbe::new("test.modal", 1_000);
        let _modal_enter = modal.enter();
        let suspend_guard = modal.suspend();
        let outer = modal.enter_stage("preset.dialog");
        let inner = modal.enter_stage("os.file_picker");
        assert_eq!(modal.current_substage(), Some("os.file_picker"));
        for _ in 0..6 {
            assert!(
                !scan_entries(TICK_MS, false)
                    .iter()
                    .any(|h| h.stage == "test.modal")
            );
        }
        drop(inner);
        assert_eq!(modal.current_substage(), Some("preset.dialog"));
        drop(suspend_guard);
        let mut modal_fired = Vec::new();
        for _ in 0..=threshold_ticks {
            modal_fired.extend(
                scan_entries(TICK_MS, false)
                    .into_iter()
                    .filter(|h| h.stage == "test.modal"),
            );
        }
        assert_eq!(modal_fired.len(), 1);
        assert_eq!(modal_fired[0].substage, Some("preset.dialog"));
        drop(outer);
        assert_eq!(modal.current_substage(), None);
    }

    #[test]
    fn static_watchdog_stage_ids_and_custom_stage_fallback() {
        for &(stage, label) in &WATCHDOG_STAGE_TABLE {
            assert_eq!(stage.as_str(), label);
            assert_eq!(WatchdogStage::from_id(stage as u16), Some(stage));
            assert_eq!(WatchdogStage::from_label(label), Some(stage));
        }
        assert_eq!(WatchdogStage::from_id(0), None);
        assert_eq!(WatchdogStage::from_id(u16::MAX), None);
        assert_eq!(WatchdogStage::from_label("plugin.custom_stage"), None);

        let probe = HangProbe::new("audio.process", 1_000);
        assert_eq!(probe.current_substage(), None);
        let s1 = probe.enter_static_stage(WatchdogStage::AudioDsp);
        assert_eq!(probe.current_substage(), Some("audio.dsp"));
        let s2 = probe.enter_stage("plugin.custom_convolver");
        assert_eq!(probe.current_substage(), Some("plugin.custom_convolver"));
        let s3 = probe.enter_stage("audio.fft");
        assert_eq!(probe.current_substage(), Some("audio.fft"));
        drop(s3);
        assert_eq!(probe.current_substage(), Some("plugin.custom_convolver"));
        drop(s2);
        assert_eq!(probe.current_substage(), Some("audio.dsp"));
        drop(s1);
        assert_eq!(probe.current_substage(), None);

        // Verify all Diagnostics v2 finer GPU stages round-trip cleanly.
        for stage in [
            WatchdogStage::NextDrawable,
            WatchdogStage::WaitCompleted,
            WatchdogStage::ShaderCompile,
            WatchdogStage::PsoCreate,
            WatchdogStage::Present,
            WatchdogStage::Map,
            WatchdogStage::FenceWait,
        ] {
            let g = probe.enter_static_stage(stage);
            assert_eq!(probe.current_substage(), Some(stage.as_str()));
            drop(g);
        }
    }

    #[test]
    fn frame_duration_ring_wraps_chronologically_and_recovery_emits_once() {
        let _guard = scan_lock();
        let probe = HangProbe::new("ui.frame", 1_000);
        for ms in 1u32..=20 {
            probe.record_frame_duration_ms(ms);
        }
        let recent = probe.recent_frame_durations_ms();
        let expected: Vec<u32> = (5..=20).collect();
        assert_eq!(recent, expected);

        let scope = probe.enter();
        let mut fired = Vec::new();
        for _ in 0..4 {
            let (h, r) = scan_entries_with_recovery(TICK_MS, false);
            fired.extend(h.into_iter().filter(|e| e.stage == "ui.frame"));
            assert!(r.iter().all(|e| e.stage != "ui.frame"));
        }
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].recent_frame_ms, expected);

        drop(scope);
        let (_, recovered_first) = scan_entries_with_recovery(TICK_MS, false);
        let ui_rec: Vec<_> = recovered_first
            .into_iter()
            .filter(|e| e.stage == "ui.frame")
            .collect();
        assert_eq!(ui_rec.len(), 1);
        assert!(ui_rec[0].recovered_after_ms >= 1_000);

        // Second scan must not re-emit recovery for the same hang incident.
        let (_, recovered_second) = scan_entries_with_recovery(TICK_MS, false);
        assert!(recovered_second.iter().all(|e| e.stage != "ui.frame"));

        // A later stall of the same probe is a new incident.
        let _scope = probe.enter();
        let fired_again = (0..4)
            .flat_map(|_| scan_entries(TICK_MS, false))
            .filter(|e| e.stage == "ui.frame")
            .count();
        assert_eq!(fired_again, 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "spawns OS thread")]
    fn depth_one_to_two_does_not_overwrite_owner_thread() {
        let probe = HangProbe::new_unbound("ui.owner_test", 1_000);
        assert_eq!(probe.owner_tid(), 0);

        let outer = probe.enter();
        let owner_a = probe.owner_tid();
        assert_ne!(owner_a, 0, "0 -> 1 transition must record owner thread");

        // Concurrent/nested 1 -> 2 enter from another thread MUST NOT overwrite owner_a.
        let probe_b = probe.clone();
        let (owner_during_nested, owner_after_register_busy) = std::thread::spawn(move || {
            let nested = probe_b.enter();
            let during = probe_b.owner_tid();
            probe_b.register_current_thread();
            let after_reg = probe_b.owner_tid();
            drop(nested);
            (during, after_reg)
        })
        .join()
        .expect("thread B joined");

        assert_eq!(
            owner_during_nested, owner_a,
            "depth 1 -> 2 enter must not overwrite the stalled owner thread"
        );
        assert_eq!(
            owner_after_register_busy, owner_a,
            "register_current_thread while depth > 0 must not overwrite owner thread"
        );
        assert_eq!(probe.owner_tid(), owner_a);

        // Once depth returns to 0, a fresh 0 -> 1 enter from thread B updates owner_tid.
        drop(outer);
        let probe_b2 = probe.clone();
        let owner_b = std::thread::spawn(move || {
            let scope_b = probe_b2.enter();
            let tid_b = probe_b2.owner_tid();
            drop(scope_b);
            tid_b
        })
        .join()
        .expect("thread B2 joined");

        assert_ne!(owner_b, 0);
        assert_ne!(
            owner_b, owner_a,
            "fresh 0 -> 1 enter after depth returned to 0 must update owner thread"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires host filesystem (miri isolation)")]
    fn unbound_probe_skips_stalled_thread_capture() {
        let _guard = scan_lock();
        let tmp = std::env::temp_dir().join(format!(
            "moose-watchdog-unbound-capture-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create tmp dir");

        let session_guard = super::super::SessionGuard::begin_in(
            &tmp,
            super::super::SessionInfo {
                plugin_id: "com.example.watchdog.capture".to_owned(),
                plugin_name: "Demo".to_owned(),
                plugin_version: "1.0.0".to_owned(),
                git_sha: "abc".to_owned(),
                format: crate::info::HostFormat::Vst3,
                host_name: "Host".to_owned(),
            },
        );
        let handle = session_guard.handle();

        let unbound = HangProbe::new_unbound("ui.unbound_capture_test", 1_000);
        let bound = HangProbe::new_for_session("ui.bound_capture_test", 1_000, &handle);

        let _u = unbound.enter();
        let _b = bound.enter();

        for _ in 0..4 {
            let _ = scan_entries_with_recovery(TICK_MS, false);
        }

        assert_eq!(
            unbound.capture_attempts(),
            0,
            "unbound probe with no diagnostic session must skip thread suspension/capture"
        );
        assert_eq!(
            bound.capture_attempts(),
            1,
            "session-bound non-audio probe must attempt stalled-thread capture once"
        );

        drop(session_guard);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
