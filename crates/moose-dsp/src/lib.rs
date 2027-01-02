#![forbid(unsafe_code)]
// Sample indices and FFT sizes stay far below 2^23.
#![allow(clippy::cast_precision_loss)]
// Filter banks index their lanes `0..LANES` across several arrays at once.
#![allow(clippy::needless_range_loop)]
// The banks' lane loops must inline into `moose_simd::vectorize`'s
// per-tier `#[target_feature]` functions to vectorize at that tier.
#![allow(clippy::inline_always)]

//! Realtime-safe DSP primitives shared by Matari plugins.
//!
//! Everything allocates, if at all, only when it is built; the per-sample
//! and per-block calls never allocate, lock or panic. Filters and smoothers
//! are generic over [`Float`] (`f32` and `f64`) and do their arithmetic in
//! the order the plugins that share them always did, so moving a plugin onto
//! this crate does not move a single output bit.
//!
//! - [`time`]: one-pole time constants, `exp(-1/τ)` and `1 - exp(-1/τ)`.
//! - [`smooth`]: one-pole smoothers (`OnePole`, `OnePoleBank`) and sample-counted
//!   ramps (`LinearRamp`, `LogRamp`).
//! - [`dc`]: one-pole DC blocking high-pass filter.
//! - [`delay`]: power-of-two ring-buffer delay lines (`DelayLine`, `FixedRing`)
//!   with linear and 4-point cubic Hermite interpolation.
//! - [`fast_math`]: branchless scalar `fast_exp2`, `exp2_f32`, `pow10_f32`,
//!   `fast_log2`, and `smoothstep`.
//! - [`follower`]: attack/release envelope followers (meter ballistics).
//! - [`biquad`]: transposed direct form II sections, cookbook designs,
//!   4th-order Linkwitz-Riley crossovers (`Lr4`, `Lr4Pair`), zero-phase
//!   Butterworth filtering, and BS.1770 K-weighting.
//! - [`svf`]: the trapezoidal (TPT) state-variable filter and orthonormal
//!   `O(3)` port-balanced scattering stage (`O3Svf`).
//! - [`poisson`]: `O(M)` weighted tridiagonal screened-Poisson M-matrix
//!   smoother (`ScreenedPoisson`) and (under `fft`) `2x`-padded doubly-positive
//!   Fejér spectral gain projector (`FejerProjector`).
//! - [`resample`]: realtime-safe Kaiser-windowed polyphase sinc resampler
//!   (`PolyphaseResampler`, `resample_mono`, `resample_planar`).
//! - [`window`]: Hann, Blackman-Harris and Kaiser windows.
//! - `fft` (feature `fft`): real and complex FFTs whose plans are made once per size.
//! - `overlap` (feature `fft`): real-time overlap-add.
//! - [`output`]: click-free FX output stage (`OutputStage`, `OutputTargets`)
//!   with bypass crossfade, delta audition, polarity flip, trim gain, and
//!   post-bypass mono summing.
//! - [`note`] and [`rng`]: names of notes, and random numbers.
//! - [`simd`]: `moose-simd`'s runtime-dispatched block ops and
//!   transcendentals, for block-rate code next to these primitives.
//!
//! The banks ([`biquad::BiquadBank`], [`svf::SvfBank`],
//! [`smooth::OnePoleBank`], [`follower::FollowerBank`]) run `LANES`
//! independent filters with their state stored lane by lane. Their block
//! calls run once per block under [`moose_simd::vectorize`], so the lane
//! loops vectorize at the CPU's tier, and every lane matches its one-lane
//! type bit for bit on every tier.

mod float;

pub mod biquad;
pub mod dc;
pub mod delay;
pub mod fast_math;
#[cfg(feature = "fft")]
pub mod fft;
pub mod follower;
pub mod heap_array;
pub mod note;
pub mod output;
#[cfg(feature = "fft")]
pub mod overlap;
pub mod poisson;
pub mod resample;
pub mod rng;
pub mod smooth;
pub mod svf;
pub mod time;
pub mod window;

pub use float::Float;
pub use heap_array::HeapArray;
pub use moose_simd as simd;
pub use output::{OutputStage, OutputTargets};

/// Zeroes `x` when it has decayed below `floor`, so rung-out state never
/// feeds subnormals to what follows (the audio thread runs without FTZ).
#[inline]
pub fn flush<T: Float>(x: &mut T, floor: T) {
    if x.abs() < floor {
        *x = T::ZERO;
    }
}

/// Converts decibels to linear amplitude (`10^(db / 20)`).
#[inline]
#[must_use]
pub fn db_to_gain<T: Float>(db: T) -> T {
    T::from_f64(10.0).powf(db * T::from_f64(0.05))
}

/// Converts linear amplitude to decibels (`20 * log10(max(gain, floor))`).
/// Clamps non-positive values at `1e-12` (-240 dB) to avoid `-inf` / `NaN`.
#[inline]
#[must_use]
pub fn gain_to_db<T: Float>(gain: T) -> T {
    T::from_f64(20.0) * gain.max(T::from_f64(1e-12)).log10()
}

/// Converts a MIDI note number (69.0 = A4 = 440 Hz) to frequency in Hz.
#[inline]
#[must_use]
pub fn midi_to_hz<T: Float>(midi: T) -> T {
    T::from_f64(440.0) * ((midi - T::from_f64(69.0)) / T::from_f64(12.0)).exp2()
}

/// Converts a positive frequency in Hz to a MIDI note number (440 Hz = 69.0).
/// Clamps non-positive inputs at `1e-6` Hz to avoid `-inf` / `NaN`.
#[inline]
#[must_use]
pub fn hz_to_midi<T: Float>(hz: T) -> T {
    T::from_f64(69.0) + T::from_f64(12.0) * (hz.max(T::from_f64(1e-6)) / T::from_f64(440.0)).log2()
}

/// `frames` samples of `channels`, at most: the shortest channel.
fn frames<T>(channels: &[&mut [T]]) -> usize {
    channels.iter().map(|c| c.len()).min().unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod test_util {
    /// Deterministic values in `[-1, 1)`.
    pub fn noise(n: usize, seed: u64) -> Vec<f32> {
        let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                #[allow(clippy::cast_possible_truncation)]
                let v = (s >> 40) as f32 / (1_u64 << 23) as f32 - 1.0;
                v
            })
            .collect()
    }

    /// Block lengths: empty, short, odd and longer than any vector.
    pub const LENGTHS: [usize; 6] = [0, 1, 7, 64, 129, 527];
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn db_gain_round_trips_and_clamps_zero() {
        assert!((db_to_gain(0.0_f64) - 1.0).abs() < 1e-12);
        assert!((db_to_gain(-6.020_599_913_279_624_f64) - 0.5).abs() < 1e-12);
        assert!((gain_to_db(db_to_gain(-18.0_f32)) + 18.0).abs() < 1e-4);
        assert!(gain_to_db(0.0_f32).is_finite());
        assert!(gain_to_db(-1.0_f64).is_finite());
    }

    #[test]
    fn midi_hz_round_trips_and_clamps_zero() {
        assert!((midi_to_hz(69.0_f64) - 440.0).abs() < 1e-12);
        assert!((midi_to_hz(81.0_f64) - 880.0).abs() < 1e-12);
        assert!((hz_to_midi(midi_to_hz(60.0_f32)) - 60.0).abs() < 1e-4);
        assert!(hz_to_midi(0.0_f32).is_finite());
    }
}
