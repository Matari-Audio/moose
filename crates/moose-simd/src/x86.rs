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

use crate::backend::{Backend, Elem};

/// Round to nearest, ties to even, without raising exceptions.
const NEAREST: i32 = _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC;

/// The SSE2 blend and round (`and`/`andnot`/`or` and the `ROUND` trick) and
/// their SSE4.1 instructions, for the two SSE tiers.
macro_rules! sse_flavours {
    ($t:ty, $v:ty, $set1:ident, $add:ident, $sub:ident, $and:ident, $andnot:ident, $or:ident,
     $blendv:ident, $round:ident,
     $sel2:ident, $round2:ident, $sel41:ident, $round41:ident) => {
        /// # Safety
        /// SSE2 only, part of every `x86_64` target.
        #[inline(always)]
        unsafe fn $sel2(m: $v, a: $v, b: $v) -> $v {
            // SAFETY: SSE2 is part of every `x86_64` target.
            unsafe { $or($and(m, a), $andnot(m, b)) }
        }
        /// # Safety
        /// As for the blend above.
        #[inline(always)]
        unsafe fn $round2(x: $v) -> $v {
            // SAFETY: SSE2 is part of every `x86_64` target.
            unsafe {
                let r = $set1(<$t as Elem>::ROUND);
                $sub($add(x, r), r)
            }
        }
        /// # Safety
        /// The CPU must support SSE4.1.
        #[inline(always)]
        unsafe fn $sel41(m: $v, a: $v, b: $v) -> $v {
            // SAFETY: the caller guarantees SSE4.1.
            unsafe { $blendv(b, a, m) }
        }
        /// # Safety
        /// The CPU must support SSE4.1.
        #[inline(always)]
        unsafe fn $round41(x: $v) -> $v {
            // SAFETY: the caller guarantees SSE4.1.
            unsafe { $round::<NEAREST>(x) }
        }
    };
}

sse_flavours!(
    f32,
    __m128,
    _mm_set1_ps,
    _mm_add_ps,
    _mm_sub_ps,
    _mm_and_ps,
    _mm_andnot_ps,
    _mm_or_ps,
    _mm_blendv_ps,
    _mm_round_ps,
    select_sse2_ps,
    round_sse2_ps,
    select_sse41_ps,
    round_sse41_ps
);
sse_flavours!(
    f64,
    __m128d,
    _mm_set1_pd,
    _mm_add_pd,
    _mm_sub_pd,
    _mm_and_pd,
    _mm_andnot_pd,
    _mm_or_pd,
    _mm_blendv_pd,
    _mm_round_pd,
    select_sse2_pd,
    round_sse2_pd,
    select_sse41_pd,
    round_sse41_pd
);

macro_rules! sse_backend {
    (
        $(#[$doc:meta])*
        $name:ident, $t:ty, $v:ty, $lanes:literal, $mant:literal,
        $set1:ident, $loadu:ident, $storeu:ident, $add:ident, $sub:ident, $mul:ident,
        $div:ident, $sqrt:ident, $min:ident, $max:ident, $and:ident, $or:ident, $xor:ident,
        $to_int:ident, $from_int:ident, $slli:ident, $srli:ident,
        $cmplt:ident, $cmpeq:ident, $cmpunord:ident, $movemask:ident,
        $select:ident, $round:ident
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
            #[inline(always)]
            fn add(self, a: $v, b: $v) -> $v {
                // SAFETY: SSE2 is part of every `x86_64` target.
                unsafe { $add(a, b) }
            }
            #[inline(always)]
            fn sub(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $sub(a, b) }
            }
            #[inline(always)]
            fn mul(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $mul(a, b) }
            }
            #[inline(always)]
            fn div(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $div(a, b) }
            }
            #[inline(always)]
            fn fma(self, a: $v, b: $v, c: $v) -> $v {
                // SAFETY: as above.
                unsafe { $add($mul(a, b), c) }
            }
            #[inline(always)]
            fn min(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $min(a, b) }
            }
            #[inline(always)]
            fn max(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $max(a, b) }
            }
            #[inline(always)]
            fn sqrt(self, a: $v) -> $v {
                // SAFETY: as above.
                unsafe { $sqrt(a) }
            }
            #[inline(always)]
            fn round(self, x: $v) -> $v {
                // SAFETY: `Self` exists only on CPUs with its tier's features
                // (`assume`).
                unsafe { $round(x) }
            }
            #[inline(always)]
            fn and(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $and(a, b) }
            }
            #[inline(always)]
            fn xor(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $xor(a, b) }
            }
            #[inline(always)]
            fn or(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $or(a, b) }
            }
            #[inline(always)]
            fn shl_mant(self, a: $v) -> $v {
                // SAFETY: as above.
                unsafe { $from_int($slli::<$mant>($to_int(a))) }
            }
            #[inline(always)]
            fn shr_mant(self, a: $v) -> $v {
                // SAFETY: as above.
                unsafe { $from_int($srli::<$mant>($to_int(a))) }
            }
            #[inline(always)]
            fn lt(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $cmplt(a, b) }
            }
            #[inline(always)]
            fn eq(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $cmpeq(a, b) }
            }
            #[inline(always)]
            fn nan(self, a: $v) -> $v {
                // SAFETY: as above.
                unsafe { $cmpunord(a, a) }
            }
            #[inline(always)]
            fn mask_or(self, a: $v, b: $v) -> $v {
                // SAFETY: as above.
                unsafe { $or(a, b) }
            }
            #[inline(always)]
            fn any(self, m: $v) -> bool {
                // SAFETY: as above.
                unsafe { $movemask(m) != 0 }
            }
            #[inline(always)]
            fn select(self, m: $v, a: $v, b: $v) -> $v {
                // SAFETY: as in `round`.
                unsafe { $select(m, a, b) }
            }
        }
    };
}

sse_backend!(
    /// SSE2, part of every `x86_64` target. No FMA.
    Sse2F32,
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
    select_sse2_ps,
    round_sse2_ps
);

sse_backend!(
    /// SSE2, part of every `x86_64` target. No FMA.
    Sse2F64,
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
    select_sse2_pd,
    round_sse2_pd
);

sse_backend!(
    /// SSE4.1 + SSE4.2: hardware round and blend. No FMA. Made only after
    /// the CPU reports both.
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
    select_sse41_ps,
    round_sse41_ps
);

sse_backend!(
    /// SSE4.1 + SSE4.2: hardware round and blend. No FMA. Made only after
    /// the CPU reports both.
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
    select_sse41_pd,
    round_sse41_pd
);

macro_rules! avx2_backend {
    (
        $name:ident, $t:ty, $lanes:literal, $mant:literal,
        $add:ident, $sub:ident, $mul:ident,
        $div:ident, $sqrt:ident, $round:ident, $fmadd:ident, $min:ident, $max:ident,
        $and:ident, $or:ident, $xor:ident,
        $to_int:ident, $from_int:ident, $slli:ident, $srli:ident,
        $cmp:ident, $blendv:ident, $movemask:ident
    ) => {
        /// AVX2 with FMA. Made only after the CPU reports both.
        #[derive(Clone, Copy)]
        pub(crate) struct $name(());

        impl Backend for $name {
            type T = $t;
            type V = [$t; $lanes];
            type M = [$t; $lanes];
            const LANES: usize = $lanes;
            // As for SSE: 16 registers.
            const UNROLL: usize = 1;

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
            #[inline(always)]
            fn add(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: `Self` exists only on CPUs with AVX2 and FMA
                // (`assume`); arrays and registers have the same size.
                unsafe { transmute($add(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn sub(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($sub(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn mul(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($mul(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn div(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($div(transmute(a), transmute(b))) }
            }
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
            #[inline(always)]
            fn xor(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add` (AVX-512DQ provides the float `xor`).
                unsafe { transmute($xor(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn fma(self, a: [$t; $lanes], b: [$t; $lanes], c: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($fmadd(transmute(a), transmute(b), transmute(c))) }
            }
            #[inline(always)]
            fn min(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($min(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn max(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($max(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn and(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($and(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn or(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($or(transmute(a), transmute(b))) }
            }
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
        }
    };
}

avx2_backend!(
    Avx2F32,
    f32,
    8,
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
    _mm256_cmp_ps,
    _mm256_blendv_ps,
    _mm256_movemask_ps
);

avx2_backend!(
    Avx2F64,
    f64,
    4,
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
    _mm256_cmp_pd,
    _mm256_blendv_pd,
    _mm256_movemask_pd
);

macro_rules! avx512_backend {
    (
        $name:ident, $t:ty, $lanes:literal, $mask:ty, $mant:literal,
        $add:ident, $sub:ident, $mul:ident,
        $div:ident, $sqrt:ident, $round:ident, $fmadd:ident, $min:ident, $max:ident,
        $and:ident, $or:ident, $xor:ident,
        $to_int:ident, $from_int:ident, $slli:ident, $srli:ident,
        $cmp:ident, $blend:ident
    ) => {
        /// AVX-512 F/VL/DQ/BW with AVX2 and FMA. Made only after the CPU
        /// reports all of them.
        #[derive(Clone, Copy)]
        pub(crate) struct $name(());

        impl Backend for $name {
            type T = $t;
            type V = [$t; $lanes];
            type M = $mask;
            const LANES: usize = $lanes;
            // 32 registers: two vectors in flight, no spills.
            const UNROLL: usize = 2;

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
            #[inline(always)]
            fn add(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: `Self` exists only on CPUs with the AVX-512 tier's
                // features (`assume`); arrays and registers have the same size.
                unsafe { transmute($add(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn sub(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($sub(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn mul(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($mul(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn div(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($div(transmute(a), transmute(b))) }
            }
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
            #[inline(always)]
            fn xor(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add` (AVX-512DQ provides the float `xor`).
                unsafe { transmute($xor(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn fma(self, a: [$t; $lanes], b: [$t; $lanes], c: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($fmadd(transmute(a), transmute(b), transmute(c))) }
            }
            #[inline(always)]
            fn min(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($min(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn max(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add`.
                unsafe { transmute($max(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn and(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `add` (AVX-512DQ provides the float `and`).
                unsafe { transmute($and(transmute(a), transmute(b))) }
            }
            #[inline(always)]
            fn or(self, a: [$t; $lanes], b: [$t; $lanes]) -> [$t; $lanes] {
                // SAFETY: as in `and`.
                unsafe { transmute($or(transmute(a), transmute(b))) }
            }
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
        }
    };
}

avx512_backend!(
    Avx512F32,
    f32,
    16,
    __mmask16,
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
    _mm512_cmp_ps_mask,
    _mm512_mask_blend_ps
);

avx512_backend!(
    Avx512F64,
    f64,
    8,
    __mmask8,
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
    _mm512_cmp_pd_mask,
    _mm512_mask_blend_pd
);
