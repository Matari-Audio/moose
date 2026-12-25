//! Nightly `core::simd` over the same runtime [`Tier`](crate::Tier) as the
//! rest of the crate (feature `portable-simd`).
//!
//! Write a kernel once over `Simd<f32, LANES>` or the ergonomic wrappers in
//! [`lanes`]; [`dispatch!`] compiles it per tier with that tier's target
//! features and calls the one [`tier`] selects. [`MulAdd::madd`] fuses
//! wherever the enclosing function has FMA.
//!
//! [`math`] provides lane-wise `exp`, `exp2`, `ln`, `log2`, `sin_cos`,
//! `rsqrt_f32x4`/`8`/`16`, `round_ties_even`, and [`softplus`] provides
//! producer-prepared quintic `ln(1 + exp(x))` on `Simd<f64, N>`.
//!
//! [`tier`]: crate::tier
#![allow(
    non_camel_case_types,
    reason = "lane-count type names follow `core::simd`"
)]

mod exp2_table;
pub mod lanes;
pub mod math;
pub mod softplus;

pub use crate::dispatch;
pub use core::simd::cmp::{SimdOrd, SimdPartialEq, SimdPartialOrd};
pub use core::simd::num::{SimdFloat, SimdInt, SimdUint};
pub use core::simd::{
    Mask, Simd, f32x4, f32x8, f32x16, f64x2, f64x4, f64x8, i32x4, i32x8, i32x16, u32x4, u32x8,
    u32x16,
};
pub use math::{
    PortableMath, clamp, exp, exp2, ln, log2, round_ties_even, rsqrt_f32x4, rsqrt_f32x8,
    rsqrt_f32x16, sin_cos, sin_cos_f32,
};
pub use softplus::{evaluate as softplus_f64, prepare as prepare_softplus};

/// Compiles a function once per [`Tier`](crate::Tier) and calls the
/// selected one. The body sees `const LANES: usize`, the tier's `f32` lane
/// count (4, 8 or 16). `max = Tier::Avx2;` caps one kernel below the
/// process-wide tier. Dispatch per block, outside sample loops.
#[macro_export]
macro_rules! dispatch {
    (
        @kernel [$max:path]
        $(#[$meta:meta])*
        $vis:vis fn $name:ident $(<$($lt:lifetime),*>)? ($($arg:ident : $ty:ty),* $(,)?) $(-> $ret:ty)?
        $body:block
    ) => {
        $(#[$meta])*
        $vis fn $name $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? {
            #[inline(always)]
            fn body<$($($lt,)*)? const LANES: usize>($($arg: $ty),*) $(-> $ret)? $body
            match $crate::tier().min($max) {
                #[cfg(target_arch = "x86_64")]
                $crate::Tier::Avx512 => {
                    #[target_feature(enable = "avx512f,avx512vl,avx512dq,avx512bw,avx2,fma")]
                    fn avx512 $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? { body::<16>($($arg),*) }
                    // SAFETY: `tier` returns only tiers this CPU supports.
                    unsafe { avx512($($arg),*) }
                }
                #[cfg(target_arch = "x86_64")]
                $crate::Tier::Avx2 => {
                    #[target_feature(enable = "avx2,fma")]
                    fn avx2 $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? { body::<8>($($arg),*) }
                    // SAFETY: `tier` returns only tiers this CPU supports.
                    unsafe { avx2($($arg),*) }
                }
                #[cfg(target_arch = "x86_64")]
                $crate::Tier::Sse42 => {
                    #[target_feature(enable = "sse4.1,sse4.2")]
                    fn sse42 $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? { body::<4>($($arg),*) }
                    // SAFETY: `tier` returns only tiers this CPU supports.
                    unsafe { sse42($($arg),*) }
                }
                _ => body::<4>($($arg),*),
            }
        }
    };
    (max = $max:path; $($rest:tt)*) => {
        $crate::dispatch! { @kernel [$max] $($rest)* }
    };
    ($($rest:tt)*) => {
        $crate::dispatch! { @kernel [$crate::Tier::Avx512] $($rest)* }
    };
}

/// `a * b + c`, fused where the enclosing function has FMA and a separate
/// multiply and add where it has not (never a software `fma` call).
pub trait MulAdd: Sized {
    #[must_use]
    fn madd(self, b: Self, c: Self) -> Self;
}

impl MulAdd for f32 {
    #[inline(always)]
    fn madd(self, b: Self, c: Self) -> Self {
        core::intrinsics::fmuladd(self, b, c)
    }
}

impl MulAdd for f64 {
    #[inline(always)]
    fn madd(self, b: Self, c: Self) -> Self {
        core::intrinsics::fmuladd(self, b, c)
    }
}

impl<const N: usize> MulAdd for Simd<f32, N> {
    #[inline(always)]
    fn madd(self, b: Self, c: Self) -> Self {
        // SAFETY: lane-wise float arithmetic on vectors of one length.
        unsafe { core::intrinsics::simd::simd_relaxed_fma(self, b, c) }
    }
}

impl<const N: usize> MulAdd for Simd<f64, N> {
    #[inline(always)]
    fn madd(self, b: Self, c: Self) -> Self {
        // SAFETY: lane-wise float arithmetic on vectors of one length.
        unsafe { core::intrinsics::simd::simd_relaxed_fma(self, b, c) }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, clippy::cast_precision_loss)]

    use super::*;
    use crate::{Tier, with_tier};

    fn relative(a: f64, b: f64) -> f64 {
        (a - b).abs() / b.abs().max(1e-30)
    }

    crate::dispatch! {
        fn lanes() -> usize {
            LANES
        }
    }

    crate::dispatch! {
        max = Tier::Avx2;
        fn capped_lanes() -> usize {
            LANES
        }
    }

    crate::dispatch! {
        fn axpy<'a>(out: &'a mut [f32], x: &'a [f32], k: f32) {
            let k = Simd::<f32, LANES>::splat(k);
            for (o, x) in out.chunks_exact_mut(LANES).zip(x.chunks_exact(LANES)) {
                let r = Simd::<f32, LANES>::from_slice(x).madd(k, Simd::from_slice(o));
                o.copy_from_slice(r.as_array());
            }
        }
    }

    #[test]
    fn dispatch_follows_the_tier_and_its_cap() {
        for tier in Tier::available() {
            with_tier(tier, || {
                let want = if cfg!(target_arch = "x86_64") {
                    tier.f32_lanes()
                } else {
                    4
                };
                assert_eq!(lanes(), want, "{tier:?}");
                assert_eq!(capped_lanes(), want.min(8), "{tier:?}");
                let x: Vec<f32> = (0..64_u8).map(|i| f32::from(i) * 0.1).collect();
                let mut out = vec![1.0; 64];
                axpy(&mut out, &x, 0.5);
                for (o, x) in out.iter().zip(&x) {
                    assert!((o - (x * 0.5 + 1.0)).abs() <= 1e-6);
                }
            });
        }
    }

    crate::dispatch! {
        /// Lanes above `limit`, counted with integer and mask lanes.
        fn count_above(x: &[f32], limit: f32) -> i32 {
            // A true mask lane is -1 as an integer.
            let mut n = Simd::<i32, LANES>::splat(0);
            for c in x.chunks_exact(LANES) {
                n -= Simd::<f32, LANES>::from_slice(c).simd_gt(Simd::splat(limit)).to_simd();
            }
            n.reduce_sum()
        }
    }

    #[test]
    fn integer_lanes_and_comparisons_follow_the_tier() {
        let x: Vec<f32> = (0..64_u8).map(f32::from).collect();
        for tier in Tier::available() {
            with_tier(tier, || assert_eq!(count_above(&x, 31.5), 32, "{tier:?}"));
        }
        let v = i32x8::from_array([-3, 1, 4, -1, 5, -9, 2, 6]);
        assert_eq!(v.abs().reduce_max(), 9);
        assert!(u32x4::splat(3).simd_lt(u32x4::splat(4)).all());
        assert_eq!(i32x4::splat(-1).simd_max(i32x4::splat(2)), i32x4::splat(2));
        assert_eq!(f32x4::splat(-2.0).abs(), f32x4::splat(2.0));
    }

    #[test]
    fn madd_is_a_multiply_add() {
        assert_eq!(2.0_f32.madd(3.0, 1.0), 7.0);
        assert_eq!(2.0_f64.madd(3.0, 1.0), 7.0);
        let v = f32x8::splat(2.0).madd(f32x8::splat(3.0), f32x8::splat(1.0));
        assert_eq!(v, f32x8::splat(7.0));
        let v = f64x4::splat(2.0).madd(f64x4::splat(3.0), f64x4::splat(1.0));
        assert_eq!(v, f64x4::splat(7.0));
    }

    #[test]
    fn portable_f32_math_tracks_std_across_tiers() {
        for tier in Tier::available() {
            with_tier(tier, || {
                for i in -4000..4000 {
                    let x = i as f32 * 0.021;
                    let v = lanes::f32x8::splat(x);
                    assert!(
                        relative(f64::from(v.exp().to_array()[0]), f64::from(x.exp())) < 3e-7,
                        "{tier:?} exp {x}"
                    );
                    assert!(
                        relative(f64::from(v.exp2().to_array()[0]), f64::from(x.exp2())) < 3e-7,
                        "{tier:?} exp2 {x}"
                    );
                    let (sin_v, cos_v) = v.sin_cos();
                    assert!(
                        (sin_v.to_array()[0] - x.sin()).abs() < 3e-7,
                        "{tier:?} sin {x}"
                    );
                    assert!(
                        (cos_v.to_array()[0] - x.cos()).abs() < 3e-7,
                        "{tier:?} cos {x}"
                    );
                    let p = x.abs() + 1e-3;
                    let lnv = lanes::f32x8::splat(p).ln().to_array()[0];
                    assert!(
                        relative(f64::from(lnv), f64::from(p.ln())) < 3e-7
                            || (lnv - p.ln()).abs() < 2e-7,
                        "{tier:?} ln {p}"
                    );
                    let l2v = lanes::f32x8::splat(p).log2().to_array()[0];
                    assert!(
                        relative(f64::from(l2v), f64::from(p.log2())) < 3e-7
                            || (l2v - p.log2()).abs() < 2e-7,
                        "{tier:?} log2 {p}"
                    );
                }
                assert_eq!(lanes::f32x8::ZERO.ln().to_array()[0], f32::NEG_INFINITY);
                assert!(lanes::f32x8::splat(-1.0).ln().to_array()[0].is_nan());
                assert_eq!(lanes::f32x8::ZERO.log2().to_array()[0], f32::NEG_INFINITY);
                assert!(lanes::f32x8::splat(-1.0).log2().to_array()[0].is_nan());
            });
        }
    }

    #[test]
    fn portable_rsqrt_tracks_exact_across_all_widths_and_tiers() {
        for tier in Tier::available() {
            with_tier(tier, || {
                let mut x = 1.0e-12_f32;
                while x < 1.0e12 {
                    let expected = 1.0 / f64::from(x).sqrt();
                    let g4 = f64::from(rsqrt_f32x4(Simd::splat(x)).to_array()[0]);
                    let g8 = f64::from(rsqrt_f32x8(Simd::splat(x)).to_array()[0]);
                    let g16 = f64::from(rsqrt_f32x16(Simd::splat(x)).to_array()[0]);
                    assert!(relative(g4, expected) < 2.0e-6, "{tier:?} rsqrt4({x})");
                    assert!(relative(g8, expected) < 2.0e-6, "{tier:?} rsqrt8({x})");
                    assert!(relative(g16, expected) < 2.0e-6, "{tier:?} rsqrt16({x})");
                    x *= 1.031_25;
                }
            });
        }
    }

    #[test]
    fn portable_f64_math_and_softplus_track_std_across_tiers() {
        prepare_softplus();
        for tier in Tier::available() {
            with_tier(tier, || {
                for i in -2000..2000 {
                    let x = f64::from(i) * 0.0173;
                    let v = lanes::f64x4::splat(x);
                    assert!(
                        relative(v.exp().to_array()[0], x.exp()) < 2e-15,
                        "{tier:?} exp {x}"
                    );
                    let (sin_v, cos_v) = v.sin_cos();
                    assert!((sin_v.to_array()[0] - x.sin()).abs() < 2e-15);
                    assert!((cos_v.to_array()[0] - x.cos()).abs() < 2e-15);
                    let p = x.abs() + 1e-6;
                    assert!((lanes::f64x4::splat(p).ln().to_array()[0] - p.ln()).abs() < 4e-15);
                    let sp = v.softplus().to_array()[0];
                    let sp_want = x.max(0.0) + (-x.abs()).exp().ln_1p();
                    assert!((sp - sp_want).abs() <= 1.5e-14, "{tier:?} softplus {x}");
                }
            });
        }
    }

    #[test]
    fn portable_math_edge_inputs_nan_exp2_and_large_rsqrt() {
        for tier in Tier::available() {
            with_tier(tier, || {
                // exp2 stays finite across [127.5, 128.0) instead of producing spurious +inf.
                for x in [127.49_f32, 127.5, 127.99] {
                    let y = lanes::f32x4::splat(x).exp2().to_array()[0];
                    assert!(y.is_finite() && y > 0.0, "{tier:?} exp2({x}) = {y}");
                }
                // ln and log2 propagate NaN instead of clamping to MIN_POSITIVE.
                assert!(lanes::f32x4::splat(f32::NAN).ln().to_array()[0].is_nan());
                assert!(lanes::f32x4::splat(f32::NAN).log2().to_array()[0].is_nan());
                assert!(lanes::f64x4::splat(f64::NAN).ln().to_array()[0].is_nan());
                // rsqrt stays accurate for large v > 2^126 (no r*r FTZ underflow).
                let big = 1.0e38_f32;
                let expected = 1.0_f64 / f64::from(big).sqrt();
                assert!(
                    relative(
                        f64::from(rsqrt_f32x4(Simd::splat(big)).to_array()[0]),
                        expected
                    ) < 2.0e-6
                );
                assert!(
                    relative(
                        f64::from(rsqrt_f32x8(Simd::splat(big)).to_array()[0]),
                        expected
                    ) < 2.0e-6
                );
                assert!(
                    relative(
                        f64::from(rsqrt_f32x16(Simd::splat(big)).to_array()[0]),
                        expected
                    ) < 2.0e-6
                );
            });
        }
    }
}
