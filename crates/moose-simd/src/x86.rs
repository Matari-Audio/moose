//! `x86_64` backends: SSE2 (the target baseline), SSE4.2 (`x86-64-v2`),
//! AVX2 + FMA, AVX-512.
//!
//! AVX2 and AVX-512 vectors cross method boundaries as plain lane arrays,
//! not `__m256`/`__m512`: the methods have no `#[target_feature]` of their
//! own, so a register type in their signatures would be an ABI mismatch.
//! Every method is `#[inline(always)]` and only ever inlined into a
//! `#[target_feature]` function from [`crate::backend::dispatch`], where the
//! array round trips disappear.
#![allow(
    clippy::missing_transmute_annotations,
    reason = "every transmute is between a lane array and its same-sized register"
)]
#![allow(clippy::wildcard_imports, reason = "the intrinsics are the vocabulary")]

use core::arch::x86_64::*;
use core::mem::transmute;

use crate::backend::Backend;

/// Round to nearest, ties to even, without raising exceptions.
const NEAREST: i32 = _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC;

/// Binary lane ops forwarding directly (SSE2) or through lane-array
/// `transmute` (AVX2 / AVX-512).
macro_rules! binops {
    (direct $v:ty; $($name:ident => $op:ident),+ $(,)?) => {
        $(
            #[inline(always)]
            fn $name(self, a: $v, b: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $op(a, b) }
            }
        )+
    };
    (transmute [$t:ty; $lanes:literal]; $($name:ident => $op:ident),+ $(,)?) => {
        $(
            #[inline(always)]
            fn $name(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: `Self` exists only on CPUs with this tier's features
                // (`assume`; AVX-512DQ provides the float bitwise ops on AVX-512);
                // arrays and registers have the same size.
                unsafe { transmute($op(transmute(a), transmute(b))) }
            }
        )+
    };
}

macro_rules! sse_tier {
    (
        $(#[$doc:meta])*
        $name:ident, $t:ty, $v:ty, $lanes:literal, $mant:literal,
        $set1:ident, $loadu:ident, $storeu:ident, $add:ident, $sub:ident, $mul:ident,
        $div:ident, $sqrt:ident, $min:ident, $max:ident, $and:ident, $or:ident, $xor:ident,
        $to_int:ident, $from_int:ident, $slli:ident, $srli:ident,
        $cmplt:ident, $cmpeq:ident, $cmpunord:ident, $movemask:ident;
        $($tier_ops:tt)*
    ) => {
        $(#[$doc])*
        #[derive(Clone, Copy)]
        pub(crate) struct $name(());

        impl Backend for $name {
            type T = $t;
            type V = $v;
            type M = $v;
            const LANES: usize = $lanes;
            // One vector per step: with 16 registers, unrolling the transcendentals
            // spills (measured 3-10% slower).
            const UNROLL: usize = 1;

            #[inline(always)]
            unsafe fn assume() -> Self {
                Self(())
            }
            #[inline(always)]
            fn splat(self, x: $t) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $set1(x) }
            }
            #[inline(always)]
            fn load(self, src: &[$t]) -> $v {
                assert!(src.len() >= $lanes);
                // SAFETY: `src` holds at least `LANES` elements; the load is
                // unaligned.
                unsafe { $loadu(src.as_ptr()) }
            }
            #[inline(always)]
            fn store(self, v: $v, dst: &mut [$t]) {
                assert!(dst.len() >= $lanes);
                // SAFETY: `dst` holds at least `LANES` elements; the store is
                // unaligned.
                unsafe { $storeu(dst.as_mut_ptr(), v) }
            }
            binops!(direct $v; add => $add, sub => $sub, mul => $mul, div => $div);
            #[inline(always)]
            fn fma(self, a: $v, b: $v, c: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $add($mul(a, b), c) }
            }
            binops!(direct $v; min => $min, max => $max);
            #[inline(always)]
            fn sqrt(self, a: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $sqrt(a) }
            }
            binops!(direct $v; and => $and, xor => $xor, or => $or);
            #[inline(always)]
            fn shl_mant(self, a: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $from_int($slli::<$mant>($to_int(a))) }
            }
            #[inline(always)]
            fn shr_mant(self, a: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $from_int($srli::<$mant>($to_int(a))) }
            }
            binops!(direct $v; lt => $cmplt, eq => $cmpeq);
            #[inline(always)]
            fn nan(self, a: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $cmpunord(a, a) }
            }
            binops!(direct $v; mask_or => $or);
            #[inline(always)]
            fn any(self, m: $v) -> bool {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $movemask(m) != 0 }
            }
            $($tier_ops)*
        }
    };
}

/// Emits both SSE2 and SSE4.2 backends for one element type from a single
/// intrinsic table. SSE2 inherits [`Backend::round`] and blends with
/// `and`/`andnot`/`or`; SSE4.2 uses hardware `round` and `blendv`.
macro_rules! sse_pair {
    (
        $sse2:ident, $sse42:ident, $t:ty, $v:ty, $lanes:literal, $mant:literal,
        $set1:ident, $loadu:ident, $storeu:ident, $add:ident, $sub:ident, $mul:ident,
        $div:ident, $sqrt:ident, $min:ident, $max:ident, $and:ident, $andnot:ident,
        $or:ident, $xor:ident, $to_int:ident, $from_int:ident, $slli:ident, $srli:ident,
        $cmplt:ident, $cmpeq:ident, $cmpunord:ident, $movemask:ident,
        $blendv:ident, $round:ident
    ) => {
        sse_tier!(
            /// SSE2, part of every `x86_64` target. No FMA.
            $sse2, $t, $v, $lanes, $mant,
            $set1, $loadu, $storeu, $add, $sub, $mul,
            $div, $sqrt, $min, $max, $and, $or, $xor,
            $to_int, $from_int, $slli, $srli,
            $cmplt, $cmpeq, $cmpunord, $movemask;
            #[inline(always)]
            fn select(self, m: $v, a: $v, b: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $or($and(m, a), $andnot(m, b)) }
            }
        );

        sse_tier!(
            /// SSE4.1 + SSE4.2: hardware round and blend. No FMA. Made only after
            /// the CPU reports both.
            $sse42, $t, $v, $lanes, $mant,
            $set1, $loadu, $storeu, $add, $sub, $mul,
            $div, $sqrt, $min, $max, $and, $or, $xor,
            $to_int, $from_int, $slli, $srli,
            $cmplt, $cmpeq, $cmpunord, $movemask;
            #[inline(always)]
            fn round(self, x: $v) -> $v {
                // SAFETY: `Self` exists only on CPUs with SSE4.1 + SSE4.2 (`assume`).
                unsafe { $round::<NEAREST>(x) }
            }
            #[inline(always)]
            fn select(self, m: $v, a: $v, b: $v) -> $v {
                // SAFETY: as in `round`.
                unsafe { $blendv(b, a, m) }
            }
        );
    };
}

sse_pair!(
    Sse2F32,
    Sse42F32,
    f32,
    __m128,
    4,
    23,
    _mm_set1_ps,
    _mm_loadu_ps,
    _mm_storeu_ps,
    _mm_add_ps,
    _mm_sub_ps,
    _mm_mul_ps,
    _mm_div_ps,
    _mm_sqrt_ps,
    _mm_min_ps,
    _mm_max_ps,
    _mm_and_ps,
    _mm_andnot_ps,
    _mm_or_ps,
    _mm_xor_ps,
    _mm_castps_si128,
    _mm_castsi128_ps,
    _mm_slli_epi32,
    _mm_srli_epi32,
    _mm_cmplt_ps,
    _mm_cmpeq_ps,
    _mm_cmpunord_ps,
    _mm_movemask_ps,
    _mm_blendv_ps,
    _mm_round_ps
);

sse_pair!(
    Sse2F64,
    Sse42F64,
    f64,
    __m128d,
    2,
    52,
    _mm_set1_pd,
    _mm_loadu_pd,
    _mm_storeu_pd,
    _mm_add_pd,
    _mm_sub_pd,
    _mm_mul_pd,
    _mm_div_pd,
    _mm_sqrt_pd,
    _mm_min_pd,
    _mm_max_pd,
    _mm_and_pd,
    _mm_andnot_pd,
    _mm_or_pd,
    _mm_xor_pd,
    _mm_castpd_si128,
    _mm_castsi128_pd,
    _mm_slli_epi64,
    _mm_srli_epi64,
    _mm_cmplt_pd,
    _mm_cmpeq_pd,
    _mm_cmpunord_pd,
    _mm_movemask_pd,
    _mm_blendv_pd,
    _mm_round_pd
);

/// Mask methods for AVX2 (lane-vector masks) and AVX-512 (k-register bitmasks).
macro_rules! avx_mask {
    ($t:ty, $lanes:literal; vec_mask($cmp:ident, $blendv:ident, $movemask:ident)) => {
        type M = [$t; $lanes];

        #[inline(always)]
        fn lt(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
            // SAFETY: as in `add`.
            unsafe { transmute($cmp::<_CMP_LT_OQ>(transmute(a), transmute(b))) }
        }
        #[inline(always)]
        fn eq(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
            // SAFETY: as in `add`.
            unsafe { transmute($cmp::<_CMP_EQ_OQ>(transmute(a), transmute(b))) }
        }
        #[inline(always)]
        fn nan(self, a: [$t; $lanes]) -> [$t; $lanes] {
            // SAFETY: as in `add`.
            unsafe { transmute($cmp::<_CMP_UNORD_Q>(transmute(a), transmute(a))) }
        }
        #[inline(always)]
        fn mask_or(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
            self.or(a, b)
        }
        #[inline(always)]
        fn any(self, m: [$t; $lanes]) -> bool {
            // SAFETY: as in `add`.
            unsafe { $movemask(transmute(m)) != 0 }
        }
        #[inline(always)]
        fn select(self, m: [$t; $lanes], a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
            // SAFETY: as in `add`.
            unsafe { transmute($blendv(transmute(b), transmute(a), transmute(m))) }
        }
    };
    ($t:ty, $lanes:literal; k_mask($mask:ty, $cmp:ident, $blend:ident)) => {
        type M = $mask;

        #[inline(always)]
        fn lt(self, a: [$t; $lanes], b: [$t; $lanes]) -> $mask {
            // SAFETY: as in `add`.
            unsafe { $cmp::<_CMP_LT_OQ>(transmute(a), transmute(b)) }
        }
        #[inline(always)]
        fn eq(self, a: [$t; $lanes], b: [$t; $lanes]) -> $mask {
            // SAFETY: as in `add`.
            unsafe { $cmp::<_CMP_EQ_OQ>(transmute(a), transmute(b)) }
        }
        #[inline(always)]
        fn nan(self, a: [$t; $lanes]) -> $mask {
            // SAFETY: as in `add`.
            unsafe { $cmp::<_CMP_UNORD_Q>(transmute(a), transmute(a)) }
        }
        #[inline(always)]
        fn mask_or(self, a: $mask, b: $mask) -> $mask {
            a | b
        }
        #[inline(always)]
        fn any(self, m: $mask) -> bool {
            m != 0
        }
        #[inline(always)]
        fn select(self, m: $mask, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
            // SAFETY: as in `add`.
            unsafe { transmute($blend(m, transmute(b), transmute(a))) }
        }
    };
}

macro_rules! avx_backend {
    (
        $(#[$doc:meta])*
        $name:ident, $t:ty, $lanes:literal, $unroll:literal, $mant:literal,
        $add:ident, $sub:ident, $mul:ident,
        $div:ident, $sqrt:ident, $round:ident, $fmadd:ident, $min:ident, $max:ident,
        $and:ident, $or:ident, $xor:ident,
        $to_int:ident, $from_int:ident, $slli:ident, $srli:ident,
        $mask_kind:ident($($mask_args:tt)+)
    ) => {
        $(#[$doc])*
        #[derive(Clone, Copy)]
        pub(crate) struct $name(());

        impl Backend for $name {
            type T = $t;
            type V = [$t; $lanes];
            const LANES: usize = $lanes;
            // AVX2 has 16 registers (`UNROLL = 1`, matching SSE); AVX-512 has
            // 32 (`UNROLL = 2`, two vectors in flight without spills).
            const UNROLL: usize = $unroll;

            #[inline(always)]
            unsafe fn assume() -> Self {
                Self(())
            }
            #[inline(always)]
            fn splat(self, x: $t) -> [$t; $lanes] {
                [x; $lanes]
            }
            #[inline(always)]
            fn load(self, src: &[$t]) -> [$t; $lanes] {
                let mut v = [src[0]; $lanes];
                v.copy_from_slice(&src[..$lanes]);
                v
            }
            #[inline(always)]
            fn store(self, v: [$t; $lanes], dst: &mut [$t]) {
                dst[..$lanes].copy_from_slice(&v);
            }
            binops!(transmute [$t; $lanes]; add => $add, sub => $sub, mul => $mul, div => $div);
            #[inline(always)]
            fn sqrt(self, a: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($sqrt(transmute(a))) }
            }
            #[inline(always)]
            fn round(self, x: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($round::<NEAREST>(transmute(x))) }
            }
            binops!(transmute [$t; $lanes]; xor => $xor);
            #[inline(always)]
            fn fma(self, a: [$t; $lanes], b: [$t; $lanes], c: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($fmadd(transmute(a), transmute(b), transmute(c))) }
            }
            binops!(transmute [$t; $lanes]; min => $min, max => $max, and => $and, or => $or);
            #[inline(always)]
            fn shl_mant(self, a: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($from_int($slli::<$mant>($to_int(transmute(a))))) }
            }
            #[inline(always)]
            fn shr_mant(self, a: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($from_int($srli::<$mant>($to_int(transmute(a))))) }
            }
            avx_mask!($t, $lanes; $mask_kind($($mask_args)+));
        }
    };
}

avx_backend!(
    /// AVX2 with FMA. Made only after the CPU reports both.
    Avx2F32,
    f32,
    8,
    1,
    23,
    _mm256_add_ps,
    _mm256_sub_ps,
    _mm256_mul_ps,
    _mm256_div_ps,
    _mm256_sqrt_ps,
    _mm256_round_ps,
    _mm256_fmadd_ps,
    _mm256_min_ps,
    _mm256_max_ps,
    _mm256_and_ps,
    _mm256_or_ps,
    _mm256_xor_ps,
    _mm256_castps_si256,
    _mm256_castsi256_ps,
    _mm256_slli_epi32,
    _mm256_srli_epi32,
    vec_mask(_mm256_cmp_ps, _mm256_blendv_ps, _mm256_movemask_ps)
);

avx_backend!(
    /// AVX2 with FMA. Made only after the CPU reports both.
    Avx2F64,
    f64,
    4,
    1,
    52,
    _mm256_add_pd,
    _mm256_sub_pd,
    _mm256_mul_pd,
    _mm256_div_pd,
    _mm256_sqrt_pd,
    _mm256_round_pd,
    _mm256_fmadd_pd,
    _mm256_min_pd,
    _mm256_max_pd,
    _mm256_and_pd,
    _mm256_or_pd,
    _mm256_xor_pd,
    _mm256_castpd_si256,
    _mm256_castsi256_pd,
    _mm256_slli_epi64,
    _mm256_srli_epi64,
    vec_mask(_mm256_cmp_pd, _mm256_blendv_pd, _mm256_movemask_pd)
);

avx_backend!(
    /// AVX-512 F/VL/DQ/BW with AVX2 and FMA. Made only after the CPU
    /// reports all of them.
    Avx512F32,
    f32,
    16,
    2,
    23,
    _mm512_add_ps,
    _mm512_sub_ps,
    _mm512_mul_ps,
    _mm512_div_ps,
    _mm512_sqrt_ps,
    _mm512_roundscale_ps,
    _mm512_fmadd_ps,
    _mm512_min_ps,
    _mm512_max_ps,
    _mm512_and_ps,
    _mm512_or_ps,
    _mm512_xor_ps,
    _mm512_castps_si512,
    _mm512_castsi512_ps,
    _mm512_slli_epi32,
    _mm512_srli_epi32,
    k_mask(__mmask16, _mm512_cmp_ps_mask, _mm512_mask_blend_ps)
);

avx_backend!(
    /// AVX-512 F/VL/DQ/BW with AVX2 and FMA. Made only after the CPU
    /// reports all of them.
    Avx512F64,
    f64,
    8,
    2,
    52,
    _mm512_add_pd,
    _mm512_sub_pd,
    _mm512_mul_pd,
    _mm512_div_pd,
    _mm512_sqrt_pd,
    _mm512_roundscale_pd,
    _mm512_fmadd_pd,
    _mm512_min_pd,
    _mm512_max_pd,
    _mm512_and_pd,
    _mm512_or_pd,
    _mm512_xor_pd,
    _mm512_castpd_si512,
    _mm512_castsi512_pd,
    _mm512_slli_epi64,
    _mm512_srli_epi64,
    k_mask(__mmask8, _mm512_cmp_pd_mask, _mm512_mask_blend_pd)
);
