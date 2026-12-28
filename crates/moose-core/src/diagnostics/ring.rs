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
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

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

/// Computes the audio buffer deadline budget in microseconds for `frames` at `sample_rate` Hz.
///
/// Returns `0.0` when `frames == 0` or `sample_rate` is non-finite or non-positive.
#[must_use]
pub fn block_budget_us(frames: usize, sample_rate: f64) -> f32 {
    if frames == 0 || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "block frame counts fit cleanly in f64; microsecond budget fits in f32"
    )]
    {
        sanitize_non_negative(((frames as f64 / sample_rate) * 1_000_000.0) as f32)
    }
}

/// Compact, integer-valued audio callback deadline-overrun and host-xrun summary
/// embedded in a [`super::DiagnosticsReport`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioPerfSummary {
    /// Total audio blocks processed during this session.
    pub blocks: u64,
    /// Callback deadline misses where `elapsed > buffer_budget` (distinct from host xruns).
    pub deadline_overruns: u64,
    /// Host-reported audio xrun/dropout count (distinct from callback deadline overruns).
    pub host_xrun_count: u64,
    /// Worst-case audio callback duration observed in microseconds.
    pub worst_block_us: u64,
    /// Most recent audio buffer deadline budget in microseconds.
    pub last_budget_us: u64,
    /// Peak callback-to-budget ratio in percent (e.g. `750` = `7.50x` budget = `750%` CPU).
    pub worst_overrun_ratio_pct: u32,
    /// Longest consecutive sustained deadline-overrun streak observed.
    pub max_overrun_streak: u32,
}

/// Live audio callback format and DSP load metrics captured from [`AudioPerfTracker`]
/// for [`super::LiveDiagnosticsSnapshot`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveAudioPerf {
    /// Compact integer callback summary matching [`super::DiagnosticsReport::audio_perf`].
    pub summary: AudioPerfSummary,
    /// Rolling average DSP CPU load in percent across the active 64-block window.
    pub cpu_pct: f32,
    /// Peak DSP CPU load in percent observed for this session.
    pub peak_pct: f32,
    /// Smoothed average audio callback duration in microseconds.
    pub avg_block_us: f32,
    /// Cumulative host-reported audio xrun/dropout count.
    pub xruns: u64,
    /// Most recently observed audio sample rate in Hz (`0` if no block has run yet).
    pub sample_rate_hz: u32,
    /// Most recently observed audio block size in frames (`0` if unset).
    pub last_block_size: u32,
    /// Largest audio block size observed in frames (`0` if unset).
    pub max_block_size: u32,
}

/// Zero-allocation audio-thread DSP performance snapshot with a 64-block rolling CPU % ring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DspPerfSnapshot {
    /// Smoothed/rolling average block duration in microseconds.
    pub total_avg_us: f32,
    /// Peak block duration observed in microseconds since creation or [`Self::reset_peaks`].
    pub total_peak_us: f32,
    /// All-time worst-case callback duration observed in microseconds.
    pub worst_block_us: f32,
    /// Rolling average CPU load in percent across the active 64-block window.
    pub total_cpu_pct: f32,
    /// Peak CPU load in percent observed since creation or [`Self::reset_peaks`].
    pub peak_cpu_pct: f32,
    /// Peak callback-to-budget ratio (`block_us / budget_us`, where `> 1.0` is an overrun).
    pub worst_overrun_ratio: f32,
    /// Latest audio block deadline budget in microseconds.
    pub budget_us: f32,
    /// Active polyphonic voice count on the most recent block.
    pub voices: u32,
    /// Cumulative host-reported audio xrun/dropout count (kept in sync with
    /// [`Self::host_xrun_count`] for backwards compatibility).
    pub xruns: u64,
    /// Cumulative host-reported audio xrun/dropout count, tracked strictly separately from
    /// callback [`Self::deadline_overruns`].
    pub host_xrun_count: u64,
    /// Cumulative callback deadline misses where `budget_us > 0.0 && block_us > budget_us`.
    pub deadline_overruns: u64,
    /// Current consecutive callback deadline-overrun streak.
    pub overrun_streak: u32,
    /// Longest consecutive sustained callback deadline-overrun streak observed.
    pub max_overrun_streak: u32,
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
            worst_block_us: 0.0,
            total_cpu_pct: 0.0,
            peak_cpu_pct: 0.0,
            worst_overrun_ratio: 0.0,
            budget_us: 0.0,
            voices: 0,
            xruns: 0,
            host_xrun_count: 0,
            deadline_overruns: 0,
            overrun_streak: 0,
            max_overrun_streak: 0,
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
    ///
    /// Tracks callback deadline misses (`budget_us > 0.0 && block_us > budget_us`) in
    /// [`Self::deadline_overruns`], [`Self::overrun_streak`], [`Self::max_overrun_streak`],
    /// and [`Self::worst_overrun_ratio`] strictly separately from host-reported xruns
    /// (`host_xrun_count` / `xruns`).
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

        let ratio = if budget_us > 0.0 {
            sanitize_ratio(block_us / budget_us)
        } else {
            0.0
        };
        let cpu_pct = sanitize_ratio(ratio * 100.0);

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
        self.worst_block_us = self.worst_block_us.max(block_us);
        self.peak_cpu_pct = self.peak_cpu_pct.max(cpu_pct);
        self.worst_overrun_ratio = self.worst_overrun_ratio.max(ratio);
        self.total_cpu_pct = self.rolling_avg_cpu_pct();
        self.budget_us = budget_us;
        self.voices = voices;

        if budget_us > 0.0 {
            if block_us > budget_us {
                self.deadline_overruns = self.deadline_overruns.saturating_add(1);
                self.overrun_streak = self.overrun_streak.saturating_add(1);
                self.max_overrun_streak = self.max_overrun_streak.max(self.overrun_streak);
            } else {
                self.overrun_streak = 0;
            }
        }
        if xrun {
            self.host_xrun_count = self.host_xrun_count.saturating_add(1);
            self.xruns = self.host_xrun_count;
        }
        self.clicks = self.clicks.saturating_add(clicks);
        self.max_delta = self.max_delta.max(max_delta);
        self.blocks = self.blocks.saturating_add(1);
    }

    /// Fraction of recorded blocks that missed their real-time deadline (`0.0..=1.0`).
    #[must_use]
    pub fn overrun_ratio(&self) -> f32 {
        if self.blocks == 0 {
            return 0.0;
        }
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "overrun fraction in [0, 1] fits cleanly in f32"
        )]
        {
            (self.deadline_overruns as f64 / self.blocks as f64) as f32
        }
    }

    /// Compact integer summary suitable for embedding in [`super::DiagnosticsReport`].
    #[must_use]
    pub fn summary(&self) -> AudioPerfSummary {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "worst_overrun_ratio is non-negative and clamped to u32::MAX"
        )]
        let worst_overrun_ratio_pct = (f64::from(self.worst_overrun_ratio) * 100.0)
            .round()
            .min(f64::from(u32::MAX)) as u32;
        AudioPerfSummary {
            blocks: self.blocks,
            deadline_overruns: self.deadline_overruns,
            host_xrun_count: self.host_xrun_count,
            worst_block_us: round_non_negative_u64(f64::from(self.worst_block_us)),
            last_budget_us: round_non_negative_u64(f64::from(self.budget_us)),
            worst_overrun_ratio_pct,
            max_overrun_streak: self.max_overrun_streak,
        }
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

fn sanitize_ratio(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v
    } else if v.is_infinite() && v.is_sign_positive() {
        f32::MAX
    } else {
        0.0
    }
}

fn round_non_negative_u64(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    // `2^53` is the exact upper bound for lossless f64 integer representation; audio
    // block durations in microseconds or nanoseconds never approach 9e15 (~104 days in ns).
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "value is verified finite, positive, and clamped to [0, 2^53] before casting"
    )]
    {
        v.round().min(9_007_199_254_740_992.0) as u64
    }
}

/// Wait-free, allocation-free, lock-free atomic audio callback timing and deadline-overrun
/// tracker shared between the audio thread and diagnostic / UI readers.
#[derive(Debug)]
pub struct AudioPerfTracker {
    blocks: AtomicU64,
    offline_blocks: AtomicU64,
    total_block_ns: AtomicU64,
    deadline_overruns: AtomicU64,
    host_xrun_count: AtomicU64,
    overrun_streak: AtomicU32,
    max_overrun_streak: AtomicU32,
    last_budget_us_bits: AtomicU32,
    worst_block_us_bits: AtomicU32,
    worst_overrun_ratio_bits: AtomicU32,
    history_cpu_pct_bits: [AtomicU32; DSP_HISTORY_LEN],
    history_cursor: AtomicU64,
    sample_rate_hz: AtomicU32,
    last_block_size: AtomicU32,
    max_block_size: AtomicU32,
    /// `0` = no clean audio block completed yet, `1` = first clean block completed
    /// (pending cold sentinel disarm), `2` = already consumed by the cold diagnostics layer.
    first_block_ok: std::sync::atomic::AtomicU8,
}

impl Default for AudioPerfTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPerfTracker {
    /// Creates a zeroed atomic audio performance tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            blocks: AtomicU64::new(0),
            offline_blocks: AtomicU64::new(0),
            total_block_ns: AtomicU64::new(0),
            deadline_overruns: AtomicU64::new(0),
            host_xrun_count: AtomicU64::new(0),
            overrun_streak: AtomicU32::new(0),
            max_overrun_streak: AtomicU32::new(0),
            last_budget_us_bits: AtomicU32::new(0),
            worst_block_us_bits: AtomicU32::new(0),
            worst_overrun_ratio_bits: AtomicU32::new(0),
            history_cpu_pct_bits: [const { AtomicU32::new(0) }; DSP_HISTORY_LEN],
            history_cursor: AtomicU64::new(0),
            sample_rate_hz: AtomicU32::new(0),
            last_block_size: AtomicU32::new(0),
            max_block_size: AtomicU32::new(0),
            first_block_ok: std::sync::atomic::AtomicU8::new(0),
        }
    }

    /// Returns the total number of timed realtime audio blocks recorded so far. Wait-free.
    #[inline]
    #[must_use]
    pub fn block_count(&self) -> u64 {
        self.blocks.load(Ordering::Relaxed)
    }

    /// Returns the total number of completed offline audio blocks recorded so far. Wait-free.
    #[inline]
    #[must_use]
    pub fn offline_block_count(&self) -> u64 {
        self.offline_blocks.load(Ordering::Relaxed)
    }

    /// Returns the total number of completed audio blocks across realtime and offline modes.
    /// Wait-free.
    #[inline]
    #[must_use]
    pub fn completed_block_count(&self) -> u64 {
        self.blocks
            .load(Ordering::Relaxed)
            .saturating_add(self.offline_blocks.load(Ordering::Relaxed))
    }

    /// Audio thread: records that an offline audio block completed without contributing to
    /// realtime deadline-overrun or CPU% statistics. Wait-free; zero allocations, zero locks.
    #[inline]
    pub fn record_offline_block(&self) {
        self.offline_blocks.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns `true` once a clean first audio block has been marked (either pending
    /// watchdog drain or already consumed). Wait-free single relaxed byte load.
    #[inline]
    #[must_use]
    pub fn is_first_block_ok_marked(&self) -> bool {
        self.first_block_ok.load(Ordering::Relaxed) != 0
    }

    /// Audio thread: marks that the first audio block completed cleanly so the cold
    /// watchdog thread can disarm the `AudioProcessEnter` sentinel. Wait-free; zero
    /// allocations, zero locks.
    #[inline]
    pub fn mark_first_block_ok(&self) {
        if self.first_block_ok.load(Ordering::Relaxed) == 0
            && self
                .first_block_ok
                .compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed)
                .is_ok()
        {
            super::watchdog::wake_now();
        }
    }

    /// Cold thread: returns `true` if a clean first audio block is waiting to disarm
    /// the active sentinel.
    #[inline]
    pub(crate) fn has_pending_first_block_ok(&self) -> bool {
        self.first_block_ok.load(Ordering::Acquire) == 1
    }

    /// Cold thread: atomically consumes the pending first-block-ok signal (`1 -> 2`).
    #[inline]
    pub(crate) fn take_pending_first_block_ok(&self) -> bool {
        self.first_block_ok
            .compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Audio thread: records one block duration (`block_us`) against its deadline budget
    /// (`budget_us`). Strictly wait-free atomics; zero allocations, zero locks.
    #[inline]
    pub fn record_block(&self, block_us: f32, budget_us: f32) {
        let block_us = sanitize_non_negative(block_us);
        let budget_us = sanitize_non_negative(budget_us);
        let ratio = if budget_us > 0.0 {
            sanitize_ratio(block_us / budget_us)
        } else {
            0.0
        };
        let cpu_pct = sanitize_ratio(ratio * 100.0);

        self.blocks.fetch_add(1, Ordering::Relaxed);
        let elapsed_ns = round_non_negative_u64(f64::from(block_us) * 1_000.0);
        self.total_block_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        // Non-negative finite IEEE-754 f32 values preserve total order as unsigned u32 bits.
        self.worst_block_us_bits
            .fetch_max(block_us.to_bits(), Ordering::Relaxed);
        self.worst_overrun_ratio_bits
            .fetch_max(ratio.to_bits(), Ordering::Relaxed);

        if budget_us > 0.0 {
            self.last_budget_us_bits
                .store(budget_us.to_bits(), Ordering::Relaxed);
            if block_us > budget_us {
                self.deadline_overruns.fetch_add(1, Ordering::Relaxed);
                let streak = self
                    .overrun_streak
                    .load(Ordering::Relaxed)
                    .saturating_add(1);
                self.overrun_streak.store(streak, Ordering::Relaxed);
                self.max_overrun_streak.fetch_max(streak, Ordering::Relaxed);
            } else if self.overrun_streak.load(Ordering::Relaxed) != 0 {
                self.overrun_streak.store(0, Ordering::Relaxed);
            }
        }

        let seq = self.history_cursor.fetch_add(1, Ordering::Relaxed);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "modulo DSP_HISTORY_LEN (64) always fits in usize"
        )]
        let idx = (seq % (DSP_HISTORY_LEN as u64)) as usize;
        self.history_cpu_pct_bits[idx].store(cpu_pct.to_bits(), Ordering::Release);
    }

    /// Audio thread: records observed audio stream format (`frames` and `sample_rate`) using
    /// strictly wait-free relaxed atomics (zero allocations, zero locks).
    #[inline]
    pub fn record_audio_format(&self, frames: usize, sample_rate: f64) {
        if sample_rate.is_finite() && sample_rate > 0.0 {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "sample_rate is verified finite, positive, and clamped to u32::MAX"
            )]
            let hz = sample_rate.round().min(f64::from(u32::MAX)) as u32;
            if hz > 0 {
                self.sample_rate_hz.store(hz, Ordering::Relaxed);
            }
        }
        if frames > 0 {
            let block_frames = u32::try_from(frames).unwrap_or(u32::MAX);
            self.last_block_size.store(block_frames, Ordering::Relaxed);
            self.max_block_size
                .fetch_max(block_frames, Ordering::Relaxed);
        }
    }

    /// Most recently observed sample rate in Hz (`0` if unset). Wait-free.
    #[inline]
    #[must_use]
    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz.load(Ordering::Relaxed)
    }

    /// Most recently observed audio block size in frames (`0` if unset). Wait-free.
    #[inline]
    #[must_use]
    pub fn last_block_size(&self) -> u32 {
        self.last_block_size.load(Ordering::Relaxed)
    }

    /// Largest observed audio block size in frames (`0` if unset). Wait-free.
    #[inline]
    #[must_use]
    pub fn max_block_size(&self) -> u32 {
        self.max_block_size.load(Ordering::Relaxed)
    }

    /// Audio thread: records a measured [`Duration`] against the deadline budget for
    /// `frames` at `sample_rate` Hz. Strictly wait-free atomics; zero allocations, zero locks.
    #[inline]
    pub fn record_block_duration(&self, elapsed: Duration, frames: usize, sample_rate: f64) {
        self.record_audio_format(frames, sample_rate);
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "block durations fit comfortably in f32 microseconds"
        )]
        let block_us = (elapsed.as_nanos() as f64 / 1_000.0) as f32;
        let budget_us = block_budget_us(frames, sample_rate);
        self.record_block(block_us, budget_us);
    }

    /// Audio or host thread: records a host-reported xrun/dropout strictly separately from
    /// callback deadline overruns. Wait-free.
    #[inline]
    pub fn record_host_xrun(&self) {
        self.host_xrun_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Captures a point-in-time [`DspPerfSnapshot`] from the wait-free atomic counters.
    #[must_use]
    pub fn snapshot(&self) -> DspPerfSnapshot {
        let blocks = self.blocks.load(Ordering::Acquire);
        let total_block_ns = self.total_block_ns.load(Ordering::Relaxed);
        let deadline_overruns = self.deadline_overruns.load(Ordering::Relaxed);
        let host_xrun_count = self.host_xrun_count.load(Ordering::Relaxed);
        let overrun_streak = self.overrun_streak.load(Ordering::Relaxed);
        let max_overrun_streak = self.max_overrun_streak.load(Ordering::Relaxed);
        let budget_us = f32::from_bits(self.last_budget_us_bits.load(Ordering::Relaxed));
        let worst_block_us = f32::from_bits(self.worst_block_us_bits.load(Ordering::Relaxed));
        let worst_overrun_ratio =
            f32::from_bits(self.worst_overrun_ratio_bits.load(Ordering::Relaxed));
        let cursor = self.history_cursor.load(Ordering::Acquire);

        let mut snap = DspPerfSnapshot::new();
        snap.blocks = blocks;
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "average block microseconds fits cleanly in f32"
        )]
        {
            snap.total_avg_us = if blocks > 0 {
                (total_block_ns as f64 / blocks as f64 / 1_000.0) as f32
            } else {
                0.0
            };
        }
        snap.total_peak_us = worst_block_us;
        snap.worst_block_us = worst_block_us;
        snap.worst_overrun_ratio = worst_overrun_ratio;
        snap.peak_cpu_pct = sanitize_ratio(worst_overrun_ratio * 100.0);
        snap.budget_us = budget_us;
        snap.deadline_overruns = deadline_overruns;
        snap.host_xrun_count = host_xrun_count;
        snap.xruns = host_xrun_count;
        snap.overrun_streak = overrun_streak;
        snap.max_overrun_streak = max_overrun_streak;

        let len = cursor.min(DSP_HISTORY_LEN as u64);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "DSP_HISTORY_LEN is 64, always fits in u8 and usize"
        )]
        {
            snap.history_len = len as u8;
            snap.history_head = (cursor % (DSP_HISTORY_LEN as u64)) as u8;
        }
        for (dst, src) in snap
            .history_cpu_pct
            .iter_mut()
            .zip(self.history_cpu_pct_bits.iter())
        {
            *dst = f32::from_bits(src.load(Ordering::Acquire));
        }
        snap.total_cpu_pct = snap.rolling_avg_cpu_pct();
        snap
    }

    /// Returns a compact [`AudioPerfSummary`] if at least one block or host xrun was recorded.
    #[must_use]
    pub fn summary(&self) -> Option<AudioPerfSummary> {
        let blocks = self.blocks.load(Ordering::Acquire);
        let host_xrun_count = self.host_xrun_count.load(Ordering::Relaxed);
        if blocks == 0 && host_xrun_count == 0 {
            return None;
        }
        Some(self.snapshot().summary())
    }

    /// Captures live audio format and DSP load metrics for [`super::LiveDiagnosticsSnapshot`].
    ///
    /// Returns `None` until at least one audio block, host xrun, or audio format has been
    /// observed on this tracker.
    #[must_use]
    pub fn live_audio_perf(&self) -> Option<LiveAudioPerf> {
        let blocks = self.blocks.load(Ordering::Acquire);
        let offline_blocks = self.offline_blocks.load(Ordering::Relaxed);
        let host_xrun_count = self.host_xrun_count.load(Ordering::Relaxed);
        let sample_rate_hz = self.sample_rate_hz.load(Ordering::Relaxed);
        let last_block_size = self.last_block_size.load(Ordering::Relaxed);
        let max_block_size = self.max_block_size.load(Ordering::Relaxed);
        if blocks == 0
            && offline_blocks == 0
            && host_xrun_count == 0
            && sample_rate_hz == 0
            && max_block_size == 0
        {
            return None;
        }
        let snap = self.snapshot();
        Some(LiveAudioPerf {
            summary: snap.summary(),
            cpu_pct: snap.total_cpu_pct,
            peak_pct: snap.peak_cpu_pct,
            avg_block_us: snap.total_avg_us,
            xruns: snap.host_xrun_count,
            sample_rate_hz,
            last_block_size,
            max_block_size,
        })
    }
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
        // Lifetime worst-case block duration and overrun counters survive peak-meter resets.
        assert!((perf.worst_block_us - 750.0).abs() < 1e-4);
        assert_eq!(perf.host_xrun_count, 1);
        assert_eq!(perf.deadline_overruns, 0);
    }

    #[test]
    fn dsp_perf_deadline_overruns_are_tracked_separately_from_host_xruns() {
        let budget_128_48k = block_budget_us(128, 48_000.0);
        assert!(
            (budget_128_48k - 2_666.666_7).abs() < 0.01,
            "128 frames @ 48 kHz = 2.6667 ms budget, got {budget_128_48k}"
        );
        assert_eq!(block_budget_us(0, 48_000.0), 0.0);
        assert_eq!(block_budget_us(128, 0.0), 0.0);
        assert_eq!(block_budget_us(128, f64::NAN), 0.0);

        let mut perf = DspPerfSnapshot::new();
        // Fast on-time block with a host-reported xrun -> host_xrun_count only, zero overruns.
        perf.record_block(500.0, budget_128_48k, 4, true, 0, 0.0);
        assert_eq!(perf.host_xrun_count, 1);
        assert_eq!(perf.xruns, 1);
        assert_eq!(perf.deadline_overruns, 0);
        assert_eq!(perf.overrun_streak, 0);

        // 20 ms callback at 128 samples / 48 kHz (2.67 ms budget = 7.5x budget, far below 3,000 ms hang).
        perf.record_block(20_000.0, budget_128_48k, 8, false, 0, 0.0);
        perf.record_block(6_000.0, budget_128_48k, 8, false, 0, 0.0);
        assert_eq!(perf.deadline_overruns, 2);
        assert_eq!(
            perf.host_xrun_count, 1,
            "deadline misses must not bump host_xrun_count"
        );
        assert_eq!(perf.overrun_streak, 2);
        assert_eq!(perf.max_overrun_streak, 2);
        assert!((perf.worst_block_us - 20_000.0).abs() < 1e-2);
        assert!((perf.worst_overrun_ratio - 7.5).abs() < 1e-3);

        // Next on-time block resets active streak while preserving max_overrun_streak.
        perf.record_block(1_000.0, budget_128_48k, 8, false, 0, 0.0);
        assert_eq!(perf.overrun_streak, 0);
        assert_eq!(perf.max_overrun_streak, 2);
        assert!((perf.overrun_ratio() - 0.5).abs() < 1e-5);
    }

    #[test]
    fn audio_perf_tracker_records_overruns_and_host_xruns_wait_free() {
        let tracker = AudioPerfTracker::new();
        assert!(tracker.summary().is_none());

        // Under rt-paranoid, verify zero audio-thread allocations and zero locks.
        let ((), violations) = crate::rt::audit(|| {
            let _rt = crate::rt::RtSection::enter();
            tracker.record_block_duration(Duration::from_micros(500), 128, 48_000.0);
            tracker.record_block_duration(Duration::from_millis(20), 128, 48_000.0);
            tracker.record_block_duration(Duration::from_millis(4), 128, 48_000.0);
            tracker.record_block_duration(Duration::from_micros(900), 128, 48_000.0);
            tracker.record_host_xrun();
        });
        assert_eq!(
            violations, 0,
            "AudioPerfTracker must perform zero allocations/locks on the audio thread"
        );

        let snap = tracker.snapshot();
        assert_eq!(snap.blocks, 4);
        assert_eq!(snap.deadline_overruns, 2);
        assert_eq!(snap.host_xrun_count, 1);
        assert_eq!(snap.xruns, 1);
        assert!((snap.worst_block_us - 20_000.0).abs() < 1e-2);
        assert!((snap.worst_overrun_ratio - 7.5).abs() < 1e-3);
        assert_eq!(snap.overrun_streak, 0);
        assert_eq!(snap.max_overrun_streak, 2);
        assert_eq!(snap.history_len(), 4);

        let summary = tracker.summary().expect("summary populated");
        assert_eq!(summary.blocks, 4);
        assert_eq!(summary.deadline_overruns, 2);
        assert_eq!(summary.host_xrun_count, 1);
        assert_eq!(summary.worst_block_us, 20_000);
        assert_eq!(summary.last_budget_us, 2_667);
        assert_eq!(summary.worst_overrun_ratio_pct, 750);
        assert_eq!(summary.max_overrun_streak, 2);

        // Zero-frame renders (budget_us == 0.0) must preserve the last valid block budget.
        tracker.record_block_duration(Duration::from_micros(100), 0, 48_000.0);
        let after_zero_frame = tracker.snapshot();
        assert_eq!(after_zero_frame.blocks, 5);
        assert!(
            (after_zero_frame.budget_us - block_budget_us(128, 48_000.0)).abs() < 1e-2,
            "zero-frame render must not overwrite last valid budget_us"
        );

        // `overrun_streak` must saturate at `u32::MAX` rather than wrapping to 0.
        tracker.overrun_streak.store(u32::MAX, Ordering::Relaxed);
        tracker.record_block(20_000.0, block_budget_us(128, 48_000.0));
        let saturated = tracker.snapshot();
        assert_eq!(saturated.overrun_streak, u32::MAX);
        assert_eq!(saturated.max_overrun_streak, u32::MAX);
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
