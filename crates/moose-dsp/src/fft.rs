//! Planned complex FFTs over `rustfft` that own their scratch, so the
//! transform itself never allocates.

use std::sync::Arc;

pub use rustfft::FftNum;
pub use rustfft::num_complex::Complex;

/// The sample types an [`Fft`] runs at: `f32` and `f64`.
pub trait FftFloat: FftNum + crate::Float {
    /// `values[i] *= k`, through the runtime-dispatched SIMD kernel.
    #[doc(hidden)]
    fn scale(values: &mut [Complex<Self>], k: Self);
}

impl FftFloat for f32 {
    fn scale(values: &mut [Complex<Self>], k: Self) {
        moose_simd::ops::gain_block(bytemuck::cast_slice_mut(values), k);
    }
}

impl FftFloat for f64 {
    fn scale(values: &mut [Complex<Self>], k: Self) {
        moose_simd::ops64::gain_block(bytemuck::cast_slice_mut(values), k);
    }
}

/// A complex FFT of one size, forward and inverse.
///
/// Forward uses `exp(-iωt)`; [`Fft::inverse`] uses `exp(+iωt)` and scales
/// by `1/N`, so `inverse(forward(x)) == x`.
pub struct Fft<T: FftFloat> {
    forward: Arc<dyn rustfft::Fft<T>>,
    inverse: Arc<dyn rustfft::Fft<T>>,
    scratch: Vec<Complex<T>>,
    scale: T,
}

impl<T: FftFloat> Fft<T> {
    /// Plans both directions for `len` points. Allocates.
    #[must_use]
    pub fn new(len: usize) -> Self {
        let mut planner = rustfft::FftPlanner::new();
        let forward = planner.plan_fft_forward(len);
        let inverse = planner.plan_fft_inverse(len);
        let scratch = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        Self {
            forward,
            inverse,
            scratch: vec![Complex::new(T::zero(), T::zero()); scratch],
            scale: T::one() / T::from_usize(len.max(1)).unwrap_or_else(T::one),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.forward.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Forward transform of `values` in place.
    ///
    /// # Panics
    /// If `values.len()` is not the planned length.
    pub fn forward(&mut self, values: &mut [Complex<T>]) {
        assert_eq!(
            values.len(),
            self.len(),
            "FFT buffer does not match its plan"
        );
        self.forward.process_with_scratch(values, &mut self.scratch);
    }

    /// Inverse transform of `values` in place, scaled by `1/N`.
    ///
    /// # Panics
    /// If `values.len()` is not the planned length.
    pub fn inverse(&mut self, values: &mut [Complex<T>]) {
        assert_eq!(
            values.len(),
            self.len(),
            "FFT buffer does not match its plan"
        );
        self.inverse.process_with_scratch(values, &mut self.scratch);
        T::scale(values, self.scale);
    }

    /// [`Fft::forward`] or [`Fft::inverse`].
    pub fn transform(&mut self, values: &mut [Complex<T>], inverse: bool) {
        if inverse {
            self.inverse(values);
        } else {
            self.forward(values);
        }
    }
}

impl<T: FftFloat> core::fmt::Debug for Fft<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fft")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f64::consts::TAU;

    #[test]
    fn a_bin_centred_sine_lands_in_its_bin() {
        let n = 64;
        let mut fft = Fft::<f64>::new(n);
        let mut x: Vec<Complex<f64>> = (0..n)
            .map(|i| Complex::new((TAU * 5.0 * i as f64 / n as f64).cos(), 0.0))
            .collect();
        fft.forward(&mut x);
        for (bin, v) in x.iter().enumerate() {
            let want = if bin == 5 || bin == n - 5 {
                n as f64 / 2.0
            } else {
                0.0
            };
            assert!((v.norm() - want).abs() < 1e-9, "bin {bin}: {}", v.norm());
        }
    }

    #[test]
    fn inverse_undoes_forward() {
        let mut fft = Fft::<f32>::new(32);
        let src: Vec<Complex<f32>> = (0..32)
            .map(|i| Complex::new((i as f32 * 0.37).sin(), (i as f32 * 0.11).cos()))
            .collect();
        let mut x = src.clone();
        fft.forward(&mut x);
        fft.inverse(&mut x);
        for (a, b) in x.iter().zip(&src) {
            assert!((a - b).norm() < 1e-5);
        }
    }

    /// The SIMD scaling is bit-identical to scaling each complex value, at
    /// lengths below and above the dispatch threshold (including tails past
    /// the last whole vector), on every tier.
    fn inverse_scaling_matches_per_value_scaling<T: FftFloat>(bits: impl Fn(T) -> u64) {
        for tier in moose_simd::Tier::available() {
            moose_simd::with_tier(tier, || {
                for n in [1, 7, 64, 65, 67, 256, 263] {
                    let src: Vec<Complex<T>> = (0..n)
                        .map(|i| {
                            let i = i as f64;
                            let v = |x: f64| T::from_f64(x).unwrap_or_else(T::zero);
                            Complex::new(v((i * 0.37).sin()), v((i * 0.11).cos()))
                        })
                        .collect();
                    let mut fft = Fft::<T>::new(n);
                    let mut got = src.clone();
                    fft.inverse(&mut got);
                    let mut want = src.clone();
                    fft.inverse
                        .process_with_scratch(&mut want, &mut fft.scratch);
                    for (g, w) in got.iter().zip(&want) {
                        let w = *w * fft.scale;
                        assert_eq!(
                            (bits(g.re), bits(g.im)),
                            (bits(w.re), bits(w.im)),
                            "{tier:?} n={n}"
                        );
                    }
                }
            });
        }
    }

    #[test]
    fn inverse_scaling_matches_per_value_scaling_f32() {
        inverse_scaling_matches_per_value_scaling::<f32>(|x| u64::from(x.to_bits()));
    }

    #[test]
    fn inverse_scaling_matches_per_value_scaling_f64() {
        inverse_scaling_matches_per_value_scaling::<f64>(f64::to_bits);
    }

    #[test]
    fn an_impulse_is_flat() {
        let mut fft = Fft::<f64>::new(16);
        let mut x = vec![Complex::new(0.0, 0.0); 16];
        x[0] = Complex::new(1.0, 0.0);
        fft.forward(&mut x);
        assert!(
            x.iter()
                .all(|v| (v - Complex::new(1.0, 0.0)).norm() < 1e-12)
        );
    }
}
