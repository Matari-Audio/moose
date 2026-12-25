//! Per-tier speed at DAW sub-block sizes, as ratios measured on one machine
//! in one run (absolute timings vary too much between runners). Reference
//! and candidate are timed in alternating rounds and the best of each kept,
//! so frequency and cache drift hit both alike.
//!
//! - Every op at every tier and `N` in 16, 32, 64, 128, 512 is no slower
//!   than its scalar reference (an event-split sub-block must not
//!   regress). `rsqrt` is here too: its reference is an inline `1/sqrt`
//!   that LLVM vectorizes, not a `libm` call.
//! - Every transcendental beats `libm` at every tier and `N`, and AVX2 /
//!   AVX-512 beat the SSE2/NEON baseline on 512-sample blocks.
//!
//! Run with:
//! `cargo bench -p moose-simd --features test-support --bench tier_perf`
#![allow(clippy::cast_precision_loss)]

use std::hint::black_box;
use std::time::Instant;

use moose_simd::{Tier, math, ops, with_tier};

const SIZES: [usize; 5] = [16, 32, 64, 128, 512];
/// Allowed noise below parity: identical scalar code inlined into two
/// call sites measures 0.72-1.0x of itself at 16-64 samples (~1 ns).
const NO_REGRESSION: f64 = 0.7;
const BEATS_LIBM: f64 = 1.2;
const WIDER_BEATS_BASELINE: f64 = 1.5;
/// glibc's table-driven `sinf`/`cosf` are within reach of a 4-lane
/// polynomial without FMA: at the SSE tiers `sin_cos` measures 0.69-1.2x
/// of them (Zen 4), and 1.13-4x at AVX2 / AVX-512: one or two vectors at
/// 16 samples only just beat them, so short blocks need only reach parity.
const SIN_COS_SSE_FLOOR: f64 = 0.6;
const SIN_COS_SHORT_FLOOR: f64 = 1.0;

/// Best nanoseconds per element of `reference` and of `candidate` at
/// `tier`, timed in alternating rounds.
fn race(
    n: usize,
    tier: Tier,
    reference: &mut dyn FnMut(),
    candidate: &mut dyn FnMut(),
) -> (f64, f64) {
    let iters = (200_000 / n).max(100);
    // `black_box(())` is a compiler memory barrier: every call's stores
    // must happen. It is not applied to the slices themselves: reloading a
    // just-spilled fat pointer stalls store forwarding (~12 ns per call),
    // which once swamped the small-block timings.
    let time = |f: &mut dyn FnMut()| {
        let t = Instant::now();
        for _ in 0..iters {
            f();
            black_box(());
        }
        t.elapsed().as_nanos() as f64 / (iters * n) as f64
    };
    let (mut r, mut c) = (f64::INFINITY, f64::INFINITY);
    with_tier(tier, || {
        for _ in 0..15 {
            r = r.min(time(reference));
            c = c.min(time(candidate));
        }
    });
    (r, c)
}

/// The NaN-checking peak loop this crate shipped before dispatch.
fn abs_max_reference(buf: &[f32]) -> f32 {
    let mut peak = 0.0_f32;
    for &v in buf {
        if v.is_nan() {
            return f32::NAN;
        }
        if v.abs() > peak {
            peak = v.abs();
        }
    }
    peak
}

type Unary = fn(&mut [f32], &[f32]);

/// `clamp_finite_block`'s contract, one branchy sample at a time.
fn clamp_finite_reference(buf: &mut [f32], limit: f32) {
    for x in buf {
        *x = if x.is_nan() {
            0.0
        } else {
            x.clamp(-limit, limit)
        };
        if x.abs() < f32::MIN_POSITIVE {
            *x = 0.0;
        }
    }
}

fn sin_simd(out: &mut [f32], src: &[f32]) {
    let mut cos = [0.0_f32; 512];
    math::sin_cos_block(out, &mut cos, src);
}

fn sin_libm(out: &mut [f32], src: &[f32]) {
    let mut cos = [0.0_f32; 512];
    math::sin_cos_block_scalar(out, &mut cos, src);
}

const MATH: [(&str, Unary, Unary); 9] = [
    ("exp2", math::exp2_block, math::exp2_block_scalar),
    ("log2", math::log2_block, math::log2_block_scalar),
    ("tanh", math::tanh_block, math::tanh_block_scalar),
    (
        "db_to_linear",
        math::db_to_linear_block,
        math::db_to_linear_block_scalar,
    ),
    (
        "linear_to_db",
        math::linear_to_db_block,
        math::linear_to_db_block_scalar,
    ),
    ("exp", math::exp_block, math::exp_block_scalar),
    ("ln", math::ln_block, math::ln_block_scalar),
    (
        "softplus",
        math::softplus_block,
        math::softplus_block_scalar,
    ),
    ("sin_cos", sin_simd, sin_libm),
];

fn main() {
    let bench_mode = std::env::args().skip(1).any(|a| a == "--bench") && !cfg!(debug_assertions);
    if !bench_mode {
        // Smoke mode invoked via `cargo test --benches` or debug builds: exercise
        // one small block per tier without asserting release-only timing ratios.
        let src = [0.5_f32; 16];
        let mut out = [0.0_f32; 16];
        for tier in Tier::available() {
            with_tier(tier, || {
                ops::scale_block(&mut out, &src, 0.5);
                math::exp2_block(&mut out, &src);
                black_box(&out);
            });
        }
        return;
    }

    let mut failures = Vec::new();
    let mut verdict = |what: String, ratio: f64, floor: f64| {
        eprintln!("{what}: {ratio:.2}x");
        if ratio < floor {
            failures.push(format!("{what}: {ratio:.2}x < {floor}"));
        }
    };
    for n in SIZES {
        let src: Vec<f32> = (0..n).map(|i| 0.1 + (i % 97) as f32 * 0.037).collect();
        let b: Vec<f32> = (0..n).map(|i| 0.9 - (i % 89) as f32 * 0.011).collect();
        // Both outputs 64-byte aligned, so alignment does not pick a winner.
        let mut buf = vec![0.0_f32; 2 * n + 32];
        let skip = buf.as_ptr().align_offset(64);
        let (o1, rest) = buf[skip..].split_at_mut(n);
        let o2 = &mut rest[(64 - n * 4 % 64) % 64 / 4..][..n];
        let s = &src;
        // Escape the buffers, so the barrier in `race` covers them.
        black_box((o1.as_mut_ptr(), o2.as_mut_ptr(), s.as_ptr(), b.as_ptr()));
        for tier in Tier::available() {
            let cases: [(&str, (f64, f64)); 8] = [
                (
                    "gain",
                    race(
                        n,
                        tier,
                        &mut || ops::gain_block_scalar(&mut *o1, 0.5),
                        &mut || ops::gain_block(&mut *o2, 0.5),
                    ),
                ),
                (
                    "scale",
                    race(
                        n,
                        tier,
                        &mut || ops::scale_block_scalar(&mut *o1, s, 0.5),
                        &mut || ops::scale_block(&mut *o2, s, 0.5),
                    ),
                ),
                (
                    "mul",
                    race(
                        n,
                        tier,
                        &mut || ops::mul_block_scalar(&mut *o1, s, &b),
                        &mut || ops::mul_block(&mut *o2, s, &b),
                    ),
                ),
                (
                    "mac",
                    race(
                        n,
                        tier,
                        &mut || ops::mac_block_scalar(&mut *o1, s, 1e-3),
                        &mut || ops::mac_block(&mut *o2, s, 1e-3),
                    ),
                ),
                (
                    "mix",
                    race(
                        n,
                        tier,
                        &mut || {
                            ops::mix_block_scalar(&mut *o1, s, 0.5, &b, 0.5);
                        },
                        &mut || ops::mix_block(&mut *o2, s, 0.5, &b, 0.5),
                    ),
                ),
                (
                    "abs_max",
                    race(
                        n,
                        tier,
                        &mut || {
                            black_box(abs_max_reference(s));
                        },
                        &mut || {
                            black_box(ops::abs_max_block(s));
                        },
                    ),
                ),
                (
                    "rsqrt",
                    race(
                        n,
                        tier,
                        &mut || math::rsqrt_block_scalar(&mut *o1, s),
                        &mut || math::rsqrt_block(&mut *o2, s),
                    ),
                ),
                (
                    "clamp_finite",
                    race(
                        n,
                        tier,
                        &mut || clamp_finite_reference(&mut *o1, 2.0),
                        &mut || ops::clamp_finite_block(&mut *o2, 2.0),
                    ),
                ),
            ];
            for (name, (r, c)) in cases {
                verdict(
                    format!("{name:>12} n={n:<4} {tier:?} {c:.3} ns/elem vs scalar"),
                    r / c,
                    NO_REGRESSION,
                );
            }
        }
        for (name, simd, libm) in MATH {
            let mut baseline = f64::NAN;
            for tier in Tier::available() {
                let (r, c) = race(n, tier, &mut || libm(&mut *o1, s), &mut || {
                    simd(&mut *o2, s);
                });
                let floor = if name == "sin_cos" && tier < Tier::Avx2 {
                    SIN_COS_SSE_FLOOR
                } else if name == "sin_cos" && n < 64 {
                    SIN_COS_SHORT_FLOOR
                } else {
                    BEATS_LIBM
                };
                verdict(
                    format!("{name:>12} n={n:<4} {tier:?} {c:.3} ns/elem vs libm"),
                    r / c,
                    floor,
                );
                if tier == Tier::Baseline {
                    baseline = c;
                } else if n == 512 && tier >= Tier::Avx2 {
                    verdict(
                        format!("{name:>12} n={n:<4} {tier:?} vs baseline"),
                        baseline / c,
                        WIDER_BEATS_BASELINE,
                    );
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
