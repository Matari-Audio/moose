//! Ergonomic audio SIMD vector types (`f32x4`, `f32x8`, `f32x16`, `f64x2`,
//! `f64x4`, `f64x8`, `i32x4`, `i32x8`, `i32x16`, `i64x2`, `i64x4`, `i64x8`)
//! backed by `core::simd::Simd` and [`super::math`].
//!
//! All methods inline into [`crate::dispatch!`] bodies so one safe source
//! compiles cleanly to SSE2, SSE4.2, AVX2+FMA, AVX-512, and NEON.

#![allow(
    non_camel_case_types,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "ergonomic SIMD vector types mirror `core::simd` naming and bitmask casts"
)]

use super::MulAdd;
use super::math;
use super::softplus;
use core::ops::{
    Add, AddAssign, BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, Div, DivAssign,
    Mul, MulAssign, Neg, Not, Shl, Shr, Sub, SubAssign,
};
use core::simd::cmp::{SimdOrd, SimdPartialEq, SimdPartialOrd};
use core::simd::num::{SimdFloat, SimdInt, SimdUint};
use core::simd::{Select, Simd};
use std::simd::StdFloat;

/// Comparisons returning an all-ones lane mask in the compared type.
macro_rules! comparison_traits {
    ($($trait:ident :: $method:ident),*) => {$(
        pub trait $trait<Rhs = Self> {
            type Output;
            fn $method(self, rhs: Rhs) -> Self::Output;
        }
    )*};
}
comparison_traits!(
    CmpEq::cmp_eq,
    CmpNe::cmp_ne,
    CmpLt::cmp_lt,
    CmpLe::cmp_le,
    CmpGt::cmp_gt,
    CmpGe::cmp_ge
);

macro_rules! scalar_vec_ops {
    (
        $name:ident, $elem:ty;
        $($trait:ident :: $method:ident ($op:tt), $assign_trait:ident :: $assign_method:ident ($assign_op:tt));+ $(;)?
    ) => {$(
        impl $trait for $name {
            type Output = Self;
            #[inline(always)]
            fn $method(self, rhs: Self) -> Self {
                Self(self.0 $op rhs.0)
            }
        }
        impl $trait<$elem> for $name {
            type Output = Self;
            #[inline(always)]
            fn $method(self, rhs: $elem) -> Self {
                Self(self.0 $op Simd::splat(rhs))
            }
        }
        impl $trait<$name> for $elem {
            type Output = $name;
            #[inline(always)]
            fn $method(self, rhs: $name) -> $name {
                $name(Simd::splat(self) $op rhs.0)
            }
        }
        impl $assign_trait for $name {
            #[inline(always)]
            fn $assign_method(&mut self, rhs: Self) {
                self.0 $assign_op rhs.0;
            }
        }
        impl $assign_trait<$elem> for $name {
            #[inline(always)]
            fn $assign_method(&mut self, rhs: $elem) {
                self.0 $assign_op Simd::splat(rhs);
            }
        }
    )+};
}

macro_rules! float_bit_ops {
    (
        $name:ident;
        $($trait:ident :: $method:ident ($op:tt), $assign_trait:ident :: $assign_method:ident);+ $(;)?
    ) => {$(
        impl $trait for $name {
            type Output = Self;
            #[inline(always)]
            fn $method(self, rhs: Self) -> Self {
                Self::from_bits(self.to_bits() $op rhs.to_bits())
            }
        }
        impl $assign_trait for $name {
            #[inline(always)]
            fn $assign_method(&mut self, rhs: Self) {
                *self = *self $op rhs;
            }
        }
    )+};
}

macro_rules! int_bit_ops {
    ($name:ident; $($trait:ident :: $method:ident ($op:tt)),+ $(,)?) => {$(
        impl $trait for $name {
            type Output = Self;
            #[inline(always)]
            fn $method(self, rhs: Self) -> Self {
                Self(self.0 $op rhs.0)
            }
        }
    )+};
}

macro_rules! impl_cmps {
    ($name:ident; $($trait:ident :: $method:ident => $simd:ident),+ $(,)?) => {$(
        impl $trait for $name {
            type Output = Self;
            #[inline(always)]
            fn $method(self, rhs: Self) -> Self {
                Self::mask(self.0.$simd(rhs.0))
            }
        }
    )+};
}

macro_rules! forward_unary {
    (simd: $($method:ident),+ $(,)?) => {$(
        #[inline(always)]
        pub fn $method(self) -> Self {
            Self(self.0.$method())
        }
    )+};
    (math: $($method:ident),+ $(,)?) => {$(
        #[inline(always)]
        pub fn $method(self) -> Self {
            Self(math::$method(self.0))
        }
    )+};
}

macro_rules! vector_common {
    ($name:ident, $elem:ty, $n:literal, $zero:expr, $one:expr) => {
        scalar_vec_ops!(
            $name, $elem;
            Add::add (+), AddAssign::add_assign (+=);
            Sub::sub (-), SubAssign::sub_assign (-=);
            Mul::mul (*), MulAssign::mul_assign (*=);
        );

        impl Neg for $name {
            type Output = Self;
            #[inline(always)]
            fn neg(self) -> Self {
                Self(-self.0)
            }
        }
        impl From<[$elem; $n]> for $name {
            #[inline(always)]
            fn from(lanes: [$elem; $n]) -> Self {
                Self(Simd::from_array(lanes))
            }
        }
        impl From<$elem> for $name {
            #[inline(always)]
            fn from(value: $elem) -> Self {
                Self::splat(value)
            }
        }

        impl $name {
            pub const ZERO: Self = Self(Simd::from_array([$zero; $n]));
            pub const ONE: Self = Self(Simd::from_array([$one; $n]));

            #[inline(always)]
            pub const fn splat(value: $elem) -> Self {
                Self(Simd::from_array([value; $n]))
            }
            #[inline(always)]
            pub const fn new(lanes: [$elem; $n]) -> Self {
                Self(Simd::from_array(lanes))
            }
            #[inline(always)]
            pub fn to_array(self) -> [$elem; $n] {
                self.0.to_array()
            }
            #[inline(always)]
            pub fn as_array_ref(&self) -> &[$elem; $n] {
                self.0.as_array()
            }
            #[inline(always)]
            pub fn abs(self) -> Self {
                Self(self.0.abs())
            }
            #[inline(always)]
            pub fn reduce_add(self) -> $elem {
                self.0.reduce_sum()
            }
        }
    };
}

macro_rules! float_vector {
    ($name:ident, $elem:ty, $n:literal, $bits:ty, $int:ty, $ivec:ident, $pow:ident) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq)]
        #[repr(transparent)]
        pub struct $name(pub Simd<$elem, $n>);

        vector_common!($name, $elem, $n, 0.0, 1.0);
        scalar_vec_ops!($name, $elem; Div::div (/), DivAssign::div_assign (/=));
        float_bit_ops!(
            $name;
            BitAnd::bitand (&), BitAndAssign::bitand_assign;
            BitOr::bitor (|), BitOrAssign::bitor_assign;
            BitXor::bitxor (^), BitXorAssign::bitxor_assign;
        );

        impl Not for $name {
            type Output = Self;
            #[inline(always)]
            fn not(self) -> Self {
                Self::from_bits(!self.to_bits())
            }
        }
        impl From<$name> for [$elem; $n] {
            #[inline(always)]
            fn from(v: $name) -> Self {
                v.0.to_array()
            }
        }
        impl From<Simd<$elem, $n>> for $name {
            #[inline(always)]
            fn from(v: Simd<$elem, $n>) -> Self {
                Self(v)
            }
        }
        impl MulAdd for $name {
            #[inline(always)]
            fn madd(self, b: Self, c: Self) -> Self {
                Self(self.0.madd(b.0, c.0))
            }
        }
        impl core::iter::Sum for $name {
            fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
                iter.fold(Self::ZERO, |a, b| a + b)
            }
        }

        impl $name {
            pub const LANES: usize = $n;
            pub const HALF: Self = Self(Simd::from_array([0.5; $n]));

            #[inline(always)]
            pub fn as_array_mut(&mut self) -> &mut [$elem; $n] {
                self.0.as_mut_array()
            }
            /// Load `LANES` values from the start of `values`.
            #[inline(always)]
            pub fn load(values: &[$elem]) -> Self {
                Self(Simd::from_slice(values))
            }
            /// Store into the start of `out`.
            #[inline(always)]
            pub fn store(self, out: &mut [$elem]) {
                self.0.copy_to_slice(out);
            }
            #[inline(always)]
            pub fn to_bits(self) -> Simd<$bits, $n> {
                self.0.to_bits()
            }
            #[inline(always)]
            pub fn from_bits(bits: Simd<$bits, $n>) -> Self {
                Self(Simd::from_bits(bits))
            }
            #[inline(always)]
            fn mask(m: core::simd::Mask<$int, $n>) -> Self {
                Self::from_bits(m.select(Simd::splat(<$bits>::MAX), Simd::splat(0)))
            }
            #[inline(always)]
            fn lanes_set(self) -> core::simd::Mask<$int, $n> {
                let spread = self.to_bits().cast::<$int>() >> Simd::splat(<$int>::BITS as $int - 1);
                // SAFETY: an arithmetic shift by width - 1 leaves 0 or -1.
                unsafe { core::simd::Mask::from_simd_unchecked(spread) }
            }
            /// `self` is a comparison mask (all-ones or zero lanes): `t` where
            /// set, else `f`.
            #[inline(always)]
            pub fn blend(self, t: Self, f: Self) -> Self {
                let m = self.to_bits();
                Self::from_bits((m & t.to_bits()) | (!m & f.to_bits()))
            }
            #[inline(always)]
            pub fn any(self) -> bool {
                self.lanes_set().any()
            }
            #[inline(always)]
            pub fn all(self) -> bool {
                self.lanes_set().all()
            }
            /// One bit per lane, lane 0 lowest, for a comparison mask.
            #[inline(always)]
            pub fn move_mask(self) -> i32 {
                self.lanes_set().to_bitmask() as i32
            }
            #[inline(always)]
            pub fn is_nan(self) -> Self {
                Self::mask(self.0.is_nan())
            }
            #[inline(always)]
            pub fn is_finite(self) -> Self {
                Self::mask(self.0.is_finite())
            }
            /// Hardware maximum: `rhs` when either lane is NaN.
            #[inline(always)]
            pub fn max(self, rhs: Self) -> Self {
                Self(self.0.simd_gt(rhs.0).select(self.0, rhs.0))
            }
            /// Hardware minimum: `rhs` when either lane is NaN.
            #[inline(always)]
            pub fn min(self, rhs: Self) -> Self {
                Self(self.0.simd_lt(rhs.0).select(self.0, rhs.0))
            }
            #[inline(always)]
            pub fn fast_max(self, rhs: Self) -> Self {
                self.max(rhs)
            }
            #[inline(always)]
            pub fn fast_min(self, rhs: Self) -> Self {
                self.min(rhs)
            }
            #[inline(always)]
            pub fn clamp(self, low: Self, high: Self) -> Self {
                self.max(low).min(high)
            }
            forward_unary!(simd: sqrt, recip, floor, ceil, trunc, signum);
            /// Round to nearest, ties to even, like the hardware rounding mode.
            #[inline(always)]
            pub fn round(self) -> Self {
                Self(math::round_ties_even(self.0))
            }
            #[inline(always)]
            pub fn fract(self) -> Self {
                self - self.floor()
            }
            #[inline(always)]
            pub fn copysign(self, sign: Self) -> Self {
                Self(self.0.copysign(sign.0))
            }
            #[inline(always)]
            pub fn mul_add(self, b: Self, c: Self) -> Self {
                self.madd(b, c)
            }
            #[inline(always)]
            pub fn mul_sub(self, b: Self, c: Self) -> Self {
                self.madd(b, -c)
            }
            #[inline(always)]
            pub fn mul_neg_add(self, b: Self, c: Self) -> Self {
                (-self).madd(b, c)
            }
            #[inline(always)]
            pub fn reduce_max(self) -> $elem {
                self.0.reduce_max()
            }
            #[inline(always)]
            pub fn reduce_min(self) -> $elem {
                self.0.reduce_min()
            }
            #[inline(always)]
            pub fn trunc_int(self) -> $ivec {
                $ivec(self.trunc().0.cast())
            }
            forward_unary!(math: exp, exp2, ln, log2);
            #[inline(always)]
            pub fn log10(self) -> Self {
                Self(math::ln(self.0) * Simd::splat(core::f64::consts::LOG10_E as $elem))
            }
            #[inline(always)]
            pub fn sin_cos(self) -> (Self, Self) {
                let (s, c) = math::sin_cos(self.0);
                (Self(s), Self(c))
            }
            #[inline(always)]
            pub fn sin(self) -> Self {
                self.sin_cos().0
            }
            #[inline(always)]
            pub fn cos(self) -> Self {
                self.sin_cos().1
            }
            #[inline(always)]
            pub fn tan(self) -> Self {
                let (s, c) = self.sin_cos();
                s / c
            }
            /// `self ^ exponent` for positive `self`; zero gives zero.
            #[inline(always)]
            pub fn powf(self, exponent: $elem) -> Self {
                self.pow_vec(Self::splat(exponent))
            }
            /// Lane-wise `self ^ exponent` for positive `self`; zero gives zero.
            #[inline(always)]
            pub fn $pow(self, exponent: Self) -> Self {
                self.pow_vec(exponent)
            }
            #[inline(always)]
            pub fn recip_sqrt(self) -> Self {
                Self::ONE / self.sqrt()
            }
            /// Lane-wise `self ^ exponent` for positive `self`; zero gives zero.
            #[inline(always)]
            pub fn pow_vec(self, exponent: Self) -> Self {
                let value = (exponent * self.ln()).exp();
                CmpEq::cmp_eq(self, Self::ZERO).blend(Self::ZERO, value)
            }
        }

        impl_cmps!(
            $name;
            CmpEq::cmp_eq => simd_eq,
            CmpNe::cmp_ne => simd_ne,
            CmpLt::cmp_lt => simd_lt,
            CmpLe::cmp_le => simd_le,
            CmpGt::cmp_gt => simd_gt,
            CmpGe::cmp_ge => simd_ge,
        );
    };
}

macro_rules! int_vector {
    ($name:ident, $elem:ty, $n:literal, $float:ident) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        #[repr(transparent)]
        pub struct $name(pub Simd<$elem, $n>);

        vector_common!($name, $elem, $n, 0, 1);
        int_bit_ops!($name; BitAnd::bitand (&), BitOr::bitor (|), BitXor::bitxor (^));

        impl Not for $name {
            type Output = Self;
            #[inline(always)]
            fn not(self) -> Self {
                Self(!self.0)
            }
        }
        impl Shl<i32> for $name {
            type Output = Self;
            #[inline(always)]
            fn shl(self, rhs: i32) -> Self {
                Self(self.0 << Simd::splat(rhs as $elem))
            }
        }
        impl Shr<i32> for $name {
            type Output = Self;
            #[inline(always)]
            fn shr(self, rhs: i32) -> Self {
                Self(self.0 >> Simd::splat(rhs as $elem))
            }
        }

        impl $name {
            #[inline(always)]
            fn mask(m: core::simd::Mask<$elem, $n>) -> Self {
                Self(m.to_simd())
            }
            #[inline(always)]
            pub fn blend(self, t: Self, f: Self) -> Self {
                Self(self.0.simd_lt(Simd::splat(0)).select(t.0, f.0))
            }
            #[inline(always)]
            pub fn max(self, rhs: Self) -> Self {
                Self(self.0.simd_max(rhs.0))
            }
            #[inline(always)]
            pub fn min(self, rhs: Self) -> Self {
                Self(self.0.simd_min(rhs.0))
            }
            #[inline(always)]
            pub fn round_float(self) -> $float {
                $float(self.0.cast())
            }
            #[inline(always)]
            pub fn move_mask(self) -> i32 {
                self.0.simd_lt(Simd::splat(0)).to_bitmask() as i32
            }
        }

        impl_cmps!($name; CmpEq::cmp_eq => simd_eq, CmpLt::cmp_lt => simd_lt, CmpGt::cmp_gt => simd_gt);
    };
}

float_vector!(f32x4, f32, 4, u32, i32, i32x4, pow_f32x4);
float_vector!(f32x8, f32, 8, u32, i32, i32x8, pow_f32x8);
float_vector!(f32x16, f32, 16, u32, i32, i32x16, pow_f32x16);
float_vector!(f64x2, f64, 2, u64, i64, i64x2, pow_f64x2);
float_vector!(f64x4, f64, 4, u64, i64, i64x4, pow_f64x4);
float_vector!(f64x8, f64, 8, u64, i64, i64x8, pow_f64x8);

impl From<f32x4> for f64x4 {
    #[inline]
    fn from(value: f32x4) -> Self {
        Self(value.0.cast())
    }
}
impl From<f64x4> for f32x4 {
    #[inline]
    fn from(value: f64x4) -> Self {
        Self(value.0.cast())
    }
}

int_vector!(i32x4, i32, 4, f32x4);
int_vector!(i32x8, i32, 8, f32x8);
int_vector!(i32x16, i32, 16, f32x16);
int_vector!(i64x2, i64, 2, f64x2);
int_vector!(i64x4, i64, 4, f64x4);
int_vector!(i64x8, i64, 8, f64x8);

impl f32x4 {
    /// Pipelined hardware reciprocal square root (`rsqrt` + Newton-Raphson FMA).
    /// Caller must ensure every lane is `> 0`.
    #[inline(always)]
    pub fn fast_recip_sqrt(self) -> Self {
        Self(math::rsqrt_f32x4(self.0))
    }
}

impl f32x8 {
    /// Pipelined hardware reciprocal square root (`rsqrt` + NR FMA),
    /// runtime-dispatched to AVX2 `_mm256_rsqrt_ps` when available.
    /// Caller must ensure every lane is `> 0`.
    #[inline(always)]
    pub fn fast_recip_sqrt(self) -> Self {
        Self(math::rsqrt_f32x8(self.0))
    }
}

impl f32x16 {
    /// Pipelined hardware reciprocal square root (`rsqrt` + NR FMA),
    /// runtime-dispatched to AVX-512 `_mm512_rsqrt14_ps` when available.
    /// Caller must ensure every lane is `> 0`.
    #[inline(always)]
    pub fn fast_recip_sqrt(self) -> Self {
        Self(math::rsqrt_f32x16(self.0))
    }
}

impl f64x4 {
    /// Stable `ln(1 + exp(x))`, reconstructed from producer-prepared quintics.
    /// Absolute error is bounded by `1.5e-14` in the clipped asymptotic tail.
    #[inline(always)]
    pub fn softplus(self) -> Self {
        Self(softplus::evaluate(self.0))
    }
}
