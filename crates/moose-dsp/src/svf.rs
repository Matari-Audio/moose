//! The trapezoidal (TPT) state-variable filter, after Zavalishin and
//! Simper. Its states are integrator outputs, so retuning it every block
//! while audio runs neither clicks nor destabilizes it.

use crate::Float;

/// SVF coefficients for a corner `g = tan(π·hz/rate)` and damping `k = 1/Q`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvfCoeffs<T> {
    pub g: T,
    pub k: T,
    pub a1: T,
    pub a2: T,
    pub a3: T,
}

impl<T: Float> SvfCoeffs<T> {
    /// Coefficients at `hz` (already clamped below Nyquist by the caller)
    /// and damping `k`.
    #[must_use]
    pub fn new(hz: T, k: T, rate: T) -> Self {
        Self::from_g((T::PI * hz / rate).tan(), k)
    }

    /// Coefficients for a pre-warped corner `g`.
    #[must_use]
    pub fn from_g(g: T, k: T) -> Self {
        let a1 = T::ONE / (T::ONE + g * (g + k));
        let a2 = g * a1;
        Self {
            g,
            k,
            a1,
            a2,
            a3: g * a2,
        }
    }
}

/// One tick's outputs. `low` and `band` are the filter's own; the rest
/// are mixes of them with the input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SvfOut<T> {
    pub input: T,
    pub band: T,
    pub low: T,
    pub k: T,
}

impl<T: Float> SvfOut<T> {
    #[must_use]
    pub fn high(self) -> T {
        self.input - self.k * self.band - self.low
    }

    #[must_use]
    pub fn notch(self) -> T {
        self.input - self.k * self.band
    }

    /// The band-pass scaled to unity gain at the corner whatever the Q.
    #[must_use]
    pub fn band_norm(self) -> T {
        self.k * self.band
    }
}

/// The SVF's two integrator states.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Svf<T> {
    pub ic1: T,
    pub ic2: T,
}

impl<T: Float> Svf<T> {
    /// Filters one sample with `c`.
    #[inline]
    pub fn tick(&mut self, x: T, c: &SvfCoeffs<T>) -> SvfOut<T> {
        let v3 = x - self.ic2;
        let v1 = c.a1 * self.ic1 + c.a2 * v3;
        let v2 = self.ic2 + c.a2 * self.ic1 + c.a3 * v3;
        self.ic1 = T::TWO * v1 - self.ic1;
        self.ic2 = T::TWO * v2 - self.ic2;
        SvfOut {
            input: x,
            band: v1,
            low: v2,
            k: c.k,
        }
    }

    /// Zeroes states that have decayed below `floor`.
    pub fn flush(&mut self, floor: T) {
        crate::flush(&mut self.ic1, floor);
        crate::flush(&mut self.ic2, floor);
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// `LANES` independent [`Svf`]s with coefficients and state stored lane by
/// lane, stepped together. Each lane computes exactly what [`Svf::tick`]
/// does, bit for bit, on every tier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SvfBank<T, const LANES: usize> {
    pub k: [T; LANES],
    pub a1: [T; LANES],
    pub a2: [T; LANES],
    pub a3: [T; LANES],
    pub ic1: [T; LANES],
    pub ic2: [T; LANES],
}

impl<T: Float, const LANES: usize> SvfBank<T, LANES> {
    /// One filter per lane, at rest.
    #[must_use]
    pub fn new(coeffs: [SvfCoeffs<T>; LANES]) -> Self {
        let mut bank = Self {
            k: [T::ZERO; LANES],
            a1: [T::ZERO; LANES],
            a2: [T::ZERO; LANES],
            a3: [T::ZERO; LANES],
            ic1: [T::ZERO; LANES],
            ic2: [T::ZERO; LANES],
        };
        for (lane, c) in coeffs.iter().enumerate() {
            bank.set(lane, c);
        }
        bank
    }

    /// Retunes `lane`, keeping its state.
    ///
    /// # Panics
    /// If `lane >= LANES`.
    pub fn set(&mut self, lane: usize, c: &SvfCoeffs<T>) {
        self.k[lane] = c.k;
        self.a1[lane] = c.a1;
        self.a2[lane] = c.a2;
        self.a3[lane] = c.a3;
    }

    /// Filters one sample per lane.
    #[inline(always)]
    pub fn tick(&mut self, x: [T; LANES]) -> [SvfOut<T>; LANES] {
        core::array::from_fn(|l| {
            let v3 = x[l] - self.ic2[l];
            let v1 = self.a1[l] * self.ic1[l] + self.a2[l] * v3;
            let v2 = self.ic2[l] + self.a2[l] * self.ic1[l] + self.a3[l] * v3;
            self.ic1[l] = T::TWO * v1 - self.ic1[l];
            self.ic2[l] = T::TWO * v2 - self.ic2[l];
            SvfOut {
                input: x[l],
                band: v1,
                low: v2,
                k: self.k[l],
            }
        })
    }

    /// Filters `channels[lane]` in place through `lane`, writing the
    /// `response` of each tick (`|o| o.low`, [`SvfOut::high`], ...), over
    /// the shortest channel.
    pub fn process_block_planar<R: Fn(SvfOut<T>) -> T>(
        &mut self,
        channels: &mut [&mut [T]; LANES],
        response: R,
    ) {
        moose_simd::vectorize(Planar(self, channels, response));
    }

    /// Zeroes states that have decayed below `floor`.
    pub fn flush(&mut self, floor: T) {
        for s in self.ic1.iter_mut().chain(&mut self.ic2) {
            crate::flush(s, floor);
        }
    }

    pub fn reset(&mut self) {
        self.ic1 = [T::ZERO; LANES];
        self.ic2 = [T::ZERO; LANES];
    }
}

struct Planar<'a, 'c, T, R, const LANES: usize>(
    &'a mut SvfBank<T, LANES>,
    &'a mut [&'c mut [T]; LANES],
    R,
);

impl<T: Float, R: Fn(SvfOut<T>) -> T, const LANES: usize> moose_simd::Vectorize
    for Planar<'_, '_, T, R, LANES>
{
    type Output = ();
    #[inline(always)]
    fn run(self) {
        let Self(bank, channels, response) = self;
        for i in 0..crate::frames(&channels[..]) {
            let y = bank.tick(core::array::from_fn(|l| channels[l][i]));
            for l in 0..LANES {
                channels[l][i] = response(y[l]);
            }
        }
    }
}

/// Evaluates the explicit `3x3` orthonormal `O(3)` port-balanced TPT-SVF
/// scattering matrix `U(g, alpha)` mapping `[x, z1, z2]^T -> [y_allpass, z1^+, z2^+]^T`,
/// where `g = tan(pi * hz / rate)` and `alpha = sqrt(g / Q)`.
///
/// Satisfies `U^T * U == I_3` and `U(0, 0) == I_3` for every `(g, alpha)`.
#[inline]
#[must_use]
pub fn o3_scattering_matrix<T: Float>(g: T, alpha: T) -> [[T; 3]; 3] {
    let g2 = g * g;
    let a2 = alpha * alpha;
    let inv_d = T::ONE / (T::ONE + g2 + a2);
    let two_a = T::TWO * alpha;
    let two_g = T::TWO * g;
    let cross_ag = two_a * g;
    [
        [
            (T::ONE + g2 - a2) * inv_d,
            (-two_a) * inv_d,
            cross_ag * inv_d,
        ],
        [two_a * inv_d, (T::ONE - g2 - a2) * inv_d, (-two_g) * inv_d],
        [cross_ag * inv_d, two_g * inv_d, (T::ONE - g2 + a2) * inv_d],
    ]
}

/// Orthonormal `O(3)` port-balanced 2nd-order TPT-SVF stage.
///
/// Unlike unnormalized SVF integrators, the port-balanced wave states
/// `(z1, z2)` evolve under an exact `3x3` orthogonal operator `U(g, alpha)`,
/// conserving discrete-time energy
/// `y_allpass[n]^2 + z1[n+1]^2 + z2[n+1]^2 == x[n]^2 + z1[n]^2 + z2[n]^2`
/// to machine precision even under arbitrary audio-rate `(g[n], Q[n])`
/// modulation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct O3Svf<T> {
    pub z1: T,
    pub z2: T,
}

impl<T: Float> O3Svf<T> {
    /// Creates a new stage at rest.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Instantaneous orthonormal wave-state energy `z1^2 + z2^2`.
    #[inline]
    #[must_use]
    pub fn state_energy(&self) -> T {
        self.z1 * self.z1 + self.z2 * self.z2
    }

    /// Division-safe orthonormal `O(3)` allpass scattering step
    /// `[x, z1, z2]^T -> [y_allpass, z1^+, z2^+]^T`.
    ///
    /// At `(g, alpha) == (0, 0)`, acts as an exact identity wire (`y == x`).
    #[inline(always)]
    pub fn tick_allpass(&mut self, x: T, g: T, alpha: T) -> T {
        let g2 = g * g;
        let a2 = alpha * alpha;
        let inv_d = T::ONE / (T::ONE + g2 + a2);

        let s1 = self.z1;
        let s2 = self.z2;
        let two_a = T::TWO * alpha;
        let two_g = T::TWO * g;
        let cross_ag = two_a * g;

        let y = ((T::ONE + g2 - a2) * x - two_a * s1 + cross_ag * s2) * inv_d;
        self.z1 = (two_a * x + (T::ONE - g2 - a2) * s1 - two_g * s2) * inv_d;
        self.z2 = (cross_ag * x + two_g * s1 + (T::ONE - g2 + a2) * s2) * inv_d;
        y
    }

    /// Port-balanced scattering step for pre-warped corner `g` and quality
    /// factor `q`, returning `(band_norm, allpass)` where
    /// `band_norm = 0.5 * (x - allpass)` has unity gain at the corner.
    ///
    /// Non-positive or non-finite `g` clamps to `0` (exact identity wire).
    #[inline]
    pub fn tick_port_balanced(&mut self, x: T, g: T, q: T) -> (T, T) {
        let g = if g.is_finite() {
            g.max(T::ZERO)
        } else {
            T::ZERO
        };
        let q = if q.is_finite() {
            q.max(T::from_f64(1.0e-12))
        } else {
            T::ONE
        };
        let k = T::ONE / q;
        let alpha = (g * k).sqrt();
        let y_ap = self.tick_allpass(x, g, alpha);
        let y_bp_norm = T::from_f64(0.5) * (x - y_ap);
        (y_bp_norm, y_ap)
    }

    /// Lossless `SO(2) ⊂ O(3)` free-resonator rotation (`k = 0`, `x = 0`)
    /// preserving `z1^2 + z2^2` exactly.
    #[inline]
    pub fn tick_free_rotation(&mut self, g: T) {
        let g2 = g * g;
        let inv_d = T::ONE / (T::ONE + g2);
        let s1 = self.z1;
        let s2 = self.z2;
        self.z1 = ((T::ONE - g2) * s1 - T::TWO * g * s2) * inv_d;
        self.z2 = (T::TWO * g * s1 + (T::ONE - g2) * s2) * inv_d;
    }

    /// Zeroes states that have decayed below `floor`.
    pub fn flush(&mut self, floor: T) {
        crate::flush(&mut self.z1, floor);
        crate::flush(&mut self.z2, floor);
    }

    /// Resets both wave states to zero.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biquad::{Biquad, cookbook};
    use crate::test_util::{LENGTHS, noise};
    use moose_simd::{Tier, with_tier};

    #[test]
    fn bank_matches_scalar_svfs_bit_for_bit() {
        let coeffs = [
            SvfCoeffs::new(100.0_f32, 1.4, 48_000.0),
            SvfCoeffs::new(900.0, 0.3, 48_000.0),
            SvfCoeffs::new(4_000.0, 1.0, 48_000.0),
            SvfCoeffs::new(12_000.0, 0.1, 48_000.0),
        ];
        for tier in Tier::available() {
            with_tier(tier, || {
                for n in LENGTHS {
                    let mut chans: [Vec<f32>; 4] = core::array::from_fn(|l| noise(n, l as u64));
                    let want: Vec<Vec<u32>> = chans
                        .iter()
                        .zip(&coeffs)
                        .map(|(c, k)| {
                            let mut f = Svf::default();
                            c.iter().map(|&x| f.tick(x, k).high().to_bits()).collect()
                        })
                        .collect();
                    let mut bank = SvfBank::new(coeffs);
                    let [a, b, c, d] = &mut chans;
                    bank.process_block_planar(&mut [a, b, c, d], SvfOut::high);
                    let got: Vec<Vec<u32>> = chans
                        .iter()
                        .map(|c| c.iter().map(|v| v.to_bits()).collect())
                        .collect();
                    assert_eq!(got, want, "{tier:?} n={n}");
                }
            });
        }
    }
    use core::f64::consts::{PI, TAU};

    /// The TPT SVF low-pass and the cookbook low-pass are the same bilinear
    /// transform of one analog prototype, so their impulse responses agree.
    #[test]
    fn low_pass_impulse_matches_the_cookbook_biquad() {
        let (hz, quality, rate) = (2_000.0, 0.9, 48_000.0);
        let c = SvfCoeffs::new(hz, 1.0 / quality, rate);
        let w = TAU * hz / rate;
        let mut bq = Biquad::new(cookbook::low_pass(w.cos(), w.sin() / (2.0 * quality)));
        let mut svf = Svf::default();
        for i in 0..256 {
            let x = if i == 0 { 1.0 } else { 0.0 };
            let (tpt, tdf) = (svf.tick(x, &c).low, bq.process(x));
            assert!((tpt - tdf).abs() < 1e-12, "sample {i}: {tpt} vs {tdf}");
        }
    }

    #[test]
    fn step_settles_low_at_one_and_high_band_at_zero() {
        let c = SvfCoeffs::new(500.0_f32, 1.0, 48_000.0);
        let mut svf = Svf::default();
        let mut out = svf.tick(1.0, &c);
        for _ in 0..48_000 {
            out = svf.tick(1.0, &c);
        }
        assert!((out.low - 1.0).abs() < 1e-5);
        assert!(out.band.abs() < 1e-5 && out.high().abs() < 1e-5);
        assert!((out.notch() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn normalized_band_has_unity_gain_at_the_corner() {
        let (hz, rate) = (1_000.0, 48_000.0);
        let c = SvfCoeffs::new(hz, 1.0 / 8.0, rate);
        let mut svf = Svf::default();
        let mut peak = 0.0_f64;
        for i in 0..48_000 {
            let y = svf
                .tick((TAU * hz * f64::from(i) / rate).sin(), &c)
                .band_norm();
            if i > 24_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!((peak - 1.0).abs() < 1e-3, "{peak}");
        assert!(c.g > 0.0 && c.g < (PI / 2.0).tan());
    }

    #[test]
    fn o3_scattering_matrix_is_strictly_orthonormal() {
        for &(g, alpha) in &[
            (0.0_f64, 0.0),
            (0.01, 0.05),
            (0.45, 0.7),
            (1.8, 0.25),
            (12.0, 4.5),
        ] {
            let u = o3_scattering_matrix(g, alpha);
            for r in 0..3 {
                for c in 0..3 {
                    let dot: f64 = (0..3).map(|k| u[k][r] * u[k][c]).sum();
                    let want = if r == c { 1.0 } else { 0.0 };
                    assert!(
                        (dot - want).abs() < 1e-14,
                        "U^T U[{r},{c}] = {dot} (want {want}) at g={g}, alpha={alpha}"
                    );
                }
            }
            let det = u[0][0] * (u[1][1] * u[2][2] - u[1][2] * u[2][1])
                - u[0][1] * (u[1][0] * u[2][2] - u[1][2] * u[2][0])
                + u[0][2] * (u[1][0] * u[2][1] - u[1][1] * u[2][0]);
            assert!((det - 1.0).abs() < 1e-14, "det(U) = {det}");
        }
        let mut s = O3Svf::<f64>::new();
        assert!((s.tick_allpass(0.75, 0.0, 0.0) - 0.75).abs() < 1e-15);
    }

    #[test]
    fn o3_svf_conserves_energy_under_audio_rate_random_modulation() {
        let len = 8_192;
        let input = noise(len, 42);
        let mod_g = noise(len, 99);
        let mod_q = noise(len, 137);
        let mut stage = O3Svf::<f64>::new();
        let mut e_in = 0.0_f64;
        let mut e_out = 0.0_f64;
        for i in 0..len {
            let sample = f64::from(input[i]);
            let hz = 40.0 * (16_000.0_f64 / 40.0).powf(f64::midpoint(f64::from(mod_g[i]), 1.0));
            let corner_g = (PI * hz / 48_000.0).tan();
            let quality = 0.25 * (40.0_f64 / 0.25).powf(f64::midpoint(f64::from(mod_q[i]), 1.0));
            let (_, y_ap) = stage.tick_port_balanced(sample, corner_g, quality);
            e_in += sample * sample;
            e_out += y_ap * y_ap;
        }
        let total_out = e_out + stage.state_energy();
        let rel_err = (total_out - e_in).abs() / e_in.max(1e-30);
        assert!(
            rel_err < 1e-13,
            "O(3) energy conservation violated: rel_err={rel_err:.3e}"
        );
    }

    #[test]
    fn o3_svf_band_norm_matches_tpt_svf_impulse_response() {
        for &(hz, q) in &[(180.0_f64, 0.707), (1_500.0, 3.2), (9_500.0, 8.0)] {
            let rate = 48_000.0_f64;
            let k = 1.0 / q;
            let c = SvfCoeffs::new(hz, k, rate);
            let mut ref_svf = Svf::<f64>::default();
            let mut o3 = O3Svf::<f64>::new();
            for i in 0..512 {
                let x = if i == 0 { 1.0 } else { 0.0 };
                let want = ref_svf.tick(x, &c).band_norm();
                let (got, _) = o3.tick_port_balanced(x, c.g, q);
                assert!(
                    (got - want).abs() < 1e-12,
                    "hz={hz} q={q} sample={i}: got={got} want={want}"
                );
            }
        }
    }

    #[test]
    fn o3_svf_free_rotation_preserves_state_energy() {
        let mut stage = O3Svf::<f64> { z1: 0.6, z2: -0.8 };
        let e0 = stage.state_energy();
        let g = (PI * 1_234.0 / 48_000.0).tan();
        for _ in 0..10_000 {
            stage.tick_free_rotation(g);
        }
        assert!(
            (stage.state_energy() - e0).abs() < 1e-12,
            "free rotation drifted: {} vs {e0}",
            stage.state_energy()
        );
    }

    #[test]
    fn o3_svf_f32_and_degenerate_inputs_stay_finite_and_safe() {
        let mut stage = O3Svf::<f32>::new();
        // Negative and NaN `g` act as an identity wire without poisoning state.
        for &(g, q) in &[
            (-1.0_f32, 1.0),
            (f32::NAN, 1.0),
            (0.0, 0.0),
            (0.0, -5.0),
            (0.0, f32::NAN),
        ] {
            let (bp, ap) = stage.tick_port_balanced(0.5, g, q);
            assert!(
                bp.is_finite() && ap.is_finite(),
                "g={g} q={q}: ({bp}, {ap})"
            );
            assert!((ap - 0.5).abs() < 1e-6 && bp.abs() < 1e-6);
            assert!(stage.z1.is_finite() && stage.z2.is_finite());
        }
        // Positive `g` with `q <= 0` or `q = NaN` stays finite and energy-conserving in f32.
        let mut stage_f32 = O3Svf::<f32>::new();
        let g = (core::f32::consts::PI * 2_000.0 / 48_000.0).tan();
        let (bp, ap) = stage_f32.tick_port_balanced(0.75, g, 0.0);
        assert!(bp.is_finite() && ap.is_finite());
        let (bp2, ap2) = stage_f32.tick_port_balanced(0.75, g, f32::NAN);
        assert!(bp2.is_finite() && ap2.is_finite());
    }
}
