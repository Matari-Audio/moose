//! Windows embedded-editor frame pacer: DWM `VBlank` first, `10 ms` `SetTimer` fallback.
//!
//! On Windows, Win32 `SetTimer` quantizes to the system timer interrupt
//! (`15.625 ms` / 64 Hz by default). Requesting `16 ms` rounds up to 2 ticks
//! (`31.25 ms` ≈ 32 FPS), capping plugin UIs at half frame rate.
//!
//! `Win32EditorPacer` drives embedded editors on the host UI thread at the
//! exact monitor refresh rate (60 / 120 / 144 / 165 / 240 Hz) with 0% idle CPU:
//!
//! 1. Dynamically loads `dwmapi.dll!DwmFlush` from System32 (`LOAD_LIBRARY_SEARCH_SYSTEM32`).
//! 2. Pins the plugin module via `crate::tasks::pin_module_for_shared_workers`
//!    and runs **one shared** lightweight background thread per dylib that
//!    parks when no editors are open and kernel-sleeps on `DwmFlush()` while
//!    at least one window is subscribed.
//! 3. On each `VBlank`, snapshots active subscribers under the registry lock,
//!    drops the lock before posting any messages, coalesces per-window via an
//!    atomic pending flag, and posts `WM_APP_VBLANK` carrying each window's
//!    monotonic generation token to its `HWND_MESSAGE` window on the host UI
//!    thread.
//! 4. Automatically falls back to `SetTimer(hwnd, id, 10, None)` (`USER_TIMER_MINIMUM`)
//!    for all active and future subscribers and exits the shared background
//!    thread if `dwmapi.dll`/`DwmFlush` is unavailable, returns `HRESULT < 0`
//!    (`DWM_E_COMPOSITIONDISABLED` on RDP/headless/CI/Win7), or returns in
//!    `< 1 ms` 4 consecutive times (Wine/dummy stub) so it never busy-spins.
//! 5. Dropping `Win32EditorPacer` sets the stop flag, unregisters its token,
//!    and destroys the message window without blocking the host UI thread on
//!    `JoinHandle::join`.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Win32 `USER_TIMER_MINIMUM` (`10 ms`) used for fallback timers.
///
/// Strictly below Windows' default `15.625 ms` (64 Hz) timer tick so `SetTimer`
/// fires every tick (~64 Hz on default tick, 100 Hz when the host sets
/// `timeBeginPeriod(1)`) instead of quantizing `16 ms` up to 2 ticks
/// (`31.25 ms` ≈ 32 FPS).
pub const FALLBACK_TIMER_MS: u32 = 10;

/// Minimum elapsed time expected from a real `DwmFlush()` `VBlank` wait.
///
/// Even 500 Hz monitors have a `2 ms` `VBlank` period; returning faster than
/// `1 ms` repeatedly indicates a dummy/stub implementation (e.g., Wine).
const MIN_VBLANK_INTERVAL: Duration = Duration::from_millis(1);

/// Number of consecutive sub-millisecond `DwmFlush()` returns that trigger the
/// `SetTimer` fallback to prevent busy-spinning.
const FAST_RETURN_LIMIT: u32 = 4;

/// Fair per-tick UI-thread slice budget (`8 ms`) on Windows.
///
/// If `on_tick` runs longer than this budget on the host UI thread, the pacer
/// enters an overload cooldown so `WM_PAINT`, `WM_TIMER`, and host input
/// messages always receive breathing room between heavy frames.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const UI_TICK_BUDGET: Duration = Duration::from_millis(8);

/// Upper bound on overload cooldown (`50 ms`) so even severely overloaded
/// editors keep rendering while guaranteeing host UI-thread breathing room.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const MAX_OVERLOAD_COOLDOWN: Duration = Duration::from_millis(50);

/// Maximum number of consecutive `WM_APP_VBLANK` ticks yielded due to pending
/// host keyboard or mouse-button input (`QS_KEY | QS_MOUSEBUTTON`) before
/// forcing one plugin tick so held/flooded input can never permanently starve
/// the plugin UI.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const MAX_CONSECUTIVE_INPUT_YIELDS: u32 = 2;

/// Process-wide monotonic origin for microsecond cooldown timestamps shared
/// between the UI thread and the `DwmFlush` worker thread.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
static PACER_EPOCH: OnceLock<Instant> = OnceLock::new();

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[must_use]
fn monotonic_now_us() -> u64 {
    let epoch = PACER_EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Computes the overload cooldown duration for a completed `on_tick` wall
/// duration.
///
/// Ticks within [`UI_TICK_BUDGET`] (`<= 8 ms`) incur zero cooldown so healthy
/// editors pace at full native monitor refresh rate. Ticks exceeding the
/// budget enter a proportional 1:1 duty-cycle cooldown capped at
/// [`MAX_OVERLOAD_COOLDOWN`].
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[must_use]
fn compute_overload_cooldown(elapsed: Duration) -> Duration {
    if elapsed > UI_TICK_BUDGET {
        elapsed.min(MAX_OVERLOAD_COOLDOWN)
    } else {
        Duration::ZERO
    }
}

/// Pack a 64-bit monotonic generation token into `(WPARAM, LPARAM)` without
/// losing high bits on 32-bit Windows.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const fn pack_token(token: u64) -> (usize, isize) {
    let bytes = token.to_le_bytes();
    let lo = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let hi = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    (lo, isize::from_ne_bytes(hi.to_ne_bytes()))
}

/// Unpack a 64-bit monotonic generation token from `(WPARAM, LPARAM)`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[allow(
    clippy::cast_possible_truncation,
    reason = "each half is masked to 32 bits before narrowing to u32"
)]
const fn unpack_token(wparam: usize, lparam: isize) -> u64 {
    let lo = (wparam & 0xFFFF_FFFF) as u32;
    let hi = (usize::from_ne_bytes(lparam.to_ne_bytes()) & 0xFFFF_FFFF) as u32;
    (lo as u64) | ((hi as u64) << 32)
}

/// Per-window stop + coalescing + overload-cooldown + fallback-ack + monotonic
/// generation state shared between the UI message window and the dylib's
/// single shared `VBlank` worker thread.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
struct PacerSignal {
    token: u64,
    stop: AtomicBool,
    vblank_pending: AtomicBool,
    /// Set to `true` on the UI thread ONLY after `SetTimer(...) != 0` succeeds
    /// (either during `Win32EditorPacer::start` or inside `WM_APP_FALLBACK_TIMER`).
    fallback_armed: AtomicBool,
    /// Monotonic microsecond deadline (`0` = none) until which `WM_APP_VBLANK`
    /// delivery is suppressed after an overloaded tick (`> UI_TICK_BUDGET`).
    cooldown_until_us: AtomicU64,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl PacerSignal {
    const fn new(token: u64) -> Self {
        Self {
            token,
            stop: AtomicBool::new(false),
            vblank_pending: AtomicBool::new(false),
            fallback_armed: AtomicBool::new(false),
            cooldown_until_us: AtomicU64::new(0),
        }
    }

    #[must_use]
    fn in_cooldown(&self, now_us: u64) -> bool {
        let until_us = self.cooldown_until_us.load(Ordering::Acquire);
        until_us != 0 && now_us < until_us
    }

    fn record_tick_duration(&self, now_us: u64, elapsed: Duration) {
        let cooldown = compute_overload_cooldown(elapsed);
        if cooldown.is_zero() {
            self.cooldown_until_us.store(0, Ordering::Release);
        } else {
            let cooldown_us = u64::try_from(cooldown.as_micros()).unwrap_or(u64::MAX);
            // Keep the deadline non-zero even when `now_us == 0` in synthetic tests.
            let until_us = now_us.saturating_add(cooldown_us).max(1);
            self.cooldown_until_us.store(until_us, Ordering::Release);
        }
    }
}

/// Panic-safe RAII guard that keeps `vblank_pending == true` for the entire
/// duration of `WM_APP_VBLANK` execution and clears it strictly AFTER
/// `on_tick` returns (or unwinds) and any overload cooldown has been stored.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[must_use = "dropping the guard clears vblank_pending immediately"]
struct VblankPendingGuard<'a> {
    signal: &'a PacerSignal,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl Drop for VblankPendingGuard<'_> {
    fn drop(&mut self) {
        self.signal.vblank_pending.store(false, Ordering::Release);
    }
}

/// Outcome of handling one `WM_APP_VBLANK` delivery on the host UI thread.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VblankTickOutcome {
    /// Generation token did not match this window's active pacer.
    TokenMismatch,
    /// Pacer was already stopped before the tick ran.
    Stopped,
    /// Subscriber is still inside an overload cooldown window.
    CooldownActive,
    /// Deferred to let a pending host keystroke or mouse click run first.
    YieldedToHostInput,
    /// Executed `on_tick`.
    Executed,
}

/// UI-thread fairness gate for `WM_APP_VBLANK` messages.
///
/// Tracks consecutive host-input yields (bounded by
/// [`MAX_CONSECUTIVE_INPUT_YIELDS`]) so discrete keystrokes and clicks
/// (`QS_KEY | QS_MOUSEBUTTON`) preempt plugin repaints with zero delay without
/// allowing held or flooded input to permanently starve the plugin.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Default)]
struct VblankTickGate {
    consecutive_input_yields: Cell<u32>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl VblankTickGate {
    const fn new() -> Self {
        Self {
            consecutive_input_yields: Cell::new(0),
        }
    }

    /// Processes a single `WM_APP_VBLANK` delivery on the owning UI thread.
    ///
    /// Guarantees:
    /// 1. `signal.vblank_pending` remains `true` for the entire duration of
    ///    `on_tick` and is cleared via [`VblankPendingGuard`] only AFTER
    ///    `on_tick` returns (or unwinds) and any overload cooldown is stored.
    /// 2. If `has_pending_host_input()` reports a waiting discrete keystroke
    ///    or mouse click (`QS_KEY | QS_MOUSEBUTTON`, never `QS_MOUSEMOVE`),
    ///    yields up to [`MAX_CONSECUTIVE_INPUT_YIELDS`] consecutive `VBlank`s
    ///    so the host processes Play/Pause/Spacebar immediately.
    /// 3. Measures `on_tick` wall duration via `now_us` and records an
    ///    overload cooldown on `signal` whenever `on_tick` exceeds
    ///    [`UI_TICK_BUDGET`].
    fn handle_vblank_message<I, C, F>(
        &self,
        msg_token: u64,
        signal: &PacerSignal,
        has_pending_host_input: I,
        mut now_us: C,
        on_tick: F,
    ) -> VblankTickOutcome
    where
        I: FnOnce() -> bool,
        C: FnMut() -> u64,
        F: FnOnce(),
    {
        if msg_token != signal.token {
            return VblankTickOutcome::TokenMismatch;
        }

        // Declared first so `vblank_pending` stays `true` throughout `on_tick`
        // and clears strictly after overload cooldown is published (or on unwind).
        let _pending_guard = VblankPendingGuard { signal };

        if signal.stop.load(Ordering::Acquire) {
            return VblankTickOutcome::Stopped;
        }

        let start_us = now_us();
        if signal.in_cooldown(start_us) {
            return VblankTickOutcome::CooldownActive;
        }

        if has_pending_host_input() {
            let yields = self.consecutive_input_yields.get();
            if yields < MAX_CONSECUTIVE_INPUT_YIELDS {
                self.consecutive_input_yields.set(yields + 1);
                return VblankTickOutcome::YieldedToHostInput;
            }
        }
        self.consecutive_input_yields.set(0);

        on_tick();

        let end_us = now_us();
        let elapsed = Duration::from_micros(end_us.saturating_sub(start_us));
        signal.record_tick_duration(end_us, elapsed);

        VblankTickOutcome::Executed
    }
}

/// One active window subscription inside `SharedPacerHub`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone)]
struct Subscriber {
    token: u64,
    hwnd_raw: usize,
    signal: Arc<PacerSignal>,
}

/// Lifecycle state of the dylib's single shared `DwmFlush` worker thread.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerState {
    /// No worker thread has been spawned yet (or an earlier spawn attempt failed).
    Idle,
    /// A subscriber is currently inside `std::thread::Builder::spawn`.
    /// Concurrent subscribers wait on `spawn_cv` so they never assume a live
    /// worker exists before the spawn succeeds.
    Spawning,
    /// The single shared worker thread was spawned and owns draining `subscribers`.
    Running,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
struct HubState {
    subscribers: Vec<Subscriber>,
    /// Live windows waiting for `WM_APP_FALLBACK_TIMER` delivery + `SetTimer`
    /// acknowledgement after DWM failed. Kept alive until `fallback_armed`,
    /// explicit `unregister`/`stop`, or `!is_window(hwnd)`.
    pending_fallback: Vec<Subscriber>,
    dwm_failed: bool,
    worker_state: WorkerState,
    shutdown: bool,
}

/// Ensures `worker_state` returns to `Idle` and wakes waiting subscribers if a
/// `spawn_worker` callback unwinds unexpectedly.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
struct SpawnResetGuard<'a> {
    hub: &'a SharedPacerHub,
    committed: bool,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl Drop for SpawnResetGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let mut guard = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.worker_state == WorkerState::Spawning {
                guard.worker_state = WorkerState::Idle;
            }
            self.hub.spawn_cv.notify_all();
        }
    }
}

/// Per-dylib shared `DwmFlush` subscriber registry and worker coordinator.
///
/// The mutex protects only subscriber vector mutations and flag checks; it is
/// ALWAYS dropped before invoking `spawn_worker`, `flush`, `post_vblank`,
/// `post_fallback`, `is_window`, or any editor callback so re-entrant
/// register/unregister from a callback can never deadlock.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
struct SharedPacerHub {
    next_token: AtomicU64,
    state: Mutex<HubState>,
    wake_cv: Condvar,
    spawn_cv: Condvar,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl SharedPacerHub {
    fn new() -> Self {
        Self {
            next_token: AtomicU64::new(1),
            state: Mutex::new(HubState {
                subscribers: Vec::new(),
                pending_fallback: Vec::new(),
                dwm_failed: false,
                worker_state: WorkerState::Idle,
                shutdown: false,
            }),
            wake_cv: Condvar::new(),
            spawn_cv: Condvar::new(),
        }
    }

    /// Allocate a non-zero monotonic generation token and per-window signal
    /// without mutating subscriber or worker state.
    fn alloc_signal(&self) -> Arc<PacerSignal> {
        let token = loop {
            let candidate = self.next_token.fetch_add(1, Ordering::Relaxed);
            if candidate != 0 {
                break candidate;
            }
        };
        Arc::new(PacerSignal::new(token))
    }

    /// Subscribe `hwnd_raw` + `signal` and ensure the single shared DWM worker
    /// thread is running.
    ///
    /// Returns `true` ONLY when a live shared worker thread is guaranteed to
    /// service this subscription; returns `false` when DWM has permanently
    /// failed, the hub is shut down, or spawning the worker failed (in which
    /// case `signal` is NOT inserted into `subscribers` and the caller must
    /// arm its local `SetTimer` fallback).
    ///
    /// Concurrent callers arriving while another thread is spawning the worker
    /// wait on `spawn_cv` until the spawn either succeeds (`Running`) or fails
    /// (`Idle`), so no subscriber can ever be stranded without either a live
    /// worker or a fallback timer.
    fn subscribe_and_ensure_worker<S>(
        self: &Arc<Self>,
        hwnd_raw: usize,
        signal: Arc<PacerSignal>,
        spawn_worker: S,
    ) -> bool
    where
        S: FnOnce(Arc<Self>) -> bool,
    {
        let mut spawn_worker = Some(spawn_worker);
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if guard.dwm_failed || guard.shutdown {
                return false;
            }
            match guard.worker_state {
                WorkerState::Running => {
                    guard.subscribers.push(Subscriber {
                        token: signal.token,
                        hwnd_raw,
                        signal,
                    });
                    self.wake_cv.notify_one();
                    return true;
                }
                WorkerState::Spawning => {
                    guard = self
                        .spawn_cv
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                WorkerState::Idle => {
                    guard.worker_state = WorkerState::Spawning;
                    drop(guard);

                    let mut reset_guard = SpawnResetGuard {
                        hub: self,
                        committed: false,
                    };
                    let spawned = spawn_worker
                        .take()
                        .is_some_and(|spawn| spawn(Arc::clone(self)));

                    guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if spawned {
                        guard.worker_state = WorkerState::Running;
                        reset_guard.committed = true;
                        let active = !guard.dwm_failed && !guard.shutdown;
                        if active {
                            guard.subscribers.push(Subscriber {
                                token: signal.token,
                                hwnd_raw,
                                signal,
                            });
                            self.wake_cv.notify_one();
                        }
                        self.spawn_cv.notify_all();
                        return active;
                    }
                    guard.worker_state = WorkerState::Idle;
                    reset_guard.committed = true;
                    self.spawn_cv.notify_all();
                    return false;
                }
            }
        }
    }

    /// Remove the subscriber matching `token` from active and pending-fallback sets.
    fn unregister(&self, token: u64) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.subscribers.retain(|sub| sub.token != token);
        let had_pending = !guard.pending_fallback.is_empty();
        guard.pending_fallback.retain(|sub| sub.token != token);
        if had_pending && guard.pending_fallback.is_empty() {
            self.wake_cv.notify_all();
        }
    }

    /// Acknowledge that the UI thread successfully installed `SetTimer` for
    /// `token`, removing it from `pending_fallback` and waking the worker if
    /// all fallback handovers have completed.
    fn ack_fallback(&self, token: u64) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let had_pending = !guard.pending_fallback.is_empty();
        guard.pending_fallback.retain(|sub| sub.token != token);
        if had_pending && guard.pending_fallback.is_empty() {
            self.wake_cv.notify_all();
        }
    }

    /// Mark DWM unavailable for this hub, moving all active subscribers into
    /// `pending_fallback` so the worker retries handover until each window
    /// confirms `SetTimer` succeeded, stops/unregisters, or disappears.
    fn mark_dwm_failed(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.dwm_failed = true;
        let mut active = std::mem::take(&mut guard.subscribers);
        guard.pending_fallback.append(&mut active);
        self.wake_cv.notify_all();
        self.spawn_cv.notify_all();
    }

    /// Snapshot all currently unacknowledged fallback subscribers into `out`
    /// and immediately drop the registry lock. Returns `false` when the hub is
    /// shut down or no unacknowledged fallback subscribers remain.
    fn snapshot_pending_fallback(&self, out: &mut Vec<Subscriber>) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.shutdown || guard.pending_fallback.is_empty() {
            out.clear();
            return false;
        }
        out.clear();
        out.extend(guard.pending_fallback.iter().cloned());
        true
    }

    /// Remove acknowledged, stopped, or destroyed tokens from `pending_fallback`.
    fn prune_pending_fallback(&self, done_tokens: &[u64]) {
        if done_tokens.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .pending_fallback
            .retain(|sub| !done_tokens.contains(&sub.token));
        if guard.pending_fallback.is_empty() {
            self.wake_cv.notify_all();
        }
    }

    /// Wait up to `delay` before the next fallback retry pass, waking early if
    /// all pending fallback subscribers acknowledge/unregister or the hub shuts
    /// down. Returns `true` if another retry pass should run.
    fn wait_fallback_backoff(&self, delay: Duration) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.shutdown || guard.pending_fallback.is_empty() {
            return false;
        }
        if delay.is_zero() {
            return true;
        }
        let deadline = std::time::Instant::now() + delay;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next_guard, timeout) = self
                .wake_cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
            if guard.shutdown || guard.pending_fallback.is_empty() {
                return false;
            }
            if timeout.timed_out() {
                break;
            }
        }
        !guard.shutdown && !guard.pending_fallback.is_empty()
    }

    /// Wait until at least one subscriber is active (or shutdown/failure), then
    /// return whether the worker should run a `flush()` cycle. Never holds the
    /// lock on return.
    fn wait_until_active(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.subscribers.is_empty() && !guard.shutdown && !guard.dwm_failed {
            guard = self
                .wake_cv
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        !guard.shutdown && !guard.dwm_failed
    }

    /// Snapshot all currently registered subscribers into `out` and immediately
    /// drop the registry lock.
    fn snapshot_subscribers(&self, out: &mut Vec<Subscriber>) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.shutdown || guard.dwm_failed {
            out.clear();
            return false;
        }
        out.clear();
        out.extend(guard.subscribers.iter().cloned());
        true
    }

    /// Remove any tokens that stopped or whose target windows disappeared.
    fn prune_tokens(&self, dead_tokens: &[u64]) {
        if dead_tokens.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .subscribers
            .retain(|sub| !dead_tokens.contains(&sub.token));
    }

    #[cfg(test)]
    fn subscriber_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .subscribers
            .len()
    }

    #[cfg(test)]
    fn pending_fallback_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending_fallback
            .len()
    }

    #[cfg(test)]
    fn shutdown(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.shutdown = true;
        self.wake_cv.notify_all();
        self.spawn_cv.notify_all();
    }
}

/// Initial backoff between fallback handover retry passes when `PostMessageW`
/// fails transiently or the UI thread has not yet confirmed `SetTimer`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const FALLBACK_RETRY_INITIAL: Duration = Duration::from_millis(10);

/// Upper bound on exponential backoff between fallback handover retry passes.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const FALLBACK_RETRY_MAX: Duration = Duration::from_millis(250);

/// Handle a `WM_APP_FALLBACK_TIMER` delivery on the owning UI thread.
///
/// Verifies the generation token and stop flag, calls `arm_timer()` (`SetTimer`)
/// BEFORE marking `signal.fallback_armed = true`, and invokes `on_armed()` only
/// after `arm_timer()` succeeds. If `arm_timer()` fails transiently,
/// `fallback_armed` stays `false` so the worker retries delivery until the
/// timer is installed or the window closes.
///
/// Returns `true` if the fallback timer was newly armed by this call.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn handle_fallback_timer_message<A, T>(
    msg_token: u64,
    signal: &PacerSignal,
    arm_timer: A,
    on_armed: T,
) -> bool
where
    A: FnOnce() -> bool,
    T: FnOnce(),
{
    if msg_token != signal.token
        || signal.stop.load(Ordering::Acquire)
        || signal.fallback_armed.load(Ordering::Acquire)
    {
        return false;
    }
    if !arm_timer() {
        return false;
    }
    signal.fallback_armed.store(true, Ordering::Release);
    on_armed();
    true
}

/// Deliver `WM_APP_FALLBACK_TIMER` to every live subscriber with bounded
/// exponential backoff until each subscriber either confirms `SetTimer`
/// succeeded (`fallback_armed`), stops/unregisters, or its HWND disappears.
///
/// The hub's subscriber lock is NEVER held while calling `post_fallback` or
/// `is_window`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn deliver_fallback_until_acked<B, W>(
    hub: &SharedPacerHub,
    pending: &mut Vec<Subscriber>,
    initial_backoff: Duration,
    max_backoff: Duration,
    post_fallback: &mut B,
    is_window: &mut W,
) where
    B: FnMut(usize, u64) -> bool,
    W: FnMut(usize) -> bool,
{
    hub.mark_dwm_failed();
    let mut backoff = initial_backoff;
    let mut done_tokens: Vec<u64> = Vec::new();

    while hub.snapshot_pending_fallback(pending) {
        done_tokens.clear();
        let mut any_needs_retry = false;

        for sub in pending.iter() {
            if sub.signal.stop.load(Ordering::Acquire)
                || sub.signal.fallback_armed.load(Ordering::Acquire)
                || !is_window(sub.hwnd_raw)
            {
                done_tokens.push(sub.token);
                continue;
            }

            let posted = post_fallback(sub.hwnd_raw, sub.token);
            if sub.signal.stop.load(Ordering::Acquire)
                || sub.signal.fallback_armed.load(Ordering::Acquire)
                || (!posted && !is_window(sub.hwnd_raw))
            {
                done_tokens.push(sub.token);
            } else {
                // Either `PostMessageW` failed transiently on a live window
                // (e.g. temporarily full message queue), or the message was
                // posted and the UI thread has not yet confirmed `SetTimer`.
                any_needs_retry = true;
            }
        }

        hub.prune_pending_fallback(&done_tokens);
        pending.clear();

        if !any_needs_retry || !hub.wait_fallback_backoff(backoff) {
            break;
        }
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
}

/// Exponential backoff bounds for fallback timer handover retries.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Copy)]
struct FallbackBackoff {
    initial: Duration,
    max: Duration,
}

/// Platform-agnostic shared `VBlank` pacing loop, factored out so all
/// multi-window fan-out, fallback, coalescing, cooldown, and reentrancy paths
/// are deterministically unit-tested on every OS.
///
/// The hub's subscriber lock is NEVER held while calling `flush`,
/// `post_vblank`, `post_fallback`, or `is_window`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn run_shared_vblank_loop<F, V, B, W>(
    hub: &SharedPacerHub,
    flush: F,
    post_vblank: V,
    post_fallback: B,
    is_window: W,
) where
    F: FnMut() -> (i32, Duration),
    V: FnMut(usize, u64) -> bool,
    B: FnMut(usize, u64) -> bool,
    W: FnMut(usize) -> bool,
{
    run_shared_vblank_loop_with_clock(
        hub,
        FallbackBackoff {
            initial: FALLBACK_RETRY_INITIAL,
            max: FALLBACK_RETRY_MAX,
        },
        monotonic_now_us,
        flush,
        post_vblank,
        post_fallback,
        is_window,
    );
}

#[cfg(test)]
fn run_shared_vblank_loop_with_backoff<F, V, B, W>(
    hub: &SharedPacerHub,
    initial_backoff: Duration,
    max_backoff: Duration,
    flush: F,
    post_vblank: V,
    post_fallback: B,
    is_window: W,
) where
    F: FnMut() -> (i32, Duration),
    V: FnMut(usize, u64) -> bool,
    B: FnMut(usize, u64) -> bool,
    W: FnMut(usize) -> bool,
{
    run_shared_vblank_loop_with_clock(
        hub,
        FallbackBackoff {
            initial: initial_backoff,
            max: max_backoff,
        },
        monotonic_now_us,
        flush,
        post_vblank,
        post_fallback,
        is_window,
    );
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn run_shared_vblank_loop_with_clock<C, F, V, B, W>(
    hub: &SharedPacerHub,
    backoff: FallbackBackoff,
    mut now_us: C,
    mut flush: F,
    mut post_vblank: V,
    mut post_fallback: B,
    mut is_window: W,
) where
    C: FnMut() -> u64,
    F: FnMut() -> (i32, Duration),
    V: FnMut(usize, u64) -> bool,
    B: FnMut(usize, u64) -> bool,
    W: FnMut(usize) -> bool,
{
    let mut fast_returns = 0u32;
    let mut snapshot: Vec<Subscriber> = Vec::new();
    let mut dead_tokens: Vec<u64> = Vec::new();

    while hub.wait_until_active() {
        let (hr, elapsed) = flush();
        if hr < 0 {
            deliver_fallback_until_acked(
                hub,
                &mut snapshot,
                backoff.initial,
                backoff.max,
                &mut post_fallback,
                &mut is_window,
            );
            break;
        }
        if elapsed < MIN_VBLANK_INTERVAL {
            fast_returns = fast_returns.saturating_add(1);
            if fast_returns >= FAST_RETURN_LIMIT {
                deliver_fallback_until_acked(
                    hub,
                    &mut snapshot,
                    backoff.initial,
                    backoff.max,
                    &mut post_fallback,
                    &mut is_window,
                );
                break;
            }
        } else {
            fast_returns = 0;
        }

        if !hub.snapshot_subscribers(&mut snapshot) {
            break;
        }
        let tick_now_us = now_us();
        dead_tokens.clear();
        for sub in &snapshot {
            if sub.signal.stop.load(Ordering::Acquire) {
                dead_tokens.push(sub.token);
                continue;
            }
            if sub.signal.in_cooldown(tick_now_us) {
                continue;
            }
            if sub
                .signal
                .vblank_pending
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // Re-check cooldown after synchronizing with the UI thread's
                // post-tick `vblank_pending.store(false, Release)` so a tick
                // that just entered cooldown never receives an extra post.
                if sub.signal.in_cooldown(tick_now_us) {
                    sub.signal.vblank_pending.store(false, Ordering::Release);
                } else if !post_vblank(sub.hwnd_raw, sub.token) {
                    sub.signal.vblank_pending.store(false, Ordering::Release);
                    if !is_window(sub.hwnd_raw) {
                        dead_tokens.push(sub.token);
                    }
                }
            }
        }
        hub.prune_tokens(&dead_tokens);
        // Drop `Arc<PacerSignal>` clones promptly before blocking in the next `flush()`.
        snapshot.clear();
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    use std::time::Instant;

    use super::{
        FALLBACK_TIMER_MS, PacerSignal, SharedPacerHub, VblankTickGate,
        handle_fallback_timer_message, monotonic_now_us, pack_token, run_shared_vblank_loop,
        unpack_token,
    };

    const WM_CLOSE: u32 = 0x0010;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_TIMER: u32 = 0x0113;
    const WM_APP_VBLANK: u32 = 0x8001;
    const WM_APP_FALLBACK_TIMER: u32 = 0x8002;
    const FALLBACK_TIMER_ID: usize = 1;
    const GWLP_USERDATA: i32 = -21;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const DROP_CLOSE_TIMEOUT_MS: u32 = 250;
    const QS_KEY: u32 = 0x0001;
    const QS_MOUSEBUTTON: u32 = 0x0004;
    const QS_HOST_PRIORITY_INPUT: u32 = QS_KEY | QS_MOUSEBUTTON;
    const HWND_MESSAGE: *mut c_void = -3isize as *mut c_void;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    type WndProc = unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize;
    type DwmFlushFn = unsafe extern "system" fn() -> i32;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<WndProc>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeLibrary(module: *mut c_void) -> i32;
        fn GetModuleHandleExW(
            flags: u32,
            module_name: *const c_void,
            module: *mut *mut c_void,
        ) -> i32;
        fn LoadLibraryExW(lib_file_name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, proc_name: *const c_char) -> *const c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(wc: *const WndClassExW) -> u16;
        fn UnregisterClassW(name: *const u16, instance: *mut c_void) -> i32;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: *mut c_void,
            menu: *mut c_void,
            instance: *mut c_void,
            param: *mut c_void,
        ) -> *mut c_void;
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn IsWindow(hwnd: *mut c_void) -> i32;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn SendMessageTimeoutW(
            hwnd: *mut c_void,
            msg: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowLongPtrW(hwnd: *mut c_void, index: i32, new_long: isize) -> isize;
        fn GetWindowLongPtrW(hwnd: *mut c_void, index: i32) -> isize;
        fn SetTimer(
            hwnd: *mut c_void,
            id_event: usize,
            elapse_ms: u32,
            timer_func: Option<unsafe extern "system" fn(*mut c_void, u32, usize, u32)>,
        ) -> usize;
        fn KillTimer(hwnd: *mut c_void, id_event: usize) -> i32;
        fn GetQueueStatus(flags: u32) -> u32;
    }

    static CLASS_NAME: [u16; 23] = [
        b'M' as u16,
        b'o' as u16,
        b'o' as u16,
        b's' as u16,
        b'e' as u16,
        b'W' as u16,
        b'i' as u16,
        b'n' as u16,
        b'3' as u16,
        b'2' as u16,
        b'E' as u16,
        b'd' as u16,
        b'i' as u16,
        b't' as u16,
        b'o' as u16,
        b'r' as u16,
        b'P' as u16,
        b'a' as u16,
        b'c' as u16,
        b'e' as u16,
        b'r' as u16,
        b'W' as u16,
        0,
    ];

    static DWMAPI_DLL: [u16; 11] = [
        b'd' as u16,
        b'w' as u16,
        b'm' as u16,
        b'a' as u16,
        b'p' as u16,
        b'i' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];

    static CLASS_USERS: Mutex<usize> = Mutex::new(0);
    static DWM_FLUSH: OnceLock<Option<DwmFlushFn>> = OnceLock::new();
    static SHARED_HUB: OnceLock<Arc<SharedPacerHub>> = OnceLock::new();

    fn shared_hub() -> &'static Arc<SharedPacerHub> {
        SHARED_HUB.get_or_init(|| Arc::new(SharedPacerHub::new()))
    }

    fn load_dwm_flush() -> Option<DwmFlushFn> {
        *DWM_FLUSH.get_or_init(|| {
            // SAFETY: `DWMAPI_DLL` is a static NUL-terminated UTF-16 string and
            // `LOAD_LIBRARY_SEARCH_SYSTEM32` restricts resolution to System32.
            // The system DLL handle is intentionally kept mapped for process
            // lifetime so the cached function pointer stays valid.
            let module = unsafe {
                LoadLibraryExW(
                    DWMAPI_DLL.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                return None;
            }
            // SAFETY: `module` is a live handle to `dwmapi.dll` and `"DwmFlush"`
            // is a NUL-terminated C string.
            let proc = unsafe { GetProcAddress(module, c"DwmFlush".as_ptr()) };
            if proc.is_null() {
                // SAFETY: `module` was returned by `LoadLibraryExW` above and
                // no pointer into it is retained.
                unsafe { FreeLibrary(module) };
                return None;
            }
            // SAFETY: `DwmFlush` has exact Win32 ABI `extern "system" fn() -> HRESULT (i32)`.
            Some(unsafe { std::mem::transmute::<*const c_void, DwmFlushFn>(proc) })
        })
    }

    struct Win32PacerCtx {
        on_tick: Box<dyn Fn()>,
        signal: Arc<PacerSignal>,
        tick_gate: VblankTickGate,
    }

    /// Clones a strong `Rc<Win32PacerCtx>` from `GWLP_USERDATA` on the owning UI thread so
    /// re-entrant `DestroyWindow` -> `WM_NCDESTROY` during `(ctx.on_tick)()` (e.g. nested modal
    /// `DoDragDrop` or synchronous close) cannot free `Win32PacerCtx` while `on_tick` is live.
    unsafe fn retain_pacer_ctx(hwnd: *mut c_void) -> Option<std::rc::Rc<Win32PacerCtx>> {
        // SAFETY: `GWLP_USERDATA` holds `Rc::into_raw` on this owning UI thread until `WM_NCDESTROY`.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Win32PacerCtx;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` owns a live strong count in `GWLP_USERDATA` on this thread; incrementing
        // before wrapping yields an independent `Rc` guard.
        unsafe {
            std::rc::Rc::increment_strong_count(ptr);
            Some(std::rc::Rc::from_raw(ptr))
        }
    }

    unsafe extern "system" fn pacer_wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_APP_VBLANK => {
                // SAFETY: Called on the owning UI thread where `GWLP_USERDATA` is managed.
                if let Some(ctx) = unsafe { retain_pacer_ctx(hwnd) } {
                    let msg_token = unpack_token(wparam, lparam);
                    ctx.tick_gate.handle_vblank_message(
                        msg_token,
                        &ctx.signal,
                        || {
                            // SAFETY: `GetQueueStatus` inspects the calling UI thread's input
                            // queue without removing messages. Only discrete key/click flags
                            // (`QS_KEY | QS_MOUSEBUTTON`) yield; `QS_MOUSEMOVE` is excluded so
                            // continuous knob drags keep repainting smoothly.
                            unsafe { GetQueueStatus(QS_HOST_PRIORITY_INPUT) != 0 }
                        },
                        monotonic_now_us,
                        || (ctx.on_tick)(),
                    );
                }
                0
            }
            WM_APP_FALLBACK_TIMER => {
                // SAFETY: Called on the owning UI thread where `GWLP_USERDATA` is managed.
                if let Some(ctx) = unsafe { retain_pacer_ctx(hwnd) } {
                    handle_fallback_timer_message(
                        unpack_token(wparam, lparam),
                        &ctx.signal,
                        || {
                            // SAFETY: `hwnd` is live on this owning thread; arm `USER_TIMER_MINIMUM`.
                            unsafe {
                                SetTimer(hwnd, FALLBACK_TIMER_ID, FALLBACK_TIMER_MS, None) != 0
                            }
                        },
                        || {
                            if ctx.signal.token != 0 {
                                shared_hub().ack_fallback(ctx.signal.token);
                            }
                            crate::diagnostics::record_pacer_mode("SetTimer10ms");
                            (ctx.on_tick)();
                        },
                    );
                }
                0
            }
            WM_TIMER if wparam == FALLBACK_TIMER_ID => {
                // SAFETY: Called on the owning UI thread where `GWLP_USERDATA` is managed.
                if let Some(ctx) = unsafe { retain_pacer_ctx(hwnd) }
                    && !ctx.signal.stop.load(Ordering::Acquire)
                {
                    (ctx.on_tick)();
                }
                0
            }
            WM_CLOSE => {
                // SAFETY: Runs on the owning thread; stops any fallback timer and destroys `hwnd`.
                unsafe {
                    KillTimer(hwnd, FALLBACK_TIMER_ID);
                    DestroyWindow(hwnd) as isize
                }
            }
            WM_NCDESTROY => {
                // SAFETY: Final message on the owning thread; swap user data to 0 first.
                let ptr =
                    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *const Win32PacerCtx;
                if !ptr.is_null() {
                    // SAFETY: Allocated via `Rc::into_raw` in `Win32EditorPacer::start`; this
                    // drops the window's strong reference while any active `retain_pacer_ctx`
                    // guard on the stack remains valid until `on_tick` returns.
                    drop(unsafe { std::rc::Rc::from_raw(ptr) });
                }
                // SAFETY: Standard default teardown.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            // SAFETY: Standard fallback for unhandled window messages.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn retain_module() -> *mut c_void {
        let mut module = std::ptr::null_mut();
        // SAFETY: `pacer_wnd_proc` is a code address inside this module; increments module refcount.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                pacer_wnd_proc as *const c_void,
                &raw mut module,
            )
        };
        if ok != 0 {
            module
        } else {
            std::ptr::null_mut()
        }
    }

    fn acquire_class(hinst: *mut c_void) -> bool {
        let mut users = CLASS_USERS.lock().unwrap_or_else(PoisonError::into_inner);
        if *users == 0 {
            let wc = WndClassExW {
                cb_size: u32::try_from(std::mem::size_of::<WndClassExW>()).unwrap_or(0),
                style: 0,
                lpfn_wnd_proc: Some(pacer_wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: std::ptr::null_mut(),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: CLASS_NAME.as_ptr(),
                h_icon_sm: std::ptr::null_mut(),
            };
            // SAFETY: `wc` is initialized and `CLASS_NAME` is static NUL-terminated UTF-16.
            let atom = unsafe { RegisterClassExW(&raw const wc) };
            if atom == 0 {
                return false;
            }
        }
        *users += 1;
        true
    }

    fn release_class_and_module(hinst: *mut c_void) {
        let mut users = CLASS_USERS.lock().unwrap_or_else(PoisonError::into_inner);
        if *users > 0 {
            *users -= 1;
            // SAFETY: Last window using `CLASS_NAME` has been destroyed.
            if *users == 0 && unsafe { UnregisterClassW(CLASS_NAME.as_ptr(), hinst) } == 0 {
                *users = 1;
                return;
            }
        }
        drop(users);
        // SAFETY: Balances `retain_module`.
        unsafe { FreeLibrary(hinst) };
    }

    /// Monitor-refresh-rate DWM `VBlank` pacer (with automatic `10 ms` `SetTimer`
    /// fallback) delivering ticks on the host UI thread.
    pub struct Win32EditorPacer {
        hwnd: *mut c_void,
        module: *mut c_void,
        thread: std::thread::ThreadId,
        signal: Arc<PacerSignal>,
        subscribed: bool,
    }

    // SAFETY: `signal` is atomic; `DestroyWindow` runs on the owning thread directly or via
    // thread-safe `SendMessageTimeoutW(..., WM_CLOSE, ...)`. `Win32PacerCtx` (including `on_tick`)
    // is created, invoked, and dropped strictly on the owning UI thread.
    unsafe impl Send for Win32EditorPacer {}
    // SAFETY: No `&self` method mutates the window handle.
    unsafe impl Sync for Win32EditorPacer {}

    impl Win32EditorPacer {
        /// Start pacing `on_tick` on the calling (host UI) thread.
        ///
        /// Uses `dwmapi.dll!DwmFlush()` on a pinned background thread when
        /// available, automatically falling back to a `10 ms` Win32 `SetTimer`
        /// if DWM is unavailable, returns an error, or stub-spins.
        #[must_use]
        pub fn start<F>(on_tick: F) -> Option<Self>
        where
            F: Fn() + 'static,
        {
            let hinst = retain_module();
            if hinst.is_null() {
                return None;
            }
            if !acquire_class(hinst) {
                // SAFETY: Releases module refcount on class registration failure.
                unsafe { FreeLibrary(hinst) };
                return None;
            }
            // SAFETY: `CLASS_NAME` is registered for `hinst` and NUL-terminated.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    CLASS_NAME.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null_mut(),
                )
            };
            if hwnd.is_null() {
                release_class_and_module(hinst);
                return None;
            }

            // Probe `dwmapi.dll!DwmFlush` BEFORE touching the shared hub so
            // DWM-less systems never touch worker state or register a token.
            let dwm_flush = load_dwm_flush();
            let signal = if dwm_flush.is_some() {
                shared_hub().alloc_signal()
            } else {
                Arc::new(PacerSignal::new(0))
            };
            let ctx = std::rc::Rc::into_raw(std::rc::Rc::new(Win32PacerCtx {
                on_tick: Box::new(on_tick),
                signal: Arc::clone(&signal),
                tick_gate: VblankTickGate::new(),
            }));
            // SAFETY: `hwnd` was just created on this thread; `WM_NCDESTROY` reclaims `ctx`.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize) };

            let started_vblank = if let Some(flush) = dwm_flush {
                shared_hub().subscribe_and_ensure_worker(
                    hwnd as usize,
                    Arc::clone(&signal),
                    |worker_hub| {
                        crate::tasks::pin_module_for_shared_workers();
                        std::thread::Builder::new()
                            .name("moose-dwm-pacer".into())
                            .spawn(move || {
                                run_shared_vblank_loop(
                                    &worker_hub,
                                    || {
                                        let start = Instant::now();
                                        // SAFETY: `flush` is the system `dwmapi.dll!DwmFlush` entry point.
                                        let hr = unsafe { flush() };
                                        (hr, start.elapsed())
                                    },
                                    |hwnd_raw, token| {
                                        let (wparam, lparam) = pack_token(token);
                                        // SAFETY: `PostMessageW` is thread-safe and returns 0 if `hwnd`
                                        // was destroyed.
                                        unsafe {
                                            PostMessageW(
                                                hwnd_raw as *mut c_void,
                                                WM_APP_VBLANK,
                                                wparam,
                                                lparam,
                                            ) != 0
                                        }
                                    },
                                    |hwnd_raw, token| {
                                        let (wparam, lparam) = pack_token(token);
                                        // SAFETY: `PostMessageW` is thread-safe and returns 0 if `hwnd`
                                        // was destroyed or the queue is transiently full.
                                        unsafe {
                                            PostMessageW(
                                                hwnd_raw as *mut c_void,
                                                WM_APP_FALLBACK_TIMER,
                                                wparam,
                                                lparam,
                                            ) != 0
                                        }
                                    },
                                    |hwnd_raw| {
                                        // SAFETY: `IsWindow` is thread-safe for validity checks.
                                        unsafe { IsWindow(hwnd_raw as *mut c_void) != 0 }
                                    },
                                );
                            })
                            .is_ok()
                    },
                )
            } else {
                false
            };

            if started_vblank {
                crate::diagnostics::record_pacer_mode("DwmVBlank");
            } else {
                // SAFETY: `hwnd` is live on this owning UI thread; arm `USER_TIMER_MINIMUM` fallback.
                if unsafe { SetTimer(hwnd, FALLBACK_TIMER_ID, FALLBACK_TIMER_MS, None) } == 0 {
                    signal.stop.store(true, Ordering::Release);
                    // SAFETY: Destroying `hwnd` on its owning thread reclaims `ctx` in `WM_NCDESTROY`.
                    unsafe { DestroyWindow(hwnd) };
                    release_class_and_module(hinst);
                    return None;
                }
                signal.fallback_armed.store(true, Ordering::Release);
                crate::diagnostics::record_pacer_mode("SetTimer10ms");
            }

            Some(Self {
                hwnd,
                module: hinst,
                thread: std::thread::current().id(),
                signal,
                subscribed: started_vblank,
            })
        }
    }

    impl Drop for Win32EditorPacer {
        fn drop(&mut self) {
            self.signal.stop.store(true, Ordering::Release);
            if self.subscribed {
                shared_hub().unregister(self.signal.token);
            }
            let on_owner = std::thread::current().id() == self.thread;
            let destroyed = if on_owner {
                // SAFETY: Owning UI thread may kill any fallback timer and destroy `hwnd` directly.
                unsafe {
                    KillTimer(self.hwnd, FALLBACK_TIMER_ID);
                    DestroyWindow(self.hwnd) != 0
                }
            } else {
                let mut result = 0usize;
                // SAFETY: Thread-safe bounded synchronous dispatch of `WM_CLOSE`.
                unsafe {
                    SendMessageTimeoutW(
                        self.hwnd,
                        WM_CLOSE,
                        0,
                        0,
                        SMTO_ABORTIFHUNG,
                        DROP_CLOSE_TIMEOUT_MS,
                        &raw mut result,
                    ) != 0
                        && result != 0
                }
            };
            // Only release the module reference on the owning UI thread where the host guarantees
            // the plugin DLL stays mapped; off-thread drops leak the ref to avoid self-FreeLibrary.
            if destroyed && on_owner {
                release_class_and_module(self.module);
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::Win32EditorPacer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_timer_interval_avoids_win32_32fps_quantization_cliff() {
        const { assert!(FALLBACK_TIMER_MS == 10) };
        const { assert!(FALLBACK_TIMER_MS < 16) };
    }

    #[test]
    fn generation_token_round_trips_through_wparam_lparam() {
        for token in [
            1u64,
            0xFFFF_FFFF,
            0x0000_0001_0000_0000,
            0xDEAD_BEEF_CAFE_BABE,
            u64::MAX,
        ] {
            let (wparam, lparam) = pack_token(token);
            assert_eq!(unpack_token(wparam, lparam), token);
        }
    }

    fn test_subscribe(hub: &Arc<SharedPacerHub>, hwnd: usize) -> (Arc<PacerSignal>, bool) {
        let signal = hub.alloc_signal();
        let active = hub.subscribe_and_ensure_worker(hwnd, Arc::clone(&signal), |_| true);
        (signal, active)
    }

    #[test]
    fn shared_hub_spawns_single_worker_for_sixteen_instances_and_assigns_monotonic_tokens() {
        let hub = Arc::new(SharedPacerHub::new());
        let mut signals = Vec::new();
        let mut spawn_requests = 0usize;
        let mut prev_token = 0u64;

        for idx in 1..=16usize {
            let signal = hub.alloc_signal();
            let active = hub.subscribe_and_ensure_worker(idx * 0x100, Arc::clone(&signal), |_| {
                spawn_requests += 1;
                true
            });
            assert!(active);
            assert!(
                signal.token > prev_token,
                "tokens must be strictly monotonic"
            );
            prev_token = signal.token;
            signals.push(signal);
        }

        assert_eq!(
            spawn_requests, 1,
            "16 instances must share exactly one DwmFlush worker thread"
        );
        assert_eq!(hub.subscriber_count(), 16);

        // Fan out one VBlank across all 16 windows while window #1 stays busy on VBlank #2.
        let mut flush_calls = 0u32;
        let mut posted: Vec<(usize, u64)> = Vec::new();
        run_shared_vblank_loop(
            &hub,
            || {
                flush_calls += 1;
                if flush_calls == 2 {
                    // Drain windows 2..=16, leaving window 1 pending so only window 1 coalesces.
                    for sig in &signals[1..] {
                        sig.vblank_pending.store(false, Ordering::Release);
                    }
                } else if flush_calls == 3 {
                    hub.shutdown();
                }
                (0, Duration::from_millis(8))
            },
            |hwnd, token| {
                posted.push((hwnd, token));
                true
            },
            |_, _| true,
            |_| true,
        );

        assert_eq!(flush_calls, 3);
        // VBlank #1: all 16 posted. VBlank #2: 15 posted (window 1 coalesced). VBlank #3: shutdown.
        assert_eq!(posted.len(), 31);
        let win1_posts = posted
            .iter()
            .filter(|&&(hwnd, token)| hwnd == 0x100 && token == signals[0].token)
            .count();
        assert_eq!(win1_posts, 1, "busy window 1 must coalesce independently");
    }

    #[test]
    fn shared_hub_callbacks_never_hold_registry_lock_under_reentrancy() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig1, active1) = test_subscribe(&hub, 0x1000);
        let (sig2, active2) = test_subscribe(&hub, 0x2000);
        assert!(active1 && active2);
        let mut dynamic_token = None;
        let mut flush_calls = 0u32;
        let mut seen_tokens: Vec<u64> = Vec::new();

        run_shared_vblank_loop(
            &hub,
            || {
                flush_calls += 1;
                if flush_calls == 2 {
                    sig1.vblank_pending.store(false, Ordering::Release);
                    sig2.vblank_pending.store(false, Ordering::Release);
                } else if flush_calls == 3 {
                    hub.shutdown();
                }
                (0, Duration::from_millis(8))
            },
            |_hwnd, token| {
                seen_tokens.push(token);
                // Re-entrantly mutate the registry from inside the dispatch callback:
                // this would deadlock immediately if the registry lock were held.
                if token == sig1.token && dynamic_token.is_none() {
                    hub.unregister(sig2.token);
                    let sig3 = hub.alloc_signal();
                    let mut spawned_again = false;
                    let active3 =
                        hub.subscribe_and_ensure_worker(0x3000, Arc::clone(&sig3), |_| {
                            spawned_again = true;
                            true
                        });
                    assert!(active3);
                    assert!(!spawned_again);
                    assert!(sig3.token > sig2.token);
                    dynamic_token = Some(sig3.token);
                }
                true
            },
            |_, _| true,
            |_| true,
        );

        let reg3_token = dynamic_token.expect("re-entrant registration must succeed");
        // VBlank #1 snapshotted [sig1, sig2]; VBlank #2 snapshotted [sig1, sig3].
        assert!(seen_tokens.contains(&sig1.token));
        assert!(seen_tokens.contains(&reg3_token));
        assert_eq!(
            seen_tokens.iter().filter(|&&t| t == sig2.token).count(),
            1,
            "unregistered sig2 must not receive VBlank #2"
        );
    }

    #[test]
    fn vblank_loop_paces_coalesces_and_stops_cleanly() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);
        let mut flush_calls = 0u32;
        let mut vblanks = 0u32;
        let mut fallbacks = 0u32;

        run_shared_vblank_loop(
            &hub,
            || {
                flush_calls += 1;
                if flush_calls == 2 {
                    // Simulate UI thread still busy from VBlank #1: vblank_pending stays true.
                    assert!(sig.vblank_pending.load(Ordering::Acquire));
                } else if flush_calls == 3 {
                    // UI thread drained VBlank #1 before VBlank #3 arrives.
                    sig.vblank_pending.store(false, Ordering::Release);
                } else if flush_calls == 4 {
                    sig.stop.store(true, Ordering::Release);
                    hub.shutdown();
                }
                (0, Duration::from_millis(8))
            },
            |_hwnd, token| {
                assert_eq!(token, sig.token);
                vblanks += 1;
                true
            },
            |_, _| {
                fallbacks += 1;
                true
            },
            |_| true,
        );

        assert_eq!(flush_calls, 4);
        assert_eq!(vblanks, 2, "busy UI VBlank #2 must coalesce");
        assert_eq!(fallbacks, 0);
    }

    #[test]
    fn vblank_loop_falls_back_immediately_on_dwm_error_hresult_for_all_and_future_subscribers() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig1, active1) = test_subscribe(&hub, 0x10);
        let (sig2, active2) = test_subscribe(&hub, 0x20);
        assert!(active1 && active2);
        let mut flush_calls = 0u32;
        let mut vblanks = 0u32;
        let mut fallbacks: Vec<(usize, u64)> = Vec::new();

        // DWM_E_COMPOSITIONDISABLED = 0x80263001 (negative i32)
        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_shared_vblank_loop_with_backoff(
            &hub,
            Duration::ZERO,
            Duration::ZERO,
            || {
                flush_calls += 1;
                (dwm_disabled, Duration::from_micros(50))
            },
            |_, _| {
                vblanks += 1;
                true
            },
            |hwnd, token| {
                fallbacks.push((hwnd, token));
                if token == sig1.token {
                    sig1.fallback_armed.store(true, Ordering::Release);
                } else if token == sig2.token {
                    sig2.fallback_armed.store(true, Ordering::Release);
                }
                true
            },
            |_| true,
        );

        assert_eq!(flush_calls, 1);
        assert_eq!(vblanks, 0);
        assert_eq!(fallbacks, vec![(0x10, sig1.token), (0x20, sig2.token)]);
        assert_eq!(hub.pending_fallback_count(), 0);

        // Any future window sees `dwm_failed == true` immediately and arms fallback directly.
        let sig3 = hub.alloc_signal();
        let mut spawned = false;
        let active3 = hub.subscribe_and_ensure_worker(0x30, sig3, |_| {
            spawned = true;
            true
        });
        assert!(!active3);
        assert!(!spawned);
    }

    #[test]
    fn vblank_loop_retries_transient_fallback_post_failure() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);
        let mut attempts = 0u32;

        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_shared_vblank_loop_with_backoff(
            &hub,
            Duration::ZERO,
            Duration::ZERO,
            || (dwm_disabled, Duration::from_micros(50)),
            |_, _| true,
            |_, token| {
                attempts += 1;
                attempts >= 2
                    && handle_fallback_timer_message(
                        token,
                        &sig,
                        || true,
                        || hub.ack_fallback(token),
                    )
            },
            |_| true,
        );

        assert_eq!(
            attempts, 2,
            "transient fallback PostMessageW failure must retry"
        );
        assert!(sig.fallback_armed.load(Ordering::Acquire));
        assert_eq!(hub.pending_fallback_count(), 0);
    }

    #[test]
    fn vblank_loop_retries_fallback_past_five_failures_until_live_window_recovers() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);
        let mut attempts = 0u32;
        let mut armed_ticks = 0u32;

        // Simulate a live HWND whose message queue is full for 8 consecutive attempts
        // (> old 5-attempt cap) before recovering on attempt 9.
        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_shared_vblank_loop_with_backoff(
            &hub,
            Duration::ZERO,
            Duration::ZERO,
            || (dwm_disabled, Duration::from_micros(50)),
            |_, _| true,
            |_, token| {
                attempts += 1;
                if attempts <= 8 {
                    return false;
                }
                assert!(handle_fallback_timer_message(
                    token,
                    &sig,
                    || true,
                    || {
                        hub.ack_fallback(token);
                        armed_ticks += 1;
                    },
                ));
                true
            },
            |_| true,
        );

        assert_eq!(
            attempts, 9,
            "live HWND must keep retrying past 5 full-queue failures until delivered"
        );
        assert!(sig.fallback_armed.load(Ordering::Acquire));
        assert_eq!(armed_ticks, 1);
        assert_eq!(hub.pending_fallback_count(), 0);
    }

    #[test]
    fn fallback_timer_retries_when_set_timer_fails_transiently() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);

        // Stale token must be ignored without touching `SetTimer` or `fallback_armed`.
        let mut stale_called = false;
        assert!(!handle_fallback_timer_message(
            sig.token.wrapping_add(99),
            &sig,
            || {
                stale_called = true;
                true
            },
            || {},
        ));
        assert!(!stale_called);
        assert!(!sig.fallback_armed.load(Ordering::Acquire));

        let mut post_attempts = 0u32;
        let mut set_timer_calls = 0u32;
        let mut on_armed_calls = 0u32;

        // `PostMessageW` succeeds every pass, but `SetTimer` transiently returns 0
        // on the first two deliveries and succeeds on the third.
        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_shared_vblank_loop_with_backoff(
            &hub,
            Duration::ZERO,
            Duration::ZERO,
            || (dwm_disabled, Duration::from_micros(50)),
            |_, _| true,
            |_, token| {
                post_attempts += 1;
                let armed = handle_fallback_timer_message(
                    token,
                    &sig,
                    || {
                        set_timer_calls += 1;
                        set_timer_calls >= 3
                    },
                    || {
                        hub.ack_fallback(token);
                        on_armed_calls += 1;
                    },
                );
                if set_timer_calls < 3 {
                    assert!(
                        !armed && !sig.fallback_armed.load(Ordering::Acquire),
                        "failed SetTimer must leave fallback unacknowledged for retry"
                    );
                } else {
                    assert!(armed && sig.fallback_armed.load(Ordering::Acquire));
                }
                true
            },
            |_| true,
        );

        assert_eq!(post_attempts, 3);
        assert_eq!(set_timer_calls, 3);
        assert_eq!(on_armed_calls, 1);
        assert_eq!(hub.pending_fallback_count(), 0);

        // Duplicate delivery after arming is a strict no-op (no double SetTimer/tick).
        assert!(!handle_fallback_timer_message(
            sig.token,
            &sig,
            || {
                set_timer_calls += 1;
                true
            },
            || {
                on_armed_calls += 1;
            },
        ));
        assert_eq!(set_timer_calls, 3);
        assert_eq!(on_armed_calls, 1);
    }

    #[test]
    fn pending_fallback_prunes_closed_or_destroyed_windows_without_hanging() {
        use std::sync::atomic::AtomicU32;

        let hub = Arc::new(SharedPacerHub::new());
        let (sig_unreg, active1) = test_subscribe(&hub, 0x10);
        let (_sig_dead, active2) = test_subscribe(&hub, 0x20);
        assert!(active1 && active2);

        let mut passes_10 = 0u32;
        let passes_20 = AtomicU32::new(0);
        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_shared_vblank_loop_with_backoff(
            &hub,
            Duration::ZERO,
            Duration::ZERO,
            || (dwm_disabled, Duration::from_micros(50)),
            |_, _| true,
            |hwnd, token| {
                if hwnd == 0x10 {
                    passes_10 += 1;
                    if passes_10 == 3 {
                        // Simulate editor dropping mid-retry while queue is still full.
                        sig_unreg.stop.store(true, Ordering::Release);
                        hub.unregister(token);
                    }
                } else if hwnd == 0x20 {
                    passes_20.fetch_add(1, Ordering::AcqRel);
                }
                false
            },
            |hwnd| {
                // Window 0x20 is destroyed externally after 4 failed post attempts.
                !(hwnd == 0x20 && passes_20.load(Ordering::Acquire) >= 4)
            },
        );

        assert_eq!(passes_10, 3);
        assert_eq!(passes_20.load(Ordering::Acquire), 4);
        assert_eq!(hub.pending_fallback_count(), 0);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn vblank_loop_falls_back_after_four_consecutive_sub_ms_returns() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);
        let mut flush_calls = 0u32;
        let mut fallbacks = 0u32;

        run_shared_vblank_loop_with_backoff(
            &hub,
            Duration::ZERO,
            Duration::ZERO,
            || {
                flush_calls += 1;
                (0, Duration::from_micros(100))
            },
            |_, _| true,
            |_, token| {
                fallbacks += 1;
                handle_fallback_timer_message(token, &sig, || true, || hub.ack_fallback(token))
            },
            |_| true,
        );

        assert_eq!(flush_calls, FAST_RETURN_LIMIT);
        assert_eq!(fallbacks, 1);
        assert_eq!(hub.pending_fallback_count(), 0);
    }

    #[test]
    fn vblank_loop_resets_fast_return_streak_on_normal_vblank() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);
        let mut flush_calls = 0u32;
        let mut fallbacks = 0u32;

        // 3 fast returns, 1 normal VBlank (resets streak), 3 fast returns, then stop: no fallback.
        run_shared_vblank_loop(
            &hub,
            || {
                flush_calls += 1;
                match flush_calls {
                    1..=3 | 5..=7 => (0, Duration::from_micros(200)),
                    4 => (0, Duration::from_millis(6)),
                    _ => {
                        sig.stop.store(true, Ordering::Release);
                        hub.shutdown();
                        (0, Duration::from_millis(6))
                    }
                }
            },
            |_, _| true,
            |_, _| {
                fallbacks += 1;
                true
            },
            |_| true,
        );

        assert_eq!(fallbacks, 0);
        assert_eq!(flush_calls, 8);
    }

    #[test]
    fn vblank_loop_prunes_window_destroyed_during_post() {
        let hub = Arc::new(SharedPacerHub::new());
        let (sig, active) = test_subscribe(&hub, 0x10);
        assert!(active);
        let mut flush_calls = 0u32;
        let mut fallbacks = 0u32;

        run_shared_vblank_loop(
            &hub,
            || {
                flush_calls += 1;
                (0, Duration::from_millis(8))
            },
            |_, _| false,
            |_, _| {
                fallbacks += 1;
                true
            },
            |_| {
                hub.shutdown();
                false
            },
        );

        assert_eq!(flush_calls, 1);
        assert_eq!(fallbacks, 0);
        assert!(!sig.vblank_pending.load(Ordering::Acquire));
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn concurrent_subscribers_across_failed_worker_spawn_are_never_stranded() {
        use std::sync::mpsc;

        // Case 1: Subscriber 1 fails to spawn while Subscriber 2 arrives concurrently.
        // Subscriber 2 must block until Subscriber 1's spawn settles, then attempt its
        // own spawn (and succeed) rather than observing a phantom worker.
        let hub = Arc::new(SharedPacerHub::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (sub2_done_tx, sub2_done_rx) = mpsc::channel();
        let sub2_spawned = Arc::new(AtomicBool::new(false));

        let hub1 = Arc::clone(&hub);
        let t1 = std::thread::spawn(move || {
            let sig1 = hub1.alloc_signal();
            hub1.subscribe_and_ensure_worker(0x100, sig1, |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                false
            })
        });

        // Wait until Thread 1 has entered `WorkerState::Spawning`.
        entered_rx.recv().unwrap();

        let hub2 = Arc::clone(&hub);
        let sub2_spawned_clone = Arc::clone(&sub2_spawned);
        let t2 = std::thread::spawn(move || {
            let sig2 = hub2.alloc_signal();
            let active = hub2.subscribe_and_ensure_worker(0x200, sig2, |_| {
                sub2_spawned_clone.store(true, Ordering::Release);
                true
            });
            sub2_done_tx.send(active).unwrap();
            active
        });

        // While Thread 1 is mid-spawn, Thread 2 MUST NOT return early assuming a worker exists.
        assert!(
            matches!(
                sub2_done_rx.recv_timeout(Duration::from_millis(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "concurrent subscriber must wait for in-flight spawn to resolve"
        );

        // Fail Thread 1's spawn.
        release_tx.send(()).unwrap();
        assert!(
            !t1.join().unwrap(),
            "failed spawner must receive false and arm SetTimer fallback"
        );
        assert!(
            t2.join().unwrap(),
            "waiting subscriber must take over spawn after failure and succeed"
        );
        assert!(
            sub2_spawned.load(Ordering::Acquire),
            "waiting subscriber must actually spawn the worker once state returns to Idle"
        );
        assert_eq!(
            hub.subscriber_count(),
            1,
            "failed spawner must not remain registered; only the active subscriber is tracked"
        );

        // Case 2: Both concurrent subscribers fail to spawn -> neither is stranded,
        // both get `false` (arm SetTimer), subscriber count is 0, and a later subscriber
        // can still spawn cleanly.
        let hub_both_fail = Arc::new(SharedPacerHub::new());
        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel();

        let hf1 = Arc::clone(&hub_both_fail);
        let f1 = std::thread::spawn(move || {
            let sig = hf1.alloc_signal();
            hf1.subscribe_and_ensure_worker(0x300, sig, |_| {
                entered2_tx.send(()).unwrap();
                release2_rx.recv().unwrap();
                false
            })
        });
        entered2_rx.recv().unwrap();

        let hf2 = Arc::clone(&hub_both_fail);
        let f2 = std::thread::spawn(move || {
            let sig = hf2.alloc_signal();
            hf2.subscribe_and_ensure_worker(0x400, sig, |_| false)
        });

        release2_tx.send(()).unwrap();
        assert!(!f1.join().unwrap());
        assert!(!f2.join().unwrap());
        assert_eq!(hub_both_fail.subscriber_count(), 0);

        let sig3 = hub_both_fail.alloc_signal();
        let mut third_spawned = false;
        assert!(hub_both_fail.subscribe_and_ensure_worker(0x500, sig3, |_| {
            third_spawned = true;
            true
        }));
        assert!(third_spawned);
        assert_eq!(hub_both_fail.subscriber_count(), 1);
    }

    #[test]
    fn vblank_pending_stays_true_during_on_tick_and_clears_on_return_and_panic() {
        let signal = PacerSignal::new(7);
        let gate = VblankTickGate::new();

        // Token mismatch leaves `vblank_pending` untouched and skips `on_tick`.
        signal.vblank_pending.store(true, Ordering::Release);
        let mut ran = false;
        assert_eq!(
            gate.handle_vblank_message(999, &signal, || false, || 10_000, || ran = true,),
            VblankTickOutcome::TokenMismatch
        );
        assert!(!ran);
        assert!(signal.vblank_pending.load(Ordering::Acquire));

        // Normal execution: `vblank_pending` MUST remain true throughout `on_tick`,
        // blocking any concurrent `DwmFlush` CAS, then clear strictly after return.
        let mut clock_calls = 0u32;
        let outcome = gate.handle_vblank_message(
            signal.token,
            &signal,
            || false,
            || {
                clock_calls += 1;
                if clock_calls == 1 { 10_000 } else { 12_000 }
            },
            || {
                ran = true;
                assert!(
                    signal.vblank_pending.load(Ordering::Acquire),
                    "vblank_pending must stay true while on_tick is executing"
                );
                assert!(
                    signal
                        .vblank_pending
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err(),
                    "DwmFlush thread must not post a second VBlank while on_tick is running"
                );
            },
        );
        assert_eq!(outcome, VblankTickOutcome::Executed);
        assert!(ran);
        assert!(
            !signal.vblank_pending.load(Ordering::Acquire),
            "vblank_pending must clear after on_tick returns"
        );

        // Panic unwind: RAII guard must still clear `vblank_pending`.
        signal.vblank_pending.store(true, Ordering::Release);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = gate.handle_vblank_message(
                signal.token,
                &signal,
                || false,
                || 20_000,
                || {
                    assert!(signal.vblank_pending.load(Ordering::Acquire));
                    panic!("simulated Win32 tick panic");
                },
            );
        }));
        assert!(res.is_err(), "panic must propagate to catch_unwind");
        assert!(
            !signal.vblank_pending.load(Ordering::Acquire),
            "vblank_pending must clear even when on_tick panics"
        );
    }

    #[test]
    fn vblank_tick_gate_yields_to_host_input_with_bounded_starvation_cap() {
        let signal = PacerSignal::new(11);
        let gate = VblankTickGate::new();
        let mut ticks = 0u32;

        // Up to `MAX_CONSECUTIVE_INPUT_YIELDS` consecutive VBlanks yield immediately
        // when a discrete keystroke or mouse click is pending in the host queue.
        for yield_idx in 0..MAX_CONSECUTIVE_INPUT_YIELDS {
            signal.vblank_pending.store(true, Ordering::Release);
            let outcome = gate.handle_vblank_message(
                signal.token,
                &signal,
                || true,
                || 10_000 + u64::from(yield_idx) * 8_000,
                || ticks += 1,
            );
            assert_eq!(
                outcome,
                VblankTickOutcome::YieldedToHostInput,
                "yield #{yield_idx} must defer to host click/key"
            );
            assert!(
                !signal.vblank_pending.load(Ordering::Acquire),
                "yielded tick must clear vblank_pending so next VBlank can post"
            );
        }
        assert_eq!(ticks, 0);

        // Next VBlank hits the consecutive yield cap and runs `on_tick` so held or
        // flooded input can never permanently starve plugin repaints.
        signal.vblank_pending.store(true, Ordering::Release);
        assert_eq!(
            gate.handle_vblank_message(signal.token, &signal, || true, || 30_000, || ticks += 1,),
            VblankTickOutcome::Executed
        );
        assert_eq!(ticks, 1);
        assert!(!signal.vblank_pending.load(Ordering::Acquire));

        // After executing, the yield budget resets; a subsequent discrete click yields again.
        signal.vblank_pending.store(true, Ordering::Release);
        assert_eq!(
            gate.handle_vblank_message(signal.token, &signal, || true, || 40_000, || ticks += 1,),
            VblankTickOutcome::YieldedToHostInput
        );
        assert_eq!(ticks, 1);

        // Once host input drains, normal ticks execute and reset any partial yield streak.
        signal.vblank_pending.store(true, Ordering::Release);
        assert_eq!(
            gate.handle_vblank_message(signal.token, &signal, || false, || 50_000, || ticks += 1,),
            VblankTickOutcome::Executed
        );
        assert_eq!(ticks, 2);

        // Full yield allowance is available again after the clean tick.
        for _ in 0..MAX_CONSECUTIVE_INPUT_YIELDS {
            signal.vblank_pending.store(true, Ordering::Release);
            assert_eq!(
                gate.handle_vblank_message(
                    signal.token,
                    &signal,
                    || true,
                    || 60_000,
                    || ticks += 1,
                ),
                VblankTickOutcome::YieldedToHostInput
            );
        }
        assert_eq!(ticks, 2);
    }

    #[test]
    fn overloaded_tick_enters_bounded_cooldown_and_resumes_after_expiry() {
        assert_eq!(
            compute_overload_cooldown(Duration::from_millis(8)),
            Duration::ZERO,
            "ticks at or below 8 ms budget must incur zero cooldown"
        );
        assert_eq!(
            compute_overload_cooldown(Duration::from_millis(12)),
            Duration::from_millis(12)
        );
        assert_eq!(
            compute_overload_cooldown(Duration::from_millis(200)),
            MAX_OVERLOAD_COOLDOWN,
            "extreme overruns must cap cooldown at 50 ms"
        );

        let signal = PacerSignal::new(42);
        let gate = VblankTickGate::new();
        let mut ticks = 0u32;

        // Tick takes 12 ms (10_000 us -> 22_000 us) > 8 ms budget -> cooldown until 34_000 us.
        signal.vblank_pending.store(true, Ordering::Release);
        let mut step = 0u32;
        assert_eq!(
            gate.handle_vblank_message(
                signal.token,
                &signal,
                || false,
                || {
                    step += 1;
                    if step == 1 { 10_000 } else { 22_000 }
                },
                || ticks += 1,
            ),
            VblankTickOutcome::Executed
        );
        assert_eq!(ticks, 1);
        assert!(signal.in_cooldown(22_000));
        assert!(signal.in_cooldown(33_999));
        assert!(!signal.in_cooldown(34_000));

        // Delivery arriving during cooldown is skipped without invoking `on_tick`.
        signal.vblank_pending.store(true, Ordering::Release);
        assert_eq!(
            gate.handle_vblank_message(signal.token, &signal, || false, || 28_000, || ticks += 1,),
            VblankTickOutcome::CooldownActive
        );
        assert_eq!(ticks, 1);
        assert!(!signal.vblank_pending.load(Ordering::Acquire));

        // Once cooldown expires at 34_000 us, a fast 2 ms tick runs and clears cooldown.
        signal.vblank_pending.store(true, Ordering::Release);
        step = 0;
        assert_eq!(
            gate.handle_vblank_message(
                signal.token,
                &signal,
                || false,
                || {
                    step += 1;
                    if step == 1 { 34_000 } else { 36_000 }
                },
                || ticks += 1,
            ),
            VblankTickOutcome::Executed
        );
        assert_eq!(ticks, 2);
        assert!(!signal.in_cooldown(36_000));
    }

    #[test]
    fn vblank_loop_skips_posting_during_overload_cooldown_and_resumes_automatically() {
        let hub = Arc::new(SharedPacerHub::new());
        let (heavy_sig, active_heavy) = test_subscribe(&hub, 0x100);
        let (light_sig, active_light) = test_subscribe(&hub, 0x200);
        assert!(active_heavy && active_light);

        let heavy_gate = VblankTickGate::new();
        let light_gate = VblankTickGate::new();

        // Synthetic 120 Hz VBlank timestamps (every 8_000 us).
        // VBlank #1 (t = 10_000): heavy tick runs 15 ms (ends at 25_000 -> cooldown until 40_000),
        //                         light tick runs 2 ms (no cooldown).
        // VBlank #2 (t = 26_000): heavy is in cooldown (26_000 < 40_000) -> NOT posted; light posts.
        // VBlank #3 (t = 34_000): heavy is still in cooldown (34_000 < 40_000) -> NOT posted; light posts.
        // VBlank #4 (t = 42_000): heavy cooldown expired (42_000 >= 40_000) -> posts & resumes!
        let vblank_times_us = [10_000u64, 26_000, 34_000, 42_000];
        let mut vblank_idx = 0usize;
        let current_now_us = Cell::new(0u64);
        let mut heavy_posts = 0u32;
        let mut light_posts = 0u32;

        run_shared_vblank_loop_with_clock(
            &hub,
            FallbackBackoff {
                initial: Duration::ZERO,
                max: Duration::ZERO,
            },
            || current_now_us.get(),
            || {
                if vblank_idx < vblank_times_us.len() {
                    current_now_us.set(vblank_times_us[vblank_idx]);
                    vblank_idx += 1;
                } else {
                    hub.shutdown();
                }
                (0, Duration::from_millis(8))
            },
            |hwnd, token| {
                if hwnd == 0x100 {
                    heavy_posts += 1;
                    let start = current_now_us.get();
                    let duration_us = if heavy_posts == 1 { 15_000 } else { 2_000 };
                    let mut calls = 0u32;
                    assert_eq!(
                        heavy_gate.handle_vblank_message(
                            token,
                            &heavy_sig,
                            || false,
                            || {
                                calls += 1;
                                if calls == 1 {
                                    start
                                } else {
                                    start + duration_us
                                }
                            },
                            || {},
                        ),
                        VblankTickOutcome::Executed
                    );
                } else if hwnd == 0x200 {
                    light_posts += 1;
                    let start = current_now_us.get();
                    let mut calls = 0u32;
                    assert_eq!(
                        light_gate.handle_vblank_message(
                            token,
                            &light_sig,
                            || false,
                            || {
                                calls += 1;
                                if calls == 1 { start } else { start + 2_000 }
                            },
                            || {},
                        ),
                        VblankTickOutcome::Executed
                    );
                }
                true
            },
            |_, _| true,
            |_| true,
        );

        assert_eq!(
            heavy_posts, 2,
            "DwmFlush worker must skip posting to overloaded window during cooldown and resume after"
        );
        assert_eq!(
            light_posts, 4,
            "healthy sibling window must keep pacing at full refresh rate independently"
        );
    }
}
