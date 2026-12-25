//! Parameter smoothers: one-pole exponentials ([`OnePole`], [`OnePoleBank`])
//! and exact sample-counted ramps ([`LinearRamp`], [`LogRamp`]).

use crate::Float;

/// A value gliding toward its target: `y += (x - y)·c` per sample, `c` from
/// [`crate::time::coeff`]. The coefficient is passed per step so one
/// smoother can follow a time constant the caller changes on the fly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OnePole<T> {
    pub value: T,
}

impl<T: Float> OnePole<T> {
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self { value }
    }

    /// Steps once toward `target` and returns the new value.
    #[inline]
    pub fn step(&mut self, target: T, coeff: T) -> T {
        self.value += (target - self.value) * coeff;
        self.value
    }
}

/// `LANES` independent [`OnePole`]s stored lane by lane. Each lane
/// computes exactly what [`OnePole::step`] does, bit for bit, on every tier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnePoleBank<T, const LANES: usize> {
    pub value: [T; LANES],
}

impl<T: Float, const LANES: usize> Default for OnePoleBank<T, LANES> {
    fn default() -> Self {
        Self::new([T::ZERO; LANES])
    }
}

impl<T: Float, const LANES: usize> OnePoleBank<T, LANES> {
    #[must_use]
    pub const fn new(value: [T; LANES]) -> Self {
        Self { value }
    }

    /// Steps every lane once toward its target.
    #[inline(always)]
    pub fn step(&mut self, target: [T; LANES], coeff: [T; LANES]) -> [T; LANES] {
        for l in 0..LANES {
            self.value[l] += (target[l] - self.value[l]) * coeff[l];
        }
        self.value
    }

    /// Replaces each sample of `channels[lane]`, read as a target, with
    /// `lane`'s smoothed value, over the shortest channel.
    pub fn process_block_planar(&mut self, channels: &mut [&mut [T]; LANES], coeff: [T; LANES]) {
        moose_simd::vectorize(Planar(self, channels, coeff));
    }
}

struct Planar<'a, 'c, T, const LANES: usize>(
    &'a mut OnePoleBank<T, LANES>,
    &'a mut [&'c mut [T]; LANES],
    [T; LANES],
);

impl<T: Float, const LANES: usize> moose_simd::Vectorize for Planar<'_, '_, T, LANES> {
    type Output = ();
    #[inline(always)]
    fn run(self) {
        let Self(bank, channels, coeff) = self;
        for i in 0..crate::frames(&channels[..]) {
            let y = bank.step(core::array::from_fn(|l| channels[l][i]), coeff);
            for l in 0..LANES {
                channels[l][i] = y[l];
            }
        }
    }
}

/// Exact sample-counted linear parameter ramp.
///
/// Advances by `(target - value) / steps` per sample and lands bit-identically
/// on `target` when `remaining` reaches zero.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinearRamp<T> {
    value: T,
    target: T,
    step: T,
    remaining: u32,
}

impl<T: Float> Default for LinearRamp<T> {
    fn default() -> Self {
        Self::new(T::ZERO)
    }
}

impl<T: Float> LinearRamp<T> {
    /// Creates a settled ramp at `value`.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value,
            target: value,
            step: T::ZERO,
            remaining: 0,
        }
    }

    /// Immediately jumps to `value`, ending any active ramp.
    #[inline]
    pub fn snap(&mut self, value: T) {
        self.value = value;
        self.target = value;
        self.step = T::ZERO;
        self.remaining = 0;
    }

    /// Starts a new ramp toward `target` over `steps.max(1)` samples whenever
    /// `target` differs from the current target.
    #[inline]
    #[allow(
        clippy::float_cmp,
        reason = "exact change detection: any target move restarts the ramp"
    )]
    pub fn set_target(&mut self, target: T, steps: u32) {
        if target != self.target {
            let steps = steps.max(1);
            self.target = target;
            self.remaining = steps;
            self.step = (target - self.value) / T::from_f64(f64::from(steps));
        }
    }

    /// Advances the ramp by one sample and returns the new value.
    #[inline]
    pub fn step(&mut self) -> T {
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

    /// Retargets if `target` moved, then advances one sample.
    #[inline]
    pub fn step_toward(&mut self, target: T, steps: u32) -> T {
        self.set_target(target, steps);
        self.step()
    }

    /// Fills `out` with the next `out.len()` ramp samples.
    #[inline]
    pub fn process_block(&mut self, out: &mut [T]) {
        if self.remaining == 0 {
            out.fill(self.value);
            return;
        }
        for slot in out {
            *slot = self.step();
        }
    }

    /// Current smoothed value.
    #[inline]
    #[must_use]
    pub const fn value(&self) -> T {
        self.value
    }

    /// Current target value.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> T {
        self.target
    }

    /// Remaining ramp samples (0 when settled).
    #[inline]
    #[must_use]
    pub const fn remaining(&self) -> u32 {
        self.remaining
    }

    /// Returns `true` while the ramp has not yet reached [`Self::target`].
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.remaining > 0
    }
}

/// Exact sample-counted geometric (logarithmic) parameter ramp for strictly
/// positive quantities such as frequencies and decay times.
///
/// Multiplies by `(target / value)^(1 / steps)` per sample (computed in `f64`)
/// and lands bit-identically on `target` when `remaining` reaches zero.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogRamp<T> {
    value: T,
    target: T,
    ratio: T,
    remaining: u32,
}

impl<T: Float> Default for LogRamp<T> {
    fn default() -> Self {
        Self::new(T::ONE)
    }
}

impl<T: Float> LogRamp<T> {
    /// Creates a settled geometric ramp at `value` (should be `> 0`).
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value,
            target: value,
            ratio: T::ONE,
            remaining: 0,
        }
    }

    /// Immediately jumps to `value`, ending any active ramp.
    #[inline]
    pub fn snap(&mut self, value: T) {
        self.value = value;
        self.target = value;
        self.ratio = T::ONE;
        self.remaining = 0;
    }

    /// Starts a new geometric ramp toward `target` over `steps.max(1)` samples.
    #[inline]
    #[allow(
        clippy::float_cmp,
        reason = "exact change detection: any target move restarts the ramp"
    )]
    pub fn set_target(&mut self, target: T, steps: u32) {
        if target != self.target {
            let steps = steps.max(1);
            self.target = target;
            self.remaining = steps;
            self.ratio = (target / self.value).powf(T::ONE / T::from_f64(f64::from(steps)));
        }
    }

    /// Advances the ramp by one sample and returns the new value.
    #[inline]
    pub fn step(&mut self) -> T {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.value = if self.remaining == 0 {
                self.target
            } else {
                self.value * self.ratio
            };
        }
        self.value
    }

    /// Retargets if `target` moved, then advances one sample.
    #[inline]
    pub fn step_toward(&mut self, target: T, steps: u32) -> T {
        self.set_target(target, steps);
        self.step()
    }

    /// Fills `out` with the next `out.len()` ramp samples.
    #[inline]
    pub fn process_block(&mut self, out: &mut [T]) {
        if self.remaining == 0 {
            out.fill(self.value);
            return;
        }
        for slot in out {
            *slot = self.step();
        }
    }

    /// Current smoothed value.
    #[inline]
    #[must_use]
    pub const fn value(&self) -> T {
        self.value
    }

    /// Current target value.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> T {
        self.target
    }

    /// Remaining ramp samples (0 when settled).
    #[inline]
    #[must_use]
    pub const fn remaining(&self) -> u32 {
        self.remaining
    }

    /// Returns `true` while the ramp has not yet reached [`Self::target`].
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.remaining > 0
    }
}

impl LogRamp<f32> {
    /// Retargets with `f64` ratio computation narrowed back to `f32`, preserving
    /// full precision for long ramps at high sample rates.
    #[inline]
    #[allow(
        clippy::float_cmp,
        clippy::cast_possible_truncation,
        reason = "exact target change detection; f64 step narrows cleanly to f32"
    )]
    pub fn set_target_f64_ratio(&mut self, target: f32, steps: u32) {
        if target != self.target {
            let steps = steps.max(1);
            self.target = target;
            self.remaining = steps;
            self.ratio =
                (f64::from(target) / f64::from(self.value)).powf(1.0 / f64::from(steps)) as f32;
        }
    }

    /// Retargets via [`Self::set_target_f64_ratio`] and advances one sample.
    #[inline]
    pub fn step_toward_f64_ratio(&mut self, target: f32, steps: u32) -> f32 {
        self.set_target_f64_ratio(target, steps);
        self.step()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{LENGTHS, noise};
    use crate::time::coeff_secs;
    use moose_simd::{Tier, with_tier};

    #[test]
    fn bank_matches_scalar_smoothers_bit_for_bit() {
        let coeff = [0.001_f32, 0.01, 0.1, 0.9];
        for tier in Tier::available() {
            with_tier(tier, || {
                for n in LENGTHS {
                    let mut chans: [Vec<f32>; 4] = core::array::from_fn(|l| noise(n, l as u64));
                    let want: Vec<Vec<u32>> = chans
                        .iter()
                        .zip(coeff)
                        .map(|(c, k)| {
                            let mut s = OnePole::new(0.25);
                            c.iter().map(|&x| s.step(x, k).to_bits()).collect()
                        })
                        .collect();
                    let mut bank = OnePoleBank::new([0.25; 4]);
                    let [a, b, c, d] = &mut chans;
                    bank.process_block_planar(&mut [a, b, c, d], coeff);
                    let got: Vec<Vec<u32>> = chans
                        .iter()
                        .map(|c| c.iter().map(|v| v.to_bits()).collect())
                        .collect();
                    assert_eq!(got, want, "{tier:?} n={n}");
                }
            });
        }
    }

    #[test]
    fn converges_on_the_target_and_never_overshoots() {
        let c = coeff_secs(0.005_f32, 48_000.0);
        let mut s = OnePole::new(0.0_f32);
        let mut last = 0.0;
        for _ in 0..48_000 / 10 {
            let y = s.step(1.0, c);
            assert!(y >= last && y <= 1.0);
            last = y;
        }
        // In f32 the step stalls once `(1 - y)·c` is under half an ulp of 1:
        // a one-pole lands near its target, never on it.
        assert!((1.0 - last) < 1e-4, "{last}");
    }

    #[test]
    fn a_unit_coefficient_jumps() {
        let mut s = OnePole::new(0.25_f64);
        assert!((s.step(-3.0, 1.0) + 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn linear_and_log_ramps_land_exactly_on_target() {
        let mut lin = LinearRamp::new(0.0_f32);
        lin.set_target(1.0, 10);
        let mut buf = [0.0_f32; 12];
        lin.process_block(&mut buf);
        assert!((buf[0] - 0.1).abs() < 1e-6);
        assert_eq!(buf[9].to_bits(), 1.0_f32.to_bits());
        assert_eq!(buf[11].to_bits(), 1.0_f32.to_bits());
        assert!(!lin.is_active());

        let mut log = LogRamp::new(100.0_f32);
        let mut mid = 0.0;
        for i in 0..10 {
            let v = log.step_toward_f64_ratio(400.0, 10);
            if i == 4 {
                mid = v;
            }
        }
        assert!((mid - 200.0).abs() < 1e-3, "geometric midpoint: {mid}");
        assert_eq!(log.value().to_bits(), 400.0_f32.to_bits());
        assert!(!log.is_active());
    }
}
