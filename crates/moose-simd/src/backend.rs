//! The vector vocabulary every kernel is written against, and the dispatch
//! that picks a backend for the current [`Tier`].
//!
//! A backend is a zero-sized token. Tokens for instruction sets beyond the
//! build baseline are made only by [`Backend::assume`], whose caller proves
//! CPU support, so their safe methods may use those instructions. Kernels are
//! generic `#[inline(always)]` code; [`dispatch`] instantiates them inside a
//! `#[target_feature]` function per tier, where the intrinsics inline.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "constant tables: small integer indices, and f64 constants rounded to f32 on purpose"
)]

#[cfg(any(test, target_arch = "x86_64"))]
use crate::runtime::Tier;
use crate::runtime::tier;

/// One SIMD instruction set at one element type.
pub(crate) trait Backend: Copy {
    type T: Elem;
    /// A vector of [`Self::LANES`] elements.
    type V: Copy;
    /// A per-lane boolean.
    type M: Copy;
    const LANES: usize;
    /// Independent vectors a streaming loop keeps in flight per iteration,
    /// enough to cover the FMA latency on every execution port.
    const UNROLL: usize;

    /// # Safety
    /// The CPU must support this backend's instructions.
    unsafe fn assume() -> Self;

    fn splat(self, x: Self::T) -> Self::V;
    /// Loads the first `LANES` elements. Panics if `src` is shorter.
    fn load(self, src: &[Self::T]) -> Self::V;
    /// Stores to the first `LANES` elements. Panics if `dst` is shorter.
    fn store(self, v: Self::V, dst: &mut [Self::T]);

    fn add(self, a: Self::V, b: Self::V) -> Self::V;
    fn sub(self, a: Self::V, b: Self::V) -> Self::V;
    fn mul(self, a: Self::V, b: Self::V) -> Self::V;
    fn div(self, a: Self::V, b: Self::V) -> Self::V;
    /// `a * b + c`, fused on FMA instruction sets and a separate multiply
    /// and add elsewhere (never a software `fma` call).
    fn fma(self, a: Self::V, b: Self::V, c: Self::V) -> Self::V;
    /// Lane minimum; unspecified for NaN lanes.
    fn min(self, a: Self::V, b: Self::V) -> Self::V;
    /// Lane maximum; unspecified for NaN lanes.
    fn max(self, a: Self::V, b: Self::V) -> Self::V;

    fn sqrt(self, a: Self::V) -> Self::V;
    /// Nearest integer, ties to even. The default is exact for
    /// `|x| < 2^(MANT_BITS - 1)`, which is every caller's range.
    #[inline(always)]
    fn round(self, x: Self::V) -> Self::V {
        let r = self.splat(Self::T::ROUND);
        self.sub(self.add(x, r), r)
    }
    #[inline(always)]
    fn abs(self, a: Self::V) -> Self::V {
        self.and(a, self.splat(Self::T::ABS))
    }

    fn and(self, a: Self::V, b: Self::V) -> Self::V;
    fn or(self, a: Self::V, b: Self::V) -> Self::V;
    fn xor(self, a: Self::V, b: Self::V) -> Self::V;
    /// Shifts each lane's bits left by the mantissa width.
    fn shl_mant(self, a: Self::V) -> Self::V;
    /// Shifts each lane's bits right (logically) by the mantissa width.
    fn shr_mant(self, a: Self::V) -> Self::V;

    fn lt(self, a: Self::V, b: Self::V) -> Self::M;
    fn eq(self, a: Self::V, b: Self::V) -> Self::M;
    /// Lanes that are NaN.
    fn nan(self, a: Self::V) -> Self::M;
    fn mask_or(self, a: Self::M, b: Self::M) -> Self::M;
    fn any(self, m: Self::M) -> bool;
    /// `m ? a : b` per lane.
    fn select(self, m: Self::M, a: Self::V, b: Self::V) -> Self::V;
}

/// `f32` or `f64`, with the constants the shared kernels need and the
/// backends that run them.
pub(crate) trait Elem: Copy + PartialEq + PartialOrd + 'static {
    type Scalar: Backend<T = Self, V = Self, M = bool>;
    #[cfg(target_arch = "x86_64")]
    type Sse2: Backend<T = Self>;
    #[cfg(target_arch = "x86_64")]
    type Sse42: Backend<T = Self>;
    #[cfg(target_arch = "x86_64")]
    type Avx2: Backend<T = Self>;
    #[cfg(target_arch = "x86_64")]
    type Avx512: Backend<T = Self>;
    #[cfg(target_arch = "aarch64")]
    type Neon: Backend<T = Self>;

    const ZERO: Self;
    const HALF: Self;
    const ONE: Self;
    const TWO: Self;
    const NAN: Self;
    const INF: Self;
    const NEG_INF: Self;
    /// Only the sign bit set (`-0.0`).
    const SIGN: Self;
    /// Every bit but the sign.
    const ABS: Self;
    /// The mantissa bits.
    const MANT: Self;
    /// `1.5 * 2^MANT_BITS`: `(x + R) - R` rounds `x` to an integer.
    const ROUND: Self;
    /// `ROUND + exponent bias`: `shl_mant(n + P)` is `2^n` for an integer
    /// `n` in the normal exponent range.
    const POW2: Self;
    /// `2^MANT_BITS`, whose bits OR'd with a small integer `k` read back as
    /// `2^MANT_BITS + k`.
    const INT: Self;
    const BIAS: Self;
    const MIN_POSITIVE: Self;
    /// `2^S`, rescaling subnormals into the normal range, and `BIAS + S`.
    const SUBNORMAL_SCALE: Self;
    const SUBNORMAL_BIAS: Self;
    const SQRT_2: Self;

    /// Clamp range where `2^x` is past overflow and below the smallest
    /// subnormal's half.
    const EXP2_MIN: Self;
    const EXP2_MAX: Self;
    /// Taylor series of `2^f` on `|f| <= 1/2`, constant term first.
    const EXP2_POLY: &'static [Self];
    /// `1/3, 1/5, ...`: `ln m = 2t (1 + t² P(t²))`, `t = (m-1)/(m+1)`.
    const LOG_POLY: &'static [Self];
    const TWO_OVER_LN_2: Self;

    /// `log2(10)/20` split so `x_hi * DB_HI` is exact for `x_hi = x & DB_SPLIT`.
    const DB_SPLIT: Self;
    const DB_HI: Self;
    const DB_LO: Self;
    /// dB clamp range, past overflow and underflow of `10^(x/20)`.
    const DB_MIN: Self;
    const DB_MAX: Self;
    /// `20 / log2(10)` and `40 / ln(10)`.
    const DB_PER_LOG2: Self;
    const DB_PER_LN: Self;

    /// `|x|` above which `tanh(x)` rounds to `±1`.
    const TANH_MAX: Self;
    /// `|x|` below which `tanh(x)` rounds to `x` (`x²/3` under half an ULP).
    const TANH_TINY: Self;
    const INV_LN_2: Self;
    /// `ln 2` split so `n * LN_2_HI` is exact for small `n`.
    const LN_2_HI: Self;
    const LN_2_LO: Self;
    /// `1/2!, 1/3!, ...`: `expm1(r) = r + r² P(r)` on `|r| <= ln2/2`.
    const EXPM1_POLY: &'static [Self];

    /// `ln 2`, rounded.
    const LN_2: Self;
    /// Clamp range where `e^x` is past overflow and below the smallest
    /// subnormal's half (`EXP2_MIN·ln 2`, `EXP2_MAX·ln 2`).
    const EXP_MIN: Self;
    const EXP_MAX: Self;

    /// `2/π` and `π/2` in three parts; `n·PIO2_1` and `n·PIO2_2` are exact
    /// for `|n|` below `2^12` (`f32`) / `2^20` (`f64`).
    const TWO_OVER_PI: Self;
    const PIO2_1: Self;
    const PIO2_2: Self;
    const PIO2_3: Self;
    /// `-1/3!, 1/5!, ...`: `sin r = r + r z S(z)`, `z = r²`, `|r| <= π/4`.
    const SIN_POLY: &'static [Self];
    /// `-1/2!, 1/4!, ...`: `cos r = 1 + z C(z)`.
    const COS_POLY: &'static [Self];
    /// Only the lowest / second-lowest bit set: quadrant bits of a
    /// `ROUND`-biased integer.
    const BIT0: Self;
    const BIT1: Self;
    /// `|x|` up to which `n·PIO2_1` stays exact; `sin_cos` clamps to it.
    const SIN_COS_MAX: Self;
    const NEG_SIN_COS_MAX: Self;
}

const fn exp2_taylor<const N: usize>() -> [f64; N] {
    let mut c = [1.0; N];
    let mut k = 1;
    while k < N {
        c[k] = c[k - 1] * core::f64::consts::LN_2 / k as f64;
        k += 1;
    }
    c
}

const fn odd_reciprocals<const N: usize>() -> [f64; N] {
    let mut c = [0.0; N];
    let mut k = 0;
    while k < N {
        c[k] = 1.0 / (2 * k + 3) as f64;
        k += 1;
    }
    c
}

const fn expm1_taylor<const N: usize>() -> [f64; N] {
    // 1/2!, 1/3!, ...
    let mut c = [0.5; N];
    let mut k = 1;
    while k < N {
        c[k] = c[k - 1] / (k + 2) as f64;
        k += 1;
    }
    c
}

/// `(-1)^(k+1) / (2k + first)!` for `k = 0..N`: `first = 3` gives the sine
/// series after `r`, `first = 2` the cosine series after `1`.
const fn alternating_inverse_factorials<const N: usize>(first: usize) -> [f64; N] {
    let mut c = [0.0; N];
    let mut fact = 1.0;
    let mut i = 1;
    while i < first {
        i += 1;
        fact *= i as f64;
    }
    let mut k = 0;
    while k < N {
        c[k] = if k % 2 == 0 { -1.0 / fact } else { 1.0 / fact };
        fact *= ((first + 2 * k + 1) * (first + 2 * k + 2)) as f64;
        k += 1;
    }
    c
}

const fn narrow<const N: usize>(c: [f64; N]) -> [f32; N] {
    let mut out = [0.0; N];
    let mut k = 0;
    while k < N {
        out[k] = c[k] as f32;
        k += 1;
    }
    out
}

// Degrees: remainder term below 0.1 ULP over the reduced range.
const EXP2_POLY_F32: [f32; 8] = narrow(exp2_taylor());
const EXP2_POLY_F64: [f64; 14] = exp2_taylor();
const LOG_POLY_F32: [f32; 5] = narrow(odd_reciprocals());
const LOG_POLY_F64: [f64; 11] = odd_reciprocals();
const EXPM1_POLY_F32: [f32; 7] = narrow(expm1_taylor());
const EXPM1_POLY_F64: [f64; 13] = expm1_taylor();
const SIN_POLY_F32: [f32; 5] = narrow(alternating_inverse_factorials(3));
const SIN_POLY_F64: [f64; 10] = alternating_inverse_factorials(3);
const COS_POLY_F32: [f32; 6] = narrow(alternating_inverse_factorials(2));
const COS_POLY_F64: [f64; 11] = alternating_inverse_factorials(2);

/// `π/2` in three `f32` parts of 12, 12 and 24 significant bits.
const PIO2_F64: f64 = core::f64::consts::FRAC_PI_2;
const PIO2_1_F32: f32 = f32::from_bits((PIO2_F64 as f32).to_bits() & 0xffff_f000);
const PIO2_2_F32: f32 =
    f32::from_bits(((PIO2_F64 - PIO2_1_F32 as f64) as f32).to_bits() & 0xffff_f000);
const PIO2_3_F32: f32 = (PIO2_F64 - PIO2_1_F32 as f64 - PIO2_2_F32 as f64) as f32;

/// `log2(10) / 20` as a double-double.
const DB_SCALE_F64: f64 = f64::from_bits(0x3fc5_42a5_a12e_1c5b);
const DB_SCALE_TAIL_F64: f64 = f64::from_bits(0xbc63_3e2b_b36c_d142);
const DB_HI_F32: f32 = f32::from_bits((DB_SCALE_F64 as f32).to_bits() & 0xffff_f000);
const DB_HI_F64: f64 = f64::from_bits(DB_SCALE_F64.to_bits() & 0xffff_ffff_f800_0000);
const LN_2_HI_F32: f32 = f32::from_bits(core::f32::consts::LN_2.to_bits() & 0xffff_f000);

impl Elem for f32 {
    type Scalar = Scalar<f32>;
    #[cfg(target_arch = "x86_64")]
    type Sse2 = crate::x86::Sse2F32;
    #[cfg(target_arch = "x86_64")]
    type Sse42 = crate::x86::Sse42F32;
    #[cfg(target_arch = "x86_64")]
    type Avx2 = crate::x86::Avx2F32;
    #[cfg(target_arch = "x86_64")]
    type Avx512 = crate::x86::Avx512F32;
    #[cfg(target_arch = "aarch64")]
    type Neon = crate::neon::NeonF32;

    const ZERO: Self = 0.0;
    const HALF: Self = 0.5;
    const ONE: Self = 1.0;
    const TWO: Self = 2.0;
    const NAN: Self = f32::NAN;
    const INF: Self = f32::INFINITY;
    const NEG_INF: Self = f32::NEG_INFINITY;
    const SIGN: Self = -0.0;
    const ABS: Self = f32::from_bits(0x7fff_ffff);
    const MANT: Self = f32::from_bits(0x007f_ffff);
    const ROUND: Self = 12_582_912.0;
    const POW2: Self = 12_582_912.0 + 127.0;
    const INT: Self = 8_388_608.0;
    const BIAS: Self = 127.0;
    const MIN_POSITIVE: Self = f32::MIN_POSITIVE;
    const SUBNORMAL_SCALE: Self = 16_777_216.0;
    const SUBNORMAL_BIAS: Self = 127.0 + 24.0;
    const SQRT_2: Self = core::f32::consts::SQRT_2;
    const EXP2_MIN: Self = -151.0;
    const EXP2_MAX: Self = 129.0;
    const EXP2_POLY: &'static [Self] = &EXP2_POLY_F32;
    const LOG_POLY: &'static [Self] = &LOG_POLY_F32;
    const TWO_OVER_LN_2: Self = 2.0 * core::f32::consts::LOG2_E;
    const DB_SPLIT: Self = f32::from_bits(0xffff_f000);
    const DB_HI: Self = DB_HI_F32;
    const DB_LO: Self = (DB_SCALE_F64 - DB_HI_F32 as f64) as f32;
    const DB_MIN: Self = -910.0;
    const DB_MAX: Self = 780.0;
    const DB_PER_LOG2: Self = (20.0 * core::f64::consts::LOG10_2) as f32;
    const DB_PER_LN: Self = (40.0 * core::f64::consts::LOG10_E) as f32;
    const TANH_MAX: Self = 10.0;
    const TANH_TINY: Self = 1.0 / 4096.0;
    const INV_LN_2: Self = core::f32::consts::LOG2_E;
    const LN_2_HI: Self = LN_2_HI_F32;
    const LN_2_LO: Self = (core::f64::consts::LN_2 - LN_2_HI_F32 as f64) as f32;
    const EXPM1_POLY: &'static [Self] = &EXPM1_POLY_F32;
    const LN_2: Self = core::f32::consts::LN_2;
    const EXP_MIN: Self = (-151.0 * core::f64::consts::LN_2) as f32;
    const EXP_MAX: Self = (129.0 * core::f64::consts::LN_2) as f32;
    const TWO_OVER_PI: Self = core::f32::consts::FRAC_2_PI;
    const PIO2_1: Self = PIO2_1_F32;
    const PIO2_2: Self = PIO2_2_F32;
    const PIO2_3: Self = PIO2_3_F32;
    const SIN_POLY: &'static [Self] = &SIN_POLY_F32;
    const COS_POLY: &'static [Self] = &COS_POLY_F32;
    const BIT0: Self = f32::from_bits(1);
    const BIT1: Self = f32::from_bits(2);
    // 4096 · π/2 ≈ 6434: `|n| < 2^12`.
    const SIN_COS_MAX: Self = 6400.0;
    const NEG_SIN_COS_MAX: Self = -6400.0;
}

impl Elem for f64 {
    type Scalar = Scalar<f64>;
    #[cfg(target_arch = "x86_64")]
    type Sse2 = crate::x86::Sse2F64;
    #[cfg(target_arch = "x86_64")]
    type Sse42 = crate::x86::Sse42F64;
    #[cfg(target_arch = "x86_64")]
    type Avx2 = crate::x86::Avx2F64;
    #[cfg(target_arch = "x86_64")]
    type Avx512 = crate::x86::Avx512F64;
    #[cfg(target_arch = "aarch64")]
    type Neon = crate::neon::NeonF64;

    const ZERO: Self = 0.0;
    const HALF: Self = 0.5;
    const ONE: Self = 1.0;
    const TWO: Self = 2.0;
    const NAN: Self = f64::NAN;
    const INF: Self = f64::INFINITY;
    const NEG_INF: Self = f64::NEG_INFINITY;
    const SIGN: Self = -0.0;
    const ABS: Self = f64::from_bits(0x7fff_ffff_ffff_ffff);
    const MANT: Self = f64::from_bits(0x000f_ffff_ffff_ffff);
    const ROUND: Self = 6_755_399_441_055_744.0;
    const POW2: Self = 6_755_399_441_055_744.0 + 1023.0;
    const INT: Self = 4_503_599_627_370_496.0;
    const BIAS: Self = 1023.0;
    const MIN_POSITIVE: Self = f64::MIN_POSITIVE;
    const SUBNORMAL_SCALE: Self = 18_014_398_509_481_984.0;
    const SUBNORMAL_BIAS: Self = 1023.0 + 54.0;
    const SQRT_2: Self = core::f64::consts::SQRT_2;
    const EXP2_MIN: Self = -1076.0;
    const EXP2_MAX: Self = 1025.0;
    const EXP2_POLY: &'static [Self] = &EXP2_POLY_F64;
    const LOG_POLY: &'static [Self] = &LOG_POLY_F64;
    const TWO_OVER_LN_2: Self = 2.0 * core::f64::consts::LOG2_E;
    const DB_SPLIT: Self = f64::from_bits(0xffff_ffff_f800_0000);
    const DB_HI: Self = DB_HI_F64;
    const DB_LO: Self = (DB_SCALE_F64 - DB_HI_F64) + DB_SCALE_TAIL_F64;
    const DB_MIN: Self = -6480.0;
    const DB_MAX: Self = 6170.0;
    const DB_PER_LOG2: Self = 20.0 * core::f64::consts::LOG10_2;
    const DB_PER_LN: Self = 40.0 * core::f64::consts::LOG10_E;
    const TANH_MAX: Self = 20.0;
    const TANH_TINY: Self = 1.0 / 134_217_728.0;
    const INV_LN_2: Self = core::f64::consts::LOG2_E;
    // fdlibm's split: the low 32 bits of LN_2_HI are zero.
    const LN_2_HI: Self = f64::from_bits(0x3fe6_2e42_fee0_0000);
    const LN_2_LO: Self = f64::from_bits(0x3dea_39ef_3579_3c76);
    const EXPM1_POLY: &'static [Self] = &EXPM1_POLY_F64;
    const LN_2: Self = core::f64::consts::LN_2;
    const EXP_MIN: Self = -1076.0 * core::f64::consts::LN_2;
    const EXP_MAX: Self = 1025.0 * core::f64::consts::LN_2;
    const TWO_OVER_PI: Self = core::f64::consts::FRAC_2_PI;
    // fdlibm's `pio2_1`, `pio2_2` (33 bits each) and `pio2_2t`.
    const PIO2_1: Self = f64::from_bits(0x3ff9_21fb_5440_0000);
    const PIO2_2: Self = f64::from_bits(0x3dd0_b461_1a60_0000);
    const PIO2_3: Self = f64::from_bits(0x3ba3_198a_2e03_7073);
    const SIN_POLY: &'static [Self] = &SIN_POLY_F64;
    const COS_POLY: &'static [Self] = &COS_POLY_F64;
    const BIT0: Self = f64::from_bits(1);
    const BIT1: Self = f64::from_bits(2);
    // 2^20 · π/2 ≈ 1.647e6: `|n| < 2^20`.
    const SIN_COS_MAX: Self = 1.6e6;
    const NEG_SIN_COS_MAX: Self = -1.6e6;
}

/// One lane at a time: the tail of every kernel, and the whole kernel on
/// targets without a vector backend. `fma` is a separate multiply and add.
#[derive(Clone, Copy)]
pub(crate) struct Scalar<T>(core::marker::PhantomData<T>);

macro_rules! scalar_backend {
    ($t:ty, $mant:expr) => {
        impl Backend for Scalar<$t> {
            type T = $t;
            type V = $t;
            type M = bool;
            const LANES: usize = 1;
            const UNROLL: usize = 1;

            #[inline(always)]
            unsafe fn assume() -> Self {
                Self(core::marker::PhantomData)
            }
            #[inline(always)]
            fn splat(self, x: $t) -> $t {
                x
            }
            #[inline(always)]
            fn load(self, src: &[$t]) -> $t {
                src[0]
            }
            #[inline(always)]
            fn store(self, v: $t, dst: &mut [$t]) {
                dst[0] = v;
            }
            #[inline(always)]
            fn add(self, a: $t, b: $t) -> $t {
                a + b
            }
            #[inline(always)]
            fn sub(self, a: $t, b: $t) -> $t {
                a - b
            }
            #[inline(always)]
            fn mul(self, a: $t, b: $t) -> $t {
                a * b
            }
            #[inline(always)]
            fn div(self, a: $t, b: $t) -> $t {
                a / b
            }
            #[inline(always)]
            fn fma(self, a: $t, b: $t, c: $t) -> $t {
                a * b + c
            }
            #[inline(always)]
            fn min(self, a: $t, b: $t) -> $t {
                if a < b { a } else { b }
            }
            #[inline(always)]
            fn max(self, a: $t, b: $t) -> $t {
                if a > b { a } else { b }
            }
            #[inline(always)]
            fn sqrt(self, a: $t) -> $t {
                a.sqrt()
            }
            #[inline(always)]
            fn xor(self, a: $t, b: $t) -> $t {
                <$t>::from_bits(a.to_bits() ^ b.to_bits())
            }
            #[inline(always)]
            fn and(self, a: $t, b: $t) -> $t {
                <$t>::from_bits(a.to_bits() & b.to_bits())
            }
            #[inline(always)]
            fn or(self, a: $t, b: $t) -> $t {
                <$t>::from_bits(a.to_bits() | b.to_bits())
            }
            #[inline(always)]
            fn shl_mant(self, a: $t) -> $t {
                <$t>::from_bits(a.to_bits() << $mant)
            }
            #[inline(always)]
            fn shr_mant(self, a: $t) -> $t {
                <$t>::from_bits(a.to_bits() >> $mant)
            }
            #[inline(always)]
            fn lt(self, a: $t, b: $t) -> bool {
                a < b
            }
            #[inline(always)]
            #[allow(clippy::float_cmp, reason = "lane equality is the operation")]
            fn eq(self, a: $t, b: $t) -> bool {
                a == b
            }
            #[inline(always)]
            fn nan(self, a: $t) -> bool {
                a.is_nan()
            }
            #[inline(always)]
            fn mask_or(self, a: bool, b: bool) -> bool {
                a | b
            }
            #[inline(always)]
            fn any(self, m: bool) -> bool {
                m
            }
            #[inline(always)]
            fn select(self, m: bool, a: $t, b: $t) -> $t {
                if m { a } else { b }
            }
        }
    };
}

scalar_backend!(f32, 23);
scalar_backend!(f64, 52);

/// The scalar backend for `T`.
#[inline(always)]
pub(crate) fn scalar<T: Elem>() -> T::Scalar {
    // SAFETY: the scalar backend uses no instructions beyond the target's.
    unsafe { T::Scalar::assume() }
}

/// A computation generic over the backend, run by [`dispatch`].
pub(crate) trait Kernel<T: Elem> {
    type Out;
    /// Run the SSE tiers (`Baseline`, `Sse42`) on the scalar backend, whose
    /// plain loop LLVM vectorizes as well as a hand-written one. NEON always
    /// runs its own backend, which fuses `mac`/`mix`.
    #[cfg_attr(
        not(target_arch = "x86_64"),
        allow(dead_code, reason = "only x86 has an unfused vector baseline")
    )]
    const BASELINE_SCALAR: bool = false;
    fn run<B: Backend<T = T>>(self, b: B) -> Self::Out;
}

/// Runs `k` with the backend for the current [`tier`]. Out of line, so a
/// caller's short-block fast path keeps a lean prologue.
#[inline(never)]
pub(crate) fn dispatch<T: Elem, K: Kernel<T>>(k: K) -> K::Out {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx512f,avx512vl,avx512dq,avx512bw,avx2,fma")]
        fn avx512<T: Elem, K: Kernel<T>>(k: K) -> K::Out {
            // SAFETY: this function has the AVX-512 tier's features, so the
            // CPU running it supports them.
            k.run(unsafe { T::Avx512::assume() })
        }
        #[target_feature(enable = "avx2,fma")]
        fn avx2<T: Elem, K: Kernel<T>>(k: K) -> K::Out {
            // SAFETY: this function has the AVX2 tier's features, so the CPU
            // running it supports them.
            k.run(unsafe { T::Avx2::assume() })
        }
        #[target_feature(enable = "sse4.1,sse4.2")]
        fn sse42<T: Elem, K: Kernel<T>>(k: K) -> K::Out {
            // SAFETY: this function has the SSE4.2 tier's features, so the
            // CPU running it supports them.
            k.run(unsafe { T::Sse42::assume() })
        }
        match tier() {
            // SAFETY: `tier` returns only tiers whose features the CPU has.
            Tier::Avx512 => unsafe { avx512::<T, K>(k) },
            // SAFETY: as above.
            Tier::Avx2 => unsafe { avx2::<T, K>(k) },
            Tier::Baseline | Tier::Sse42 if K::BASELINE_SCALAR => k.run(scalar::<T>()),
            // SAFETY: as above.
            Tier::Sse42 => unsafe { sse42::<T, K>(k) },
            // SAFETY: SSE2 is part of every `x86_64` target.
            Tier::Baseline => k.run(unsafe { T::Sse2::assume() }),
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        let _ = tier();
        // SAFETY: NEON is part of every `aarch64` target.
        k.run(unsafe { T::Neon::assume() })
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = tier();
        k.run(scalar::<T>())
    }
}

/// A block of plain code for [`vectorize`] to compile once per tier.
///
/// Implement [`Vectorize::run`] with `#[inline(always)]`: that is what
/// makes it inline into each per-tier copy (stable Rust cannot put the
/// attribute on a closure, and a closure left out of line runs at the
/// build baseline).
pub trait Vectorize {
    type Output;
    fn run(self) -> Self::Output;
}

/// Runs `work` compiled with the current [`tier`]'s instruction set, so
/// plain loops over arrays inside it (a bank of filters stepped lane by
/// lane) auto-vectorize at that width. Call it once per block, around the
/// sample loop. Safe: it only adds instructions the CPU has, and Rust never
/// fuses or reorders float arithmetic, so results are bit-identical on
/// every tier.
#[inline]
pub fn vectorize<W: Vectorize>(work: W) -> W::Output {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx512f,avx512vl,avx512dq,avx512bw,avx2,fma")]
        fn avx512<W: Vectorize>(work: W) -> W::Output {
            work.run()
        }
        #[target_feature(enable = "avx2,fma")]
        fn avx2<W: Vectorize>(work: W) -> W::Output {
            work.run()
        }
        #[target_feature(enable = "sse4.1,sse4.2")]
        fn sse42<W: Vectorize>(work: W) -> W::Output {
            work.run()
        }
        match tier() {
            // SAFETY: `tier` returns only tiers whose features the CPU has.
            Tier::Avx512 => unsafe { avx512(work) },
            // SAFETY: as above.
            Tier::Avx2 => unsafe { avx2(work) },
            // SAFETY: as above.
            Tier::Sse42 => unsafe { sse42(work) },
            Tier::Baseline => work.run(),
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = tier();
        work.run()
    }
}

/// Whether `mac`/`mix` fuse at `tier` (their vector part, long blocks).
#[cfg(test)]
pub(crate) fn fused_at(tier: Tier) -> bool {
    cfg!(target_arch = "aarch64") || tier >= Tier::Avx2
}

/// Vector lanes the dispatched backend uses at `tier` for `T`.
#[cfg(test)]
pub(crate) fn lanes_at<T: Elem>(tier: Tier) -> usize {
    struct Lanes;
    impl<T: Elem> Kernel<T> for Lanes {
        type Out = usize;
        fn run<B: Backend<T = T>>(self, _: B) -> usize {
            B::LANES
        }
    }
    crate::runtime::with_tier(tier, || dispatch::<T, _>(Lanes))
}
