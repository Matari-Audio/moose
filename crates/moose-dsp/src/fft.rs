//! Real and complex FFTs that own their scratch, so the transform itself never allocates.
//!
//! Each size is planned once per process, and every transform of it shares the tables. Planning
//! takes a lock and allocates, so it must not happen on the audio thread.

use std::sync::{Arc, LazyLock, Mutex, PoisonError};

pub use realfft::{ComplexToReal, FftError, RealToComplex};
pub use rustfft::num_complex::{Complex, Complex32, Complex64};
pub use rustfft::{Fft as Plan, FftNum};

/// The sample types an [`Fft`] runs at: `f32` and `f64`.
pub trait FftFloat: FftNum + crate::Float {
    /// `values[i] *= k`, through the runtime-dispatched SIMD kernel.
    #[doc(hidden)]
    fn scale(values: &mut [Complex<Self>], k: Self);
    #[doc(hidden)]
    fn planners() -> &'static Mutex<Planners<Self>>;
}

#[doc(hidden)]
pub struct Planners<T: FftNum> {
    complex: rustfft::FftPlanner<T>,
    real: realfft::RealFftPlanner<T>,
}

impl<T: FftNum> Planners<T> {
    fn new() -> Mutex<Self> {
        Mutex::new(Self {
            complex: rustfft::FftPlanner::new(),
            real: realfft::RealFftPlanner::new(),
        })
    }
}

fn plan<T: FftFloat, R>(make: impl FnOnce(&mut Planners<T>) -> R) -> R {
    make(&mut T::planners().lock().unwrap_or_else(PoisonError::into_inner))
}

/// The shared complex plan for `len` points, for code that keeps its own scratch.
#[must_use]
pub fn complex_forward<T: FftFloat>(len: usize) -> Arc<dyn Plan<T>> {
    plan(|p| p.complex.plan_fft_forward(len))
}

/// The way back from [`complex_forward`], which comes out `len` times too loud.
#[must_use]
pub fn complex_inverse<T: FftFloat>(len: usize) -> Arc<dyn Plan<T>> {
    plan(|p| p.complex.plan_fft_inverse(len))
}

/// The shared plan from `len` samples to `len / 2 + 1` bins, for code that keeps its own scratch.
#[must_use]
pub fn real_forward<T: FftFloat>(len: usize) -> Arc<dyn RealToComplex<T>> {
    plan(|p| p.real.plan_fft_forward(len))
}

/// The shared plan from `len / 2 + 1` bins to `len` samples, which come out `len` times too loud.
#[must_use]
pub fn real_inverse<T: FftFloat>(len: usize) -> Arc<dyn ComplexToReal<T>> {
    plan(|p| p.real.plan_fft_inverse(len))
}

impl FftFloat for f32 {
    fn planners() -> &'static Mutex<Planners<Self>> {
        static PLANNERS: LazyLock<Mutex<Planners<f32>>> = LazyLock::new(Planners::new);
        &PLANNERS
    }
    fn scale(values: &mut [Complex<Self>], k: Self) {
        moose_simd::ops::gain_block(bytemuck::cast_slice_mut(values), k);
    }
}

impl FftFloat for f64 {
    fn planners() -> &'static Mutex<Planners<Self>> {
        static PLANNERS: LazyLock<Mutex<Planners<f64>>> = LazyLock::new(Planners::new);
        &PLANNERS
    }
    fn scale(values: &mut [Complex<Self>], k: Self) {
        moose_simd::ops64::gain_block(bytemuck::cast_slice_mut(values), k);
    }
}

/// A complex FFT of one size, forward and inverse.
///
/// Forward uses `exp(-iωt)`; [`Fft::inverse`] uses `exp(+iωt)` and scales
/// by `1/N`, so `inverse(forward(x)) == x`.
#[derive(Clone)]
pub struct Fft<T: FftFloat> {
    forward: Arc<dyn Plan<T>>,
    inverse: Arc<dyn Plan<T>>,
    scratch: Vec<Complex<T>>,
    scale: T,
}

impl<T: FftFloat> Fft<T> {
    /// Plans both directions for `len` points. Allocates.
    #[must_use]
    pub fn new(len: usize) -> Self {
        let (forward, inverse) = plan(|p| {
            let planner = &mut p.complex;
            (planner.plan_fft_forward(len), planner.plan_fft_inverse(len))
        });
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

/// An FFT between `len` real samples and the `len / 2 + 1` bins from 0 Hz to half the sample rate.
/// It takes about half the time of a complex one.
#[derive(Clone)]
pub struct RealFft<T: FftFloat> {
    forward: Arc<dyn RealToComplex<T>>,
    inverse: Arc<dyn ComplexToReal<T>>,
    scratch: Vec<Complex<T>>,
    scale: T,
}

impl<T: FftFloat> RealFft<T> {
    /// Plans both directions for `len` samples. Allocates.
    #[must_use]
    pub fn new(len: usize) -> Self {
        let (forward, inverse) = (real_forward::<T>(len), real_inverse::<T>(len));
        let scratch = forward.get_scratch_len().max(inverse.get_scratch_len());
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

    /// Transforms `time` into `bins`. What is in `time` afterwards is of no use.
    ///
    /// # Panics
    /// If a length is not the planned one.
    pub fn forward(&mut self, time: &mut [T], bins: &mut [Complex<T>]) {
        let done = self
            .forward
            .process_with_scratch(time, bins, &mut self.scratch);
        assert!(done.is_ok(), "FFT buffers do not match their plan");
    }

    /// Transforms `bins` back into `time`, scaled by `1/len`. What is in `bins` afterwards is of
    /// no use. The first bin counts as real, and for an even length the last one too.
    ///
    /// # Panics
    /// If a length is not the planned one.
    pub fn inverse(&mut self, bins: &mut [Complex<T>], time: &mut [T]) {
        if let Some(first) = bins.first_mut() {
            first.im = T::zero();
        }
        if self.len().is_multiple_of(2)
            && let Some(last) = bins.last_mut()
        {
            last.im = T::zero();
        }
        let done = self
            .inverse
            .process_with_scratch(bins, time, &mut self.scratch);
        assert!(done.is_ok(), "FFT buffers do not match their plan");
        for x in time {
            *x = *x * self.scale;
        }
    }
}

impl<T: FftFloat> core::fmt::Debug for RealFft<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RealFft")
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
                            let v = |x: f64| <T as crate::Float>::from_f64(x);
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
