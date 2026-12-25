//! Lane-wise portable SIMD math (`exp`, `exp2`, `ln`, `log2`, `sin_cos`,
//! `rsqrt`, `softplus`, `round_ties_even`) designed to inline into
//! [`crate::dispatch!`] bodies across SSE2, SSE4.2, AVX2+FMA, AVX-512, and NEON.

#![allow(
    clippy::many_single_char_names,
    clippy::similar_names,
    reason = "Cephes polynomial algebra uses standard mathematical notation"
)]

use super::MulAdd;
use super::exp2_table;
use core::simd::cmp::{SimdPartialEq, SimdPartialOrd};
use core::simd::num::{SimdFloat, SimdInt, SimdUint};
use core::simd::{Select, Simd};
use std::simd::StdFloat;

/// Hardware-style clamp: compare-selects lower to bare `max`/`min` where
/// `simd_clamp` would add NaN fix-ups on x86.
#[inline(always)]
#[must_use]
pub fn clamp<T: SimdPartialOrd + Copy>(x: T, low: T, high: T) -> T
where
    T::Mask: Select<T>,
{
    let x = x.simd_gt(low).select(x, low);
    x.simd_lt(high).select(x, high)
}

/// Horner's rule over `coefficients`, highest power first.
#[inline(always)]
fn horner<T: MulAdd + Copy, const K: usize>(x: T, coefficients: [T; K]) -> T {
    let mut p = coefficients[0];
    for &c in &coefficients[1..] {
        p = p.madd(x, c);
    }
    p
}

/// Sealed trait for lane-wise portable SIMD transcendentals on `Simd<f32, N>`
/// and `Simd<f64, N>`.
pub trait PortableMath: Sized {
    /// Natural exponential `e^x`.
    #[must_use]
    fn exp(self) -> Self;
    /// Base-2 exponential `2^x`.
    #[must_use]
    fn exp2(self) -> Self;
    /// Natural logarithm `ln(x)`.
    #[must_use]
    fn ln(self) -> Self;
    /// Base-2 logarithm `log2(x)`.
    #[must_use]
    fn log2(self) -> Self;
    /// Simultaneous `(sin(x), cos(x))`.
    #[must_use]
    fn sin_cos(self) -> (Self, Self);
    /// Round to nearest integer, ties to even.
    #[must_use]
    fn round_ties_even(self) -> Self;
}

/// Lane-wise natural exponential `e^x`.
#[inline(always)]
#[must_use]
pub fn exp<T: PortableMath>(x: T) -> T {
    x.exp()
}

/// Lane-wise base-2 exponential `2^x`.
#[inline(always)]
#[must_use]
pub fn exp2<T: PortableMath>(x: T) -> T {
    x.exp2()
}

/// Lane-wise natural logarithm `ln(x)`.
#[inline(always)]
#[must_use]
pub fn ln<T: PortableMath>(x: T) -> T {
    x.ln()
}

/// Lane-wise base-2 logarithm `log2(x)`.
#[inline(always)]
#[must_use]
pub fn log2<T: PortableMath>(x: T) -> T {
    x.log2()
}

/// Lane-wise `(sin(x), cos(x))`.
#[inline(always)]
#[must_use]
pub fn sin_cos<T: PortableMath>(x: T) -> (T, T) {
    x.sin_cos()
}

/// Lane-wise round to nearest, ties to even.
#[inline(always)]
#[must_use]
pub fn round_ties_even<T: PortableMath>(x: T) -> T {
    x.round_ties_even()
}

/// Vector `sin_cos` over any `Simd<f32, N>` using Estrin Cephes polynomials.
#[inline(always)]
#[must_use]
pub fn sin_cos_f32<const N: usize>(x: Simd<f32, N>) -> (Simd<f32, N>, Simd<f32, N>) {
    sin_cos(x)
}

/// Pipelined hardware reciprocal square root (`rsqrt` + Newton-Raphson FMA)
/// over 4 `f32` lanes.
///
/// Uses SSE `_mm_rsqrt_ps` + 1 NR FMA (~22.8 bits / -137 dB) on `x86_64`,
/// NEON `vrsqrteq_f32` + 2 NR steps (~23.5 bits) on `aarch64`, and
/// `1.0 / sqrt(x)` elsewhere. Caller must ensure every lane is `> 0`.
#[inline(always)]
#[must_use]
pub fn rsqrt_f32x4(v: Simd<f32, 4>) -> Simd<f32, 4> {
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::{__m128, _mm_rsqrt_ps};
        // SAFETY: SSE1 is mandatory on x86_64; LLVM VEX-encodes under AVX/AVX-512.
        let r = Simd::<f32, 4>::from(unsafe { _mm_rsqrt_ps(__m128::from(v)) });
        let half_x = v * Simd::splat(0.5);
        r * ((-half_x) * r).madd(r, Simd::splat(1.5))
    }
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{float32x4_t, vmulq_f32, vrsqrteq_f32, vrsqrtsq_f32};
        // SAFETY: NEON is mandatory on aarch64; 2 NR steps reach ~23.5 bits.
        unsafe {
            let x: float32x4_t = v.into();
            let mut r = vrsqrteq_f32(x);
            r = vmulq_f32(r, vrsqrtsq_f32(vmulq_f32(x, r), r));
            r = vmulq_f32(r, vrsqrtsq_f32(vmulq_f32(x, r), r));
            r.into()
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Simd::splat(1.0) / v.sqrt()
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn rsqrt_f32x8_avx2(v: Simd<f32, 8>) -> Simd<f32, 8> {
    use core::arch::x86_64::{__m256, _mm256_rsqrt_ps};
    let r = Simd::<f32, 8>::from(_mm256_rsqrt_ps(__m256::from(v)));
    let half_x = v * Simd::splat(0.5);
    r * ((-half_x) * r).madd(r, Simd::splat(1.5))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx2,fma")]
#[inline]
unsafe fn rsqrt_f32x16_avx512(v: Simd<f32, 16>) -> Simd<f32, 16> {
    use core::arch::x86_64::{__m512, _mm512_rsqrt14_ps};
    let r = Simd::<f32, 16>::from(_mm512_rsqrt14_ps(__m512::from(v)));
    let half_x = v * Simd::splat(0.5);
    r * ((-half_x) * r).madd(r, Simd::splat(1.5))
}

/// Pipelined hardware reciprocal square root (`rsqrt` + NR FMA) over 8 `f32` lanes.
///
/// Runtime-dispatches via [`crate::tier`] to AVX2 `_mm256_rsqrt_ps` (inlining
/// directly inside `dispatch!` AVX2/AVX-512 bodies without compile-time
/// `#[cfg(target_feature = "avx")]`), falling back to two 4-lane calls on
/// SSE2/SSE4.2/NEON. Caller must ensure every lane is `> 0`.
#[inline(always)]
#[must_use]
pub fn rsqrt_f32x8(v: Simd<f32, 8>) -> Simd<f32, 8> {
    #[cfg(target_arch = "x86_64")]
    if crate::tier() >= crate::Tier::Avx2 {
        // SAFETY: `crate::tier()` only returns `Avx2` or higher when this CPU supports AVX2 + FMA.
        return unsafe { rsqrt_f32x8_avx2(v) };
    }
    let a = v.to_array();
    let lo = rsqrt_f32x4(Simd::from_array([a[0], a[1], a[2], a[3]])).to_array();
    let hi = rsqrt_f32x4(Simd::from_array([a[4], a[5], a[6], a[7]])).to_array();
    Simd::from_array([lo[0], lo[1], lo[2], lo[3], hi[0], hi[1], hi[2], hi[3]])
}

/// Pipelined hardware reciprocal square root (`rsqrt` + NR FMA) over 16 `f32` lanes.
///
/// Runtime-dispatches via [`crate::tier`] to AVX-512 `_mm512_rsqrt14_ps` (14-bit
/// seed + 1 NR FMA -> full `f32` accuracy), AVX2 `2 × _mm256_rsqrt_ps`, or
/// `4 × rsqrt_f32x4`. Caller must ensure every lane is `> 0`.
#[inline(always)]
#[must_use]
pub fn rsqrt_f32x16(v: Simd<f32, 16>) -> Simd<f32, 16> {
    #[cfg(target_arch = "x86_64")]
    if crate::tier() >= crate::Tier::Avx512 {
        // SAFETY: `crate::tier()` only returns `Avx512` when this CPU supports AVX-512F + AVX2 + FMA.
        return unsafe { rsqrt_f32x16_avx512(v) };
    }
    let a = v.to_array();
    let lo = rsqrt_f32x8(Simd::from_array([
        a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7],
    ]))
    .to_array();
    let hi = rsqrt_f32x8(Simd::from_array([
        a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15],
    ]))
    .to_array();
    Simd::from_array([
        lo[0], lo[1], lo[2], lo[3], lo[4], lo[5], lo[6], lo[7], hi[0], hi[1], hi[2], hi[3], hi[4],
        hi[5], hi[6], hi[7],
    ])
}

impl<const N: usize> PortableMath for Simd<f32, N> {
    #[inline(always)]
    fn exp(self) -> Self {
        let s = Self::splat;
        let x = clamp(self, s(-88.376_26), s(88.376_26));
        let n = (x * s(core::f32::consts::LOG2_E) + s(0.5)).floor();
        let x = x - n * s(0.693_359_4) - n * s(-2.121_944_4e-4);
        let z = x * x;
        let z2 = z * z;
        // Estrin evaluation of the degree-5 Cephes polynomial: cuts FMA
        // dependency depth from 5 serial stages to 3 stages.
        let a = s(1.666_666_5e-1).madd(x, s(5.0e-1));
        let b = s(8.333_452e-3).madd(x, s(4.166_579_6e-2));
        let c = s(1.987_569_1e-4).madd(x, s(1.398_199_9e-3));
        let p = c.madd(z2, b.madd(z, a));
        let y = p.madd(z, x + s(1.0));
        // SAFETY: the clamp keeps `n` within [-128, 128].
        let bits = (unsafe { n.to_int_unchecked::<i32>() } + Simd::splat(127)) << Simd::splat(23);
        let result = y * Self::from_bits(bits.cast::<u32>());
        // Below the clamp the true value underflows; keep it exactly zero.
        self.simd_lt(s(-88.376_26)).select(s(0.0), result)
    }

    #[inline(always)]
    fn exp2(self) -> Self {
        // Direct base-2 Estrin minimax on [-0.5, 0.5]: eliminates the
        // `x * LN_2` -> `x * LOG2_E` round-trip and halves FMA chain depth.
        let s = Self::splat;
        let x = clamp(self, s(-126.999_99), s(127.499_99));
        let n = (x + s(0.5)).floor();
        let f = x - n;
        let f2 = f * f;
        let f4 = f2 * f2;
        let a = s(6.931_472e-1).madd(f, s(1.0));
        let b = s(5.550_411e-2).madd(f, s(2.402_265e-1));
        let c = s(1.540_353e-4).madd(f2, s(1.333_355_8e-3).madd(f, s(9.618_129e-3)));
        let y = c.madd(f4, b.madd(f2, a));
        // SAFETY: clamp keeps `n` in [-127, 127], so `n + 127` fits in [0, 254] (never `+inf`).
        let bits = (unsafe { n.to_int_unchecked::<i32>() } + Simd::splat(127)) << Simd::splat(23);
        let result = y * Self::from_bits(bits.cast::<u32>());
        self.simd_lt(s(-126.999_99)).select(s(0.0), result)
    }

    #[inline(always)]
    fn ln(self) -> Self {
        let s = Self::splat;
        let invalid = !self.simd_gt(s(0.0));
        let zero = self.simd_eq(s(0.0));
        let x = self
            .simd_gt(s(f32::MIN_POSITIVE))
            .select(self, s(f32::MIN_POSITIVE));
        let bits = x.to_bits();
        let mut e = ((bits >> Simd::splat(23)).cast::<i32>() - Simd::splat(126)).cast::<f32>();
        let mut m = Self::from_bits((bits & Simd::splat(!0x7f80_0000)) | Simd::splat(0x3f00_0000));
        let small = m.simd_lt(s(core::f32::consts::FRAC_1_SQRT_2));
        e -= small.select(s(1.0), s(0.0));
        m = m - s(1.0) + small.select(m, s(0.0));
        let z = m * m;
        let z2 = z * z;
        // Estrin evaluation of the degree-8 Cephes polynomial: cuts FMA
        // dependency depth from 8 serial stages to 4 stages.
        let p0 = s(-2.499_999_4e-1).madd(m, s(3.333_333e-1));
        let p1 = s(-1.666_805_8e-1).madd(m, s(2.000_071_4e-1));
        let p2 = s(-1.242_014_1e-1).madd(m, s(1.424_932_3e-1));
        let p3 = s(-1.151_461e-1).madd(m, s(1.167_699_9e-1));
        let lo = p1.madd(z, p0);
        let hi = s(7.037_683_6e-2).madd(z2, p3.madd(z, p2));
        let p = hi.madd(z2, lo);
        let y = (p * m).madd(z, e.madd(s(-2.121_944_4e-4), -s(0.5) * z));
        let result = e.madd(s(0.693_359_4), m + y);
        let result = invalid.select(s(f32::NAN), result);
        zero.select(s(f32::NEG_INFINITY), result)
    }

    #[inline(always)]
    fn log2(self) -> Self {
        let s = Self::splat;
        let invalid = !self.simd_gt(s(0.0));
        let zero = self.simd_eq(s(0.0));
        let x = self
            .simd_gt(s(f32::MIN_POSITIVE))
            .select(self, s(f32::MIN_POSITIVE));
        let bits = x.to_bits();
        let mut e = ((bits >> Simd::splat(23)).cast::<i32>() - Simd::splat(126)).cast::<f32>();
        let mut m = Self::from_bits((bits & Simd::splat(!0x7f80_0000)) | Simd::splat(0x3f00_0000));
        let small = m.simd_lt(s(core::f32::consts::FRAC_1_SQRT_2));
        e -= small.select(s(1.0), s(0.0));
        m = m - s(1.0) + small.select(m, s(0.0));
        let z = m * m;
        let z2 = z * z;
        let p0 = s(-2.499_999_4e-1).madd(m, s(3.333_333e-1));
        let p1 = s(-1.666_805_8e-1).madd(m, s(2.000_071_4e-1));
        let p2 = s(-1.242_014_1e-1).madd(m, s(1.424_932_3e-1));
        let p3 = s(-1.151_461e-1).madd(m, s(1.167_699_9e-1));
        let lo = p1.madd(z, p0);
        let hi = s(7.037_683_6e-2).madd(z2, p3.madd(z, p2));
        let p = hi.madd(z2, lo);
        let ln_m = m + (p * m).madd(z, -s(0.5) * z);
        let result = ln_m.madd(s(core::f32::consts::LOG2_E), e);
        let result = invalid.select(s(f32::NAN), result);
        zero.select(s(f32::NEG_INFINITY), result)
    }

    #[inline(always)]
    fn sin_cos(self) -> (Self, Self) {
        let s = Self::splat;
        let sign = self.simd_lt(s(0.0));
        let x = self.abs();
        let j = (x * s(core::f32::consts::FRAC_PI_4.recip())).cast::<i32>();
        let j = (j + Simd::splat(1)) & Simd::splat(!1);
        let y = j.cast::<f32>();
        let x = x - y * s(0.785_156_25) - y * s(2.418_756_5e-4) - y * s(3.774_895e-8);
        let z = x * x;
        let z2 = z * z;
        // Estrin evaluation of sin & cos simultaneously on dual FMA pipes.
        let cos_hi = s(2.443_315_7e-5).madd(z, s(-1.388_731_6e-3));
        let cos_p = cos_hi.madd(z, s(4.166_664_6e-2));
        let cos = cos_p.madd(z2, (-s(0.5)).madd(z, s(1.0)));
        let sin_hi = s(-1.951_529_6e-4).madd(z, s(8.332_161e-3));
        let sin_p = sin_hi.madd(z, s(-1.666_665_5e-1));
        let sin = sin_p.madd(z * x, x);
        let swap = (j & Simd::splat(2)).simd_ne(Simd::splat(0));
        let (sin, cos) = (swap.select(cos, sin), swap.select(sin, cos));
        let sin_negative = sign ^ (j & Simd::splat(4)).simd_ne(Simd::splat(0));
        let cos_negative = ((j - Simd::splat(2)) & Simd::splat(4)).simd_eq(Simd::splat(0));
        (
            sin_negative.select(-sin, sin),
            cos_negative.select(-cos, cos),
        )
    }

    #[inline(always)]
    fn round_ties_even(self) -> Self {
        // SAFETY: lane-wise rounding; one `roundps` on SSE4.1 and up.
        unsafe { core::intrinsics::simd::simd_round_ties_even(self) }
    }
}

impl<const N: usize> PortableMath for Simd<f64, N> {
    #[inline(always)]
    fn exp2(self) -> Self {
        PortableMath::exp(self * Self::splat(core::f64::consts::LN_2))
    }

    #[inline(always)]
    fn log2(self) -> Self {
        PortableMath::ln(self) * Self::splat(core::f64::consts::LOG2_E)
    }

    #[inline(always)]
    fn exp(self) -> Self {
        let s = Self::splat;
        let underflow = self.simd_lt(s(-746.0));
        if underflow.all() {
            return s(0.0);
        }
        if !((self.simd_ge(s(-700.0)) & self.simd_le(s(700.0))) | underflow).all() {
            return Self::from_array(self.to_array().map(f64::exp));
        }
        let x = underflow.select(s(0.0), self);
        let n = (x * s(core::f64::consts::LOG2_E * 64.0) + s(0.5)).floor();
        let residual =
            x - n * s(6.931_457_519_531_25e-1 / 64.0) - n * s(1.428_606_820_309_417_2e-6 / 64.0);
        // SAFETY: retained lanes are finite and within [-700, 700], so the
        // reduced integer lies strictly inside i32.
        let indices = unsafe { n.to_int_unchecked::<i32>() };
        let rows = indices.to_array();
        let table = Self::from_array(core::array::from_fn(|i| {
            #[allow(clippy::cast_sign_loss, reason = "masked with 63 to 0..64")]
            let idx = (rows[i] & 63) as usize;
            exp2_table::EXP2[idx]
        }));
        let exponent = ((indices >> Simd::splat(6)) + Simd::splat(1023)).cast::<i64>();
        let scale = Self::from_bits((exponent << Simd::splat(52)).cast::<u64>());
        let polynomial = horner(
            residual,
            [s(1.0 / 120.0), s(1.0 / 24.0), s(1.0 / 6.0), s(0.5)],
        );
        let tail = (residual * residual).madd(polynomial, residual);
        underflow.select(s(0.0), (s(1.0) + tail) * table * scale)
    }

    #[inline(always)]
    fn ln(self) -> Self {
        let s = Self::splat;
        let invalid = !self.simd_gt(s(0.0));
        let zero = self.simd_eq(s(0.0));
        let x = self
            .simd_gt(s(f64::MIN_POSITIVE))
            .select(self, s(f64::MIN_POSITIVE));
        let bits = x.to_bits();
        let mut e = ((bits >> Simd::splat(52)).cast::<i32>() - Simd::splat(1022)).cast::<f64>();
        let mut m = Self::from_bits(
            (bits & Simd::splat(!0x7ff0_0000_0000_0000)) | Simd::splat(0x3fe0_0000_0000_0000),
        );
        let small = m.simd_lt(s(core::f64::consts::FRAC_1_SQRT_2));
        e -= small.select(s(1.0), s(0.0));
        m = m - s(1.0) + small.select(m, s(0.0));
        let z = m * m;
        let p = horner(
            m,
            [
                s(1.018_756_638_045_809_3e-4),
                s(4.974_949_949_767_47e-1),
                s(4.705_791_198_788_817),
                s(1.449_892_253_416_109_3e1),
                s(1.793_686_785_078_198_2e1),
                s(7.708_387_337_558_854),
            ],
        );
        let q = horner(
            m,
            [
                s(1.0),
                s(1.128_735_871_891_674_5e1),
                s(4.522_791_458_375_322e1),
                s(8.298_752_669_127_766e1),
                s(7.115_447_506_185_639e1),
                s(2.312_516_201_267_653_4e1),
            ],
        );
        let y = m * z * p / q + e * s(-2.121_944_400_546_905_8e-4) - s(0.5) * z;
        let result = m + y + e * s(0.693_359_375);
        let result = invalid.select(s(f64::NAN), result);
        zero.select(s(f64::NEG_INFINITY), result)
    }

    #[inline(always)]
    fn sin_cos(self) -> (Self, Self) {
        let s = Self::splat;
        let sign = self.simd_lt(s(0.0));
        let x = self.abs();
        let j = (x * s(core::f64::consts::FRAC_PI_4.recip())).cast::<i32>();
        let j = (j + Simd::splat(1)) & Simd::splat(!1);
        let y = j.cast::<f64>();
        let x = x
            - y * s(7.853_981_256_484_985e-1)
            - y * s(3.774_894_707_930_798e-8)
            - y * s(2.695_151_429_079_059_5e-15);
        let z = x * x;
        let sin = (x * z).madd(
            horner(
                z,
                [
                    s(1.589_623_015_765_465_7e-10),
                    s(-2.505_074_776_285_780_7e-8),
                    s(2.755_731_362_138_572_5e-6),
                    s(-1.984_126_982_958_954e-4),
                    s(8.333_333_333_322_118e-3),
                    s(-1.666_666_666_666_663e-1),
                ],
            ),
            x,
        );
        let cos = (z * z).madd(
            horner(
                z,
                [
                    s(-1.135_853_652_138_768_2e-11),
                    s(2.087_570_084_197_473e-9),
                    s(-2.755_731_417_929_674e-7),
                    s(2.480_158_728_885_170_5e-5),
                    s(-1.388_888_888_887_305_6e-3),
                    s(4.166_666_666_666_659_3e-2),
                ],
            ),
            s(1.0) - s(0.5) * z,
        );
        let swap = (j & Simd::splat(2)).simd_ne(Simd::splat(0));
        let (sin, cos) = (swap.select(cos, sin), swap.select(sin, cos));
        let sin_negative = sign.cast::<i32>() ^ (j & Simd::splat(4)).simd_ne(Simd::splat(0));
        let cos_negative = ((j - Simd::splat(2)) & Simd::splat(4)).simd_eq(Simd::splat(0));
        (
            sin_negative.select(-sin, sin),
            cos_negative.select(-cos, cos),
        )
    }

    #[inline(always)]
    fn round_ties_even(self) -> Self {
        // SAFETY: lane-wise rounding; one `roundpd` on SSE4.1 and up.
        unsafe { core::intrinsics::simd::simd_round_ties_even(self) }
    }
}
