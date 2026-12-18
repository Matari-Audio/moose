//! Fixed-size diagnostic ring buffers for UI frame timings, DSP profiler snapshots,
//! and bounded activity logs.
//!
//! - [`FrameTimings`]: zero-allocation 512-sample ring buffer computing p50/p95/p99/max
//!   frame durations on demand.
//! - [`DspPerfSnapshot`]: zero-allocation 64-block rolling CPU % ring with peak/budget,
//!   voice/xrun/click counters, and per-stage breakdown.
//! - [`ActivityRing`]: bounded FIFO ring buffer for structured live activity logs.

use std::collections::VecDeque;
use std::fmt::Write as _;

/// Fixed sample capacity of [`FrameTimings`].
pub const FRAME_TIMING_CAPACITY: usize = 512;

/// Fixed rolling-block history length of [`DspPerfSnapshot`].
pub const DSP_HISTORY_LEN: usize = 64;

/// Maximum number of per-stage DSP breakdown entries stored in [`DspPerfSnapshot`].
pub const MAX_DSP_STAGES: usize = 8;

/// Default bounded capacity of [`ActivityRing`].
pub const DEFAULT_ACTIVITY_CAPACITY: usize = 256;

/// Summary percentiles produced by [`FrameTimings::summary`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameTimingSummary {
    /// 50th percentile (median) frame time in milliseconds.
    pub p50_ms: f32,
    /// 95th percentile frame time in milliseconds.
    pub p95_ms: f32,
    /// 99th percentile frame time in milliseconds.
    pub p99_ms: f32,
    /// Maximum frame time in milliseconds within the active window.
    pub max_ms: f32,
    /// Number of recorded samples in the window (`0..=512`).
    pub count: usize,
}

/// Zero-allocation fixed 512-sample frame timing ring buffer.
///
/// Recording is `O(1)` with zero heap allocations; sorting occurs only when
/// [`Self::summary`] is explicitly requested.
#[derive(Clone, Copy, Debug)]
pub struct FrameTimings {
    samples_ms: [f32; FRAME_TIMING_CAPACITY],
    count: usize,
    next: usize,
}

impl Default for FrameTimings {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTimings {
    /// Creates an empty frame-timing ring buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples_ms: [0.0; FRAME_TIMING_CAPACITY],
            count: 0,
            next: 0,
        }
    }

    /// Records one frame duration in milliseconds.
    ///
    /// Non-finite or negative values are clamped to `0.0`.
    pub fn push_ms(&mut self, ms: f32) {
        let clean = if ms.is_finite() && ms > 0.0 { ms } else { 0.0 };
        self.samples_ms[self.next] = clean;
        self.next = (self.next + 1) % FRAME_TIMING_CAPACITY;
        self.count = (self.count + 1).min(FRAME_TIMING_CAPACITY);
    }

    /// Number of samples currently stored (`0..=512`).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` when no samples have been recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Resets all recorded samples.
    pub fn clear(&mut self) {
        self.count = 0;
        self.next = 0;
    }

    /// Computes nearest-rank p50, p95, p99, and maximum frame duration in milliseconds.
    #[must_use]
    pub fn summary(&self) -> FrameTimingSummary {
        if self.count == 0 {
            return FrameTimingSummary::default();
        }
        let mut sorted = self.samples_ms;
        let active = &mut sorted[..self.count];
        active.sort_unstable_by(f32::total_cmp);

        let percentile = |pct: usize| -> f32 {
            let idx = (self.count * pct).div_ceil(100).saturating_sub(1);
            active[idx.min(self.count - 1)]
        };

        FrameTimingSummary {
            p50_ms: percentile(50),
            p95_ms: percentile(95),
            p99_ms: percentile(99),
            max_ms: active[self.count - 1],
            count: self.count,
        }
    }
}

/// Per-stage DSP CPU timing breakdown entry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DspStageSample {
    /// Static human-readable stage name (e.g. `"Voice Render"`, `"Filters"`).
    pub name: &'static str,
    /// Average stage duration in microseconds.
    pub avg_us: f32,
    /// Peak stage duration in microseconds.
    pub peak_us: f32,
    /// Share of the audio block budget in percent (`0.0..=100.0+`).
    pub budget_pct: f32,
}

/// Zero-allocation audio-thread DSP performance snapshot with a 64-block rolling CPU % ring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DspPerfSnapshot {
    /// Smoothed/rolling average block duration in microseconds.
    pub total_avg_us: f32,
    /// Peak block duration observed in microseconds.
    pub total_peak_us: f32,
    /// Rolling average CPU load in percent across the active 64-block window.
    pub total_cpu_pct: f32,
    /// Peak CPU load in percent observed since creation or [`Self::reset_peaks`].
    pub peak_cpu_pct: f32,
    /// Latest audio block deadline budget in microseconds.
    pub budget_us: f32,
    /// Active polyphonic voice count on the most recent block.
    pub voices: u32,
    /// Cumulative audio buffer overrun (xrun) count.
    pub xruns: u64,
    /// Cumulative output discontinuity / click count.
    pub clicks: u64,
    /// Largest single-sample output delta observed.
    pub max_delta: f32,
    /// Total audio blocks recorded.
    pub blocks: u64,
    /// Rolling 64-block CPU % ring buffer.
    pub history_cpu_pct: [f32; DSP_HISTORY_LEN],
    /// Next write cursor inside [`Self::history_cpu_pct`].
    pub history_head: u8,
    /// Number of valid entries in [`Self::history_cpu_pct`] (`0..=64`).
    pub history_len: u8,
    /// Fixed per-stage timing breakdown slots.
    pub stages: [DspStageSample; MAX_DSP_STAGES],
    /// Number of active stages populated in [`Self::stages`] (`0..=8`).
    pub stage_count: u8,
}

impl Default for DspPerfSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl DspPerfSnapshot {
    /// Creates a zeroed DSP performance snapshot.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            total_avg_us: 0.0,
            total_peak_us: 0.0,
            total_cpu_pct: 0.0,
            peak_cpu_pct: 0.0,
            budget_us: 0.0,
            voices: 0,
            xruns: 0,
            clicks: 0,
            max_delta: 0.0,
            blocks: 0,
            history_cpu_pct: [0.0; DSP_HISTORY_LEN],
            history_head: 0,
            history_len: 0,
            stages: [DspStageSample {
                name: "",
                avg_us: 0.0,
                peak_us: 0.0,
                budget_pct: 0.0,
            }; MAX_DSP_STAGES],
            stage_count: 0,
        }
    }

    /// Records one completed audio block into the 64-block rolling history and counters.
    pub fn record_block(
        &mut self,
        block_us: f32,
        budget_us: f32,
        voices: u32,
        xrun: bool,
        clicks: u64,
        max_delta: f32,
    ) {
        let block_us = sanitize_non_negative(block_us);
        let budget_us = sanitize_non_negative(budget_us);
        let max_delta = sanitize_non_negative(max_delta);

        let cpu_pct = if budget_us > 0.0 {
            (block_us / budget_us) * 100.0
        } else {
            0.0
        };

        let head = usize::from(self.history_head) % DSP_HISTORY_LEN;
        self.history_cpu_pct[head] = cpu_pct;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "DSP_HISTORY_LEN is 64, always fits in u8"
        )]
        {
            self.history_head = ((head + 1) % DSP_HISTORY_LEN) as u8;
            self.history_len = (usize::from(self.history_len) + 1).min(DSP_HISTORY_LEN) as u8;
        }

        if self.blocks == 0 {
            self.total_avg_us = block_us;
        } else {
            self.total_avg_us = self.total_avg_us * 0.875 + block_us * 0.125;
        }
        self.total_peak_us = self.total_peak_us.max(block_us);
        self.peak_cpu_pct = self.peak_cpu_pct.max(cpu_pct);
        self.total_cpu_pct = self.rolling_avg_cpu_pct();
        self.budget_us = budget_us;
        self.voices = voices;
        if xrun {
            self.xruns = self.xruns.saturating_add(1);
        }
        self.clicks = self.clicks.saturating_add(clicks);
        self.max_delta = self.max_delta.max(max_delta);
        self.blocks = self.blocks.saturating_add(1);
    }

    /// Copies up to [`MAX_DSP_STAGES`] stage breakdown samples into this snapshot.
    pub fn set_stages(&mut self, stages: &[DspStageSample]) {
        let count = stages.len().min(MAX_DSP_STAGES);
        self.stages[..count].copy_from_slice(&stages[..count]);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "MAX_DSP_STAGES is 8, always fits in u8"
        )]
        {
            self.stage_count = count as u8;
        }
    }

    /// Active slice of populated stage breakdown samples.
    #[must_use]
    pub fn stages(&self) -> &[DspStageSample] {
        let count = usize::from(self.stage_count).min(MAX_DSP_STAGES);
        &self.stages[..count]
    }

    /// Number of recorded blocks in the rolling CPU history (`0..=64`).
    #[must_use]
    pub fn history_len(&self) -> usize {
        usize::from(self.history_len).min(DSP_HISTORY_LEN)
    }

    /// Returns the `index`-th oldest CPU % sample (`0 <= index < history_len()`).
    #[must_use]
    pub fn history_cpu_at(&self, index: usize) -> f32 {
        let len = self.history_len();
        if index >= len || len == 0 {
            return 0.0;
        }
        let head = usize::from(self.history_head) % DSP_HISTORY_LEN;
        let start = (head + DSP_HISTORY_LEN - len) % DSP_HISTORY_LEN;
        self.history_cpu_pct[(start + index) % DSP_HISTORY_LEN]
    }

    /// Computes the arithmetic mean CPU % across the active rolling history window.
    #[must_use]
    pub fn rolling_avg_cpu_pct(&self) -> f32 {
        let len = self.history_len();
        if len == 0 {
            return 0.0;
        }
        let mut sum = 0.0_f64;
        for i in 0..len {
            sum += f64::from(self.history_cpu_at(i));
        }
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "len <= 64 fits exactly in f64; final percentage fits comfortably in f32"
        )]
        {
            (sum / len as f64) as f32
        }
    }

    /// Resets peak hold metrics (`total_peak_us`, `peak_cpu_pct`, `max_delta`).
    pub fn reset_peaks(&mut self) {
        self.total_peak_us = 0.0;
        self.peak_cpu_pct = 0.0;
        self.max_delta = 0.0;
    }
}

fn sanitize_non_negative(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

/// Severity level for [`ActivityEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Level {
    /// Fine-grained diagnostic trace.
    Trace,
    /// Developer debugging message.
    Debug,
    /// Routine operational event.
    Info,
    /// Recoverable issue or degraded state.
    Warn,
    /// Operation failure or error condition.
    Error,
}

impl Level {
    /// Uppercase wire/display tag for this severity level.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Single structured entry stored in an [`ActivityRing`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityEntry {
    /// Severity level.
    pub level: Level,
    /// Timestamp in seconds (typically Unix epoch seconds or session uptime seconds).
    pub timestamp_secs: u64,
    /// Short subsystem or domain label (e.g. `"midi"`, `"preset"`, `"gpu"`).
    pub category: String,
    /// Human-readable activity message.
    pub message: String,
}

/// Bounded FIFO ring buffer for live diagnostic activity logs.
///
/// When full, pushing a new entry evicts the oldest entry and increments [`Self::dropped`].
#[derive(Clone, Debug)]
pub struct ActivityRing {
    entries: VecDeque<ActivityEntry>,
    capacity: usize,
    dropped: u64,
}

impl Default for ActivityRing {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityRing {
    /// Creates a ring buffer with [`DEFAULT_ACTIVITY_CAPACITY`] (256) slots.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_ACTIVITY_CAPACITY)
    }

    /// Creates a ring buffer with the specified maximum capacity (clamped to at least 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            entries: VecDeque::with_capacity(cap),
            capacity: cap,
            dropped: 0,
        }
    }

    /// Appends an entry, evicting the oldest entry if the ring is at capacity.
    pub fn push(&mut self, entry: ActivityEntry) {
        if self.entries.len() >= self.capacity {
            let _ = self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(entry);
    }

    /// Convenience helper to construct and push an [`ActivityEntry`].
    pub fn log(
        &mut self,
        level: Level,
        timestamp_secs: u64,
        category: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.push(ActivityEntry {
            level,
            timestamp_secs,
            category: category.into(),
            message: message.into(),
        });
    }

    /// Iterates over retained entries from oldest to newest.
    #[must_use]
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, ActivityEntry> {
        self.entries.iter()
    }

    /// Number of retained entries currently in the ring.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no entries are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Maximum number of entries retained before wrap-around eviction.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Total number of oldest entries evicted due to capacity wrap-around.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Removes all retained entries and resets the dropped counter.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.dropped = 0;
    }

    /// Formats all retained entries as newline-delimited log lines.
    #[must_use]
    pub fn format_lines(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            let _ = writeln!(
                out,
                "[{}] [{}] [{}] {}",
                entry.timestamp_secs,
                entry.level.as_str(),
                entry.category,
                entry.message
            );
        }
        out
    }
}

impl<'a> IntoIterator for &'a ActivityRing {
    type Item = &'a ActivityEntry;
    type IntoIter = std::collections::vec_deque::Iter<'a, ActivityEntry>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_timings_empty_and_percentiles_and_wrap() {
        let mut timings = FrameTimings::new();
        assert!(timings.is_empty());
        assert_eq!(timings.summary(), FrameTimingSummary::default());

        // Fill beyond 512 samples with 1.0 ms frames.
        for _ in 0..1024 {
            timings.push_ms(1.0);
        }
        assert_eq!(timings.len(), FRAME_TIMING_CAPACITY);

        // One spike of 20.0 ms is < 1% of 512 samples (index 511), so p50/p95/p99 stay 1.0 ms while max is 20.0 ms.
        timings.push_ms(20.0);
        let s1 = timings.summary();
        assert_eq!(s1.count, 512);
        assert!((s1.p50_ms - 1.0).abs() < f32::EPSILON);
        assert!((s1.p95_ms - 1.0).abs() < f32::EPSILON);
        assert!((s1.p99_ms - 1.0).abs() < f32::EPSILON);
        assert!((s1.max_ms - 20.0).abs() < f32::EPSILON);

        // Push 52 more 20.0 ms spikes (~10% of window): p50 stays 1.0 ms, p95 & p99 jump to 20.0 ms.
        for _ in 0..52 {
            timings.push_ms(20.0);
        }
        let s2 = timings.summary();
        assert!((s2.p50_ms - 1.0).abs() < f32::EPSILON);
        assert!((s2.p95_ms - 20.0).abs() < f32::EPSILON);
        assert!((s2.p99_ms - 20.0).abs() < f32::EPSILON);
        assert!((s2.max_ms - 20.0).abs() < f32::EPSILON);

        // Non-finite and negative durations sanitize cleanly to 0.0.
        timings.clear();
        timings.push_ms(f32::NAN);
        timings.push_ms(-5.0);
        timings.push_ms(4.0);
        let s3 = timings.summary();
        assert_eq!(s3.count, 3);
        assert!((s3.p50_ms - 0.0).abs() < f32::EPSILON);
        assert!((s3.max_ms - 4.0).abs() < f32::EPSILON);
    }

    #[test]
    fn dsp_perf_snapshot_rolling_avg_peak_and_stages() {
        let mut perf = DspPerfSnapshot::new();
        assert_eq!(perf.history_len(), 0);
        assert!((perf.rolling_avg_cpu_pct() - 0.0).abs() < f32::EPSILON);

        // Record 64 blocks at 25% CPU (250 us out of 1000 us budget).
        for _ in 0..64 {
            perf.record_block(250.0, 1000.0, 8, false, 0, 0.01);
        }
        assert_eq!(perf.history_len(), 64);
        assert_eq!(perf.blocks, 64);
        assert!((perf.total_cpu_pct - 25.0).abs() < 1e-4);
        assert!((perf.peak_cpu_pct - 25.0).abs() < 1e-4);

        // Record 32 blocks at 75% CPU (750 us out of 1000 us), with 1 xrun and 2 clicks on the first.
        perf.record_block(750.0, 1000.0, 16, true, 2, 0.45);
        for _ in 0..31 {
            perf.record_block(750.0, 1000.0, 16, false, 0, 0.02);
        }
        // Window now holds 32 samples of 25% followed by 32 samples of 75% -> mean = 50%.
        assert_eq!(perf.history_len(), 64);
        assert!((perf.history_cpu_at(0) - 25.0).abs() < 1e-4);
        assert!((perf.history_cpu_at(31) - 25.0).abs() < 1e-4);
        assert!((perf.history_cpu_at(32) - 75.0).abs() < 1e-4);
        assert!((perf.history_cpu_at(63) - 75.0).abs() < 1e-4);
        assert!((perf.total_cpu_pct - 50.0).abs() < 1e-4);
        assert!((perf.peak_cpu_pct - 75.0).abs() < 1e-4);
        assert!((perf.total_peak_us - 750.0).abs() < 1e-4);
        assert_eq!(perf.xruns, 1);
        assert_eq!(perf.clicks, 2);
        assert!((perf.max_delta - 0.45).abs() < 1e-5);
        assert_eq!(perf.voices, 16);

        perf.set_stages(&[
            DspStageSample {
                name: "Voice Render",
                avg_us: 400.0,
                peak_us: 520.0,
                budget_pct: 40.0,
            },
            DspStageSample {
                name: "Bus FX",
                avg_us: 100.0,
                peak_us: 150.0,
                budget_pct: 10.0,
            },
        ]);
        assert_eq!(perf.stages().len(), 2);
        assert_eq!(perf.stages()[0].name, "Voice Render");
        assert_eq!(perf.stages()[1].name, "Bus FX");

        perf.reset_peaks();
        assert!((perf.peak_cpu_pct - 0.0).abs() < f32::EPSILON);
        assert!((perf.total_peak_us - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn activity_ring_wraps_around_and_tracks_dropped() {
        let mut ring = ActivityRing::with_capacity(3);
        assert!(ring.is_empty());
        assert_eq!(ring.capacity(), 3);

        for i in 0..5_u64 {
            ring.log(Level::Info, 1000 + i, "engine", format!("event-{i}"));
        }

        assert_eq!(ring.len(), 3);
        assert_eq!(ring.dropped(), 2);
        let messages: Vec<&str> = ring.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, vec!["event-2", "event-3", "event-4"]);

        let formatted = ring.format_lines();
        assert!(formatted.contains("[1002] [INFO] [engine] event-2"));
        assert!(formatted.contains("[1004] [INFO] [engine] event-4"));

        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.dropped(), 0);
    }
}
