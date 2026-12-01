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
//! - [`smooth`]: the one-pole smoother `y += (x - y)·c`.
//! - [`follower`]: attack/release envelope followers (meter ballistics).
//! - [`biquad`]: transposed direct form II sections, cookbook designs and
//!   BS.1770 K-weighting.
//! - [`svf`]: the trapezoidal (TPT) state-variable filter.
//! - [`window`]: Hann windows.
//! - `fft` (feature `fft`): planned complex FFTs with owned scratch.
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
#[cfg(feature = "fft")]
pub mod fft;
pub mod follower;
pub mod heap_array;
pub mod smooth;
pub mod svf;
pub mod time;
pub mod window;

pub use float::Float;
pub use heap_array::HeapArray;
pub use moose_simd as simd;

/// Zeroes `x` when it has decayed below `floor`, so rung-out state never
/// feeds subnormals to what follows (the audio thread runs without FTZ).
#[inline]
pub fn flush<T: Float>(x: &mut T, floor: T) {
    if x.abs() < floor {
        *x = T::ZERO;
    }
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
