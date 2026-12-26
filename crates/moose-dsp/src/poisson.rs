//! Real-time gain regularization and spectral projection primitives.
//!
//! - [`solve_screened_poisson`] and [`ScreenedPoisson`]: exact `O(M)` weighted
//!   symmetric tridiagonal Stieltjes M-matrix solver for
//!   `(diag(w) + lambda * D^T diag(c) D) u = diag(w) rhs`. Strictly diagonally
//!   dominant, so solutions satisfy the discrete maximum principle
//!   (`min(rhs) <= u_i <= max(rhs)`, zero overshoot) and decouple cleanly
//!   across zero-conductance edges (`c_k == 0`).
//! - `FejerProjector` (feature `fft`): `2x`-padded doubly-positive zero-phase
//!   Fejér spectral gain projector guaranteeing `gain_floor <= G(w) <= gain_ceil`,
//!   `0 deg` phase, zero Gibbs overshoot, and strictly finite time support
//!   `|tau| < support_len` (zero circular wrap-around in `2x`-padded OLA).

use crate::Float;

#[cfg(feature = "fft")]
use crate::fft::{Complex, FftFloat, RealFft};

/// Solves the weighted symmetric tridiagonal screened-Poisson Stieltjes
/// M-matrix system
/// `(diag(weights) + lambda * D^T diag(conductance) D) out = diag(weights) * rhs`
/// in `O(M)` time with zero allocations.
///
/// `conductance[i]` (`i >= 1`) is the coupling conductance between node `i - 1`
/// and node `i`; `conductance[0]` is ignored. Negative conductances are clamped
/// to `0`, and non-positive weights are floored at `1e-12` so the system stays
/// strictly diagonally dominant and satisfies the discrete maximum principle
/// (`min(rhs) <= out[i] <= max(rhs)`).
///
/// # Panics
/// If `weights`, `conductance`, or `out` differ in length from `rhs`, or if
/// `scratch.len() < rhs.len()`.
pub fn solve_screened_poisson<T: Float>(
    rhs: &[T],
    weights: &[T],
    conductance: &[T],
    lambda: T,
    out: &mut [T],
    scratch: &mut [T],
) {
    let m = rhs.len();
    assert_eq!(weights.len(), m, "weights length must match rhs");
    assert_eq!(conductance.len(), m, "conductance length must match rhs");
    assert_eq!(out.len(), m, "out length must match rhs");
    assert!(
        scratch.len() >= m,
        "scratch must have at least rhs.len() elements"
    );

    if m == 0 {
        return;
    }
    if m == 1 || !lambda.is_finite() || lambda <= T::ZERO {
        out.copy_from_slice(rhs);
        return;
    }

    let w_floor = T::from_f64(1.0e-12);
    let safe_w = |w: T| {
        if w.is_finite() {
            w.max(w_floor)
        } else {
            w_floor
        }
    };
    let safe_c = |c: T| {
        if c.is_finite() {
            lambda * c.max(T::ZERO)
        } else {
            T::ZERO
        }
    };

    // Subtraction-free GTH/Schur-complement recurrence:
    //   eff_w[0] = w[0], diag[0] = eff_w[0] + c[1], s[0] = c[1] / diag[0]
    //   eff_w[i] = w[i] + s[i-1] * eff_w[i-1], diag[i] = eff_w[i] + c[i+1], s[i] = c[i+1] / diag[i]
    // Because every term is non-negative, `diag[i] >= w_floor > 0` unconditionally in both
    // `f32` and `f64` even when `c / w >> 1 / eps` (zero catastrophic cancellation).
    let w0 = safe_w(weights[0]);
    let c1 = safe_c(conductance[1]);
    let mut eff_w = w0;
    let mut diag = eff_w + c1;
    out[0] = (w0 * rhs[0]) / diag;
    scratch[0] = c1 / diag;

    for i in 1..(m - 1) {
        let wi = safe_w(weights[i]);
        let c_left = safe_c(conductance[i]);
        let c_right = safe_c(conductance[i + 1]);
        eff_w = wi + scratch[i - 1] * eff_w;
        diag = eff_w + c_right;
        out[i] = (wi * rhs[i] + c_left * out[i - 1]) / diag;
        scratch[i] = c_right / diag;
    }

    let last = m - 1;
    let w_last = safe_w(weights[last]);
    let c_left = safe_c(conductance[last]);
    diag = w_last + scratch[last - 1] * eff_w;
    out[last] = (w_last * rhs[last] + c_left * out[last - 1]) / diag;

    for i in (0..last).rev() {
        let delta = scratch[i] * out[i + 1];
        out[i] += delta;
    }
}

/// Pre-allocated `O(M)` screened-Poisson smoother for real-time audio threads.
#[derive(Clone, Debug)]
pub struct ScreenedPoisson<T> {
    scratch: Vec<T>,
    weights: Vec<T>,
    conductance: Vec<T>,
}

impl<T: Float> ScreenedPoisson<T> {
    /// Pre-allocates scratch buffers for `len` nodes. Allocates.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            scratch: vec![T::ZERO; len],
            weights: vec![T::ONE; len],
            conductance: vec![T::ZERO; len],
        }
    }

    /// Number of nodes this solver is sized for.
    #[must_use]
    pub fn len(&self) -> usize {
        self.scratch.len()
    }

    /// Returns `true` when sized for zero nodes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scratch.is_empty()
    }

    /// Solves the general weighted screened-Poisson system with zero allocations.
    ///
    /// # Panics
    /// If any slice length differs from `self.len()`.
    pub fn solve(&mut self, rhs: &[T], weights: &[T], conductance: &[T], lambda: T, out: &mut [T]) {
        assert_eq!(rhs.len(), self.len(), "rhs length must match solver size");
        solve_screened_poisson(rhs, weights, conductance, lambda, out, &mut self.scratch);
    }

    /// Edge-stopping smoother with uniform unit weights and Gaussian
    /// conductance `phi[i] = exp(-((guide[i] - guide[i - 1]) / edge_scale)^2)`.
    ///
    /// Smooths flat regions of `guide` while preserving sharp discontinuities
    /// without overshoot. Zero allocations.
    ///
    /// # Panics
    /// If `rhs`, `guide`, or `out` differ in length from `self.len()`.
    pub fn solve_edge_stopping(
        &mut self,
        rhs: &[T],
        guide: &[T],
        lambda: T,
        edge_scale: T,
        out: &mut [T],
    ) {
        let m = self.len();
        assert_eq!(rhs.len(), m, "rhs length must match solver size");
        assert_eq!(guide.len(), m, "guide length must match solver size");
        assert_eq!(out.len(), m, "out length must match solver size");

        if m == 0 {
            return;
        }
        if m == 1 || !lambda.is_finite() || lambda <= T::ZERO {
            out.copy_from_slice(rhs);
            return;
        }

        let scale = if edge_scale.is_finite() {
            edge_scale.max(T::from_f64(1.0e-6))
        } else {
            T::from_f64(1.0e-6)
        };
        let inv_s2 = T::ONE / (scale * scale);
        let cutoff = T::from_f64(36.0);
        self.conductance[0] = T::ZERO;
        for i in 1..m {
            let diff = guide[i] - guide[i - 1];
            let arg = diff * diff * inv_s2;
            self.conductance[i] = if arg <= cutoff { (-arg).exp() } else { T::ZERO };
        }

        solve_screened_poisson(
            rhs,
            &self.weights,
            &self.conductance,
            lambda,
            out,
            &mut self.scratch,
        );
    }
}

/// `2x`-padded doubly-positive zero-phase Fejér spectral gain projector.
///
/// Given a real target magnitude response on `support_len + 1` bins (for an
/// `N = 2 * support_len` real FFT), multiplies its circular impulse response by
/// the triangular Fejér window `w[tau] = max(0, 1 - |tau| / support_len)` and
/// transforms back. Because the Fejér window's DFT is strictly non-negative,
/// frequency-domain convolution cannot create Gibbs overshoot outside
/// `[gain_floor, gain_ceil]`, and time-domain support stays strictly inside
/// `|tau| <= support_len - 1` (zero circular wrap-around in `2x`-padded OLA).
#[cfg(feature = "fft")]
#[derive(Clone)]
pub struct FejerProjector<T: FftFloat> {
    fft: RealFft<T>,
    support_len: usize,
    window: Vec<T>,
    spec: Vec<Complex<T>>,
    time: Vec<T>,
}

#[cfg(feature = "fft")]
impl<T: FftFloat> FejerProjector<T> {
    /// Plans a `2 * support_len`-point real FFT and precomputes the circular
    /// Fejér window. Allocates.
    ///
    /// # Panics
    /// If `support_len < 2`.
    #[must_use]
    pub fn new(support_len: usize) -> Self {
        assert!(support_len >= 2, "support_len must be at least 2");
        let n_fft = 2 * support_len;
        let n_bins = support_len + 1;
        let inv_l = 1.0 / support_len as f64;
        let mut window = vec![T::ZERO; n_fft];
        window[0] = T::ONE;
        for tau in 1..support_len {
            let w = <T as Float>::from_f64(1.0 - tau as f64 * inv_l);
            window[tau] = w;
            window[n_fft - tau] = w;
        }
        Self {
            fft: RealFft::new(n_fft),
            support_len,
            window,
            spec: vec![Complex::new(T::ZERO, T::ZERO); n_bins],
            time: vec![T::ZERO; n_fft],
        }
    }

    /// Strict half-support length `L` (`|tau| <= L - 1`).
    #[must_use]
    pub const fn support_len(&self) -> usize {
        self.support_len
    }

    /// Full `2x`-padded FFT length (`2 * support_len`).
    #[must_use]
    pub const fn fft_len(&self) -> usize {
        2 * self.support_len
    }

    /// Number of real-FFT frequency bins (`support_len + 1`).
    #[must_use]
    pub const fn num_bins(&self) -> usize {
        self.support_len + 1
    }

    /// Projects `gain_in` onto the doubly-positive zero-phase Fejér cone with
    /// bounds `[gain_floor, gain_ceil]`, writing the real response to
    /// `gain_out`. Zero allocations.
    ///
    /// # Panics
    /// If `gain_in.len()` or `gain_out.len()` differs from `self.num_bins()`.
    pub fn project(&mut self, gain_in: &[T], gain_floor: T, gain_ceil: T, gain_out: &mut [T]) {
        let n_bins = self.num_bins();
        assert_eq!(gain_in.len(), n_bins, "gain_in length must match num_bins");
        assert_eq!(
            gain_out.len(),
            n_bins,
            "gain_out length must match num_bins"
        );

        let f0 = if gain_floor.is_finite() {
            gain_floor
        } else {
            T::ZERO
        };
        let f1 = if gain_ceil.is_finite() {
            gain_ceil
        } else {
            T::ONE
        };
        let lo = f0.min(f1);
        let hi = f0.max(f1);
        for (slot, &g) in self.spec.iter_mut().zip(gain_in) {
            let clamped = if g.is_finite() { g.clamp(lo, hi) } else { hi };
            *slot = Complex::new(clamped, T::ZERO);
        }

        self.fft.inverse(&mut self.spec, &mut self.time);
        for (h, &w) in self.time.iter_mut().zip(&self.window) {
            *h *= w;
        }
        self.fft.forward(&mut self.time, &mut self.spec);

        for (dst, bin) in gain_out.iter_mut().zip(&self.spec) {
            *dst = bin.re.clamp(lo, hi);
        }
    }
}

#[cfg(feature = "fft")]
impl<T: FftFloat> core::fmt::Debug for FejerProjector<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FejerProjector")
            .field("support_len", &self.support_len)
            .field("fft_len", &self.fft_len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::noise;

    #[test]
    fn screened_poisson_solves_linear_system_to_machine_precision() {
        let m = 64;
        let rhs: Vec<f64> = noise(m, 11).into_iter().map(f64::from).collect();
        let weights: Vec<f64> = noise(m, 22)
            .into_iter()
            .map(|v| 0.1 + 2.0 * (0.5 * f64::from(v) + 0.5))
            .collect();
        let cond: Vec<f64> = noise(m, 33)
            .into_iter()
            .map(|v| 0.5 * f64::from(v) + 0.5)
            .collect();
        let lambda = 4.5_f64;

        let mut solver = ScreenedPoisson::<f64>::new(m);
        let mut u = vec![0.0_f64; m];
        solver.solve(&rhs, &weights, &cond, lambda, &mut u);

        // Verify explicit residual ||(W + lambda D^T C D) u - W rhs||_inf < 1e-13.
        let mut max_res = 0.0_f64;
        for i in 0..m {
            let c_l = if i > 0 { lambda * cond[i] } else { 0.0 };
            let c_r = if i + 1 < m { lambda * cond[i + 1] } else { 0.0 };
            let mut au = (weights[i] + c_l + c_r) * u[i];
            if i > 0 {
                au -= c_l * u[i - 1];
            }
            if i + 1 < m {
                au -= c_r * u[i + 1];
            }
            let res = (au - weights[i] * rhs[i]).abs();
            max_res = max_res.max(res);
        }
        assert!(max_res < 1e-13, "tridiagonal residual too large: {max_res}");
    }

    #[test]
    fn screened_poisson_obeys_discrete_maximum_principle_zero_overshoot() {
        let m = 128;
        let mut solver = ScreenedPoisson::<f64>::new(m);
        let mut u = vec![0.0_f64; m];
        for seed in 1..=8 {
            let rhs: Vec<f64> = noise(m, seed * 17)
                .into_iter()
                .map(|v| if v > 0.3 { 18.0 } else { 0.0 })
                .collect();
            let weights: Vec<f64> = noise(m, seed * 29)
                .into_iter()
                .map(|v| 0.05 + 3.0 * (0.5 * f64::from(v) + 0.5))
                .collect();
            let cond: Vec<f64> = noise(m, seed * 43)
                .into_iter()
                .map(|v| (0.5 * f64::from(v) + 0.5).powi(2))
                .collect();

            for &lambda in &[0.0, 0.25, 2.0, 25.0, 500.0] {
                solver.solve(&rhs, &weights, &cond, lambda, &mut u);
                let lo = rhs.iter().copied().fold(f64::INFINITY, f64::min);
                let hi = rhs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                for (i, &val) in u.iter().enumerate() {
                    assert!(
                        val >= lo - 1e-12 && val <= hi + 1e-12,
                        "overshoot at i={i} lambda={lambda}: {val} not in [{lo}, {hi}]"
                    );
                }
            }
        }
    }

    #[test]
    fn screened_poisson_zero_conductance_decouples_blocks_exactly() {
        let m = 32;
        let split = 16;
        let mut rhs = vec![0.0_f64; m];
        for slot in &mut rhs[split..] {
            *slot = 24.0;
        }
        let weights = vec![1.0_f64; m];
        let mut cond = vec![1.0_f64; m];
        cond[split] = 0.0; // exact block-diagonal cut between 15 and 16

        let mut solver = ScreenedPoisson::<f64>::new(m);
        let mut u = vec![0.0_f64; m];
        solver.solve(&rhs, &weights, &cond, 100.0, &mut u);

        for (i, &v) in u[..split].iter().enumerate() {
            assert!(v.abs() < 1e-15, "left block leaked at i={i}: {v}");
        }
        for (i, &v) in u[split..].iter().enumerate() {
            assert!(
                (v - 24.0).abs() < 1e-13,
                "right block drifted at i={}: {v}",
                split + i
            );
        }
    }

    #[test]
    fn screened_poisson_edge_stopping_smooths_flats_and_preserves_edges() {
        let m = 32;
        let mut guide = vec![0.0_f64; m];
        let mut rhs = vec![0.0_f64; m];
        rhs[6] = 10.0;
        for i in 16..m {
            guide[i] = 40.0;
            rhs[i] = 10.0;
        }

        let mut solver = ScreenedPoisson::<f64>::new(m);
        let mut u = vec![0.0_f64; m];
        solver.solve_edge_stopping(&rhs, &guide, 8.0, 2.0, &mut u);

        // Smooths within the flat left side, while stopping the 40-unit guide jump cleanly.
        assert!(u[5] > 1.0 && u[7] > 1.0);
        assert!(u[15] < 1.0, "left side leaked across edge: {}", u[15]);
        assert!(
            (u[16] - 10.0).abs() < 1e-12,
            "right flat plateau leaked across edge: {}",
            u[16]
        );
        // With a huge edge scale, conductance stays ~1 across index 16 and leaks strongly.
        let mut u_leak = vec![0.0_f64; m];
        solver.solve_edge_stopping(&rhs, &guide, 8.0, 1_000.0, &mut u_leak);
        assert!(
            u_leak[15] > u[15] + 2.0 && u_leak[16] < 8.0,
            "large edge_scale should diffuse across boundary: u15={} vs {}, u16={}",
            u_leak[15],
            u[15],
            u_leak[16]
        );
    }

    #[cfg(feature = "fft")]
    #[test]
    fn fejer_projector_preserves_flat_bounds_and_finite_time_support() {
        let support_len = 128;
        let mut proj = FejerProjector::<f64>::new(support_len);
        let n_bins = proj.num_bins();

        // 1. Flat response is preserved to machine precision (w[0] == 1).
        let flat = vec![0.37_f64; n_bins];
        let mut out = vec![0.0_f64; n_bins];
        proj.project(&flat, 0.01, 1.0, &mut out);
        for (k, &v) in out.iter().enumerate() {
            assert!((v - 0.37).abs() < 1e-13, "flat bin {k}: {v}");
        }

        // 2. Hard brickwall notch stays strictly inside [floor, ceil] with zero Gibbs overshoot
        //    (verified BEFORE post-clamp on `proj.spec`) and strictly zero impulse energy at `L`.
        let mut notch = vec![1.0_f64; n_bins];
        for slot in &mut notch[30..45] {
            *slot = 0.01;
        }
        proj.project(&notch, 0.01, 1.0, &mut out);
        for (k, (&v, &raw)) in out.iter().zip(&proj.spec).enumerate() {
            assert!(
                raw.re >= 0.01 - 1e-13 && raw.re <= 1.0 + 1e-13 && raw.im.abs() < 1e-13,
                "unclamped Fejer response overshot or broke zero-phase at bin {k}: {raw:?}"
            );
            assert!((0.01..=1.0).contains(&v), "Fejer overshoot at bin {k}: {v}");
        }

        // Verify the Fejer window's own DFT is strictly non-negative everywhere.
        let mut win_time = proj.window.clone();
        let mut win_spec = vec![Complex::new(0.0_f64, 0.0); n_bins];
        let mut fft = RealFft::<f64>::new(proj.fft_len());
        fft.forward(&mut win_time, &mut win_spec);
        for (k, &w) in win_spec.iter().enumerate() {
            assert!(
                w.re >= -1e-13 && w.im.abs() < 1e-13,
                "Fejer kernel DFT not real non-negative at bin {k}: {w:?}"
            );
        }

        // Verify strict time support |tau| < support_len and zero-phase symmetry h[tau] == h[N - tau].
        let mut spec: Vec<Complex<f64>> = out.iter().map(|&g| Complex::new(g, 0.0)).collect();
        let mut h = vec![0.0_f64; proj.fft_len()];
        fft.inverse(&mut spec, &mut h);
        assert!(
            h[support_len].abs() < 1e-14,
            "midpoint tap not zero: {}",
            h[support_len]
        );
        for tau in 1..support_len {
            assert!(
                (h[tau] - h[proj.fft_len() - tau]).abs() < 1e-14,
                "zero-phase symmetry broken at tau={tau}"
            );
        }

        // 3. Also verify f32 instantiation, non-finite inputs/bounds, and odd/minimal support lengths.
        let mut proj32 = FejerProjector::<f32>::new(64);
        let mut src32 = vec![0.5_f32; proj32.num_bins()];
        src32[5] = f32::NAN;
        let mut out32 = vec![0.0_f32; proj32.num_bins()];
        proj32.project(&src32, 0.05, 1.0, &mut out32);
        assert!(
            out32
                .iter()
                .all(|v| v.is_finite() && (0.05..=1.0).contains(v))
        );

        // Non-finite gain_floor / gain_ceil never panic or produce NaN.
        for &(lo, hi) in &[
            (f32::NAN, f32::NAN),
            (f32::NEG_INFINITY, f32::INFINITY),
            (f32::NAN, 0.8),
            (0.2, f32::INFINITY),
        ] {
            proj32.project(&src32, lo, hi, &mut out32);
            assert!(
                out32.iter().all(|v| v.is_finite()),
                "non-finite output for bounds ({lo}, {hi})"
            );
        }

        // Minimal (2) and odd (3, 17) support lengths preserve Fejer non-negativity and finite support.
        for support in [2_usize, 3, 17] {
            let mut p = FejerProjector::<f64>::new(support);
            let bins = p.num_bins();
            let mut inp = vec![1.0_f64; bins];
            inp[bins / 2] = 0.1;
            let mut res = vec![0.0_f64; bins];
            p.project(&inp, 0.1, 1.0, &mut res);
            for (k, (&v, &raw)) in res.iter().zip(&p.spec).enumerate() {
                assert!(
                    raw.re >= 0.1 - 1e-13 && raw.re <= 1.0 + 1e-13 && raw.im.abs() < 1e-13,
                    "support={support} bin={k}: raw={raw:?}"
                );
                assert!((0.1..=1.0).contains(&v));
            }
        }
    }

    #[test]
    fn screened_poisson_f32_extreme_ratios_and_degenerate_inputs_never_nan() {
        // J1 regression: zero weights and high c/w ratios in f32 used to cancel diag to 0 -> NaN.
        for &(w_val, lam) in &[
            (0.0_f32, 1.0_f32),
            (1e-6_f32, 100.0_f32),
            (0.0_f32, 1e5_f32),
        ] {
            let m = 32;
            let rhs: Vec<f32> = (0..m).map(|i| if i < 16 { 0.0 } else { 12.0 }).collect();
            let weights = vec![w_val; m];
            let cond = vec![1.0_f32; m];
            let mut solver = ScreenedPoisson::<f32>::new(m);
            let mut out = vec![0.0_f32; m];
            solver.solve(&rhs, &weights, &cond, lam, &mut out);
            for (i, &v) in out.iter().enumerate() {
                assert!(
                    v.is_finite() && (-1e-5..=12.0 + 1e-5).contains(&v),
                    "f32 w={w_val} lam={lam} i={i}: {v}"
                );
            }
        }
        // High lambda with w = 0 in f64 also stays strictly finite with zero overshoot.
        let mut solver64 = ScreenedPoisson::<f64>::new(16);
        let rhs64: Vec<f64> = (0_u32..16).map(f64::from).collect();
        let mut out64 = vec![0.0_f64; 16];
        solver64.solve(&rhs64, &[0.0; 16], &[1.0; 16], 1e6, &mut out64);
        assert!(
            out64
                .iter()
                .all(|&v| v.is_finite() && (-1e-9..=15.0 + 1e-9).contains(&v))
        );

        // J3 regression: m = 0, 1, 2 and lambda = NaN / -1 / +inf.
        let mut empty = ScreenedPoisson::<f64>::new(0);
        empty.solve(&[], &[], &[], 1.0, &mut []);
        let mut one = ScreenedPoisson::<f64>::new(1);
        let mut out1 = [0.0_f64];
        one.solve(&[3.5], &[1.0], &[1.0], 2.0, &mut out1);
        assert!((out1[0] - 3.5).abs() < 1e-15);

        let mut two = ScreenedPoisson::<f64>::new(2);
        let mut out2 = [0.0_f64; 2];
        for &bad_lam in &[f64::NAN, -1.0, f64::INFINITY] {
            two.solve(&[1.0, 5.0], &[1.0, 1.0], &[1.0, 1.0], bad_lam, &mut out2);
            assert!(
                (out2[0] - 1.0).abs() < 1e-15 && (out2[1] - 5.0).abs() < 1e-15,
                "bad_lam={bad_lam}: {out2:?}"
            );
            two.solve_edge_stopping(&[1.0, 5.0], &[0.0, 10.0], bad_lam, 2.0, &mut out2);
            assert!(
                (out2[0] - 1.0).abs() < 1e-15 && (out2[1] - 5.0).abs() < 1e-15,
                "edge bad_lam={bad_lam}: {out2:?}"
            );
        }
        // NaN in guide does not poison solve_edge_stopping.
        two.solve_edge_stopping(&[1.0, 5.0], &[0.0, f64::NAN], 4.0, 2.0, &mut out2);
        assert!((out2[0] - 1.0).abs() < 1e-15 && (out2[1] - 5.0).abs() < 1e-15);
    }
}
