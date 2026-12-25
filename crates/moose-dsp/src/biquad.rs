//! Second-order sections: coefficients, the transposed direct form II
//! filter, the Audio EQ Cookbook designs and BS.1770 K-weighting.

use crate::Float;

/// Normalized biquad coefficients (`a0 = 1`):
/// `H(z) = (b0 + b1 z⁻¹ + b2 z⁻²) / (1 + a1 z⁻¹ + a2 z⁻²)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coeffs<T> {
    pub b0: T,
    pub b1: T,
    pub b2: T,
    pub a1: T,
    pub a2: T,
}

impl<T: Float> Default for Coeffs<T> {
    /// The identity section.
    fn default() -> Self {
        Self {
            b0: T::ONE,
            b1: T::ZERO,
            b2: T::ZERO,
            a1: T::ZERO,
            a2: T::ZERO,
        }
    }
}

impl<T: Float> Coeffs<T> {
    /// Divides `[b0, b1, b2, a0, a1, a2]` through by `a0`, which must not be 0.
    #[must_use]
    pub fn normalize([b0, b1, b2, a0, a1, a2]: [T; 6]) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// `[b0, b1, b2, a1, a2]`.
    #[must_use]
    pub const fn to_array(self) -> [T; 5] {
        [self.b0, self.b1, self.b2, self.a1, self.a2]
    }
}

impl Coeffs<f64> {
    /// Rounds each coefficient to `f32` (design in `f64`, run in `f32`).
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub const fn to_f32(self) -> Coeffs<f32> {
        Coeffs {
            b0: self.b0 as f32,
            b1: self.b1 as f32,
            b2: self.b2 as f32,
            a1: self.a1 as f32,
            a2: self.a2 as f32,
        }
    }

    /// Linear gain at the normalized angular frequency `w = 2π·hz/rate`.
    #[must_use]
    pub fn magnitude(self, w: f64) -> f64 {
        let (s1, c1) = w.sin_cos();
        let (s2, c2) = (2.0 * w).sin_cos();
        let num = (self.b0 + self.b1 * c1 + self.b2 * c2).hypot(self.b1 * s1 + self.b2 * s2);
        let den = (1.0 + self.a1 * c1 + self.a2 * c2).hypot(self.a1 * s1 + self.a2 * s2);
        num / den
    }

    /// Complex frequency response `(re, im)` at normalized angular frequency
    /// `w = 2π·hz/rate`.
    #[must_use]
    pub fn response(self, w: f64) -> (f64, f64) {
        let (c1, s1) = (w.cos(), -w.sin());
        let (c2, s2) = ((2.0 * w).cos(), -(2.0 * w).sin());
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = self.b1 * s1 + self.b2 * s2;
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = self.a1 * s1 + self.a2 * s2;
        let den = dr * dr + di * di;
        ((nr * dr + ni * di) / den, (ni * dr - nr * di) / den)
    }
}

impl From<Coeffs<f32>> for Coeffs<f64> {
    fn from(c: Coeffs<f32>) -> Self {
        Self {
            b0: c.b0.into(),
            b1: c.b1.into(),
            b2: c.b2.into(),
            a1: c.a1.into(),
            a2: c.a2.into(),
        }
    }
}

/// Which side of its corner a shelf moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Low,
    High,
}

/// The Audio EQ Cookbook (R. Bristow-Johnson) designs.
///
/// Each takes `cos = cos(w)` and `alpha` for the section's corner
/// `w = 2π·hz/rate`, so the caller keeps its own clamping and its own form
/// of `alpha` (`sin(w)/(2Q)`, the shelf-slope form, ...); `a` is
/// `10^(dB/40)`.
#[allow(clippy::manual_midpoint)] // `(1 ± cos)/2` as the cookbook (and every caller) writes it.
pub mod cookbook {
    use super::{Coeffs, Side};

    /// The second-order low-pass.
    #[must_use]
    pub fn low_pass(cos: f64, alpha: f64) -> Coeffs<f64> {
        Coeffs::normalize([
            (1.0 - cos) / 2.0,
            1.0 - cos,
            (1.0 - cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        ])
    }

    /// The second-order high-pass.
    #[must_use]
    pub fn high_pass(cos: f64, alpha: f64) -> Coeffs<f64> {
        Coeffs::normalize([
            (1.0 + cos) / 2.0,
            -(1.0 + cos),
            (1.0 + cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        ])
    }

    /// The peaking (bell) section.
    #[must_use]
    pub fn bell(cos: f64, alpha: f64, a: f64) -> Coeffs<f64> {
        Coeffs::normalize([
            1.0 + alpha * a,
            -2.0 * cos,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos,
            1.0 - alpha / a,
        ])
    }

    /// A shelf on `side`; the high shelf is the low one with `cos` negated
    /// and `b1`, `a1` flipped.
    #[must_use]
    pub fn shelf(cos: f64, alpha: f64, a: f64, side: Side) -> Coeffs<f64> {
        let (c, sign) = match side {
            Side::Low => (cos, 1.0),
            Side::High => (-cos, -1.0),
        };
        let root = 2.0 * a.sqrt() * alpha;
        let (p, m) = (a + 1.0, a - 1.0);
        Coeffs::normalize([
            a * (p - m * c + root),
            sign * 2.0 * a * (m - p * c),
            a * (p - m * c - root),
            p + m * c + root,
            sign * -2.0 * (m + p * c),
            p + m * c - root,
        ])
    }
}

/// ITU-R BS.1770 K-weighting at `rate` Hz: the head shelf, then the RLB
/// high-pass. The standard's 48 kHz tables are this pre-warped derivation
/// (Brecht De Man's prototype form) evaluated at 48 kHz.
#[must_use]
pub fn k_weighting(rate: f64) -> [Coeffs<f64>; 2] {
    use core::f64::consts::PI;
    let (f0, gain_db, q) = (
        1_681.974_450_955_533,
        3.999_843_853_973_347,
        0.707_175_236_955_419_6,
    );
    let k = (PI * f0 / rate).tan();
    let vh = 10f64.powf(gain_db / 20.0);
    let vb = vh.powf(0.499_666_774_154_541_6);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Coeffs {
        b0: (vh + vb * k / q + k * k) / a0,
        b1: 2.0 * (k * k - vh) / a0,
        b2: (vh - vb * k / q + k * k) / a0,
        a1: 2.0 * (k * k - 1.0) / a0,
        a2: (1.0 - k / q + k * k) / a0,
    };
    let (f0, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
    let k = (PI * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let high_pass = Coeffs {
        b0: 1.0,
        b1: -2.0,
        b2: 1.0,
        a1: 2.0 * (k * k - 1.0) / a0,
        a2: (1.0 - k / q + k * k) / a0,
    };
    [shelf, high_pass]
}

/// A biquad in transposed direct form II. The default is the identity
/// section at rest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Biquad<T> {
    pub coeffs: Coeffs<T>,
    pub z1: T,
    pub z2: T,
}

impl<T: Float> Default for Biquad<T> {
    fn default() -> Self {
        Self::new(Coeffs::default())
    }
}

impl<T: Float> Biquad<T> {
    #[must_use]
    pub fn new(coeffs: Coeffs<T>) -> Self {
        Self {
            coeffs,
            z1: T::ZERO,
            z2: T::ZERO,
        }
    }

    /// Filters one sample.
    #[inline]
    pub fn process(&mut self, x: T) -> T {
        let Coeffs { b0, b1, b2, a1, a2 } = self.coeffs;
        let y = b0 * x + self.z1;
        self.z1 = b1 * x - a1 * y + self.z2;
        self.z2 = b2 * x - a2 * y;
        y
    }

    /// Zeroes state words that have decayed below `floor`.
    pub fn flush(&mut self, floor: T) {
        crate::flush(&mut self.z1, floor);
        crate::flush(&mut self.z2, floor);
    }

    pub fn reset(&mut self) {
        self.z1 = T::ZERO;
        self.z2 = T::ZERO;
    }
}

/// `LANES` independent [`Biquad`]s with coefficients and state stored lane
/// by lane (structure of arrays), stepped together. Each lane computes
/// exactly what [`Biquad::process`] does, bit for bit, on every tier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadBank<T, const LANES: usize> {
    pub b0: [T; LANES],
    pub b1: [T; LANES],
    pub b2: [T; LANES],
    pub a1: [T; LANES],
    pub a2: [T; LANES],
    pub z1: [T; LANES],
    pub z2: [T; LANES],
}

impl<T: Float, const LANES: usize> Default for BiquadBank<T, LANES> {
    /// Identity sections at rest.
    fn default() -> Self {
        Self::new([Coeffs::default(); LANES])
    }
}

impl<T: Float, const LANES: usize> BiquadBank<T, LANES> {
    /// All-zero coefficients and state (`const` constructor for banks whose
    /// coefficients are populated in `prepare`/`set`).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            b0: [T::ZERO; LANES],
            b1: [T::ZERO; LANES],
            b2: [T::ZERO; LANES],
            a1: [T::ZERO; LANES],
            a2: [T::ZERO; LANES],
            z1: [T::ZERO; LANES],
            z2: [T::ZERO; LANES],
        }
    }

    /// One section per lane, at rest.
    #[must_use]
    pub fn new(coeffs: [Coeffs<T>; LANES]) -> Self {
        let mut bank = Self {
            b0: [T::ZERO; LANES],
            b1: [T::ZERO; LANES],
            b2: [T::ZERO; LANES],
            a1: [T::ZERO; LANES],
            a2: [T::ZERO; LANES],
            z1: [T::ZERO; LANES],
            z2: [T::ZERO; LANES],
        };
        for (lane, c) in coeffs.into_iter().enumerate() {
            bank.set(lane, c);
        }
        bank
    }

    /// Replaces `lane`'s coefficients, keeping its state.
    ///
    /// # Panics
    /// If `lane >= LANES`.
    pub fn set(&mut self, lane: usize, c: Coeffs<T>) {
        self.b0[lane] = c.b0;
        self.b1[lane] = c.b1;
        self.b2[lane] = c.b2;
        self.a1[lane] = c.a1;
        self.a2[lane] = c.a2;
    }

    /// Filters one sample per lane.
    #[inline(always)]
    pub fn tick(&mut self, x: [T; LANES]) -> [T; LANES] {
        let mut y = [T::ZERO; LANES];
        for l in 0..LANES {
            y[l] = self.b0[l] * x[l] + self.z1[l];
            self.z1[l] = self.b1[l] * x[l] - self.a1[l] * y[l] + self.z2[l];
            self.z2[l] = self.b2[l] * x[l] - self.a2[l] * y[l];
        }
        y
    }

    /// Feeds `x` to every lane and returns the lanes' sum, running the lane
    /// loop under [`moose_simd::vectorize`] so wide parallel banks (e.g. 24-mode
    /// resonators) vectorize at the CPU's tier without unsafe intrinsics.
    #[inline]
    pub fn tick_summed(&mut self, x: T) -> T {
        moose_simd::vectorize(TickSummed(self, x))
    }

    /// Feeds `input` to every lane and writes the lanes' sum, in lane order,
    /// to `output` (a parallel filter bank: resonators, a graphic EQ's
    /// bands). Covers the shorter of the two slices.
    pub fn process_block_summed(&mut self, input: &[T], output: &mut [T]) {
        moose_simd::vectorize(Summed(self, input, output));
    }

    /// Filters `channels[lane]` in place through `lane`'s section, over the
    /// shortest channel.
    pub fn process_block_planar(&mut self, channels: &mut [&mut [T]; LANES]) {
        moose_simd::vectorize(Planar(self, channels));
    }

    /// Zeroes state words that have decayed below `floor`.
    pub fn flush(&mut self, floor: T) {
        for z in self.z1.iter_mut().chain(&mut self.z2) {
            crate::flush(z, floor);
        }
    }

    pub fn reset(&mut self) {
        self.z1 = [T::ZERO; LANES];
        self.z2 = [T::ZERO; LANES];
    }
}

struct TickSummed<'a, T, const LANES: usize>(&'a mut BiquadBank<T, LANES>, T);

impl<T: Float, const LANES: usize> moose_simd::Vectorize for TickSummed<'_, T, LANES> {
    type Output = T;
    #[inline(always)]
    fn run(self) -> T {
        let Self(bank, x) = self;
        let y = bank.tick([x; LANES]);
        let mut sum = T::ZERO;
        for v in y {
            sum += v;
        }
        sum
    }
}

struct Summed<'a, T, const LANES: usize>(&'a mut BiquadBank<T, LANES>, &'a [T], &'a mut [T]);

impl<T: Float, const LANES: usize> moose_simd::Vectorize for Summed<'_, T, LANES> {
    type Output = ();
    #[inline(always)]
    fn run(self) {
        let Self(bank, input, output) = self;
        for (&x, o) in input.iter().zip(output) {
            let y = bank.tick([x; LANES]);
            let mut sum = T::ZERO;
            for v in y {
                sum += v;
            }
            *o = sum;
        }
    }
}

struct Planar<'a, 'c, T, const LANES: usize>(
    &'a mut BiquadBank<T, LANES>,
    &'a mut [&'c mut [T]; LANES],
);

impl<T: Float, const LANES: usize> moose_simd::Vectorize for Planar<'_, '_, T, LANES> {
    type Output = ();
    #[inline(always)]
    fn run(self) {
        let Self(bank, channels) = self;
        for i in 0..crate::frames(&channels[..]) {
            let y = bank.tick(core::array::from_fn(|l| channels[l][i]));
            for l in 0..LANES {
                channels[l][i] = y[l];
            }
        }
    }
}

/// Fourth-order Linkwitz-Riley (LR4) low-pass or high-pass filter: two
/// cascaded second-order Butterworth sections (`Q = 1 / sqrt(2)`).
///
/// The low-pass and high-pass outputs at the same corner frequency `fc` share
/// phase, so their sum is an all-pass with flat magnitude across all
/// frequencies (Linkwitz 1976, JAES 24).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lr4<T> {
    sections: [Biquad<T>; 2],
}

impl<T: Float> Default for Lr4<T> {
    fn default() -> Self {
        Self {
            sections: [Biquad::default(), Biquad::default()],
        }
    }
}

impl<T: Float> Lr4<T> {
    /// Creates an LR4 section from a single Butterworth biquad's coefficients.
    #[must_use]
    pub fn from_butterworth(coeffs: Coeffs<T>) -> Self {
        Self {
            sections: [Biquad::new(coeffs), Biquad::new(coeffs)],
        }
    }

    /// Creates a 4th-order Linkwitz-Riley low-pass at `fc` Hz for `sample_rate` Hz.
    #[must_use]
    pub fn low_pass(fc: f64, sample_rate: f64) -> Self {
        let c = butterworth_coeffs(fc, sample_rate, false);
        Self::from_butterworth(coeffs_as::<T>(c))
    }

    /// Creates a 4th-order Linkwitz-Riley high-pass at `fc` Hz for `sample_rate` Hz.
    #[must_use]
    pub fn high_pass(fc: f64, sample_rate: f64) -> Self {
        let c = butterworth_coeffs(fc, sample_rate, true);
        Self::from_butterworth(coeffs_as::<T>(c))
    }

    /// Retunes to a low-pass at `fc` Hz while preserving filter state.
    pub fn set_low_pass(&mut self, fc: f64, sample_rate: f64) {
        let c = coeffs_as::<T>(butterworth_coeffs(fc, sample_rate, false));
        self.sections[0].coeffs = c;
        self.sections[1].coeffs = c;
    }

    /// Retunes to a high-pass at `fc` Hz while preserving filter state.
    pub fn set_high_pass(&mut self, fc: f64, sample_rate: f64) {
        let c = coeffs_as::<T>(butterworth_coeffs(fc, sample_rate, true));
        self.sections[0].coeffs = c;
        self.sections[1].coeffs = c;
    }

    /// Filters one sample through both cascaded sections.
    #[inline]
    pub fn process(&mut self, x: T) -> T {
        let y = self.sections[0].process(x);
        self.sections[1].process(y)
    }

    /// Filters one sample and flushes subnormal state below `floor` after each
    /// section.
    #[inline]
    pub fn process_flushed(&mut self, x: T, floor: T) -> T {
        let y = self.sections[0].process(x);
        self.sections[0].flush(floor);
        let z = self.sections[1].process(y);
        self.sections[1].flush(floor);
        z
    }

    /// Zeroes state words below `floor`.
    pub fn flush(&mut self, floor: T) {
        self.sections[0].flush(floor);
        self.sections[1].flush(floor);
    }

    /// Resets both cascaded sections to rest.
    pub fn reset(&mut self) {
        self.sections[0].reset();
        self.sections[1].reset();
    }

    /// Accesses the two underlying [`Biquad`] sections.
    #[must_use]
    pub const fn sections(&self) -> &[Biquad<T>; 2] {
        &self.sections
    }
}

impl Lr4<f64> {
    /// Complex frequency response `(re, im)` at `f` Hz for `sample_rate` Hz.
    #[must_use]
    pub fn response(&self, f: f64, sample_rate: f64) -> (f64, f64) {
        let (r, i) = self.sections[0]
            .coeffs
            .response(core::f64::consts::TAU * f / sample_rate);
        (r * r - i * i, 2.0 * r * i)
    }
}

/// Complementary 4th-order Linkwitz-Riley crossover pair (`low`, `high`)
/// sharing one crossover frequency `fc`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lr4Pair<T> {
    pub low: Lr4<T>,
    pub high: Lr4<T>,
}

impl<T: Float> Default for Lr4Pair<T> {
    fn default() -> Self {
        Self {
            low: Lr4::default(),
            high: Lr4::default(),
        }
    }
}

impl<T: Float> Lr4Pair<T> {
    /// Creates a complementary LR4 crossover at `fc` Hz for `sample_rate` Hz.
    #[must_use]
    pub fn new(fc: f64, sample_rate: f64) -> Self {
        Self {
            low: Lr4::low_pass(fc, sample_rate),
            high: Lr4::high_pass(fc, sample_rate),
        }
    }

    /// Retunes both bands to `fc` Hz while preserving filter state.
    pub fn set_freq(&mut self, fc: f64, sample_rate: f64) {
        self.low.set_low_pass(fc, sample_rate);
        self.high.set_high_pass(fc, sample_rate);
    }

    /// Splits one sample into `(low, high)` whose sum is all-pass flat.
    #[inline]
    pub fn process(&mut self, x: T) -> (T, T) {
        (self.low.process(x), self.high.process(x))
    }

    /// Splits one sample into `(low, high)`, flushing subnormal state below `floor`.
    #[inline]
    pub fn process_flushed(&mut self, x: T, floor: T) -> (T, T) {
        (
            self.low.process_flushed(x, floor),
            self.high.process_flushed(x, floor),
        )
    }

    /// Zeroes state words below `floor`.
    pub fn flush(&mut self, floor: T) {
        self.low.flush(floor);
        self.high.flush(floor);
    }

    /// Resets both crossover bands to rest.
    pub fn reset(&mut self) {
        self.low.reset();
        self.high.reset();
    }
}

fn butterworth_coeffs(fc: f64, sample_rate: f64, high: bool) -> Coeffs<f64> {
    let (sin_w, cos_w) = (core::f64::consts::TAU * fc / sample_rate).sin_cos();
    let alpha = sin_w / (2.0 * core::f64::consts::FRAC_1_SQRT_2);
    if high {
        cookbook::high_pass(cos_w, alpha)
    } else {
        cookbook::low_pass(cos_w, alpha)
    }
}

fn coeffs_as<T: Float>(c: Coeffs<f64>) -> Coeffs<T> {
    Coeffs {
        b0: T::from_f64(c.b0),
        b1: T::from_f64(c.b1),
        b2: T::from_f64(c.b2),
        a1: T::from_f64(c.a1),
        a2: T::from_f64(c.a2),
    }
}

/// Offline zero-phase forward-backward filter (`filtfilt` without edge padding)
/// over `x` using `coeffs`. Allocates output buffers; call off the audio thread.
#[must_use]
pub fn zero_phase_filter(x: &[f64], coeffs: Coeffs<f64>) -> Vec<f64> {
    if x.is_empty() {
        return Vec::new();
    }
    let mut fwd = Vec::with_capacity(x.len());
    let mut f = Biquad::new(coeffs);
    for &v in x {
        fwd.push(f.process(v));
    }
    f.reset();
    let mut bwd = Vec::with_capacity(x.len());
    for &v in fwd.iter().rev() {
        bwd.push(f.process(v));
    }
    bwd.reverse();
    bwd
}

/// Offline zero-phase 2-pole Butterworth low-pass at normalized frequency
/// `fc_norm = fc / sample_rate` (clamped to `[1e-4, 0.49]`).
#[must_use]
pub fn zero_phase_butterworth_low_pass(x: &[f64], fc_norm: f64) -> Vec<f64> {
    let k = (core::f64::consts::PI * fc_norm.clamp(1.0e-4, 0.49)).tan();
    let norm = 1.0 / (1.0 + core::f64::consts::SQRT_2 * k + k * k);
    let b0 = k * k * norm;
    let coeffs = Coeffs {
        b0,
        b1: 2.0 * b0,
        b2: b0,
        a1: 2.0 * (k * k - 1.0) * norm,
        a2: (1.0 - core::f64::consts::SQRT_2 * k + k * k) * norm,
    };
    zero_phase_filter(x, coeffs)
}

/// Offline zero-phase 2-pole Butterworth high-pass at normalized frequency
/// `fc_norm = fc / sample_rate` (clamped to `[1e-4, 0.49]`).
#[must_use]
pub fn zero_phase_butterworth_high_pass(x: &[f64], fc_norm: f64) -> Vec<f64> {
    let k = (core::f64::consts::PI * fc_norm.clamp(1.0e-4, 0.49)).tan();
    let norm = 1.0 / (1.0 + core::f64::consts::SQRT_2 * k + k * k);
    let coeffs = Coeffs {
        b0: norm,
        b1: -2.0 * norm,
        b2: norm,
        a1: 2.0 * (k * k - 1.0) * norm,
        a2: (1.0 - core::f64::consts::SQRT_2 * k + k * k) * norm,
    };
    zero_phase_filter(x, coeffs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{LENGTHS, noise};
    use core::f64::consts::TAU;
    use moose_simd::{Tier, with_tier};

    fn bank_coeffs() -> [Coeffs<f32>; 4] {
        let design = |hz: f64, q: f64| {
            let w = TAU * hz / 48_000.0;
            cookbook::low_pass(w.cos(), w.sin() / (2.0 * q)).to_f32()
        };
        [
            design(200.0, 0.7),
            design(1_000.0, 2.0),
            design(5_000.0, 0.5),
            cookbook::bell(0.3, 0.2, 1.5).to_f32(),
        ]
    }

    /// Every lane is its scalar `Biquad`, bit for bit, at every tier, and
    /// the summed output is their lane-order sum.
    #[test]
    fn bank_matches_scalar_biquads_bit_for_bit() {
        let coeffs = bank_coeffs();
        for tier in Tier::available() {
            with_tier(tier, || {
                for n in LENGTHS {
                    let input = noise(n, 3);
                    let mut scalar = coeffs.map(Biquad::new);
                    let want: Vec<u32> = input
                        .iter()
                        .map(|&x| {
                            let mut sum = 0.0;
                            for f in &mut scalar {
                                sum += f.process(x);
                            }
                            f32::to_bits(sum)
                        })
                        .collect();
                    let mut bank = BiquadBank::new(coeffs);
                    let mut out = vec![0.0; n];
                    bank.process_block_summed(&input, &mut out);
                    let got: Vec<u32> = out.iter().map(|v| v.to_bits()).collect();
                    assert_eq!(got, want, "summed {tier:?} n={n}");

                    let mut scalar = coeffs.map(Biquad::new);
                    let mut chans: [Vec<f32>; 4] = core::array::from_fn(|l| noise(n, l as u64));
                    let want: Vec<Vec<u32>> = chans
                        .iter()
                        .zip(&mut scalar)
                        .map(|(c, f)| c.iter().map(|&x| f.process(x).to_bits()).collect())
                        .collect();
                    let mut bank = BiquadBank::new(coeffs);
                    let [a, b, c, d] = &mut chans;
                    bank.process_block_planar(&mut [a, b, c, d]);
                    let got: Vec<Vec<u32>> = chans
                        .iter()
                        .map(|c| c.iter().map(|v| v.to_bits()).collect())
                        .collect();
                    assert_eq!(got, want, "planar {tier:?} n={n}");
                }
            });
        }
    }

    fn impulse_response(c: Coeffs<f64>, n: usize) -> Vec<f64> {
        let mut f = Biquad::new(c);
        (0..n)
            .map(|i| f.process(if i == 0 { 1.0 } else { 0.0 }))
            .collect()
    }

    /// The impulse response of a TDF-II section is its difference equation's.
    #[test]
    fn impulse_response_follows_the_difference_equation() {
        let c = Coeffs::normalize([0.3, 0.2, 0.1, 1.0, -0.5, 0.25]);
        let h = impulse_response(c, 6);
        let mut expect = vec![0.0; 6];
        for n in 0..6 {
            let x = |k: usize| if n == k { 1.0 } else { 0.0 };
            let y = |k: usize| if n >= k { expect[n - k] } else { 0.0 };
            expect[n] = c.b0 * x(0) + c.b1 * x(1) + c.b2 * x(2) - c.a1 * y(1) - c.a2 * y(2);
        }
        for (a, b) in h.iter().zip(&expect) {
            assert!((a - b).abs() < 1e-15, "{h:?} vs {expect:?}");
        }
    }

    #[test]
    fn low_pass_passes_dc_and_settles_a_step_at_unity() {
        let w = TAU * 1_000.0 / 48_000.0;
        let c = cookbook::low_pass(w.cos(), w.sin() / (2.0 * core::f64::consts::FRAC_1_SQRT_2));
        assert!((c.magnitude(1e-9) - 1.0).abs() < 1e-9);
        assert!((c.magnitude(w) - core::f64::consts::FRAC_1_SQRT_2).abs() < 1e-9);
        let mut f = Biquad::new(c);
        let y = (0..4_800)
            .map(|_| f.process(1.0))
            .last()
            .unwrap_or_default();
        assert!((y - 1.0).abs() < 1e-9, "{y}");
    }

    #[test]
    fn high_pass_blocks_dc() {
        let w = TAU * 100.0 / 48_000.0;
        let c = cookbook::high_pass(w.cos(), w.sin() / 2.0);
        assert!(c.magnitude(1e-6) < 1e-8);
        assert!((c.magnitude(core::f64::consts::PI) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn bell_and_shelves_reach_their_gain() {
        let a = 10f64.powf(6.0 / 40.0);
        let gain = 10f64.powf(6.0 / 20.0);
        let w = TAU * 1_000.0 / 48_000.0;
        let alpha = w.sin() / 2.0;
        assert!((cookbook::bell(w.cos(), alpha, a).magnitude(w) - gain).abs() < 1e-9);
        let low = cookbook::shelf(w.cos(), alpha, a, Side::Low);
        let high = cookbook::shelf(w.cos(), alpha, a, Side::High);
        assert!((low.magnitude(1e-9) - gain).abs() < 1e-6);
        assert!((low.magnitude(core::f64::consts::PI) - 1.0).abs() < 1e-6);
        assert!((high.magnitude(core::f64::consts::PI) - gain).abs() < 1e-6);
        assert!((high.magnitude(1e-9) - 1.0).abs() < 1e-6);
    }

    /// ITU-R BS.1770-4 Tables 1 and 2 at 48 kHz.
    #[test]
    fn k_weighting_matches_the_standard_at_48k() {
        let [shelf, hp] = k_weighting(48_000.0);
        let table = [
            [
                1.535_124_859_586_97,
                -2.691_696_189_406_38,
                1.198_392_810_852_85,
            ],
            [-1.690_659_293_182_41, 0.732_480_774_215_85, 0.0],
        ];
        for (got, want) in [shelf.b0, shelf.b1, shelf.b2].iter().zip(table[0]) {
            assert!((got - want).abs() < 1e-12, "{got} vs {want}");
        }
        assert!((shelf.a1 - table[1][0]).abs() < 1e-12);
        assert!((shelf.a2 - table[1][1]).abs() < 1e-12);
        assert!((hp.a1 + 1.990_047_454_833_98).abs() < 1e-12);
        assert!((hp.a2 - 0.990_072_250_366_21).abs() < 1e-12);
    }

    #[test]
    fn flush_zeroes_only_subnormal_state() {
        let mut f = Biquad::new(Coeffs::<f32>::default());
        f.z1 = 1e-25;
        f.z2 = 1e-3;
        f.flush(1e-20);
        assert!(f.z1 == 0.0 && (f.z2 - 1e-3).abs() < f32::EPSILON);
    }

    #[test]
    fn lr4_pair_sums_to_flat_allpass() {
        let fs = 48_000.0;
        let pair = Lr4Pair::<f64>::new(180.0, fs);
        for f in [20.0, 90.0, 180.0, 360.0, 2_000.0, 15_000.0] {
            let (a, b) = pair.low.response(f, fs);
            let (c, d) = pair.high.response(f, fs);
            let mag = (a + c).hypot(b + d);
            assert!((mag - 1.0).abs() < 1e-9, "{f} Hz: |LP + HP| = {mag}");
        }
    }

    #[test]
    fn tick_summed_matches_block_summed_bit_for_bit() {
        let coeffs = bank_coeffs();
        let input = noise(64, 17);
        for tier in Tier::available() {
            with_tier(tier, || {
                let mut block_bank = BiquadBank::new(coeffs);
                let mut block_out = vec![0.0; input.len()];
                block_bank.process_block_summed(&input, &mut block_out);

                let mut sample_bank = BiquadBank::new(coeffs);
                for (&x, &want) in input.iter().zip(&block_out) {
                    let got = sample_bank.tick_summed(x);
                    assert_eq!(got.to_bits(), want.to_bits(), "{tier:?}");
                }
            });
        }
    }

    #[test]
    fn zero_phase_butterworth_is_symmetric_on_centered_impulse() {
        let mut imp = vec![0.0; 129];
        imp[64] = 1.0;
        let lp = zero_phase_butterworth_low_pass(&imp, 0.12);
        let hp = zero_phase_butterworth_high_pass(&imp, 0.12);
        for d in 1..40 {
            assert!((lp[64 - d] - lp[64 + d]).abs() < 1e-12, "lp sym d={d}");
            assert!((hp[64 - d] - hp[64 + d]).abs() < 1e-12, "hp sym d={d}");
        }
    }
}
