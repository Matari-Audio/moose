//! Soft-bypass contract verification for effect plugins.

use std::f64::consts::TAU;
use std::time::Duration;

use moose_core::export::PluginExport;
use moose_driver::{InputSource, PluginDriver};
use moose_params::{ParamFlags, Params};

/// Sample rate used by [`assert_bypass_contract`] (48 kHz so millisecond
/// durations convert to exact integer frame counts).
const CONTRACT_SAMPLE_RATE: f64 = 48_000.0;

/// Process block size used by [`assert_bypass_contract`].
const CONTRACT_BLOCK_SIZE: usize = 256;

/// Mid-block sample offset for bypass toggles (37, strictly inside
/// `[32, block_size - 32]` so sample-accurate `BlockSplit { min: 32 }` splits
/// mid-block at the exact `+0.90` peak while non-`CHUNKED` plugins that
/// coalesce to block start still toggle within 0.77 ms of peak, at `>= 0.84`).
const MID_BLOCK_OFFSET: usize = 37;

/// Fundamental signal period in frames (`2400` samples = 50 ms at 48 kHz;
/// fundamental frequency 20 Hz). Keeping `toggle_off_frame - toggle_on_frame`
/// an exact multiple of this period aligns BOTH engage and release toggles to
/// the exact `+0.90` signal peak on every channel.
const SIGNAL_PERIOD_FRAMES: usize = 2_400;

/// Steady-state bypassed accuracy tolerance against latency-delayed dry input.
const BYPASS_STEADY_TOLERANCE: f32 = 1e-5;

/// Steady-state bypassed comparison window (50 ms at 48 kHz).
const MEASURE_FRAMES: usize = 2_400;

/// Maximum per-sample slope margin above `max(active_slope, bypassed_slope)`
/// allowed during a click-free bypass transition.
///
/// With signal peak `+0.90` and intrinsic slope `<= 0.012`, a smooth 5 ms ramp
/// even on a full polarity flip (`-0.90 -> +0.90`) steps by `<= 0.020`, while a
/// hard unsmoothed `wet = 0.9 * dry` switch jumps by `0.090 > 0.053` and fails.
const CLICK_STEP_MARGIN: f32 = 0.035;

/// Multiplier on the baseline signal slope for click-free transition bounds.
const CLICK_SLOPE_FACTOR: f32 = 1.5;

/// Configuration for [`assert_bypass_contract_with_config`].
#[derive(Debug, Clone, Copy)]
pub struct BypassContractConfig {
    /// Post-toggle settle window in seconds beyond reported plugin latency
    /// (default `0.100` s = 100 ms, which accommodates linear ramps up to 100 ms
    /// and one-pole exponential smoothers up to ~8 ms τ).
    pub settle_secs: f64,
    /// Minimum peak difference between settled active output and
    /// latency-aligned dry input required to prove the plugin is actually
    /// modifying audio when unbypassed (default `1e-3`).
    pub min_active_diff: f32,
}

impl Default for BypassContractConfig {
    fn default() -> Self {
        Self {
            settle_secs: 0.100,
            min_active_diff: 1e-3,
        }
    }
}

fn max_abs_step(samples: &[f32], start: usize, end: usize) -> (f32, usize) {
    let mut max_step = 0.0_f32;
    let mut max_idx = start;
    if end <= start + 1 || start >= samples.len() {
        return (0.0, start);
    }
    let end = end.min(samples.len());
    for i in (start + 1)..end {
        let step = (samples[i] - samples[i - 1]).abs();
        if step > max_step {
            max_step = step;
            max_idx = i;
        }
    }
    (max_step, max_idx)
}

/// Generates distinct, smooth per-channel test waveforms with exact period
/// dividing [`SIGNAL_PERIOD_FRAMES`] (50 ms at 48 kHz), anchored so the delayed
/// dry signal reaches exact peak (`+0.90`) at `peak_frame + k * SIGNAL_PERIOD_FRAMES`
/// on every channel.
///
/// Using orthogonal low-frequency integer multiples of 20 Hz per channel
/// catches channel swaps, accidental mono summing, polarity inversions, gain
/// drift, and even 1-sample latency errors while keeping the intrinsic
/// per-sample derivative small (`<= 0.015`) so subtle unsmoothed clicks (down
/// to `wet = 0.9 * dry`) are reliably caught.
fn bypass_test_signal(
    channels: usize,
    frames: usize,
    peak_frame: usize,
    sample_rate: f64,
) -> Vec<Vec<f32>> {
    // All frequencies are integer multiples of 20 Hz (period divides 50 ms = 2400 frames).
    const BASE_F1: [f64; 4] = [60.0, 80.0, 60.0, 100.0];
    const BASE_F2: [f64; 4] = [100.0, 140.0, 120.0, 160.0];

    (0..channels)
        .map(|ch| {
            let f1 = BASE_F1[ch % BASE_F1.len()];
            let f2 = BASE_F2[ch % BASE_F2.len()];
            let mut buf = Vec::with_capacity(frames);
            for frame in 0..frames {
                #[allow(clippy::cast_precision_loss)]
                let dt = (frame as f64 - peak_frame as f64) / sample_rate;
                #[allow(clippy::cast_possible_truncation)]
                let s = (0.65 * (TAU * f1 * dt).cos() + 0.25 * (TAU * f2 * dt).cos()) as f32;
                buf.push(s);
            }
            buf
        })
        .collect()
}

fn assert_finite_output(plugin_name: &str, stage: &str, output: &[Vec<f32>]) {
    for (ch, out) in output.iter().enumerate() {
        if let Some((i, &s)) = out.iter().enumerate().find(|(_, s)| !s.is_finite()) {
            panic!(
                "assert_bypass_contract ({stage}): plugin '{plugin_name}' emitted non-finite \
                 sample {s} on channel {ch} at frame {i}"
            );
        }
    }
}

fn assert_bypassed_window_matches_dry(
    plugin_name: &str,
    stage: &str,
    input: &[Vec<f32>],
    output: &[Vec<f32>],
    latency: usize,
    window: std::ops::Range<usize>,
) {
    for (ch, (inp, out)) in input.iter().zip(output.iter()).enumerate() {
        let mut max_err = 0.0_f32;
        let mut worst_frame = window.start;
        for i in window.clone() {
            let expected = inp[i - latency];
            let actual = out[i];
            let err = (actual - expected).abs();
            if err > max_err {
                max_err = err;
                worst_frame = i;
            }
        }
        assert!(
            max_err <= BYPASS_STEADY_TOLERANCE,
            "assert_bypass_contract ({stage}): plugin '{plugin_name}' bypassed output diverged \
             from latency-aligned dry input (latency={latency} samples) on channel {ch}: max error \
             {max_err:.3e} > {BYPASS_STEADY_TOLERANCE:.1e} at frame {worst_frame} \
             (actual={}, expected={})",
            out[worst_frame],
            inp[worst_frame - latency]
        );
    }
}

fn assert_active_differs_from_dry(
    plugin_name: &str,
    stage: &str,
    input: &[Vec<f32>],
    output: &[Vec<f32>],
    latency: usize,
    window: std::ops::Range<usize>,
    min_active_diff: f32,
) {
    let mut max_diff = 0.0_f32;
    for (inp, out) in input.iter().zip(output.iter()) {
        for i in window.clone() {
            max_diff = max_diff.max((out[i] - inp[i - latency]).abs());
        }
    }
    assert!(
        max_diff >= min_active_diff,
        "assert_bypass_contract ({stage}): plugin '{plugin_name}' active output matches \
         latency-aligned dry input (max diff {max_diff:.3e} < {min_active_diff:.1e}) — bypass \
         cannot be distinguished from a transparent no-op. If default parameters are transparent, \
         use `assert_bypass_contract_with::<P>(|d| d.set_param(...))` with an audible setting."
    );
}

/// Assert that an effect plugin upholds the canonical soft-bypass contract at
/// its default parameter settings.
///
/// For plugins whose default parameters are transparent (e.g., flat EQ or zero
/// drive), use [`assert_bypass_contract_with`] to dial in an audible setting so
/// active and bypassed outputs are distinguishable.
///
/// # Panics
///
/// Panics if any metadata, active-effect, latency-aligned bypassed passthrough,
/// start-bypassed, or click-free transition check fails.
pub fn assert_bypass_contract<P: PluginExport>() {
    assert_bypass_contract_with_config::<P>(BypassContractConfig::default(), |d| d);
}

/// Like [`assert_bypass_contract`], allowing the caller to configure the
/// [`PluginDriver`] (e.g. `.set_param(...)` or `.setup(...)`) before running
/// the bypass contract checks.
///
/// Uses the default [`BypassContractConfig`] (100 ms settle window beyond
/// reported latency, suitable for linear ramps up to 100 ms and one-pole
/// smoothers up to ~8 ms τ). For slower ramps, call
/// [`assert_bypass_contract_with_config`].
///
/// # Panics
///
/// Panics if any metadata, active-effect, latency-aligned bypassed passthrough,
/// start-bypassed, or click-free transition check fails.
pub fn assert_bypass_contract_with<P: PluginExport>(
    configure: impl Fn(PluginDriver<P>) -> PluginDriver<P>,
) {
    assert_bypass_contract_with_config(BypassContractConfig::default(), configure);
}

/// Full soft-bypass contract check with custom [`BypassContractConfig`] and
/// driver setup closure:
///
/// 1. Declares **exactly one** parameter flagged [`ParamFlags::IS_BYPASS`].
/// 2. That parameter is stepped (`range.step_count().is_some()`) and defaults
///    to `false` (`0.0` plain, `0.0` normalized, and `0.0` live initial value).
/// 3. **Run 1 (Active → Bypassed → Active, mid-block peak-aligned toggles):**
///    - Active output differs measurably from latency-aligned dry input
///      (`>= config.min_active_diff`), proving bypass isn't trivially passing a
///      transparent no-op.
///    - Steady-state bypassed output matches input delayed by reported
///      `latency()` within `1e-5` on every channel.
///    - Both mid-block transitions (`false -> true` and `true -> false`), each
///      aligned to the exact `+0.90` dry signal peak, remain click-free.
/// 4. **Run 2 (Start-Bypassed → Active, simulating a restored bypassed DAW
///    session):**
///    - Starting with `bypass = true` settles to latency-aligned dry within
///      `1e-5` with no NaNs.
///    - Releasing bypass mid-block at peak amplitude is click-free and
///      restores measurable active processing.
///
/// # Panics
///
/// Panics with a diagnostic message if any contract requirement fails or if
/// `config` contains invalid (`<= 0` or non-finite) values.
#[allow(clippy::too_many_lines)]
pub fn assert_bypass_contract_with_config<P: PluginExport>(
    config: BypassContractConfig,
    configure: impl Fn(PluginDriver<P>) -> PluginDriver<P>,
) {
    assert!(
        config.settle_secs.is_finite() && config.settle_secs > 0.0,
        "assert_bypass_contract: settle_secs must be finite and > 0 (got {})",
        config.settle_secs
    );
    assert!(
        config.min_active_diff.is_finite() && config.min_active_diff > 0.0,
        "assert_bypass_contract: min_active_diff must be finite and > 0 (got {})",
        config.min_active_diff
    );

    let info = P::info();

    // 1. Metadata & parameter-contract verification on a fresh default instance.
    let mut probe = P::create();
    probe.init();
    let param_infos = probe.params().param_infos();
    let bypass_params: Vec<_> = param_infos
        .iter()
        .filter(|pi| pi.flags.contains(ParamFlags::IS_BYPASS))
        .collect();

    assert_eq!(
        bypass_params.len(),
        1,
        "assert_bypass_contract: plugin '{}' declares {} parameters with ParamFlags::IS_BYPASS \
         (expected exactly 1): {:?}",
        info.name,
        bypass_params.len(),
        bypass_params
            .iter()
            .map(|p| (p.id, p.name))
            .collect::<Vec<_>>()
    );

    let bypass_info = bypass_params[0];
    assert!(
        bypass_info.range.step_count().is_some(),
        "assert_bypass_contract: plugin '{}' bypass parameter {} ({}) must be stepped, \
         got range {:?}",
        info.name,
        bypass_info.id,
        bypass_info.name,
        bypass_info.range
    );

    let default_norm = bypass_info.range.normalize(bypass_info.default_plain);
    assert!(
        bypass_info.default_plain.abs() < 1e-6 && default_norm.abs() < 1e-6,
        "assert_bypass_contract: plugin '{}' bypass parameter {} ({}) must default to false (0.0), \
         got default_plain={} (normalized={default_norm})",
        info.name,
        bypass_info.id,
        bypass_info.name,
        bypass_info.default_plain
    );

    let initial_plain = probe.params().get_plain(bypass_info.id).unwrap_or_else(|| {
        panic!(
            "assert_bypass_contract: plugin '{}' bypass parameter {} ({}) is unreadable via get_plain",
            info.name, bypass_info.id, bypass_info.name
        )
    });
    assert!(
        initial_plain.abs() < 1e-6,
        "assert_bypass_contract: plugin '{}' bypass parameter {} ({}) initialized to {initial_plain}, \
         expected 0.0 (unbypassed)",
        info.name,
        bypass_info.id,
        bypass_info.name
    );
    drop(probe);

    // 2. Resolve bus geometry and configured latency.
    let layouts = P::bus_layouts();
    assert!(
        !layouts.is_empty(),
        "assert_bypass_contract: plugin '{}' declares no bus layouts",
        info.name
    );
    let layout = &layouts[0];
    let in_ch = layout
        .inputs
        .first()
        .filter(|b| b.enabled)
        .map_or(0, |b| b.channels.channel_count() as usize);
    let out_ch = layout
        .outputs
        .first()
        .filter(|b| b.enabled)
        .map_or(0, |b| b.channels.channel_count() as usize);
    assert!(
        in_ch > 0 && out_ch > 0,
        "assert_bypass_contract: plugin '{}' must declare main input and output channels \
         (got {in_ch} in, {out_ch} out)",
        info.name
    );
    let channels = in_ch.min(out_ch);

    let probe_run = configure(
        PluginDriver::<P>::new()
            .sample_rate(CONTRACT_SAMPLE_RATE)
            .block_size(CONTRACT_BLOCK_SIZE)
            .channels(channels)
            .duration(Duration::from_millis(1))
            .capture_audio(false),
    )
    .run();
    let latency = probe_run.plugin.latency() as usize;
    drop(probe_run);

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let settle_extra = (config.settle_secs * CONTRACT_SAMPLE_RATE).ceil().max(1.0) as usize;
    let settle_frames = latency + settle_extra;
    let bypass_id = bypass_info.id;

    // 3. Run 1: Active -> Bypassed -> Active with mid-block, peak-aligned toggles.
    let active_warmup = latency.max(2_400) + 2_400;
    let toggle_on_block_start = active_warmup.div_ceil(CONTRACT_BLOCK_SIZE) * CONTRACT_BLOCK_SIZE;
    let toggle_on_frame = toggle_on_block_start + MID_BLOCK_OFFSET;
    let measure_start = toggle_on_frame + settle_frames;
    let measure_end = measure_start + MEASURE_FRAMES;
    // Keep `toggle_off_frame - toggle_on_frame` an exact multiple of
    // SIGNAL_PERIOD_FRAMES (2400) with at least one full block of clearance
    // after `measure_end`, so BOTH engage and release land on the exact +0.90
    // peak, stay strictly mid-block, and never coalesce back into `measure_end`
    // for non-`CHUNKED` parameters.
    let min_toggle_off = measure_end + CONTRACT_BLOCK_SIZE;
    let period_steps = (min_toggle_off - toggle_on_frame).div_ceil(SIGNAL_PERIOD_FRAMES);
    let toggle_off_frame = toggle_on_frame + period_steps * SIGNAL_PERIOD_FRAMES;
    let toggle_off_block_start = (toggle_off_frame / CONTRACT_BLOCK_SIZE) * CONTRACT_BLOCK_SIZE;
    let total_frames = toggle_off_frame + settle_frames;

    let total_ms = total_frames.div_ceil(48);
    let total_ms_u64 = u64::try_from(total_ms).expect("total_ms fits u64");
    let buffer_frames = total_ms * 48 + 64;

    let peak_frame = toggle_on_frame.saturating_sub(latency);
    let input = bypass_test_signal(channels, buffer_frames, peak_frame, CONTRACT_SAMPLE_RATE);

    let result = configure(
        PluginDriver::<P>::new()
            .sample_rate(CONTRACT_SAMPLE_RATE)
            .block_size(CONTRACT_BLOCK_SIZE)
            .channels(channels)
            .duration(Duration::from_millis(total_ms_u64))
            .input(InputSource::Buffer(input.clone()))
            .script(|s| {
                s.wait_samples(toggle_on_frame);
                s.set_param(bypass_id, 1.0);
                s.wait_samples(toggle_off_frame - toggle_on_frame);
                s.set_param(bypass_id, 0.0);
            }),
    )
    .capture_audio(true)
    .run();

    let run_latency = result.plugin.latency() as usize;
    assert_eq!(
        run_latency, latency,
        "assert_bypass_contract: plugin '{}' changed reported latency across identical prepare \
         ({latency} -> {run_latency})",
        info.name
    );
    assert_eq!(
        result.output.len(),
        channels,
        "assert_bypass_contract: output channel count {} != expected {channels}",
        result.output.len()
    );
    assert!(
        result.total_frames >= total_frames,
        "assert_bypass_contract: rendered {} frames < expected {total_frames}",
        result.total_frames
    );

    assert_finite_output(info.name, "active->bypass->active", &result.output);

    let active_window_start = toggle_on_block_start.saturating_sub(2_048).max(latency + 1);
    assert_active_differs_from_dry(
        info.name,
        "active->bypass->active",
        &input,
        &result.output,
        latency,
        active_window_start..toggle_on_block_start,
        config.min_active_diff,
    );
    assert_bypassed_window_matches_dry(
        info.name,
        "active->bypass->active",
        &input,
        &result.output,
        latency,
        measure_start..measure_end,
    );

    for (ch, out) in result.output.iter().enumerate().take(channels) {
        let (active_slope, _) = max_abs_step(out, active_window_start, toggle_on_block_start);
        let (bypass_slope, _) = max_abs_step(out, measure_start, measure_end);
        let max_allowed_step =
            active_slope.max(bypass_slope) * CLICK_SLOPE_FACTOR + CLICK_STEP_MARGIN;

        let on_start = toggle_on_block_start.saturating_sub(1);
        let (on_step, on_idx) = max_abs_step(out, on_start, measure_start);
        assert!(
            on_step <= max_allowed_step,
            "assert_bypass_contract: plugin '{}' produced a click on bypass engage \
             (false -> true) on channel {ch} at frame {on_idx}: sample step {on_step:.4} > \
             bound {max_allowed_step:.4} (active_slope={active_slope:.4}, \
             bypass_slope={bypass_slope:.4})",
            info.name
        );

        let off_start = toggle_off_block_start.saturating_sub(1);
        let (off_step, off_idx) = max_abs_step(out, off_start, total_frames);
        assert!(
            off_step <= max_allowed_step,
            "assert_bypass_contract: plugin '{}' produced a click on bypass release \
             (true -> false) on channel {ch} at frame {off_idx}: sample step {off_step:.4} > \
             bound {max_allowed_step:.4} (active_slope={active_slope:.4}, \
             bypass_slope={bypass_slope:.4})",
            info.name
        );
    }

    // 4. Run 2: Start-Bypassed -> Active (restored bypassed DAW session).
    let start_measure_start = settle_frames;
    let start_measure_end = start_measure_start + MEASURE_FRAMES;
    let release_block_start = (start_measure_end + CONTRACT_BLOCK_SIZE)
        .div_ceil(CONTRACT_BLOCK_SIZE)
        * CONTRACT_BLOCK_SIZE;
    let release_frame = release_block_start + MID_BLOCK_OFFSET;
    let active_after_start = release_frame + settle_frames;
    let run2_total_frames = active_after_start + MEASURE_FRAMES;

    let run2_ms = run2_total_frames.div_ceil(48);
    let run2_ms_u64 = u64::try_from(run2_ms).expect("run2_ms fits u64");
    let run2_buf_frames = run2_ms * 48 + 64;
    let run2_peak = release_frame.saturating_sub(latency);
    let run2_input = bypass_test_signal(channels, run2_buf_frames, run2_peak, CONTRACT_SAMPLE_RATE);

    let run2 = configure(
        PluginDriver::<P>::new()
            .sample_rate(CONTRACT_SAMPLE_RATE)
            .block_size(CONTRACT_BLOCK_SIZE)
            .channels(channels)
            .duration(Duration::from_millis(run2_ms_u64))
            .input(InputSource::Buffer(run2_input.clone())),
    )
    .set_param(bypass_id, 1.0)
    .script(|s| {
        s.wait_samples(release_frame);
        s.set_param(bypass_id, 0.0);
    })
    .capture_audio(true)
    .run();

    assert_finite_output(info.name, "start-bypassed->active", &run2.output);
    assert_bypassed_window_matches_dry(
        info.name,
        "start-bypassed->active",
        &run2_input,
        &run2.output,
        latency,
        start_measure_start..start_measure_end,
    );
    assert_active_differs_from_dry(
        info.name,
        "start-bypassed->active",
        &run2_input,
        &run2.output,
        latency,
        active_after_start..run2_total_frames,
        config.min_active_diff,
    );

    for (ch, out) in run2.output.iter().enumerate().take(channels) {
        let (bypass_slope, _) = max_abs_step(out, start_measure_start, start_measure_end);
        let (active_slope, _) = max_abs_step(out, active_after_start, run2_total_frames);
        let max_allowed_step =
            active_slope.max(bypass_slope) * CLICK_SLOPE_FACTOR + CLICK_STEP_MARGIN;

        let rel_start = release_block_start.saturating_sub(1);
        let (rel_step, rel_idx) = max_abs_step(out, rel_start, active_after_start);
        assert!(
            rel_step <= max_allowed_step,
            "assert_bypass_contract (start-bypassed->active): plugin '{}' produced a click on \
             bypass release on channel {ch} at frame {rel_idx}: sample step {rel_step:.4} > \
             bound {max_allowed_step:.4} (active_slope={active_slope:.4}, \
             bypass_slope={bypass_slope:.4})",
            info.name
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use moose_core::buffer::AudioBuffer;
    use moose_core::bus::BusLayout;
    use moose_core::config::AudioConfig;
    use moose_core::events::EventList;
    use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
    use moose_core::meters::MeterStore;
    use moose_core::plugin::{PluginRuntime, PreparationConfig, PreparationError};
    use moose_core::process::{ProcessContext, ProcessStatus};
    use moose_core::snapshot::SnapshotSlot;
    use moose_dsp::{OutputStage, OutputTargets};
    use moose_params::{ParamFlags, ParamInfo, ParamRange, ParamUnit, ParamValueKind, Params};

    use super::*;

    const BYPASS_ID: u32 = 1;
    const EXTRA_BYPASS_ID: u32 = 2;
    const DRIVE_ID: u32 = 3;
    const MOCK_LATENCY: usize = 128;

    // Modes for `BypassMockPlugin<MODE>`:
    //  0 = clean zero-latency stereo effect with `OutputStage`
    //  1 = clean latent (128 samples) stereo effect with `OutputStage`
    //  2 = clean mono effect with `OutputStage::process_mono`
    //  3 = missing `IS_BYPASS` flag
    //  4 = duplicate `IS_BYPASS` parameters
    //  5 = non-stepped `IS_BYPASS` parameter (`Linear` range)
    //  6 = `IS_BYPASS` defaults to `true` (1.0)
    //  7 = broken latency compensation (reports 128 latency, passes undelayed dry)
    //  8 = hard clicking bypass (instant jump, no smoothing, wet = -dry)
    //  9 = broken bypass output (attenuates dry by 0.5 when bypassed)
    // 10 = transparent no-op plugin that ignores bypass completely
    // 11 = subtle hard unsmoothed switch with wet = 0.9 * dry
    // 12 = transparent-by-default plugin (drive = 0.0 -> dry; drive > 0 -> scales)
    // 13 = slow-ramp (150 ms) effect requiring custom `settle_secs`
    struct MockBypassParams<const MODE: u8> {
        bypass_bits: AtomicU64,
        drive_bits: AtomicU64,
    }

    impl<const MODE: u8> MockBypassParams<MODE> {
        fn new() -> Self {
            let default_val = if MODE == 6 { 1.0_f64 } else { 0.0_f64 };
            Self {
                bypass_bits: AtomicU64::new(default_val.to_bits()),
                drive_bits: AtomicU64::new(0.0_f64.to_bits()),
            }
        }

        fn bypassed(&self) -> bool {
            f64::from_bits(self.bypass_bits.load(Ordering::Relaxed)) >= 0.5
        }

        fn drive(&self) -> f64 {
            f64::from_bits(self.drive_bits.load(Ordering::Relaxed))
        }
    }

    impl<const MODE: u8> moose_params::__private::Sealed for MockBypassParams<MODE> {}

    impl<const MODE: u8> Params for MockBypassParams<MODE> {
        fn count(&self) -> usize {
            if MODE == 4 || MODE == 12 { 2 } else { 1 }
        }

        fn param_infos(&self) -> Vec<ParamInfo> {
            let base_flags = if MODE == 2 {
                // Keep mode 2 non-CHUNKED to also cover block-coalesced bypass params.
                ParamFlags::AUTOMATABLE
            } else {
                ParamFlags::AUTOMATABLE | ParamFlags::CHUNKED
            };
            let flags = if MODE == 3 {
                base_flags
            } else {
                base_flags | ParamFlags::IS_BYPASS
            };
            let range = if MODE == 5 {
                ParamRange::Linear { min: 0.0, max: 1.0 }
            } else {
                ParamRange::Discrete { min: 0, max: 1 }
            };
            let default_plain = if MODE == 6 { 1.0 } else { 0.0 };

            let mut infos = vec![ParamInfo {
                id: BYPASS_ID,
                name: "Bypass",
                short_name: "Byp",
                group: "Global",
                range,
                default_plain,
                flags,
                unit: ParamUnit::None,
                kind: ParamValueKind::Bool,
                midi_map: None,
                midi_channel: None,
            }];

            if MODE == 4 {
                infos.push(ParamInfo {
                    id: EXTRA_BYPASS_ID,
                    name: "Extra Bypass",
                    short_name: "Byp2",
                    group: "Global",
                    range: ParamRange::Discrete { min: 0, max: 1 },
                    default_plain: 0.0,
                    flags: ParamFlags::AUTOMATABLE | ParamFlags::IS_BYPASS,
                    unit: ParamUnit::None,
                    kind: ParamValueKind::Bool,
                    midi_map: None,
                    midi_channel: None,
                });
            }

            if MODE == 12 {
                infos.push(ParamInfo {
                    id: DRIVE_ID,
                    name: "Drive",
                    short_name: "Drv",
                    group: "Tone",
                    range: ParamRange::Linear { min: 0.0, max: 1.0 },
                    default_plain: 0.0,
                    flags: ParamFlags::AUTOMATABLE,
                    unit: ParamUnit::None,
                    kind: ParamValueKind::Float,
                    midi_map: None,
                    midi_channel: None,
                });
            }
            infos
        }

        fn get_normalized(&self, id: u32) -> Option<f64> {
            if id == BYPASS_ID {
                Some(f64::from_bits(self.bypass_bits.load(Ordering::Relaxed)))
            } else if MODE == 4 && id == EXTRA_BYPASS_ID {
                Some(0.0)
            } else if MODE == 12 && id == DRIVE_ID {
                Some(self.drive())
            } else {
                None
            }
        }

        fn set_normalized(&self, id: u32, value: f64) {
            if id == BYPASS_ID {
                self.bypass_bits
                    .store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
            } else if MODE == 12 && id == DRIVE_ID {
                self.drive_bits
                    .store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
            }
        }

        fn get_plain(&self, id: u32) -> Option<f64> {
            self.get_normalized(id)
        }

        fn set_plain(&self, id: u32, value: f64) {
            self.set_normalized(id, value);
        }

        fn format_value(&self, id: u32, value: f64) -> Option<String> {
            if id == BYPASS_ID {
                Some(if value >= 0.5 { "On" } else { "Off" }.to_owned())
            } else if MODE == 12 && id == DRIVE_ID {
                Some(format!("{value:.2}"))
            } else {
                None
            }
        }

        fn parse_value(&self, id: u32, text: &str) -> Option<f64> {
            if id == BYPASS_ID {
                Some(match text {
                    "On" | "1" => 1.0,
                    _ => 0.0,
                })
            } else if MODE == 12 && id == DRIVE_ID {
                text.parse::<f64>().ok()
            } else {
                None
            }
        }

        fn snap_smoothers(&self) {}

        fn set_sample_rate(&self, _sample_rate: f64) {}

        fn collect_values(&self) -> (Vec<u32>, Vec<f64>) {
            if MODE == 12 {
                (
                    vec![BYPASS_ID, DRIVE_ID],
                    vec![
                        f64::from_bits(self.bypass_bits.load(Ordering::Relaxed)),
                        self.drive(),
                    ],
                )
            } else {
                (
                    vec![BYPASS_ID],
                    vec![f64::from_bits(self.bypass_bits.load(Ordering::Relaxed))],
                )
            }
        }

        fn restore_values(&self, values: &[(u32, f64)]) {
            for &(id, value) in values {
                self.set_plain(id, value);
            }
        }
    }

    struct BypassMockPlugin<const MODE: u8> {
        params: Arc<MockBypassParams<MODE>>,
        meters: Arc<MeterStore>,
        snapshot: Arc<SnapshotSlot>,
        output_stage: OutputStage,
        dry_delay: [Vec<f32>; 2],
        delay_pos: usize,
        dry_scratch: [Vec<f32>; 2],
        wet_scratch: [Vec<f32>; 2],
    }

    impl<const MODE: u8> PluginRuntime for BypassMockPlugin<MODE> {
        type Sample = f32;

        fn info() -> PluginInfo {
            PluginInfo {
                name: "bypass-contract-mock",
                vendor: "moose-test",
                url: "https://example.invalid",
                version: "0.1.0",
                category: PluginCategory::Effect,
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: false,
                emits_midi: false,
                midi_input_dialect: MidiDialect::default(),
                midi_output_dialect: MidiDialect::default(),
                midi_input_ports: 0,
                midi_output_ports: 0,
                bundle_id: "dev.moose.bypass-mock",
                vst3_id: "dev.moose.bypass-mock",
                clap_id: "dev.moose.bypass-mock",
                fourcc: *b"Mbyp",
                au_type: *b"aufx",
                au_manufacturer: *b"Mtst",
                vst3_subcategory: None,
                preset_user_dir: None,
                preset_extension: "mbyp",
                vst3_name: None,
                clap_name: None,
                au_name: None,
                au3_name: None,
                mute_preview_output: false,
                automation: Automation::BlockSplit { min: 1 },
                legacy_au_keys: &[],
                legacy_aax_chunks: &[],
            }
        }

        fn bus_layouts() -> Vec<BusLayout> {
            if MODE == 2 {
                vec![BusLayout::mono()]
            } else {
                vec![BusLayout::stereo()]
            }
        }

        fn latency(&self) -> u32 {
            if MODE == 1 || MODE == 7 {
                #[allow(clippy::cast_possible_truncation)]
                {
                    MOCK_LATENCY as u32
                }
            } else {
                0
            }
        }

        fn prepare(&mut self, config: &PreparationConfig) -> Result<(), PreparationError> {
            #[allow(clippy::cast_possible_truncation)]
            let sr = config.audio.sample_rate as f32;
            let ramp_ms = if MODE == 13 { 150.0 } else { 5.0 };
            self.output_stage = OutputStage::new(
                sr,
                OutputTargets {
                    bypass: self.params.bypassed(),
                    ..OutputTargets::default()
                },
            )
            .with_ramp_ms(ramp_ms);
            let max_block = config.audio.max_block_size;
            for ch in 0..2 {
                self.dry_delay[ch].clear();
                self.dry_delay[ch].resize(MOCK_LATENCY, 0.0);
                self.dry_scratch[ch].resize(max_block, 0.0);
                self.wet_scratch[ch].resize(max_block, 0.0);
            }
            self.delay_pos = 0;
            Ok(())
        }

        fn reset(&mut self, _config: &AudioConfig) {
            self.output_stage.reset(OutputTargets {
                bypass: self.params.bypassed(),
                ..OutputTargets::default()
            });
            for buf in &mut self.dry_delay {
                buf.fill(0.0);
            }
            self.delay_pos = 0;
        }

        fn process(
            &mut self,
            buffer: &mut AudioBuffer,
            _events: &EventList,
            _context: &mut ProcessContext,
        ) -> ProcessStatus {
            let frames = buffer.num_samples();
            let channels = buffer.num_output_channels().min(2);
            let bypassed = self.params.bypassed();

            // Mode 10: transparent no-op that ignores bypass completely.
            if MODE == 10 {
                for ch in 0..channels {
                    for i in 0..frames {
                        let x = buffer.input(ch)[i];
                        buffer.output(ch)[i] = x;
                    }
                }
                return ProcessStatus::Normal;
            }

            #[allow(clippy::cast_possible_truncation)]
            let drive = self.params.drive() as f32;

            for i in 0..frames {
                for ch in 0..channels {
                    let x = buffer.input(ch)[i];
                    let aligned_dry = if MODE == 1 {
                        let d = self.dry_delay[ch][self.delay_pos];
                        self.dry_delay[ch][self.delay_pos] = x;
                        d
                    } else {
                        x
                    };
                    self.dry_scratch[ch][i] = if MODE == 9 {
                        0.5 * aligned_dry
                    } else {
                        aligned_dry
                    };
                    self.wet_scratch[ch][i] = match MODE {
                        11 => 0.9 * aligned_dry,
                        12 => aligned_dry * (1.0 - 0.5 * drive),
                        _ => -aligned_dry,
                    };
                }
                if MODE == 1 {
                    self.delay_pos = (self.delay_pos + 1) % MOCK_LATENCY;
                }
            }

            if MODE == 8 || MODE == 11 {
                // Bug: hard clicking bypass without smoothing.
                for ch in 0..channels {
                    let src = if bypassed {
                        &self.dry_scratch[ch][..frames]
                    } else {
                        &self.wet_scratch[ch][..frames]
                    };
                    buffer.output(ch)[..frames].copy_from_slice(src);
                }
                return ProcessStatus::Normal;
            }

            let targets = OutputTargets {
                bypass: bypassed,
                ..OutputTargets::default()
            };

            if channels == 1 {
                let _ = self.output_stage.process_mono(
                    targets,
                    &self.dry_scratch[0][..frames],
                    &mut self.wet_scratch[0][..frames],
                );
                buffer.output(0)[..frames].copy_from_slice(&self.wet_scratch[0][..frames]);
            } else {
                let [dry_l, dry_r] = &self.dry_scratch;
                let [wet_l, wet_r] = &mut self.wet_scratch;
                let _ = self.output_stage.process_stereo(
                    targets,
                    [&dry_l[..frames], &dry_r[..frames]],
                    [&mut wet_l[..frames], &mut wet_r[..frames]],
                );
                buffer.output(0)[..frames].copy_from_slice(&self.wet_scratch[0][..frames]);
                buffer.output(1)[..frames].copy_from_slice(&self.wet_scratch[1][..frames]);
            }

            ProcessStatus::Normal
        }
    }

    impl<const MODE: u8> PluginExport for BypassMockPlugin<MODE> {
        type Params = MockBypassParams<MODE>;

        fn create() -> Self {
            Self {
                params: Arc::new(MockBypassParams::new()),
                meters: MeterStore::new(),
                snapshot: SnapshotSlot::new(),
                output_stage: OutputStage::new(48_000.0, OutputTargets::default()),
                dry_delay: [Vec::new(), Vec::new()],
                delay_pos: 0,
                dry_scratch: [Vec::new(), Vec::new()],
                wet_scratch: [Vec::new(), Vec::new()],
            }
        }

        fn meter_store(&self) -> Arc<MeterStore> {
            Arc::clone(&self.meters)
        }

        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            Arc::clone(&self.snapshot)
        }

        fn params(&self) -> &Self::Params {
            &self.params
        }

        fn params_arc(&self) -> Arc<Self::Params> {
            Arc::clone(&self.params)
        }
    }

    #[test]
    fn clean_zero_latency_stereo_effect_passes_bypass_contract() {
        assert_bypass_contract::<BypassMockPlugin<0>>();
    }

    #[test]
    fn clean_latent_stereo_effect_passes_bypass_contract() {
        assert_bypass_contract::<BypassMockPlugin<1>>();
    }

    #[test]
    fn clean_mono_effect_passes_bypass_contract() {
        assert_bypass_contract::<BypassMockPlugin<2>>();
    }

    #[test]
    #[should_panic(expected = "IS_BYPASS")]
    fn missing_bypass_flag_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<3>>();
    }

    #[test]
    #[should_panic(expected = "expected exactly 1")]
    fn duplicate_bypass_flags_fail_contract() {
        assert_bypass_contract::<BypassMockPlugin<4>>();
    }

    #[test]
    #[should_panic(expected = "stepped")]
    fn non_stepped_bypass_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<5>>();
    }

    #[test]
    #[should_panic(expected = "default to false")]
    fn default_true_bypass_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<6>>();
    }

    #[test]
    #[should_panic(expected = "bypassed output diverged")]
    fn uncompensated_latency_in_bypass_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<7>>();
    }

    #[test]
    #[should_panic(expected = "click")]
    fn hard_clicking_bypass_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<8>>();
    }

    #[test]
    #[should_panic(expected = "bypassed output diverged")]
    fn attenuated_bypass_output_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<9>>();
    }

    #[test]
    #[should_panic(expected = "transparent no-op")]
    fn transparent_noop_plugin_ignoring_bypass_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<10>>();
    }

    #[test]
    #[should_panic(expected = "click")]
    fn subtle_hard_unsmoothed_switch_09_dry_fails_contract() {
        assert_bypass_contract::<BypassMockPlugin<11>>();
    }

    #[test]
    fn transparent_by_default_plugin_passes_via_assert_bypass_contract_with() {
        assert_bypass_contract_with::<BypassMockPlugin<12>>(|d| d.set_param(DRIVE_ID, 0.8));
    }

    #[test]
    fn slow_ramp_plugin_passes_with_custom_settle_secs() {
        assert_bypass_contract_with_config::<BypassMockPlugin<13>>(
            BypassContractConfig {
                settle_secs: 0.200,
                ..BypassContractConfig::default()
            },
            |d| d,
        );
    }
}
