//! The first [`moose_simd::tier`] call (CPU detection without `initialize`)
//! and every op allocate nothing on the calling thread, so both are safe on
//! an audio thread. One test per binary: nothing else has touched the tier.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use moose_simd::{math, math64, ops, ops64};

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: forwards every call unchanged to `System`; the counter is a
// const-initialized thread-local `Cell` with no destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn first_tier_lookup_and_every_op_never_allocate() {
    let src = vec![0.25_f32; 512];
    let other = vec![-0.5_f32; 512];
    let mut out = vec![0.0_f32; 512];
    let src64 = vec![0.25_f64; 512];
    let other64 = vec![-0.5_f64; 512];
    let mut out64 = vec![0.0_f64; 512];

    let before = ALLOCS.with(Cell::get);
    let tier = moose_simd::tier();
    assert!(tier.supported());
    for n in [0, 1, 17, 64, 512] {
        let (o, s, b) = (&mut out[..n], &src[..n], &other[..n]);
        ops::gain_block(o, 0.5);
        ops::scale_block(o, s, 0.5);
        ops::mul_block(o, s, b);
        ops::mac_block(o, s, 0.5);
        ops::mix_block(o, s, 0.5, b, 0.5);
        std::hint::black_box(ops::abs_max_block(s));
        math::exp2_block(o, s);
        math::log2_block(o, s);
        math::tanh_block(o, s);
        math::db_to_linear_block(o, s);
        math::linear_to_db_block(o, s);
        math::exp_block(o, s);
        math::ln_block(o, s);
        math::rsqrt_block(o, s);
        math::softplus_block(o, s);
        ops::clamp_finite_block(o, 1.0);
        let (sin, cos) = o.split_at_mut(n / 2);
        math::sin_cos_block(sin, cos, s);

        let (o, s, b) = (&mut out64[..n], &src64[..n], &other64[..n]);
        ops64::gain_block(o, 0.5);
        ops64::scale_block(o, s, 0.5);
        ops64::mul_block(o, s, b);
        ops64::mac_block(o, s, 0.5);
        ops64::mix_block(o, s, 0.5, b, 0.5);
        std::hint::black_box(ops64::abs_max_block(s));
        math64::exp2_block(o, s);
        math64::log2_block(o, s);
        math64::tanh_block(o, s);
        math64::db_to_linear_block(o, s);
        math64::linear_to_db_block(o, s);
        math64::exp_block(o, s);
        math64::ln_block(o, s);
        math64::rsqrt_block(o, s);
        math64::softplus_block(o, s);
        ops64::clamp_finite_block(o, 1.0);
        let (sin, cos) = o.split_at_mut(n / 2);
        math64::sin_cos_block(sin, cos, s);
    }
    assert_eq!(moose_simd::tier(), tier, "detection is stable");
    assert_eq!(
        ALLOCS.with(Cell::get),
        before,
        "allocated on the audio path"
    );
}
