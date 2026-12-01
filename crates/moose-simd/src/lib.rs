//! Runtime-dispatched SIMD block ops and transcendentals for audio.
//!
//! One CPU [`Tier`] is selected per process ([`initialize`] / [`tier`]) and
//! every op runs that tier's kernel: SSE2, SSE4.2, AVX2 + FMA or AVX-512 on
//! `x86_64`, NEON (with FMA) on `aarch64`, scalar elsewhere. Everything builds on
//! stable Rust with no dependencies; the `portable-simd` feature adds
//! [`portable`] (nightly `core::simd`) on top of the same [`Tier`].
//!
//! - [`ops`] / [`ops64`]: gain, scale, multiply, multiply-accumulate, mix,
//!   peak, finite clamp, stereo (de)interleave, 4×4 transpose.
//! - [`math`] / [`math64`]: `exp2`, `log2`, `exp`, `ln`, dB ↔ linear,
//!   `tanh`, `sin_cos`, `rsqrt`, `softplus`.
//! - [`vectorize`]: runs a [`Vectorize`] block at the selected tier, so
//!   plain lane loops in safe downstream code (filter banks) auto-vectorize.
//!
//! Ops are pure math: no allocation, locks or atomics beyond the one relaxed
//! tier load, so they are safe on the audio thread. Lengths are the
//! minimum of the slices passed; extra output elements are left untouched.
//!
//! ```
//! moose_simd::initialize(); // once, before audio starts
//! let src = [0.5_f32; 64];
//! let mut out = [0.0_f32; 64];
//! moose_simd::ops::scale_block(&mut out, &src, 2.0);
//! moose_simd::math::tanh_block(&mut out, &src);
//! assert!((out[0] - 0.5_f32.tanh()).abs() < 1e-6);
//! ```

#![allow(
    clippy::inline_always,
    reason = "kernels must inline into the `#[target_feature]` function dispatching them"
)]
#![cfg_attr(feature = "portable-simd", feature(portable_simd))]
#![cfg_attr(feature = "portable-simd", feature(core_intrinsics))]
#![cfg_attr(
    feature = "portable-simd",
    allow(internal_features, reason = "`fmuladd` has no stable spelling")
)]

/// `ops` / `ops64`, one element type each.
macro_rules! block_ops {
    ($t:ident) => {
        use crate::backend::dispatch;
        use crate::kernels::{AbsMax, ClampFinite, Gain, Mac, Mix, Mul, Scale};

        /// `buf[i] *= gain`, one element at a time (the reference for
        /// [`gain_block`]).
        #[inline]
        pub fn gain_block_scalar(buf: &mut [$t], gain: $t) {
            for s in buf {
                *s *= gain;
            }
        }

        /// `buf[i] *= gain`. Bit-identical to [`gain_block_scalar`].
        #[inline]
        pub fn gain_block(buf: &mut [$t], gain: $t) {
            if buf.len() < crate::DISPATCH_MIN_CHEAP {
                return gain_block_scalar(buf, gain);
            }
            dispatch(Gain(buf, gain));
        }

        /// `out[i] = src[i] * scale`, one element at a time.
        #[inline]
        pub fn scale_block_scalar(out: &mut [$t], src: &[$t], scale: $t) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s * scale;
            }
        }

        /// `out[i] = src[i] * scale`: copy and gain in one pass.
        /// Bit-identical to [`scale_block_scalar`].
        #[inline]
        pub fn scale_block(out: &mut [$t], src: &[$t], scale: $t) {
            if out.len().min(src.len()) < crate::DISPATCH_MIN_CHEAP {
                return scale_block_scalar(out, src, scale);
            }
            dispatch(Scale(out, src, scale));
        }

        /// `out[i] = a[i] * b[i]`, one element at a time.
        #[inline]
        pub fn mul_block_scalar(out: &mut [$t], a: &[$t], b: &[$t]) {
            for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
                *o = a * b;
            }
        }

        /// `out[i] = a[i] * b[i]`. Bit-identical to [`mul_block_scalar`].
        #[inline]
        pub fn mul_block(out: &mut [$t], a: &[$t], b: &[$t]) {
            if out.len().min(a.len()).min(b.len()) < crate::DISPATCH_MIN_CHEAP {
                return mul_block_scalar(out, a, b);
            }
            dispatch(Mul(out, a, b));
        }

        /// `out[i] += src[i] * scale`, one element at a time, unfused.
        #[inline]
        pub fn mac_block_scalar(out: &mut [$t], src: &[$t], scale: $t) {
            for (o, s) in out.iter_mut().zip(src) {
                *o += s * scale;
            }
        }

        /// `out[i] += src[i] * scale`. At AVX2, AVX-512 and NEON, blocks of
        /// [`DISPATCH_MIN_CHEAP`](crate::DISPATCH_MIN_CHEAP) or more fuse (one rounding)
        /// in their vector part; elsewhere, and in the scalar remainder, it
        /// is a multiply and an add.
        #[inline]
        pub fn mac_block(out: &mut [$t], src: &[$t], scale: $t) {
            if out.len().min(src.len()) < crate::DISPATCH_MIN_CHEAP {
                return mac_block_scalar(out, src, scale);
            }
            dispatch(Mac(out, src, scale));
        }

        /// `out[i] = a[i] * gain_a + b[i] * gain_b`, one element at a time,
        /// unfused.
        #[inline]
        pub fn mix_block_scalar(out: &mut [$t], a: &[$t], gain_a: $t, b: &[$t], gain_b: $t) {
            for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
                *o = a * gain_a + b * gain_b;
            }
        }

        /// `out[i] = a[i] * gain_a + b[i] * gain_b`, the dry/wet workhorse.
        /// Fused like [`mac_block`]: `fma(a, gain_a, b * gain_b)`.
        #[inline]
        pub fn mix_block(out: &mut [$t], a: &[$t], gain_a: $t, b: &[$t], gain_b: $t) {
            if out.len().min(a.len()).min(b.len()) < crate::DISPATCH_MIN_CHEAP {
                return mix_block_scalar(out, a, gain_a, b, gain_b);
            }
            dispatch(Mix(out, a, gain_a, b, gain_b));
        }

        /// `out[i] = src[i]`.
        #[inline]
        pub fn copy_block(out: &mut [$t], src: &[$t]) {
            let n = out.len().min(src.len());
            out[..n].copy_from_slice(&src[..n]);
        }

        /// `buf[i] = 0`.
        #[inline]
        pub fn zero_block(buf: &mut [$t]) {
            buf.fill(0.0);
        }

        /// `max |buf[i]|`. `0.0` for an empty slice and NaN if any element is
        /// NaN, so a meter flags a runaway plugin instead of showing an
        /// in-range peak. Always dispatched: the vector kernel wins from 16
        /// samples up.
        #[inline]
        #[must_use]
        pub fn abs_max_block(buf: &[$t]) -> $t {
            dispatch(AbsMax(buf))
        }

        /// Makes every sample safe to hand on: NaN becomes `0`, `±inf` and
        /// anything beyond `±limit` becomes `±limit`, subnormals become
        /// `+0` (a `-0` may also come back as `+0`). Branchless; `limit` must
        /// be positive and finite.
        #[inline]
        pub fn clamp_finite_block(buf: &mut [$t], limit: $t) {
            if buf.len() < crate::DISPATCH_MIN_CHEAP {
                use crate::backend::Kernel as _;
                return ClampFinite(buf, limit).run(crate::backend::scalar::<$t>());
            }
            dispatch(ClampFinite(buf, limit));
        }

        /// Splits `[l0, r0, l1, r1, ...]` into `left` and `right`, for the
        /// shortest of `left`, `right` and half of `interleaved`.
        #[inline]
        pub fn deinterleave_stereo(left: &mut [$t], right: &mut [$t], interleaved: &[$t]) {
            for ((l, r), lr) in left
                .iter_mut()
                .zip(right.iter_mut())
                .zip(interleaved.chunks_exact(2))
            {
                *l = lr[0];
                *r = lr[1];
            }
        }

        /// Writes `[l0, r0, l1, r1, ...]` from `left` and `right`.
        #[inline]
        pub fn interleave_stereo(interleaved: &mut [$t], left: &[$t], right: &[$t]) {
            for ((lr, l), r) in interleaved.chunks_exact_mut(2).zip(left).zip(right) {
                lr[0] = *l;
                lr[1] = *r;
            }
        }

        /// Transposes a 4×4 block in place: four channels of four frames
        /// become four frames of four channels, the `AoS` ↔ `SoA` step of a
        /// four-lane filter bank.
        #[inline]
        pub fn transpose_4x4(m: &mut [[$t; 4]; 4]) {
            let t = *m;
            *m = core::array::from_fn(|i| core::array::from_fn(|j| t[j][i]));
        }
    };
}

/// `math` / `math64`, one element type each.
macro_rules! math_ops {
    ($t:ident) => {
        use crate::backend::dispatch;
        use crate::kernels::{
            DbToLinear, Exp, Exp2, LinearToDb, Ln, Log2, Map, Rsqrt, SinCos, Softplus, Tanh,
        };

        /// `out[i] = 10^(src[i] / 20)`: dB to linear gain.
        #[inline]
        pub fn db_to_linear_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, DbToLinear));
        }

        /// [`db_to_linear_block`] through `libm`, one element at a time.
        #[inline]
        pub fn db_to_linear_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = (10.0 as $t).powf(s / 20.0);
            }
        }

        /// `out[i] = 20 log10(src[i])`: linear to dB. `-inf` for `±0`, NaN for
        /// negative input.
        #[inline]
        pub fn linear_to_db_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, LinearToDb));
        }

        /// [`linear_to_db_block`] through `libm`.
        #[inline]
        pub fn linear_to_db_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = 20.0 * s.log10();
            }
        }

        /// `out[i] = 2^src[i]`, including subnormal results.
        #[inline]
        pub fn exp2_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Exp2));
        }

        /// [`exp2_block`] through `libm`.
        #[inline]
        pub fn exp2_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s.exp2();
            }
        }

        /// `out[i] = log2(src[i])`, including subnormal input. `-inf` for
        /// `±0`, NaN for negative input.
        #[inline]
        pub fn log2_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Log2));
        }

        /// [`log2_block`] through `libm`.
        #[inline]
        pub fn log2_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s.log2();
            }
        }

        /// `out[i] = tanh(src[i])`, the soft-clip sigmoid. Exact sign,
        /// `tanh(x) = x` for tiny `x`, `±1` for `±inf`.
        #[inline]
        pub fn tanh_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Tanh));
        }

        /// [`tanh_block`] through `libm`.
        #[inline]
        pub fn tanh_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s.tanh();
            }
        }

        /// `out[i] = e^src[i]`, including subnormal results.
        #[inline]
        pub fn exp_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Exp));
        }

        /// [`exp_block`] through `libm`.
        #[inline]
        pub fn exp_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s.exp();
            }
        }

        /// `out[i] = ln(src[i])`, including subnormal input. `-inf` for
        /// `±0`, NaN for negative input.
        #[inline]
        pub fn ln_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Ln));
        }

        /// [`ln_block`] through `libm`.
        #[inline]
        pub fn ln_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s.ln();
            }
        }

        /// `sin[i], cos[i] = sin(src[i]), cos(src[i])`, for an oscillator
        /// or a pan law. Accurate for `|x|` up to `SIN_COS_RANGE` (module
        /// docs); beyond it the results stay in `[-1, 1]`. `±inf` gives NaN.
        #[inline]
        pub fn sin_cos_block(sin: &mut [$t], cos: &mut [$t], src: &[$t]) {
            dispatch(SinCos(sin, cos, src));
        }

        /// [`sin_cos_block`] through `libm`.
        #[inline]
        pub fn sin_cos_block_scalar(sin: &mut [$t], cos: &mut [$t], src: &[$t]) {
            for ((s, c), x) in sin.iter_mut().zip(cos.iter_mut()).zip(src) {
                (*s, *c) = x.sin_cos();
            }
        }

        /// `out[i] = 1 / sqrt(src[i])`. `inf` for `+0`, `-inf` for `-0`,
        /// NaN for negative input.
        #[inline]
        pub fn rsqrt_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Rsqrt));
        }

        /// [`rsqrt_block`] through `libm`.
        #[inline]
        pub fn rsqrt_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = 1.0 / s.sqrt();
            }
        }

        /// `out[i] = ln(1 + e^src[i])`, the smooth `ReLU`. Exactly `x` for
        /// large positive `x`, underflows to `+0` for large negative `x`.
        #[inline]
        pub fn softplus_block(out: &mut [$t], src: &[$t]) {
            dispatch(Map(out, src, Softplus));
        }

        /// [`softplus_block`] through `libm`, in the stable form
        /// `max(x, 0) + ln_1p(e^-|x|)`.
        #[inline]
        pub fn softplus_block_scalar(out: &mut [$t], src: &[$t]) {
            for (o, s) in out.iter_mut().zip(src) {
                *o = s.max(0.0) + (-s.abs()).exp().ln_1p();
            }
        }
    };
}

mod backend;
mod kernels;
#[cfg(target_arch = "aarch64")]
mod neon;
mod runtime;
#[cfg(target_arch = "x86_64")]
mod x86;

pub mod math;
pub mod math64;
pub mod ops;
pub mod ops64;
#[cfg(feature = "portable-simd")]
pub mod portable;

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
pub use runtime::with_tier;

/// Blocks shorter than this run the cheap gain/scale/mul/mac/mix ops as
/// plain loops. Measured with `tests/tier_perf.rs` on Zen 4: a dispatched
/// call loses at 16-32 samples on every tier (0.5-0.85x) and breaks even
/// around 64, so the crossover sits between 64 and 128. They also stay
/// plain loops at the SSE tiers, where LLVM already vectorizes them. The
/// transcendentals and `abs_max_block` always dispatch: they win at every
/// DAW sub-block size. `clamp_finite_block` follows the cheap ops.
pub const DISPATCH_MIN_CHEAP: usize = 128;
pub use backend::{Vectorize, vectorize};
pub use runtime::{Tier, initialize, tier};
