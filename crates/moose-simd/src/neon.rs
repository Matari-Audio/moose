//! `aarch64` backend: NEON, part of every `aarch64` target. NEON always has
//! fused multiply-add, so `mac`/`mix` and every polynomial fuse. Streaming
//! loops keep four independent vectors in flight (16 `f32` / 8 `f64` per
//! iteration): Apple M-series cores have four FP pipes and a 3-4 cycle FMA
//! latency. `min`/`max` are the IEEE `minNum`/`maxNum` forms.
#![allow(clippy::wildcard_imports, reason = "the intrinsics are the vocabulary")]

use core::arch::aarch64::*;

use crate::backend::Backend;

/// NEON at `f32`, four lanes.
#[derive(Clone, Copy)]
pub(crate) struct NeonF32(());

impl Backend for NeonF32 {
    type T = f32;
    type V = float32x4_t;
    type M = uint32x4_t;
    const LANES: usize = 4;
    const UNROLL: usize = 4;

    #[inline(always)]
    unsafe fn assume() -> Self {
        Self(())
    }
    #[inline(always)]
    fn splat(self, x: f32) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vdupq_n_f32(x) }
    }
    #[inline(always)]
    fn load(self, src: &[f32]) -> float32x4_t {
        assert!(src.len() >= 4);
        // SAFETY: `src` holds at least four elements.
        unsafe { vld1q_f32(src.as_ptr()) }
    }
    #[inline(always)]
    fn store(self, v: float32x4_t, dst: &mut [f32]) {
        assert!(dst.len() >= 4);
        // SAFETY: `dst` holds at least four elements.
        unsafe { vst1q_f32(dst.as_mut_ptr(), v) }
    }
    #[inline(always)]
    fn add(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vaddq_f32(a, b) }
    }
    #[inline(always)]
    fn sub(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vsubq_f32(a, b) }
    }
    #[inline(always)]
    fn mul(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmulq_f32(a, b) }
    }
    #[inline(always)]
    fn div(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vdivq_f32(a, b) }
    }
    #[inline(always)]
    fn fma(self, a: float32x4_t, b: float32x4_t, c: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vfmaq_f32(c, a, b) }
    }
    #[inline(always)]
    fn min(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vminnmq_f32(a, b) }
    }
    #[inline(always)]
    fn max(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmaxnmq_f32(a, b) }
    }
    #[inline(always)]
    fn sqrt(self, a: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vsqrtq_f32(a) }
    }
    #[inline(always)]
    fn round(self, x: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vrndnq_f32(x) }
    }
    #[inline(always)]
    fn abs(self, a: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vabsq_f32(a) }
    }
    #[inline(always)]
    fn xor(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe {
            vreinterpretq_f32_u32(veorq_u32(
                vreinterpretq_u32_f32(a),
                vreinterpretq_u32_f32(b),
            ))
        }
    }
    #[inline(always)]
    fn and(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe {
            vreinterpretq_f32_u32(vandq_u32(
                vreinterpretq_u32_f32(a),
                vreinterpretq_u32_f32(b),
            ))
        }
    }
    #[inline(always)]
    fn or(self, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe {
            vreinterpretq_f32_u32(vorrq_u32(
                vreinterpretq_u32_f32(a),
                vreinterpretq_u32_f32(b),
            ))
        }
    }
    #[inline(always)]
    fn shl_mant(self, a: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vreinterpretq_f32_u32(vshlq_n_u32::<23>(vreinterpretq_u32_f32(a))) }
    }
    #[inline(always)]
    fn shr_mant(self, a: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vreinterpretq_f32_u32(vshrq_n_u32::<23>(vreinterpretq_u32_f32(a))) }
    }
    #[inline(always)]
    fn lt(self, a: float32x4_t, b: float32x4_t) -> uint32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vcltq_f32(a, b) }
    }
    #[inline(always)]
    fn eq(self, a: float32x4_t, b: float32x4_t) -> uint32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vceqq_f32(a, b) }
    }
    #[inline(always)]
    fn nan(self, a: float32x4_t) -> uint32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmvnq_u32(vceqq_f32(a, a)) }
    }
    #[inline(always)]
    fn mask_or(self, a: uint32x4_t, b: uint32x4_t) -> uint32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vorrq_u32(a, b) }
    }
    #[inline(always)]
    fn any(self, m: uint32x4_t) -> bool {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmaxvq_u32(m) != 0 }
    }
    #[inline(always)]
    fn select(self, m: uint32x4_t, a: float32x4_t, b: float32x4_t) -> float32x4_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vbslq_f32(m, a, b) }
    }
}

/// NEON at `f64`, two lanes.
#[derive(Clone, Copy)]
pub(crate) struct NeonF64(());

impl Backend for NeonF64 {
    type T = f64;
    type V = float64x2_t;
    type M = uint64x2_t;
    const LANES: usize = 2;
    const UNROLL: usize = 4;

    #[inline(always)]
    unsafe fn assume() -> Self {
        Self(())
    }
    #[inline(always)]
    fn splat(self, x: f64) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vdupq_n_f64(x) }
    }
    #[inline(always)]
    fn load(self, src: &[f64]) -> float64x2_t {
        assert!(src.len() >= 2);
        // SAFETY: `src` holds at least two elements.
        unsafe { vld1q_f64(src.as_ptr()) }
    }
    #[inline(always)]
    fn store(self, v: float64x2_t, dst: &mut [f64]) {
        assert!(dst.len() >= 2);
        // SAFETY: `dst` holds at least two elements.
        unsafe { vst1q_f64(dst.as_mut_ptr(), v) }
    }
    #[inline(always)]
    fn add(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vaddq_f64(a, b) }
    }
    #[inline(always)]
    fn sub(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vsubq_f64(a, b) }
    }
    #[inline(always)]
    fn mul(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmulq_f64(a, b) }
    }
    #[inline(always)]
    fn div(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vdivq_f64(a, b) }
    }
    #[inline(always)]
    fn fma(self, a: float64x2_t, b: float64x2_t, c: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vfmaq_f64(c, a, b) }
    }
    #[inline(always)]
    fn min(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vminnmq_f64(a, b) }
    }
    #[inline(always)]
    fn max(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmaxnmq_f64(a, b) }
    }
    #[inline(always)]
    fn sqrt(self, a: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vsqrtq_f64(a) }
    }
    #[inline(always)]
    fn round(self, x: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vrndnq_f64(x) }
    }
    #[inline(always)]
    fn abs(self, a: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vabsq_f64(a) }
    }
    #[inline(always)]
    fn xor(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe {
            vreinterpretq_f64_u64(veorq_u64(
                vreinterpretq_u64_f64(a),
                vreinterpretq_u64_f64(b),
            ))
        }
    }
    #[inline(always)]
    fn and(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe {
            vreinterpretq_f64_u64(vandq_u64(
                vreinterpretq_u64_f64(a),
                vreinterpretq_u64_f64(b),
            ))
        }
    }
    #[inline(always)]
    fn or(self, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe {
            vreinterpretq_f64_u64(vorrq_u64(
                vreinterpretq_u64_f64(a),
                vreinterpretq_u64_f64(b),
            ))
        }
    }
    #[inline(always)]
    fn shl_mant(self, a: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vreinterpretq_f64_u64(vshlq_n_u64::<52>(vreinterpretq_u64_f64(a))) }
    }
    #[inline(always)]
    fn shr_mant(self, a: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vreinterpretq_f64_u64(vshrq_n_u64::<52>(vreinterpretq_u64_f64(a))) }
    }
    #[inline(always)]
    fn lt(self, a: float64x2_t, b: float64x2_t) -> uint64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vcltq_f64(a, b) }
    }
    #[inline(always)]
    fn eq(self, a: float64x2_t, b: float64x2_t) -> uint64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vceqq_f64(a, b) }
    }
    #[inline(always)]
    fn nan(self, a: float64x2_t) -> uint64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vreinterpretq_u64_u32(vmvnq_u32(vreinterpretq_u32_u64(vceqq_f64(a, a)))) }
    }
    #[inline(always)]
    fn mask_or(self, a: uint64x2_t, b: uint64x2_t) -> uint64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vorrq_u64(a, b) }
    }
    #[inline(always)]
    fn any(self, m: uint64x2_t) -> bool {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vmaxvq_u32(vreinterpretq_u32_u64(m)) != 0 }
    }
    #[inline(always)]
    fn select(self, m: uint64x2_t, a: float64x2_t, b: float64x2_t) -> float64x2_t {
        // SAFETY: NEON is part of every `aarch64` target.
        unsafe { vbslq_f64(m, a, b) }
    }
}
