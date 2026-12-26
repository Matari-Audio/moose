//! Click-free, realtime-safe FX output stage: bypass crossfade, delta
//! audition, polarity inversion, linear output trim, and post-bypass mono
//! summing.
//!
//! # Signal Flow
//!
//! Each sample follows the canonical effect output contract:
//!
//! 1. Wet-branch controls (`delta`, `invert`, `gain`) shape the processed branch
//!    `proc = pol * gain * (wet - delta * dry)`.
//! 2. Bypass crossfade (`wet_mix`) blends between latency-aligned `dry` and
//!    `proc`: `blended = (1.0 - wet_mix) * dry + wet_mix * proc` (skipping `wet`
//!    completely whenever `wet_mix == 0.0` so non-finite wet samples cannot
//!    contaminate dry output).
//!    - **Engaging / staying in bypass (`to.bypass == true`):** only `wet_mix`
//!      ramps toward `0.0` (and post-bypass `mono` tracks `to.mono`); `delta`,
//!      `pol`, and `gain` are **held** at their current values during fade-out
//!      so attenuating trim (e.g. `-24 dB` trim on a `+24 dB` wet signal) or
//!      mute (`gain == 0.0`) is never stripped mid-crossfade.
//!    - **Releasing from settled bypass (`to.bypass == false` while `wet_mix`
//!      is settled at `0.0`):** `delta`, `pol`, and `gain` **snap** directly to
//!      the new targets while the wet branch is silent before `wet_mix` ramps
//!      from `0.0` to `1.0`, guaranteeing a level-matched fade-in with no level
//!      burst.
//!    - **Live active changes (`to.bypass == false` while `wet_mix > 0.0` or
//!      still ramping):** `wet_mix`, `delta`, `pol`, `gain`, and `mono` all ramp
//!      linearly toward their targets over `ramp_samples` (~5 ms by default) via
//!      [`LinearRamp`], landing bit-identically on target when settled.
//! 3. Post-bypass audition (`mono`) remains active even when bypassed:
//!    - `mid = 0.5 * (blended_l + blended_r)`
//!    - `out_l = (1.0 - mono) * blended_l + mono * mid`
//!    - `out_r = (1.0 - mono) * blended_r + mono * mid`
//! 4. Returned block peaks use [`moose_simd::ops::abs_max_block`], propagating
//!    `NaN` identically to `AudioBuffer::output_peak`.
//!
//! When settled in the neutral active state (`wet_mix == 1, delta == 0,
//! pol == 1, gain == 1, mono == 0`), [`OutputStage::process_stereo`] and
//! [`OutputStage::process_mono`] leave the wet buffer **bit-exact** and only
//! scan block peaks. When settled in bypass with `mono == 0`, they copy `dry`
//! into `wet` **bit-exact** without reading `wet`.

use crate::smooth::LinearRamp;

/// Default sample rate used if a caller passes a non-finite or non-positive rate.
const DEFAULT_SAMPLE_RATE: f32 = 48_000.0;

/// Default click-free parameter ramp time in milliseconds.
pub const DEFAULT_RAMP_MS: f32 = 5.0;

/// Target state for [`OutputStage`].
///
/// [`Default`] represents neutral active passthrough (`bypass = false`,
/// `delta = false`, `invert = false`, `gain = 1.0`, `mono = false`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent FX output-stage toggles (bypass, delta, invert, mono)"
)]
pub struct OutputTargets {
    /// Soft bypass. When `true`, smoothly crossfades to the latency-aligned
    /// dry signal while holding `delta`, `invert`, and `gain` constant during
    /// fade-out. Post-bypass [`Self::mono`] stays active.
    pub bypass: bool,
    /// Delta audition (`wet - dry`). Active when `!bypass`.
    pub delta: bool,
    /// 180° polarity inversion applied after delta (`-(wet - dry)` when paired
    /// with `delta`). Active when `!bypass`.
    pub invert: bool,
    /// Linear output trim gain (`1.0` = 0 dB). Active when `!bypass`; non-finite
    /// values fall back to `1.0`.
    pub gain: f32,
    /// Post-bypass stereo mono audition (`0.5 * (L + R)`). Remains active even
    /// when `bypass` is `true`.
    pub mono: bool,
}

impl Default for OutputTargets {
    #[inline]
    fn default() -> Self {
        Self {
            bypass: false,
            delta: false,
            invert: false,
            gain: 1.0,
            mono: false,
        }
    }
}

/// Click-free, allocation-free FX output stage with exact settled fast-paths.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputStage {
    sample_rate: f32,
    ramp_ms: f32,
    ramp_samples: u32,
    wet_mix: LinearRamp<f32>,
    delta: LinearRamp<f32>,
    pol: LinearRamp<f32>,
    gain: LinearRamp<f32>,
    mono: LinearRamp<f32>,
}

impl Default for OutputStage {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE, OutputTargets::default())
    }
}

#[inline]
fn sanitize_sample_rate(sample_rate: f32) -> f32 {
    if sample_rate.is_finite() && sample_rate > 0.0 {
        sample_rate
    } else {
        DEFAULT_SAMPLE_RATE
    }
}

#[inline]
fn sanitize_ramp_ms(ms: f32) -> f32 {
    if ms.is_finite() && ms >= 0.0 {
        ms
    } else {
        DEFAULT_RAMP_MS
    }
}

#[inline]
fn sanitize_gain(gain: f32) -> f32 {
    if gain.is_finite() { gain } else { 1.0 }
}

#[inline]
fn compute_ramp_samples(sample_rate: f32, ramp_ms: f32) -> u32 {
    let raw = (f64::from(sample_rate) * f64::from(ramp_ms) * 1e-3).round();
    if !raw.is_finite() || raw <= 1.0 {
        1
    } else if raw >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "raw is finite and clamped to (1.0, u32::MAX)"
        )]
        {
            raw as u32
        }
    }
}

#[inline]
fn raw_targets(to: OutputTargets) -> (f32, f32, f32, f32, f32) {
    let wet_mix = if to.bypass { 0.0 } else { 1.0 };
    let delta = if to.delta { 1.0 } else { 0.0 };
    let pol = if to.invert { -1.0 } else { 1.0 };
    let gain = sanitize_gain(to.gain);
    let mono = if to.mono { 1.0 } else { 0.0 };
    (wet_mix, delta, pol, gain, mono)
}

#[inline]
fn advance_ramp(ramp: &mut LinearRamp<f32>, samples: usize) {
    if !ramp.is_active() || samples == 0 {
        return;
    }
    let rem = ramp.remaining() as usize;
    if samples >= rem {
        ramp.snap(ramp.target());
    } else {
        for _ in 0..samples {
            let _ = ramp.step();
        }
    }
}

#[inline]
fn block_peak(buf: &[f32]) -> f32 {
    moose_simd::ops::abs_max_block(buf)
}

impl OutputStage {
    /// Creates a settled `OutputStage` at `initial` with the default ~5 ms ramp.
    #[must_use]
    pub fn new(sample_rate: f32, initial: OutputTargets) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let ramp_ms = DEFAULT_RAMP_MS;
        let (wet_mix, delta, pol, gain, mono) = raw_targets(initial);
        Self {
            sample_rate: sr,
            ramp_ms,
            ramp_samples: compute_ramp_samples(sr, ramp_ms),
            wet_mix: LinearRamp::new(wet_mix),
            delta: LinearRamp::new(delta),
            pol: LinearRamp::new(pol),
            gain: LinearRamp::new(gain),
            mono: LinearRamp::new(mono),
        }
    }

    /// Overrides the click-free ramp time in milliseconds (default `5.0` ms).
    ///
    /// Negative or non-finite values fall back to [`DEFAULT_RAMP_MS`].
    #[must_use]
    pub fn with_ramp_ms(mut self, ms: f32) -> Self {
        self.ramp_ms = sanitize_ramp_ms(ms);
        self.ramp_samples = compute_ramp_samples(self.sample_rate, self.ramp_ms);
        self
    }

    /// Updates the sample rate and recomputes the ramp length in samples.
    ///
    /// Non-finite or non-positive sample rates fall back to `48_000.0` Hz.
    #[inline]
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        self.sample_rate = sanitize_sample_rate(sample_rate);
        self.ramp_samples = compute_ramp_samples(self.sample_rate, self.ramp_ms);
    }

    /// Immediately snaps all internal smoothers to `initial` with no ramp.
    #[inline]
    pub fn reset(&mut self, initial: OutputTargets) {
        let (wet_mix, delta, pol, gain, mono) = raw_targets(initial);
        self.wet_mix.snap(wet_mix);
        self.delta.snap(delta);
        self.pol.snap(pol);
        self.gain.snap(gain);
        self.mono.snap(mono);
    }

    /// Current ramp length in samples.
    #[inline]
    #[must_use]
    pub const fn ramp_samples(&self) -> u32 {
        self.ramp_samples
    }

    /// Returns `true` if any internal parameter smoother is still ramping.
    #[inline]
    #[must_use]
    pub const fn is_smoothing(&self) -> bool {
        self.wet_mix.is_active()
            || self.delta.is_active()
            || self.pol.is_active()
            || self.gain.is_active()
            || self.mono.is_active()
    }

    #[inline]
    #[allow(
        clippy::float_cmp,
        reason = "exact settled bypass check after LinearRamp lands bit-identically on 0.0"
    )]
    fn retarget(&mut self, to: OutputTargets) {
        let (_, delta_t, pol_t, gain_t, mono_t) = raw_targets(to);
        let steps = self.ramp_samples;
        self.mono.set_target(mono_t, steps);

        if to.bypass {
            // Engaging or staying in bypass: hold delta/pol/gain at their current
            // values while wet_mix fades to 0.0 so trim/mute is never stripped
            // mid-crossfade.
            self.delta.snap(self.delta.value());
            self.pol.snap(self.pol.value());
            self.gain.snap(self.gain.value());
            self.wet_mix.set_target(0.0, steps);
        } else if !self.wet_mix.is_active() && self.wet_mix.value() == 0.0 {
            // Releasing from settled bypass: wet branch is silent at sample 0,
            // so snap delta/pol/gain cleanly to the new targets before ramping
            // wet_mix from 0.0 -> 1.0 (zero level burst or muted-wet leakage).
            self.delta.snap(delta_t);
            self.pol.snap(pol_t);
            self.gain.snap(gain_t);
            self.wet_mix.set_target(1.0, steps);
        } else {
            // Live active changes (or reversing a partial fade-out with wet_mix > 0).
            self.wet_mix.set_target(1.0, steps);
            self.delta.set_target(delta_t, steps);
            self.pol.set_target(pol_t, steps);
            self.gain.set_target(gain_t, steps);
        }
    }

    /// Processes a stereo block in place on `wet`, using latency-aligned `dry`
    /// as the bypass and delta reference, and returns the post-stage block
    /// absolute peaks `[peak_l, peak_r]` (propagating `NaN`).
    ///
    /// Asserts equal channel lengths in debug builds and truncates safely to
    /// `min(dry[0].len(), dry[1].len(), wet[0].len(), wet[1].len())` in release
    /// builds so the audio thread never panics.
    #[allow(
        clippy::float_cmp,
        clippy::manual_midpoint,
        reason = "exact settled fast-path checks after LinearRamp lands bit-identically on target; branchless audio-rate midpoint avoids f32::midpoint range branches"
    )]
    pub fn process_stereo(
        &mut self,
        to: OutputTargets,
        dry: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> [f32; 2] {
        debug_assert_eq!(
            dry[0].len(),
            dry[1].len(),
            "OutputStage::process_stereo: dry channel lengths differ"
        );
        debug_assert_eq!(
            wet[0].len(),
            wet[1].len(),
            "OutputStage::process_stereo: wet channel lengths differ"
        );
        debug_assert_eq!(
            dry[0].len(),
            wet[0].len(),
            "OutputStage::process_stereo: dry and wet lengths differ"
        );

        self.retarget(to);

        let n = dry[0]
            .len()
            .min(dry[1].len())
            .min(wet[0].len())
            .min(wet[1].len());
        if n == 0 {
            return [0.0, 0.0];
        }

        let dry_l = &dry[0][..n];
        let dry_r = &dry[1][..n];
        let [wet_left, wet_right] = wet;
        let wet_l = &mut wet_left[..n];
        let wet_r = &mut wet_right[..n];

        // Fast-path 1: settled neutral active passthrough — wet stays bit-exact.
        if !self.is_smoothing()
            && self.wet_mix.value() == 1.0
            && self.delta.value() == 0.0
            && self.pol.value() == 1.0
            && self.gain.value() == 1.0
            && self.mono.value() == 0.0
        {
            return [block_peak(wet_l), block_peak(wet_r)];
        }

        // Fast-path 2: settled bypass (wet_mix == 0.0). Does not read `wet`, so
        // non-finite effect output cannot leak through bypass or bypassed mono.
        if !self.wet_mix.is_active() && self.wet_mix.value() == 0.0 {
            if !self.mono.is_active() && self.mono.value() == 0.0 {
                wet_l.copy_from_slice(dry_l);
                wet_r.copy_from_slice(dry_r);
                return [block_peak(wet_l), block_peak(wet_r)];
            }

            if !self.mono.is_active() && self.mono.value() == 1.0 {
                for i in 0..n {
                    let mid = 0.5 * (dry_l[i] + dry_r[i]);
                    wet_l[i] = mid;
                    wet_r[i] = mid;
                }
                let peak = block_peak(wet_l);
                return [peak, peak];
            }

            for i in 0..n {
                let dl = dry_l[i];
                let dr = dry_r[i];
                let mono = self.mono.step();
                let (ol, or) = if mono == 0.0 {
                    (dl, dr)
                } else {
                    let inv_mono = 1.0 - mono;
                    let mid = 0.5 * (dl + dr);
                    (inv_mono * dl + mono * mid, inv_mono * dr + mono * mid)
                };
                wet_l[i] = ol;
                wet_r[i] = or;
            }
            return [block_peak(wet_l), block_peak(wet_r)];
        }

        // General path: smooth transitions or active delta/polarity/gain/mono.
        for i in 0..n {
            let wet_mix = self.wet_mix.step();
            let delta = self.delta.step();
            let pol = self.pol.step();
            let gain = self.gain.step();
            let mono = self.mono.step();

            let dl = dry_l[i];
            let dr = dry_r[i];

            // Switch immediately to dry-only once wet_mix reaches 0.0 mid-block
            // so `0.0 * NaN` from wet buffers never contaminates dry output.
            let (blended_l, blended_r) = if wet_mix == 0.0 {
                (dl, dr)
            } else {
                let scale = pol * gain;
                let inv_wet = 1.0 - wet_mix;
                let proc_l = scale * (wet_l[i] - delta * dl);
                let proc_r = scale * (wet_r[i] - delta * dr);
                (
                    inv_wet * dl + wet_mix * proc_l,
                    inv_wet * dr + wet_mix * proc_r,
                )
            };

            let (out_l, out_r) = if mono == 0.0 {
                (blended_l, blended_r)
            } else {
                let inv_mono = 1.0 - mono;
                let mid = 0.5 * (blended_l + blended_r);
                (
                    inv_mono * blended_l + mono * mid,
                    inv_mono * blended_r + mono * mid,
                )
            };

            wet_l[i] = out_l;
            wet_r[i] = out_r;
        }
        [block_peak(wet_l), block_peak(wet_r)]
    }

    /// Processes a mono block in place on `wet`, using latency-aligned `dry`
    /// as the bypass and delta reference, and returns the post-stage block
    /// absolute peak (propagating `NaN`).
    ///
    /// On a mono bus, post-bypass mono summing is an identity; the internal
    /// `mono` smoother is still advanced to keep state coherent.
    ///
    /// Asserts `dry.len() == wet.len()` in debug builds and truncates safely to
    /// `dry.len().min(wet.len())` in release builds.
    #[allow(
        clippy::float_cmp,
        reason = "exact settled fast-path checks after LinearRamp lands bit-identically on target"
    )]
    pub fn process_mono(&mut self, to: OutputTargets, dry: &[f32], wet: &mut [f32]) -> f32 {
        debug_assert_eq!(
            dry.len(),
            wet.len(),
            "OutputStage::process_mono: dry and wet lengths differ"
        );

        self.retarget(to);

        let n = dry.len().min(wet.len());
        if n == 0 {
            return 0.0;
        }

        let dry = &dry[..n];
        let wet = &mut wet[..n];

        // Mono sum is identity on a single channel; keep the smoother in sync.
        advance_ramp(&mut self.mono, n);

        // Fast-path 1: settled neutral active passthrough — wet stays bit-exact.
        if !self.wet_mix.is_active()
            && !self.delta.is_active()
            && !self.pol.is_active()
            && !self.gain.is_active()
            && self.wet_mix.value() == 1.0
            && self.delta.value() == 0.0
            && self.pol.value() == 1.0
            && self.gain.value() == 1.0
        {
            return block_peak(wet);
        }

        // Fast-path 2: settled bypass — copies dry bit-exact without reading wet.
        if !self.wet_mix.is_active() && self.wet_mix.value() == 0.0 {
            wet.copy_from_slice(dry);
            return block_peak(wet);
        }

        for i in 0..n {
            let wet_mix = self.wet_mix.step();
            let delta = self.delta.step();
            let pol = self.pol.step();
            let gain = self.gain.step();

            let d = dry[i];
            wet[i] = if wet_mix == 0.0 {
                d
            } else {
                let proc = (pol * gain) * (wet[i] - delta * d);
                (1.0 - wet_mix) * d + wet_mix * proc
            };
        }
        block_peak(wet)
    }
}

#[cfg(test)]
#[allow(
    clippy::manual_midpoint,
    clippy::similar_names,
    clippy::many_single_char_names
)]
mod tests {
    use super::*;
    use crate::test_util::{LENGTHS, noise};

    /// Independent `f64` scalar reference oracle for [`OutputStage`].
    struct OracleRampF64 {
        value: f64,
        target: f64,
        step: f64,
        remaining: u32,
    }

    impl OracleRampF64 {
        fn new(v: f64) -> Self {
            Self {
                value: v,
                target: v,
                step: 0.0,
                remaining: 0,
            }
        }

        fn snap(&mut self, v: f64) {
            self.value = v;
            self.target = v;
            self.step = 0.0;
            self.remaining = 0;
        }

        #[allow(clippy::float_cmp)]
        fn set_target(&mut self, target: f64, steps: u32) {
            if target != self.target {
                let steps = steps.max(1);
                self.target = target;
                self.remaining = steps;
                self.step = (target - self.value) / f64::from(steps);
            }
        }

        fn step(&mut self) -> f64 {
            if self.remaining > 0 {
                self.remaining -= 1;
                self.value = if self.remaining == 0 {
                    self.target
                } else {
                    self.value + self.step
                };
            }
            self.value
        }
    }

    struct OracleOutputStageF64 {
        ramp_samples: u32,
        wet_mix: OracleRampF64,
        delta: OracleRampF64,
        pol: OracleRampF64,
        gain: OracleRampF64,
        mono: OracleRampF64,
    }

    impl OracleOutputStageF64 {
        fn new(sr: f64, ramp_ms: f64, initial: OutputTargets) -> Self {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let ramp_samples = (sr * ramp_ms * 1e-3).round().max(1.0) as u32;
            let (wm, d, p, g, m) = Self::raw(initial);
            Self {
                ramp_samples,
                wet_mix: OracleRampF64::new(wm),
                delta: OracleRampF64::new(d),
                pol: OracleRampF64::new(p),
                gain: OracleRampF64::new(g),
                mono: OracleRampF64::new(m),
            }
        }

        fn raw(to: OutputTargets) -> (f64, f64, f64, f64, f64) {
            let wm = if to.bypass { 0.0 } else { 1.0 };
            let d = if to.delta { 1.0 } else { 0.0 };
            let p = if to.invert { -1.0 } else { 1.0 };
            let g = if to.gain.is_finite() {
                f64::from(to.gain)
            } else {
                1.0
            };
            let m = if to.mono { 1.0 } else { 0.0 };
            (wm, d, p, g, m)
        }

        #[allow(clippy::float_cmp)]
        fn retarget(&mut self, to: OutputTargets) {
            let (_, d_t, p_t, g_t, m_t) = Self::raw(to);
            self.mono.set_target(m_t, self.ramp_samples);
            if to.bypass {
                self.delta.snap(self.delta.value);
                self.pol.snap(self.pol.value);
                self.gain.snap(self.gain.value);
                self.wet_mix.set_target(0.0, self.ramp_samples);
            } else if self.wet_mix.remaining == 0 && self.wet_mix.value == 0.0 {
                self.delta.snap(d_t);
                self.pol.snap(p_t);
                self.gain.snap(g_t);
                self.wet_mix.set_target(1.0, self.ramp_samples);
            } else {
                self.wet_mix.set_target(1.0, self.ramp_samples);
                self.delta.set_target(d_t, self.ramp_samples);
                self.pol.set_target(p_t, self.ramp_samples);
                self.gain.set_target(g_t, self.ramp_samples);
            }
        }

        fn nan_max(a: f64, b: f64) -> f64 {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                a.max(b)
            }
        }

        #[allow(clippy::float_cmp)]
        fn process_stereo(
            &mut self,
            to: OutputTargets,
            dry_l: &[f32],
            dry_r: &[f32],
            wet_l: &mut [f64],
            wet_r: &mut [f64],
        ) -> [f64; 2] {
            self.retarget(to);
            let n = dry_l
                .len()
                .min(dry_r.len())
                .min(wet_l.len())
                .min(wet_r.len());
            let mut pl = 0.0_f64;
            let mut pr = 0.0_f64;
            for i in 0..n {
                let wm = self.wet_mix.step();
                let d = self.delta.step();
                let p = self.pol.step();
                let g = self.gain.step();
                let m = self.mono.step();

                let dl = f64::from(dry_l[i]);
                let dr = f64::from(dry_r[i]);
                let (bl, br) = if wm == 0.0 {
                    (dl, dr)
                } else {
                    let proc_l = p * g * (wet_l[i] - d * dl);
                    let proc_r = p * g * (wet_r[i] - d * dr);
                    (dl + wm * (proc_l - dl), dr + wm * (proc_r - dr))
                };
                let (ol, or) = if m == 0.0 {
                    (bl, br)
                } else {
                    let mid = 0.5 * (bl + br);
                    (bl + m * (mid - bl), br + m * (mid - br))
                };
                wet_l[i] = ol;
                wet_r[i] = or;
                pl = Self::nan_max(pl, ol.abs());
                pr = Self::nan_max(pr, or.abs());
            }
            [pl, pr]
        }

        #[allow(clippy::float_cmp)]
        fn process_mono(&mut self, to: OutputTargets, dry: &[f32], wet: &mut [f64]) -> f64 {
            self.retarget(to);
            let n = dry.len().min(wet.len());
            let mut peak = 0.0_f64;
            for i in 0..n {
                let wm = self.wet_mix.step();
                let d = self.delta.step();
                let p = self.pol.step();
                let g = self.gain.step();
                let _ = self.mono.step();

                let dr = f64::from(dry[i]);
                let out = if wm == 0.0 {
                    dr
                } else {
                    let proc = p * g * (wet[i] - d * dr);
                    dr + wm * (proc - dr)
                };
                wet[i] = out;
                peak = Self::nan_max(peak, out.abs());
            }
            peak
        }
    }

    #[test]
    fn default_targets_are_neutral() {
        let t = OutputTargets::default();
        assert!(!t.bypass);
        assert!(!t.delta);
        assert!(!t.invert);
        assert_eq!(t.gain.to_bits(), 1.0_f32.to_bits());
        assert!(!t.mono);
    }

    #[test]
    fn neutral_settled_stereo_is_bit_exact_and_reports_peaks() {
        for &len in &LENGTHS {
            let dry_l = noise(len, 1);
            let dry_r = noise(len, 2);
            let mut wet_l = noise(len, 3);
            let mut wet_r = noise(len, 4);
            if len >= 3 {
                wet_l[0] = -0.0;
                wet_l[1] = f32::from_bits(1);
                wet_r[2] = -f32::from_bits(1);
            }
            let orig_l = wet_l.clone();
            let orig_r = wet_r.clone();

            let mut stage = OutputStage::new(48_000.0, OutputTargets::default());
            let peaks = stage.process_stereo(
                OutputTargets::default(),
                [&dry_l, &dry_r],
                [&mut wet_l, &mut wet_r],
            );

            let mut exp_l = 0.0_f32;
            let mut exp_r = 0.0_f32;
            for i in 0..len {
                assert_eq!(wet_l[i].to_bits(), orig_l[i].to_bits());
                assert_eq!(wet_r[i].to_bits(), orig_r[i].to_bits());
                exp_l = exp_l.max(orig_l[i].abs());
                exp_r = exp_r.max(orig_r[i].abs());
            }
            assert_eq!(peaks[0].to_bits(), exp_l.to_bits());
            assert_eq!(peaks[1].to_bits(), exp_r.to_bits());
        }
    }

    #[test]
    fn neutral_settled_mono_is_bit_exact_and_reports_peak() {
        for &len in &LENGTHS {
            let dry = noise(len, 10);
            let mut wet = noise(len, 11);
            if len >= 2 {
                wet[0] = -0.0;
                wet[1] = f32::from_bits(1);
            }
            let orig = wet.clone();

            let mut stage = OutputStage::new(48_000.0, OutputTargets::default());
            let peak = stage.process_mono(OutputTargets::default(), &dry, &mut wet);
            let mut exp = 0.0_f32;
            for i in 0..len {
                assert_eq!(wet[i].to_bits(), orig[i].to_bits());
                exp = exp.max(orig[i].abs());
            }
            assert_eq!(peak.to_bits(), exp.to_bits());
        }
    }

    #[test]
    fn bypass_settled_stereo_and_mono_are_bit_exact_dry_even_with_nan_wet() {
        let targets = OutputTargets {
            bypass: true,
            delta: true,
            invert: true,
            gain: 0.25,
            mono: false,
        };
        for &len in &LENGTHS {
            let mut dry_l = noise(len, 21);
            let mut dry_r = noise(len, 22);
            if len >= 2 {
                dry_l[0] = -0.0;
                dry_r[1] = f32::from_bits(1);
            }
            let mut wet_l = vec![f32::NAN; len];
            let mut wet_r = vec![f32::INFINITY; len];

            let mut stage = OutputStage::new(48_000.0, targets);
            let peaks = stage.process_stereo(targets, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);

            let mut exp_l = 0.0_f32;
            let mut exp_r = 0.0_f32;
            for i in 0..len {
                assert_eq!(wet_l[i].to_bits(), dry_l[i].to_bits());
                assert_eq!(wet_r[i].to_bits(), dry_r[i].to_bits());
                exp_l = exp_l.max(dry_l[i].abs());
                exp_r = exp_r.max(dry_r[i].abs());
            }
            assert_eq!(peaks[0].to_bits(), exp_l.to_bits());
            assert_eq!(peaks[1].to_bits(), exp_r.to_bits());

            let mut mono_wet = vec![f32::NAN; len];
            let mut mono_stage = OutputStage::new(48_000.0, targets);
            let peak = mono_stage.process_mono(targets, &dry_l, &mut mono_wet);
            for i in 0..len {
                assert_eq!(mono_wet[i].to_bits(), dry_l[i].to_bits());
            }
            assert_eq!(peak.to_bits(), exp_l.to_bits());
        }
    }

    #[test]
    fn bypass_engage_and_release_never_cause_level_burst_or_muted_leakage() {
        let sr = 48_000.0;
        let block = 512;

        // Case 1: +24 dB hot wet signal (+15.849x) trimmed by -24 dB (0.0631x)
        // so trimmed wet == dry == 0.8. Engaging or releasing bypass MUST stay
        // level-matched at 0.8 (never stripping trim to peak at +13.5 dB!).
        let trim = 1.0 / 16.0_f32;
        let dry_val = 0.8_f32;
        let hot_wet = dry_val * 16.0_f32;
        let trimmed_wet = hot_wet * trim;
        let bound = dry_val.abs().max(trimmed_wet.abs()) + 1e-5;

        let active_trimmed = OutputTargets {
            bypass: false,
            gain: trim,
            ..OutputTargets::default()
        };
        let bypassed_trimmed = OutputTargets {
            bypass: true,
            gain: trim,
            ..OutputTargets::default()
        };

        let dry_l = vec![dry_val; block];
        let dry_r = vec![-dry_val; block];
        let mut stage = OutputStage::new(sr, active_trimmed);

        // Engage bypass (active -> bypassed).
        let mut wl = vec![hot_wet; block];
        let mut wr = vec![-hot_wet; block];
        let peaks_engage =
            stage.process_stereo(bypassed_trimmed, [&dry_l, &dry_r], [&mut wl, &mut wr]);
        assert!(
            peaks_engage[0] <= bound && peaks_engage[1] <= bound,
            "bypass engage caused level burst: peaks={peaks_engage:?} > bound={bound}"
        );
        for i in 0..block {
            assert!(
                (wl[i] - dry_val).abs() <= 1e-5 && (wr[i] + dry_val).abs() <= 1e-5,
                "engage sample {i} deviated from level-matched crossfade: ({}, {})",
                wl[i],
                wr[i]
            );
        }

        // Release bypass (settled bypassed -> active with trim).
        wl.fill(hot_wet);
        wr.fill(-hot_wet);
        let peaks_release =
            stage.process_stereo(active_trimmed, [&dry_l, &dry_r], [&mut wl, &mut wr]);
        assert!(
            peaks_release[0] <= bound && peaks_release[1] <= bound,
            "bypass release caused level burst: peaks={peaks_release:?} > bound={bound}"
        );
        for i in 0..block {
            assert!(
                (wl[i] - dry_val).abs() <= 1e-5 && (wr[i] + dry_val).abs() <= 1e-5,
                "release sample {i} deviated from level-matched crossfade: ({}, {})",
                wl[i],
                wr[i]
            );
        }

        // Case 2: Muted wet (gain == 0.0) with silent dry (0.0) and hot wet (1.0).
        // Neither engaging nor releasing bypass may leak any muted wet audio!
        let muted_active = OutputTargets {
            bypass: false,
            gain: 0.0,
            ..OutputTargets::default()
        };
        let muted_bypass = OutputTargets {
            bypass: true,
            gain: 0.0,
            ..OutputTargets::default()
        };
        let zero_dry = vec![0.0_f32; block];
        let mut mute_stage = OutputStage::new(sr, muted_active);

        let mut ml = vec![1.0_f32; block];
        let mut mr = vec![-1.0_f32; block];
        let p1 =
            mute_stage.process_stereo(muted_bypass, [&zero_dry, &zero_dry], [&mut ml, &mut mr]);
        assert_eq!(
            p1,
            [0.0, 0.0],
            "bypass engage leaked muted wet audio: {p1:?}"
        );

        ml.fill(1.0);
        mr.fill(-1.0);
        let p2 =
            mute_stage.process_stereo(muted_active, [&zero_dry, &zero_dry], [&mut ml, &mut mr]);
        assert_eq!(
            p2,
            [0.0, 0.0],
            "bypass release leaked muted wet audio: {p2:?}"
        );

        // Mono equivalent for hot trimmed wet.
        let mut mono_stage = OutputStage::new(sr, active_trimmed);
        let mut mw = vec![hot_wet; block];
        let mp1 = mono_stage.process_mono(bypassed_trimmed, &dry_l, &mut mw);
        assert!(mp1 <= bound, "mono bypass engage burst: {mp1} > {bound}");
        mw.fill(hot_wet);
        let mp2 = mono_stage.process_mono(active_trimmed, &dry_l, &mut mw);
        assert!(mp2 <= bound, "mono bypass release burst: {mp2} > {bound}");
    }

    #[test]
    fn mid_block_bypass_settle_ignores_nan_wet_and_peaks_propagate_nan() {
        let sr = 48_000.0;
        let len = 4096;
        let ramp = 240; // 5 ms at 48 kHz
        let dry_l = noise(len, 77);
        let dry_r = noise(len, 78);

        // Wet is finite during the 240-sample ramp, then blows up to NaN/Inf
        // in the remainder of the same 4096-sample block.
        let mut wet_l = noise(len, 79);
        let mut wet_r = noise(len, 80);
        for i in ramp..len {
            wet_l[i] = f32::NAN;
            wet_r[i] = f32::INFINITY;
        }

        let bypass = OutputTargets {
            bypass: true,
            ..OutputTargets::default()
        };
        let mut stage = OutputStage::new(sr, OutputTargets::default());
        assert_eq!(stage.ramp_samples() as usize, ramp);
        let peaks = stage.process_stereo(bypass, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);
        assert!(
            peaks[0].is_finite() && peaks[1].is_finite(),
            "mid-block NaN after wet_mix reached 0.0 contaminated peaks: {peaks:?}"
        );
        for i in ramp..len {
            assert_eq!(
                wet_l[i].to_bits(),
                dry_l[i].to_bits(),
                "L[{i}] contaminated after mid-block settle"
            );
            assert_eq!(
                wet_r[i].to_bits(),
                dry_r[i].to_bits(),
                "R[{i}] contaminated after mid-block settle"
            );
        }

        // Mono equivalent.
        let mut mono_wet = noise(len, 81);
        for i in ramp..len {
            mono_wet[i] = f32::NAN;
        }
        let mut mono_stage = OutputStage::new(sr, OutputTargets::default());
        let mp = mono_stage.process_mono(bypass, &dry_l, &mut mono_wet);
        assert!(mp.is_finite());
        for i in ramp..len {
            assert_eq!(mono_wet[i].to_bits(), dry_l[i].to_bits());
        }

        // Peak NaN propagation in neutral fast-path, general path, and mono path.
        let mut nan_stage = OutputStage::new(sr, OutputTargets::default());
        let d = [0.5_f32; 8];
        let mut wl_nan = [f32::NAN; 8];
        let mut wr_ok = [0.25_f32; 8];
        let p_fast = nan_stage.process_stereo(
            OutputTargets::default(),
            [&d, &d],
            [&mut wl_nan, &mut wr_ok],
        );
        assert!(
            p_fast[0].is_nan(),
            "neutral fast-path must propagate NaN peak"
        );
        assert_eq!(p_fast[1], 0.25);

        let gained = OutputTargets {
            gain: 0.5,
            ..OutputTargets::default()
        };
        let mut gen_stage = OutputStage::new(sr, gained);
        let mut wl_one_nan = [0.2_f32, 0.3, f32::NAN, 0.4, 0.1, 0.2, 0.3, 0.4];
        let mut wr_clean = [0.5_f32; 8];
        let p_gen = gen_stage.process_stereo(gained, [&d, &d], [&mut wl_one_nan, &mut wr_clean]);
        assert!(
            p_gen[0].is_nan(),
            "general stereo path must propagate NaN peak"
        );
        // With mono == 0.0, L's NaN must not contaminate R!
        assert!(p_gen[1].is_finite() && (p_gen[1] - 0.25).abs() <= 1e-6);

        let mut mono_nan = [0.1_f32, f32::NAN, 0.2, 0.3];
        let mut mono_gen = OutputStage::new(sr, gained);
        assert!(
            mono_gen
                .process_mono(gained, &d[..4], &mut mono_nan)
                .is_nan()
        );
    }

    #[test]
    fn post_bypass_mono_stays_active_when_bypassed() {
        let targets = OutputTargets {
            bypass: true,
            delta: true,
            invert: true,
            gain: 2.0,
            mono: true,
        };
        let dry_l = [0.8_f32, -0.4, 0.25, 1.0];
        let dry_r = [-0.2_f32, 0.4, -0.75, -1.0];
        let mut wet_l = [f32::NAN; 4];
        let mut wet_r = [f32::NEG_INFINITY; 4];

        let mut stage = OutputStage::new(48_000.0, targets);
        let peaks = stage.process_stereo(targets, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);

        for i in 0..4 {
            let expected = 0.5 * (dry_l[i] + dry_r[i]);
            assert!((wet_l[i] - expected).abs() <= 1e-6);
            assert!((wet_r[i] - expected).abs() <= 1e-6);
            assert_eq!(wet_l[i].to_bits(), wet_r[i].to_bits());
        }
        assert!((peaks[0] - 0.3).abs() <= 1e-6);
        assert_eq!(peaks[0].to_bits(), peaks[1].to_bits());
    }

    #[test]
    fn delta_plus_bypass_outputs_dry_not_silence() {
        let sr = 48_000.0;
        let delta_on = OutputTargets {
            delta: true,
            ..OutputTargets::default()
        };
        let delta_and_bypass = OutputTargets {
            bypass: true,
            delta: true,
            ..OutputTargets::default()
        };

        let mut stage = OutputStage::new(sr, delta_on);
        let dry_l = vec![0.6_f32; 512];
        let dry_r = vec![-0.4_f32; 512];
        let mut wet_l = vec![0.9_f32; 512];
        let mut wet_r = vec![0.1_f32; 512];

        // Active + delta -> wet - dry
        let _ = stage.process_stereo(delta_on, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);
        for i in 0..512 {
            assert!((wet_l[i] - 0.3).abs() <= 1e-6);
            assert!((wet_r[i] - 0.5).abs() <= 1e-6);
        }

        // Toggle bypass while delta remains true -> smoothly ramps to dry (NOT 0.0!)
        wet_l.fill(0.9);
        wet_r.fill(0.1);
        let _ = stage.process_stereo(delta_and_bypass, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);

        // After ramp settles (240 samples at 48 kHz), output is exact dry.
        for i in 260..512 {
            assert_eq!(wet_l[i].to_bits(), dry_l[i].to_bits());
            assert_eq!(wet_r[i].to_bits(), dry_r[i].to_bits());
        }

        // Subsequent block hits bit-exact bypass fast-path.
        wet_l.fill(-0.99);
        wet_r.fill(0.99);
        let _ = stage.process_stereo(delta_and_bypass, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);
        for i in 0..512 {
            assert_eq!(wet_l[i].to_bits(), dry_l[i].to_bits());
            assert_eq!(wet_r[i].to_bits(), dry_r[i].to_bits());
        }
    }

    #[test]
    fn delta_plus_polarity_outputs_negated_delta() {
        let targets = OutputTargets {
            delta: true,
            invert: true,
            gain: 0.5,
            ..OutputTargets::default()
        };
        let dry_l = [0.25_f32, -0.5, 0.8, 0.0];
        let dry_r = [-0.3_f32, 0.7, 0.1, -0.9];
        let orig_wl = [0.75_f32, 0.1, 0.2, 0.4];
        let orig_wr = [0.2_f32, -0.1, 0.6, -0.4];
        let mut wet_l = orig_wl;
        let mut wet_r = orig_wr;

        let mut stage = OutputStage::new(48_000.0, targets);
        let _ = stage.process_stereo(targets, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);

        for i in 0..4 {
            // Must be -gain * (wet - dry), NOT -gain * (wet + dry).
            let exp_l = -0.5 * (orig_wl[i] - dry_l[i]);
            let exp_r = -0.5 * (orig_wr[i] - dry_r[i]);
            assert!(
                (wet_l[i] - exp_l).abs() <= 1e-6,
                "L[{i}]: got {}, expected {exp_l}",
                wet_l[i]
            );
            assert!(
                (wet_r[i] - exp_r).abs() <= 1e-6,
                "R[{i}]: got {}, expected {exp_r}",
                wet_r[i]
            );
        }
    }

    #[test]
    fn click_free_transitions_have_bounded_step() {
        let sr = 48_000.0;
        let mut stage = OutputStage::new(sr, OutputTargets::default());
        let block = 512;
        let dry_l = vec![0.5_f32; block];
        let dry_r = vec![-0.5_f32; block];

        let transitions = [
            // Active -> inverted + delta + gain
            OutputTargets {
                delta: true,
                invert: true,
                gain: 1.5,
                ..OutputTargets::default()
            },
            // Complex active -> Bypassed (with mono still off)
            OutputTargets {
                bypass: true,
                delta: true,
                invert: true,
                gain: 1.5,
                mono: false,
            },
            // Bypassed stereo -> Bypassed mono
            OutputTargets {
                bypass: true,
                delta: true,
                invert: true,
                gain: 1.5,
                mono: true,
            },
            // Bypassed mono -> Active mono (with different wet settings snapped cleanly)
            OutputTargets {
                bypass: false,
                delta: false,
                invert: false,
                gain: 1.0,
                mono: true,
            },
            // Active mono -> Neutral stereo
            OutputTargets::default(),
        ];

        // Prime initial steady state so prev_l/prev_r match start of transitions.
        let (mut prev_l, mut prev_r) = {
            let mut wl = vec![-0.5_f32; 16];
            let mut wr = vec![0.5_f32; 16];
            let _ = stage.process_stereo(
                OutputTargets::default(),
                [&dry_l[..16], &dry_r[..16]],
                [&mut wl, &mut wr],
            );
            (wl[15], wr[15])
        };

        for targets in transitions {
            let mut wl = vec![-0.5_f32; block];
            let mut wr = vec![0.5_f32; block];
            let _ = stage.process_stereo(targets, [&dry_l, &dry_r], [&mut wl, &mut wr]);

            let mut max_step = 0.0_f32;
            for i in 0..block {
                max_step = max_step.max((wl[i] - prev_l).abs());
                max_step = max_step.max((wr[i] - prev_r).abs());
                prev_l = wl[i];
                prev_r = wr[i];
            }
            // Over a 240-sample ramp on +-1.5 amplitude signals, per-sample
            // step stays well below 0.05 (a hard switch would jump > 0.5).
            assert!(
                max_step < 0.05,
                "transition to {targets:?} had click step {max_step}"
            );
            assert!(
                !stage.is_smoothing(),
                "512-sample block should fully settle 240-sample ramp"
            );
        }
    }

    #[test]
    fn sample_rate_invariance() {
        let rates = [
            8_000.0_f32,
            22_050.0,
            44_100.0,
            48_000.0,
            96_000.0,
            192_000.0,
        ];
        let ramp_ms = 10.0_f32;

        for &sr in &rates {
            let mut stage = OutputStage::new(sr, OutputTargets::default()).with_ramp_ms(ramp_ms);
            let expected_samples = (f64::from(sr) * f64::from(ramp_ms) * 1e-3).round();
            assert!((f64::from(stage.ramp_samples()) - expected_samples).abs() <= 1.0);

            let n = stage.ramp_samples() as usize + 16;
            let dry = vec![1.0_f32; n];
            let mut wet = vec![0.0_f32; n];
            let bypass = OutputTargets {
                bypass: true,
                ..OutputTargets::default()
            };
            let _ = stage.process_mono(bypass, &dry, &mut wet);

            // Midpoint at 50% of ramp_ms should be within one sample step of 0.5.
            let half = (stage.ramp_samples() as usize) / 2;
            let step_tol = 1.0 / (stage.ramp_samples() as f32) + 1e-5;
            assert!(
                (wet[half] - 0.5).abs() <= step_tol,
                "sr={sr}: midpoint wet[{half}] = {}, expected ~0.5",
                wet[half]
            );
            // Settled bit-exact at end of ramp.
            let end = stage.ramp_samples() as usize - 1;
            assert_eq!(wet[end].to_bits(), 1.0_f32.to_bits());
            assert!(!stage.is_smoothing());

            // Verify set_sample_rate updates ramp length identically.
            let mut resized =
                OutputStage::new(44_100.0, OutputTargets::default()).with_ramp_ms(ramp_ms);
            resized.set_sample_rate(sr);
            assert_eq!(resized.ramp_samples(), stage.ramp_samples());
        }
    }

    #[test]
    fn independent_f64_differential_oracle_stereo_and_mono() {
        for &sr in &[44_100.0_f32, 48_000.0, 96_000.0] {
            let ramp_ms = 5.0_f32;
            let mut dut = OutputStage::new(sr, OutputTargets::default()).with_ramp_ms(ramp_ms);
            let mut oracle = OracleOutputStageF64::new(
                f64::from(sr),
                f64::from(ramp_ms),
                OutputTargets::default(),
            );

            let schedule: &[(usize, OutputTargets)] = &[
                (64, OutputTargets::default()),
                (
                    129,
                    OutputTargets {
                        bypass: true,
                        ..OutputTargets::default()
                    },
                ),
                (
                    400,
                    OutputTargets {
                        bypass: true,
                        mono: true,
                        ..OutputTargets::default()
                    },
                ),
                (
                    257,
                    OutputTargets {
                        bypass: false,
                        delta: true,
                        invert: true,
                        gain: 0.75,
                        mono: true,
                    },
                ),
                (
                    19,
                    OutputTargets {
                        bypass: false,
                        delta: false,
                        invert: true,
                        gain: 1.4,
                        mono: false,
                    },
                ),
                (
                    73,
                    OutputTargets {
                        bypass: true,
                        delta: true,
                        invert: true,
                        gain: 0.3,
                        mono: false,
                    },
                ),
                (384, OutputTargets::default()),
                (
                    512,
                    OutputTargets {
                        bypass: true,
                        delta: true,
                        invert: true,
                        gain: 0.3,
                        mono: false,
                    },
                ),
            ];

            let mut seed = 100_u64;
            for &(len, targets) in schedule {
                let dry_l = noise(len, seed);
                let dry_r = noise(len, seed + 1);
                let mut wet_l = noise(len, seed + 2);
                let mut wet_r = noise(len, seed + 3);
                seed += 4;

                let mut oracle_wl: Vec<f64> = wet_l.iter().map(|&x| f64::from(x)).collect();
                let mut oracle_wr: Vec<f64> = wet_r.iter().map(|&x| f64::from(x)).collect();

                let dut_peaks =
                    dut.process_stereo(targets, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);
                let ora_peaks =
                    oracle.process_stereo(targets, &dry_l, &dry_r, &mut oracle_wl, &mut oracle_wr);

                for i in 0..len {
                    let err_l = (f64::from(wet_l[i]) - oracle_wl[i]).abs();
                    let err_r = (f64::from(wet_r[i]) - oracle_wr[i]).abs();
                    assert!(
                        err_l < 5e-5 && err_r < 5e-5,
                        "sr={sr} len={len} i={i}: err_l={err_l}, err_r={err_r}"
                    );
                }
                assert!((f64::from(dut_peaks[0]) - ora_peaks[0]).abs() < 5e-5);
                assert!((f64::from(dut_peaks[1]) - ora_peaks[1]).abs() < 5e-5);
            }

            // Mono differential oracle
            let mut dut_m = OutputStage::new(sr, OutputTargets::default()).with_ramp_ms(ramp_ms);
            let mut ora_m = OracleOutputStageF64::new(
                f64::from(sr),
                f64::from(ramp_ms),
                OutputTargets::default(),
            );
            for &(len, targets) in schedule {
                let dry = noise(len, seed);
                let mut wet = noise(len, seed + 1);
                seed += 2;
                let mut ora_w: Vec<f64> = wet.iter().map(|&x| f64::from(x)).collect();

                let dut_p = dut_m.process_mono(targets, &dry, &mut wet);
                let ora_p = ora_m.process_mono(targets, &dry, &mut ora_w);

                for i in 0..len {
                    let err = (f64::from(wet[i]) - ora_w[i]).abs();
                    assert!(err < 5e-5, "mono sr={sr} len={len} i={i}: err={err}");
                }
                assert!((f64::from(dut_p) - ora_p).abs() < 5e-5);
            }
        }
    }

    #[test]
    fn block_size_partition_invariance() {
        let total = 600;
        let dry_l = noise(total, 501);
        let dry_r = noise(total, 502);
        let wet_l_src = noise(total, 503);
        let wet_r_src = noise(total, 504);

        let target = OutputTargets {
            bypass: false,
            delta: true,
            invert: true,
            gain: 0.65,
            mono: true,
        };

        let mut single_stage = OutputStage::new(48_000.0, OutputTargets::default());
        let mut s_wl = wet_l_src.clone();
        let mut s_wr = wet_r_src.clone();
        let _ = single_stage.process_stereo(target, [&dry_l, &dry_r], [&mut s_wl, &mut s_wr]);

        let mut chunked_stage = OutputStage::new(48_000.0, OutputTargets::default());
        let mut c_wl = wet_l_src;
        let mut c_wr = wet_r_src;
        let chunks = [1, 3, 7, 19, 61, 128, 381];
        let mut offset = 0;
        for &len in &chunks {
            let end = offset + len;
            let _ = chunked_stage.process_stereo(
                target,
                [&dry_l[offset..end], &dry_r[offset..end]],
                [&mut c_wl[offset..end], &mut c_wr[offset..end]],
            );
            offset = end;
        }
        assert_eq!(offset, total);

        for i in 0..total {
            assert_eq!(s_wl[i].to_bits(), c_wl[i].to_bits(), "L mismatch at {i}");
            assert_eq!(s_wr[i].to_bits(), c_wr[i].to_bits(), "R mismatch at {i}");
        }
    }

    #[test]
    fn reset_snaps_immediately_and_non_finite_params_are_safe() {
        let mut stage = OutputStage::new(f32::NAN, OutputTargets::default()).with_ramp_ms(-5.0);
        assert!(stage.ramp_samples() >= 1);

        stage.set_sample_rate(0.0);
        assert!(stage.ramp_samples() >= 1);
        stage.set_sample_rate(f32::INFINITY);
        assert!(stage.ramp_samples() >= 1);

        let bad_gain = OutputTargets {
            gain: f32::NAN,
            ..OutputTargets::default()
        };
        stage.reset(bad_gain);
        assert!(!stage.is_smoothing());

        let dry_l = [0.2_f32, 0.3];
        let dry_r = [0.1_f32, 0.2];
        let mut wet_l = [0.5_f32, -0.5];
        let mut wet_r = [-0.25_f32, 0.75];

        // NaN gain falls back to 1.0 -> finite output and exact neutral wet.
        let peaks = stage.process_stereo(bad_gain, [&dry_l, &dry_r], [&mut wet_l, &mut wet_r]);
        assert!(peaks[0].is_finite() && peaks[1].is_finite());
        assert_eq!(wet_l[0].to_bits(), 0.5_f32.to_bits());
        assert_eq!(wet_r[1].to_bits(), 0.75_f32.to_bits());

        // Empty slices -> [0.0, 0.0], no panic.
        let mut empty_l: [f32; 0] = [];
        let mut empty_r: [f32; 0] = [];
        assert_eq!(
            stage.process_stereo(
                OutputTargets::default(),
                [&[], &[]],
                [&mut empty_l, &mut empty_r]
            ),
            [0.0, 0.0]
        );
        assert_eq!(
            stage.process_mono(OutputTargets::default(), &[], &mut empty_l),
            0.0
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lengths differ")]
    fn debug_asserts_on_mismatched_stereo_lengths() {
        let mut stage = OutputStage::new(48_000.0, OutputTargets::default());
        let dry_l = [0.2_f32, 0.3, 0.4];
        let dry_r = [0.1_f32, 0.2];
        let mut wet_l = [0.5_f32, -0.5, 0.25];
        let mut wet_r = [-0.25_f32, 0.75, 0.1];
        let _ = stage.process_stereo(
            OutputTargets::default(),
            [&dry_l, &dry_r],
            [&mut wet_l, &mut wet_r],
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lengths differ")]
    fn debug_asserts_on_mismatched_mono_lengths() {
        let mut stage = OutputStage::new(48_000.0, OutputTargets::default());
        let dry = [0.2_f32, 0.3, 0.4];
        let mut wet = [0.5_f32, -0.5];
        let _ = stage.process_mono(OutputTargets::default(), &dry, &mut wet);
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn release_truncates_mismatched_lengths_without_panicking() {
        let mut stage = OutputStage::new(48_000.0, OutputTargets::default());
        let dry_l = [0.2_f32, 0.3, 0.4];
        let dry_r = [0.1_f32, 0.2];
        let mut wet_l = [0.5_f32, -0.5, 0.25];
        let mut wet_r = [-0.25_f32, 0.75, 0.1];
        let peaks = stage.process_stereo(
            OutputTargets::default(),
            [&dry_l, &dry_r],
            [&mut wet_l, &mut wet_r],
        );
        assert_eq!(peaks, [0.5, 0.75]);
    }
}
