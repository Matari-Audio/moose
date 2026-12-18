//! Hang watchdog: one cold background thread that notices when plugin code stops making
//! progress inside a probed scope (UI frame, audio block, host callback).
//!
//! A [`HangProbe`] is two atomics. Entering a scope bumps a sequence counter and a depth
//! counter; leaving drops the depth. No clock read, lock, or allocation happens on the
//! probed thread, so probes are safe on the audio thread.
//!
//! The watchdog wakes every [`TICK_MS`]. A probe counts as stalled while its depth is
//! non-zero and its sequence has not moved since the previous tick. Once a probe has been
//! stalled for its threshold, one `hang` report is written and uploaded while the stall is
//! still going on, so the report exists even if the user then force-quits the host.
//!
//! Only stalls *inside our own code* are reported. A host that stops calling us (busy
//! project load, modal host dialog, minimised window) leaves depth at zero and never fires.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Watchdog poll interval.
const TICK_MS: u64 = 500;
/// A tick that arrives this late means the machine slept or the process was stopped
/// (debugger, `SIGSTOP`); stall counters reset instead of firing.
const SUSPEND_GAP_MS: u64 = 2_500;

/// Stall threshold for UI frame / event handling.
pub const UI_HANG_MS: u64 = 5_000;
/// Stall threshold for one audio block or latched audio-adjacent callback.
pub const AUDIO_HANG_MS: u64 = 3_000;
/// Stall threshold for host main-thread callbacks (state load/save, activation).
pub const HOST_CALLBACK_HANG_MS: u64 = 10_000;

pub(crate) struct ProbeInner {
    stage: &'static str,
    threshold_ms: u64,
    depth: AtomicU32,
    seq: AtomicU64,
    reported: AtomicBool,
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
pub struct HangScope<'a>(&'a ProbeInner);

impl Drop for HangScope<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.depth.fetch_sub(1, Ordering::Release);
    }
}

impl HangProbe {
    /// Creates and registers a probe. Cold path: call on a host or UI thread, never on the
    /// audio thread (it allocates and may spawn the watchdog thread).
    #[must_use]
    pub fn new(stage: &'static str, threshold_ms: u64) -> Self {
        let inner = Arc::new(ProbeInner {
            stage,
            threshold_ms: threshold_ms.max(TICK_MS * 2),
            depth: AtomicU32::new(0),
            seq: AtomicU64::new(0),
            reported: AtomicBool::new(false),
        });
        register(&inner);
        Self(inner)
    }

    /// Marks the start of a probed scope. Wait-free; safe on the audio thread.
    #[inline]
    pub fn enter(&self) -> HangScope<'_> {
        self.0.seq.fetch_add(1, Ordering::Relaxed);
        self.0.depth.fetch_add(1, Ordering::Acquire);
        HangScope(&self.0)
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
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(Tracked {
            probe: Arc::downgrade(probe),
            last_seq: probe.seq.load(Ordering::Relaxed),
            stalled_ms: 0,
        });
    ensure_thread();
}

fn ensure_thread() {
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
    let spawned = std::thread::Builder::new()
        .name("moose-diag-watchdog".into())
        .spawn(run);
    if spawned.is_err() {
        STARTED.store(false, Ordering::Release);
    }
}

fn run() {
    let mut last = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(TICK_MS));
        let now = Instant::now();
        let gap_ms = u64::try_from(now.duration_since(last).as_millis()).unwrap_or(u64::MAX);
        last = now;
        let suspended = gap_ms >= SUSPEND_GAP_MS;
        let fired = scan(gap_ms.min(TICK_MS * 2), suspended);
        for (stage, stalled_ms) in fired {
            super::record_hang(stage, stalled_ms);
        }
    }
}

/// One watchdog pass. Returns `(stage, stalled_ms)` for every probe that just crossed its
/// threshold. Split out from [`run`] so tests can drive it without sleeping.
pub(crate) fn scan(elapsed_ms: u64, suspended: bool) -> Vec<(&'static str, u64)> {
    let mut fired = Vec::new();
    let mut reg = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reg.retain_mut(|t| {
        let Some(p) = t.probe.upgrade() else {
            return false;
        };
        let seq = p.seq.load(Ordering::Relaxed);
        let busy = p.depth.load(Ordering::Acquire) > 0;
        if suspended || !busy || seq != t.last_seq {
            t.stalled_ms = 0;
        } else {
            t.stalled_ms = t.stalled_ms.saturating_add(elapsed_ms);
            if t.stalled_ms >= p.threshold_ms && !p.reported.swap(true, Ordering::AcqRel) {
                fired.push((p.stage, t.stalled_ms));
            }
        }
        t.last_seq = seq;
        true
    });
    fired
}

/// Process-wide probe for host main-thread callbacks that have no per-instance owner.
pub(crate) fn host_callback_probe() -> &'static HangProbe {
    static PROBE: OnceLock<HangProbe> = OnceLock::new();
    PROBE.get_or_init(|| HangProbe::new("host.callback", HOST_CALLBACK_HANG_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_busy_probe_fires_once_and_idle_or_progressing_probes_never_fire() {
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
    }
}
