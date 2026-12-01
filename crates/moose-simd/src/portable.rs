//! Nightly `core::simd` over the same runtime [`Tier`](crate::Tier) as the
//! rest of the crate (feature `portable-simd`).
//!
//! Write a kernel once over `Simd<f32, LANES>`; [`dispatch!`] compiles it per
//! tier with that tier's target features and calls the one [`tier`] selects.
//! [`MulAdd::madd`] fuses wherever the enclosing function has FMA.
//!
//! ```ignore
//! moose_simd::dispatch! {
//!     pub fn soft_clip(buf: &mut [f32]) {
//!         // ... over `Simd<f32, LANES>` ...
//!     }
//! }
//! ```
//!
//! [`tier`]: crate::tier
#![allow(
    non_camel_case_types,
    reason = "lane-count type names follow `core::simd`"
)]

pub use crate::dispatch;
pub use core::simd::cmp::{SimdOrd, SimdPartialEq, SimdPartialOrd};
pub use core::simd::num::{SimdFloat, SimdInt, SimdUint};
pub use core::simd::{
    Mask, Simd, f32x4, f32x8, f32x16, f64x2, f64x4, f64x8, i32x4, i32x8, i32x16, u32x4, u32x8,
    u32x16,
};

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
    #![allow(clippy::float_cmp)]

    use super::*;
    use crate::{Tier, with_tier};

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
}
