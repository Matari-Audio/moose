//! Every public op on every tier this CPU supports, at every length that
//! exercises full vectors and scalar remainders, against exact references.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::too_many_lines
)]

use crate::backend::{fused_at, lanes_at};
use crate::{Tier, math, math64, ops, ops64, with_tier};

/// Covers 0, sub-vector, exact multiples and one-past for every lane count,
/// and lengths at or above `DISPATCH_MIN_CHEAP` that leave 1, 3, 7 and 15
/// elements past the last whole vector (and past the last unrolled group),
/// so every dispatched kernel's scalar tail runs.
const LENGTHS: [usize; 21] = [
    0, 1, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 64, 128, 129, 131, 135, 143, 512, 513, 527,
];

/// Deterministic values in `[-scale, scale)` with varied mantissas.
fn noise32(n: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0) * scale
        })
        .collect()
}

fn noise64(n: usize, seed: u64, scale: f64) -> Vec<f64> {
    let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * scale
        })
        .collect()
}

/// Quiet NaNs of both signs with distinct payloads, and a signalling NaN.
const NANS_32: [u32; 3] = [0x7fc0_1234, 0xffc5_6789, 0x7f80_0001];
const NANS_64: [u64; 3] = [
    0x7ff8_0000_0000_1234,
    0xfff8_dead_beef_0001,
    0x7ff0_0000_0000_0001,
];

fn specials32() -> Vec<f32> {
    let mut v = vec![
        0.0,
        -0.0,
        f32::from_bits(1),
        -f32::from_bits(1),
        1e-40,
        f32::MIN_POSITIVE,
        1e-30,
        -1e-30,
        1e-7,
        -1e-7,
        1e-4,
        0.1,
        0.5,
        -0.5,
        0.999_999_9,
        1.0,
        1.000_000_1,
        -1.0,
        2.0,
        5.0,
        10.0,
        -10.0,
        50.0,
        -50.0,
        126.5,
        127.9,
        128.0,
        -149.0,
        -149.6,
        -150.0,
        -200.0,
        1e30,
        f32::MAX,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    v.extend(NANS_32.map(f32::from_bits));
    v
}

fn specials64() -> Vec<f64> {
    let mut v = vec![
        0.0,
        -0.0,
        f64::from_bits(1),
        -f64::from_bits(1),
        1e-310,
        f64::MIN_POSITIVE,
        1e-300,
        1e-30,
        -1e-30,
        1e-7,
        -1e-7,
        1e-4,
        0.1,
        0.5,
        -0.5,
        1.0 - f64::EPSILON,
        1.0,
        1.0 + f64::EPSILON,
        -1.0,
        2.0,
        5.0,
        10.0,
        -10.0,
        19.0,
        50.0,
        -50.0,
        1022.5,
        1023.9,
        1024.0,
        -1074.0,
        -1074.6,
        -1075.0,
        -2000.0,
        1e300,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    v.extend(NANS_64.map(f64::from_bits));
    v
}

/// Distance in representable values; both must be non-NaN.
fn ulps32(a: f32, b: f32) -> u64 {
    let ord = |x: f32| {
        let i = x.to_bits() as i32;
        i64::from(if i < 0 { i32::MIN.wrapping_sub(i) } else { i })
    };
    (ord(a) - ord(b)).unsigned_abs()
}

fn ulps64(a: f64, b: f64) -> u64 {
    let ord = |x: f64| {
        let i = x.to_bits() as i64;
        i128::from(if i < 0 { i64::MIN.wrapping_sub(i) } else { i })
    };
    u64::try_from((ord(a) - ord(b)).unsigned_abs()).unwrap_or(u64::MAX)
}

/// Checks `got` against `want`: NaN inputs must come back bit-for-bit,
/// other NaN expectations as any NaN, infinities and zeros exactly (with
/// sign), everything else within `bound` ULPs. Returns the worst ULP error.
macro_rules! check {
    ($ulps:ident, $name:expr, $tier:expr, $x:expr, $got:expr, $want:expr, $bound:expr) => {{
        let (x, got, want) = ($x, $got, $want);
        let ctx = || {
            format!(
                "{} {:?} x={x:e} ({:#x}): got {got:e}, want {want:e}",
                $name,
                $tier,
                x.to_bits()
            )
        };
        if x.is_nan() {
            assert_eq!(got.to_bits(), x.to_bits(), "NaN payload lost: {}", ctx());
            0
        } else if want.is_nan() {
            assert!(got.is_nan(), "{}", ctx());
            0
        } else if want.is_infinite() || want == 0.0 {
            assert_eq!(got.to_bits(), want.to_bits(), "{}", ctx());
            0
        } else {
            assert!(!got.is_nan(), "{}", ctx());
            let u = $ulps(got, want);
            assert!(u <= $bound, "{u} ULP > {}: {}", $bound, ctx());
            u
        }
    }};
}

/// Runs `op` on `xs` at every length and rotation so each value lands in
/// vector lanes and in the scalar tail, on every available tier. Returns
/// the worst error per tier.
macro_rules! sweep {
    ($ulps:ident, $name:expr, $op:expr, $xs:expr, $want:expr, $bound:expr) => {{
        let xs: Vec<_> = $xs;
        let want = $want;
        let mut worst = Vec::new();
        for tier in Tier::available() {
            let mut w = 0;
            with_tier(tier, || {
                let mut out = vec![0.0; xs.len()];
                ($op)(&mut out, &xs);
                for (&x, &g) in xs.iter().zip(&out) {
                    w = w.max(check!($ulps, $name, tier, x, g, want(x), $bound));
                }
                for n in LENGTHS {
                    for rot in [0, 1, 5] {
                        let src: Vec<_> = (0..n).map(|i| xs[(i * 7 + rot) % xs.len()]).collect();
                        let mut out = vec![0.0; n];
                        ($op)(&mut out, &src);
                        for (&x, &g) in src.iter().zip(&out) {
                            w = w.max(check!($ulps, $name, tier, x, g, want(x), $bound));
                        }
                    }
                }
            });
            worst.push((tier, w));
        }
        eprintln!("{}: worst ULP per tier {worst:?}", $name);
        worst
    }};
}

fn grid32(lo: f32, hi: f32, n: usize) -> impl Iterator<Item = f32> {
    (0..=n).map(move |i| lo + (hi - lo) * i as f32 / n as f32)
}

fn grid64(lo: f64, hi: f64, n: usize) -> impl Iterator<Item = f64> {
    (0..=n).map(move |i| lo + (hi - lo) * i as f64 / n as f64)
}

/// `±10^k` from 1e-38 to 1e38 at 50 points per decade, plus subnormals.
fn magnitudes32() -> impl Iterator<Item = f32> {
    (-1900..=1900)
        .map(|k| 10f64.powf(f64::from(k) / 50.0) as f32)
        .chain((0..30).map(|k| f32::from_bits(1 << k)))
}

fn magnitudes64() -> impl Iterator<Item = f64> {
    (-15400..=15400)
        .step_by(3)
        .map(|k| 10f64.powf(f64::from(k) / 50.0))
        .chain((0..60).map(|k| f64::from_bits(1 << k)))
}

// Pinned after measuring every tier (see the module docs of `math`).
const EXP2_32: u64 = 1;
// 3, not 2: an exhaustive scan of every positive normal f32 on every
// tier peaks at 3 ULP (x = 0x3f3517c7, near 1/sqrt(2)).
const LOG2_32: u64 = 3;
const DB2LIN_32: u64 = 1;
const LIN2DB_32: u64 = 3;
const TANH_32: u64 = 2;
const EXP2_64: u64 = 1;
const LOG2_64: u64 = 3;
const DB2LIN_64: u64 = 2;
const LIN2DB_64: u64 = 4;
const TANH_64: u64 = 2;
const EXP_32: u64 = 1;
const LN_32: u64 = 2;
const SIN_COS_32: u64 = 2;
const RSQRT_32: u64 = 1;
const SOFTPLUS_32: u64 = 3;
const EXP_64: u64 = 1;
const LN_64: u64 = 2;
const SIN_COS_64: u64 = 2;
const RSQRT_64: u64 = 1;
const SOFTPLUS_64: u64 = 3;

/// `|x|` up to which `sin_cos_block` meets its bound (module docs).
const SIN_COS_RANGE_32: f32 = 6000.0;
const SIN_COS_RANGE_64: f64 = 1e6;

fn sin32(out: &mut [f32], src: &[f32]) {
    let mut cos = vec![0.0; src.len()];
    math::sin_cos_block(out, &mut cos, src);
}

fn cos32(out: &mut [f32], src: &[f32]) {
    let mut sin = vec![0.0; src.len()];
    math::sin_cos_block(&mut sin, out, src);
}

fn sin64(out: &mut [f64], src: &[f64]) {
    let mut cos = vec![0.0; src.len()];
    math64::sin_cos_block(out, &mut cos, src);
}

fn cos64(out: &mut [f64], src: &[f64]) {
    let mut sin = vec![0.0; src.len()];
    math64::sin_cos_block(&mut sin, out, src);
}

fn softplus_ref(x: f64) -> f64 {
    x.max(0.0) + (-x.abs()).exp().ln_1p()
}

#[test]
fn exp_f32() {
    let mut xs = specials32();
    xs.extend(grid32(-110.0, 95.0, 30_011));
    xs.extend(grid32(-1.0, 1.0, 4001));
    sweep!(
        ulps32,
        "exp f32",
        math::exp_block,
        xs,
        |x: f32| f64::from(x).exp() as f32,
        EXP_32
    );
}

#[test]
fn exp_f64() {
    let mut xs = specials64();
    xs.extend(grid64(-760.0, 720.0, 40_013));
    xs.extend(grid64(-1.0, 1.0, 4001));
    sweep!(ulps64, "exp f64", math64::exp_block, xs, f64::exp, EXP_64);
}

#[test]
fn ln_f32() {
    let mut xs = specials32();
    xs.extend(magnitudes32());
    xs.extend(grid32(0.5, 2.0, 8001));
    xs.extend(grid32(-3.0, 0.0, 31));
    sweep!(
        ulps32,
        "ln f32",
        math::ln_block,
        xs,
        |x: f32| f64::from(x).ln() as f32,
        LN_32
    );
}

#[test]
fn ln_f64() {
    let mut xs = specials64();
    xs.extend(magnitudes64());
    xs.extend(grid64(0.5, 2.0, 8001));
    sweep!(ulps64, "ln f64", math64::ln_block, xs, f64::ln, LN_64);
}

#[test]
fn rsqrt_f32() {
    let mut xs = specials32();
    xs.extend(magnitudes32());
    xs.extend(grid32(0.25, 4.0, 8001));
    sweep!(
        ulps32,
        "rsqrt f32",
        math::rsqrt_block,
        xs,
        |x: f32| (1.0 / f64::from(x).sqrt()) as f32,
        RSQRT_32
    );
}

#[test]
fn rsqrt_f64() {
    let mut xs = specials64();
    xs.extend(magnitudes64());
    xs.extend(grid64(0.25, 4.0, 8001));
    sweep!(
        ulps64,
        "rsqrt f64",
        math64::rsqrt_block,
        xs,
        |x: f64| 1.0 / x.sqrt(),
        RSQRT_64
    );
}

#[test]
fn softplus_f32() {
    let mut xs = specials32();
    xs.extend(grid32(-120.0, 120.0, 40_001));
    xs.extend(grid32(-2.0, 2.0, 4001));
    xs.extend(magnitudes32().flat_map(|x| [x, -x]));
    sweep!(
        ulps32,
        "softplus f32",
        math::softplus_block,
        xs,
        |x: f32| softplus_ref(f64::from(x)) as f32,
        SOFTPLUS_32
    );
}

#[test]
fn softplus_f64() {
    let mut xs = specials64();
    xs.extend(grid64(-800.0, 800.0, 40_001));
    xs.extend(grid64(-2.0, 2.0, 4001));
    xs.extend(magnitudes64().flat_map(|x| [x, -x]));
    sweep!(
        ulps64,
        "softplus f64",
        math64::softplus_block,
        xs,
        softplus_ref,
        SOFTPLUS_64
    );
    for tier in Tier::available() {
        with_tier(tier, || {
            // Regression: `0xbff5_1b52_382d_8e7e` previously drifted -3 ULP below
            // the correctly rounded value `0x3fce_53d7_be56_4794`, which
            // combined with a +1 ULP libm `softplus` to exceed the 3 ULP bound.
            let x = f64::from_bits(0xbff5_1b52_382d_8e7e);
            let want = f64::from_bits(0x3fce_53d7_be56_4794);
            let mut out = [0.0];
            math64::softplus_block(&mut out, &[x]);
            let d = ulps64(out[0], want);
            assert!(
                d <= 1,
                "{tier:?} softplus({x:e}): got {:e} ({:#x}), want {want:e} ({:#x}), {d} ULP",
                out[0],
                out[0].to_bits(),
                want.to_bits()
            );
        });
    }
}

#[test]
fn sin_cos_f32() {
    let mut xs: Vec<f32> = specials32()
        .into_iter()
        .filter(|x| !x.is_finite() || x.abs() <= SIN_COS_RANGE_32)
        .collect();
    xs.extend(grid32(-SIN_COS_RANGE_32, SIN_COS_RANGE_32, 60_001));
    xs.extend(grid32(-7.0, 7.0, 20_001));
    xs.extend(
        magnitudes32()
            .filter(|x| *x <= SIN_COS_RANGE_32)
            .flat_map(|x| [x, -x]),
    );
    sweep!(
        ulps32,
        "sin f32",
        sin32,
        xs.clone(),
        |x: f32| f64::from(x).sin() as f32,
        SIN_COS_32
    );
    sweep!(
        ulps32,
        "cos f32",
        cos32,
        xs,
        |x: f32| f64::from(x).cos() as f32,
        SIN_COS_32
    );
}

#[test]
fn sin_cos_f64() {
    let mut xs: Vec<f64> = specials64()
        .into_iter()
        .filter(|x| !x.is_finite() || x.abs() <= SIN_COS_RANGE_64)
        .collect();
    xs.extend(grid64(-SIN_COS_RANGE_64, SIN_COS_RANGE_64, 60_001));
    xs.extend(grid64(-7.0, 7.0, 20_001));
    xs.extend(
        magnitudes64()
            .filter(|x| *x <= SIN_COS_RANGE_64)
            .flat_map(|x| [x, -x]),
    );
    sweep!(ulps64, "sin f64", sin64, xs.clone(), f64::sin, SIN_COS_64);
    sweep!(ulps64, "cos f64", cos64, xs, f64::cos, SIN_COS_64);
}

#[test]
fn new_math_special_values() {
    for tier in Tier::available() {
        with_tier(tier, || {
            let src = [0.0_f32, -0.0, 1.0, 4.0, f32::INFINITY, -1.0, 0.25, 1e30];
            let mut out = [0.0_f32; 8];
            math::rsqrt_block(&mut out, &src);
            assert_eq!(out[..5], [f32::INFINITY, f32::NEG_INFINITY, 1.0, 0.5, 0.0]);
            assert!(out[5].is_nan());
            math::ln_block(&mut out, &src);
            assert_eq!(out[..3], [f32::NEG_INFINITY, f32::NEG_INFINITY, 0.0]);
            assert_eq!(out[4], f32::INFINITY);
            assert!(out[5].is_nan());
            math::exp_block(
                &mut out,
                &[
                    0.0,
                    -0.0,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    1e30,
                    -1e30,
                    89.0,
                    -100.0,
                ],
            );
            assert_eq!(out[..6], [1.0, 1.0, f32::INFINITY, 0.0, f32::INFINITY, 0.0]);
            assert_eq!(out[6], f32::INFINITY);
            assert!(
                out[7] > 0.0 && out[7] < f32::MIN_POSITIVE,
                "{tier:?} {out:?}"
            );
            let src = [
                f32::INFINITY,
                f32::NEG_INFINITY,
                1e30,
                100.0,
                -200.0,
                -1e30,
                0.0,
                30.0,
            ];
            math::softplus_block(&mut out, &src);
            assert_eq!(out[..6], [f32::INFINITY, 0.0, 1e30, 100.0, 0.0, 0.0]);
            assert_eq!(out[6], core::f32::consts::LN_2);
            assert_eq!(out[7], 30.0);
            let src = [
                -0.0_f32,
                0.0,
                f32::INFINITY,
                f32::NEG_INFINITY,
                1e30,
                -1e30,
                f32::MAX,
                3e9,
            ];
            let (mut sin, mut cos) = ([0.0_f32; 8], [0.0_f32; 8]);
            math::sin_cos_block(&mut sin, &mut cos, &src);
            assert_eq!(sin[0].to_bits(), (-0.0_f32).to_bits());
            assert_eq!((sin[1].to_bits(), cos[0], cos[1]), (0, 1.0, 1.0));
            assert!(sin[2..4].iter().chain(&cos[2..4]).all(|v| v.is_nan()));
            assert!(
                sin[4..].iter().chain(&cos[4..]).all(|v| v.abs() <= 1.0),
                "{tier:?}"
            );

            let src = [f64::INFINITY, f64::NEG_INFINITY, 1e300, 800.0, -800.0, 0.0];
            let mut out = [0.0_f64; 6];
            math64::softplus_block(&mut out, &src);
            assert_eq!(out[..5], [f64::INFINITY, 0.0, 1e300, 800.0, 0.0]);
            assert_eq!(out[5], core::f64::consts::LN_2);
            let (mut sin, mut cos) = ([0.0_f64; 6], [0.0_f64; 6]);
            math64::sin_cos_block(&mut sin, &mut cos, &src);
            assert!(sin[..2].iter().chain(&cos[..2]).all(|v| v.is_nan()));
            assert!(
                sin[2..].iter().chain(&cos[2..]).all(|v| v.abs() <= 1.0),
                "{tier:?}"
            );
        });
    }
}

/// The documented contract of `clamp_finite_block`, one sample at a time.
fn clamp_finite_ref32(x: f32, limit: f32) -> f32 {
    let x = if x.is_nan() {
        0.0
    } else {
        x.clamp(-limit, limit)
    };
    if x.abs() < f32::MIN_POSITIVE { 0.0 } else { x }
}

fn clamp_finite_ref64(x: f64, limit: f64) -> f64 {
    let x = if x.is_nan() {
        0.0
    } else {
        x.clamp(-limit, limit)
    };
    if x.abs() < f64::MIN_POSITIVE { 0.0 } else { x }
}

#[test]
fn clamp_finite_flushes_every_hazard() {
    for tier in Tier::available() {
        with_tier(tier, || {
            for n in LENGTHS {
                let mut v = noise32(n, n as u64 + 5, 4.0);
                let hazards = [
                    f32::from_bits(NANS_32[0]),
                    f32::from_bits(NANS_32[1]),
                    f32::from_bits(NANS_32[2]),
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    f32::from_bits(1),
                    -1e-40,
                    -0.0,
                    f32::MAX,
                ];
                for (i, h) in hazards.iter().enumerate() {
                    if let Some(x) = v.get_mut((i * 37 + n / 3) % n.max(1)) {
                        *x = *h;
                    }
                }
                let want: Vec<u32> = v
                    .iter()
                    .map(|&x| clamp_finite_ref32(x, 2.0).to_bits())
                    .collect();
                ops::clamp_finite_block(&mut v, 2.0);
                assert_eq!(bits32(&v), want, "{tier:?} n={n}");

                let mut v = noise64(n, n as u64 + 5, 4.0);
                for (i, h) in [f64::NAN, f64::NEG_INFINITY, 1e-310, -0.0]
                    .iter()
                    .enumerate()
                {
                    if let Some(x) = v.get_mut((i * 37 + n / 3) % n.max(1)) {
                        *x = *h;
                    }
                }
                let want: Vec<u64> = v
                    .iter()
                    .map(|&x| clamp_finite_ref64(x, 2.0).to_bits())
                    .collect();
                ops64::clamp_finite_block(&mut v, 2.0);
                let got: Vec<u64> = v.iter().map(|x| x.to_bits()).collect();
                assert_eq!(got, want, "{tier:?} n={n}");
            }
        });
    }
}

#[test]
fn stereo_interleave_round_trips_and_transpose_swaps_axes() {
    for n in LENGTHS {
        let l = noise32(n, 1, 1.0);
        let r = noise32(n, 2, 1.0);
        let mut lr = vec![0.0; 2 * n + 1];
        ops::interleave_stereo(&mut lr, &l, &r);
        assert!(
            lr.chunks_exact(2)
                .zip(l.iter().zip(&r))
                .all(|(p, (a, b))| p == [*a, *b])
        );
        let (mut l2, mut r2) = (vec![0.0; n], vec![0.0; n]);
        ops::deinterleave_stereo(&mut l2, &mut r2, &lr);
        assert_eq!((l2, r2), (l, r));
    }
    let mut m = [[0.0_f64; 4]; 4];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, x) in row.iter_mut().enumerate() {
            *x = (i * 4 + j) as f64;
        }
    }
    let orig = m;
    ops64::transpose_4x4(&mut m);
    for i in 0..4 {
        for j in 0..4 {
            assert_eq!(m[i][j], orig[j][i]);
        }
    }
    ops64::transpose_4x4(&mut m);
    assert_eq!(m, orig);
}

/// `out[i] = x[i] * 0.5 + 0.25`, unfused, as a [`crate::Vectorize`] block.
struct Affine<'a>(&'a mut [f32], &'a [f32]);

impl crate::Vectorize for Affine<'_> {
    type Output = ();
    #[inline(always)]
    fn run(self) {
        for (o, x) in self.0.iter_mut().zip(self.1) {
            *o = x * 0.5 + 0.25;
        }
    }
}

#[test]
fn vectorize_runs_the_block_bit_identically_at_every_tier() {
    let x: Vec<f32> = noise32(527, 9, 1.0);
    let want: Vec<f32> = x.iter().map(|x| x * 0.5 + 0.25).collect();
    for tier in Tier::available() {
        with_tier(tier, || {
            let mut got = vec![0.0; x.len()];
            crate::vectorize(Affine(&mut got, &x));
            assert_eq!(bits32(&got), bits32(&want), "{tier:?}");
        });
    }
}

#[test]
fn exp2_f32() {
    let mut xs = specials32();
    xs.extend(grid32(-160.0, 140.0, 30_011));
    xs.extend(grid32(-1.0, 1.0, 4001));
    sweep!(
        ulps32,
        "exp2 f32",
        math::exp2_block,
        xs,
        |x: f32| f64::from(x).exp2() as f32,
        EXP2_32
    );
}

#[test]
fn log2_f32() {
    let mut xs = specials32();
    xs.extend(magnitudes32());
    xs.extend(grid32(0.5, 2.0, 8001));
    xs.extend(grid32(-3.0, 0.0, 31));
    sweep!(
        ulps32,
        "log2 f32",
        math::log2_block,
        xs,
        |x: f32| f64::from(x).log2() as f32,
        LOG2_32
    );
}

#[test]
fn db_to_linear_f32() {
    let mut xs = specials32();
    xs.extend(grid32(-1000.0, 800.0, 30_011));
    xs.extend(grid32(-1.0, 1.0, 2001));
    sweep!(
        ulps32,
        "db_to_linear f32",
        math::db_to_linear_block,
        xs,
        |x: f32| 10f64.powf(f64::from(x) / 20.0) as f32,
        DB2LIN_32
    );
}

#[test]
fn linear_to_db_f32() {
    let mut xs = specials32();
    xs.extend(magnitudes32());
    xs.extend(grid32(0.5, 2.0, 8001));
    sweep!(
        ulps32,
        "linear_to_db f32",
        math::linear_to_db_block,
        xs,
        |x: f32| (20.0 * f64::from(x).log10()) as f32,
        LIN2DB_32
    );
}

#[test]
fn tanh_f32() {
    let mut xs = specials32();
    xs.extend(grid32(-12.0, 12.0, 24_001));
    xs.extend(magnitudes32().filter(|x| *x < 1.0).flat_map(|x| [x, -x]));
    let worst = sweep!(
        ulps32,
        "tanh f32",
        math::tanh_block,
        xs,
        |x: f32| f64::from(x).tanh() as f32,
        TANH_32
    );
    assert!(worst.iter().all(|&(_, w)| w <= TANH_32));
    // Tiny inputs are returned exactly, sign included.
    for tier in Tier::available() {
        with_tier(tier, || {
            let src = [
                1e-30_f32,
                -1e-30,
                f32::from_bits(1),
                -0.0,
                0.0,
                1e-7,
                -1e-7,
                3e-8,
            ];
            let mut out = [1.0; 8];
            math::tanh_block(&mut out, &src);
            for (x, y) in src.iter().zip(out) {
                assert_eq!(x.to_bits(), y.to_bits(), "{tier:?} tanh({x:e}) = {y:e}");
            }
        });
    }
}

#[test]
fn exp2_f64() {
    let mut xs = specials64();
    xs.extend(grid64(-1100.0, 1100.0, 40_013));
    xs.extend(grid64(-1.0, 1.0, 4001));
    sweep!(
        ulps64,
        "exp2 f64",
        math64::exp2_block,
        xs,
        f64::exp2,
        EXP2_64
    );
}

#[test]
fn log2_f64() {
    let mut xs = specials64();
    xs.extend(magnitudes64());
    xs.extend(grid64(0.5, 2.0, 8001));
    xs.extend(grid64(-3.0, 0.0, 31));
    // Found by `property_merit`: 3 ULP from the `t = (m-1)/(m+1)` rounding.
    xs.push(f64::from_bits(0x3fe6_b8e5_191b_d5d7));
    sweep!(
        ulps64,
        "log2 f64",
        math64::log2_block,
        xs,
        f64::log2,
        LOG2_64
    );
}

/// `10^(x/20)` to about one ULP: `x * log2(10)/20` carried as a
/// double-double so the reference has no exponent error of its own.
fn db_to_linear_ref(x: f64) -> f64 {
    if !x.is_finite() {
        return 10f64.powf(x / 20.0);
    }
    let c = f64::from_bits(0x3fc5_42a5_a12e_1c5b);
    let tail = f64::from_bits(0xbc63_3e2b_b36c_d142);
    let hi = x * c;
    let lo = x.mul_add(c, -hi) + x * tail;
    hi.exp2() * lo.mul_add(core::f64::consts::LN_2, 1.0)
}

#[test]
fn db_to_linear_f64() {
    let mut xs = specials64();
    xs.extend(grid64(-6600.0, 6300.0, 40_013));
    xs.extend(grid64(-1.0, 1.0, 2001));
    sweep!(
        ulps64,
        "db_to_linear f64",
        math64::db_to_linear_block,
        xs,
        db_to_linear_ref,
        DB2LIN_64
    );
}

#[test]
fn linear_to_db_f64() {
    let mut xs = specials64();
    xs.extend(magnitudes64());
    xs.extend(grid64(0.5, 2.0, 8001));
    sweep!(
        ulps64,
        "linear_to_db f64",
        math64::linear_to_db_block,
        xs,
        |x: f64| 20.0 * x.log10(),
        LIN2DB_64
    );
}

#[test]
fn tanh_f64() {
    let mut xs = specials64();
    xs.extend(grid64(-25.0, 25.0, 40_001));
    xs.extend(magnitudes64().filter(|x| *x < 1.0).flat_map(|x| [x, -x]));
    sweep!(
        ulps64,
        "tanh f64",
        math64::tanh_block,
        xs,
        f64::tanh,
        TANH_64
    );
    for tier in Tier::available() {
        with_tier(tier, || {
            let src = [
                1e-300_f64,
                -1e-300,
                f64::from_bits(1),
                -0.0,
                0.0,
                1e-17,
                -1e-17,
            ];
            let mut out = [1.0; 7];
            math64::tanh_block(&mut out, &src);
            for (x, y) in src.iter().zip(out) {
                assert_eq!(x.to_bits(), y.to_bits(), "{tier:?} tanh({x:e}) = {y:e}");
            }
            // Regression: `0x3fcb_8c49_7d51_2d26` previously drifted +2 ULP above
            // the correctly rounded value `0x3fcb_2161_d3ae_84a1`, which combined
            // with a -1 ULP libm `tanh` to exceed the 2 ULP contract.
            let reg = [
                f64::from_bits(0x3fcb_8c49_7d51_2d26),
                -f64::from_bits(0x3fcb_8c49_7d51_2d26),
            ];
            let reg_want = [
                f64::from_bits(0x3fcb_2161_d3ae_84a1),
                -f64::from_bits(0x3fcb_2161_d3ae_84a1),
            ];
            let mut reg_out = [0.0; 2];
            math64::tanh_block(&mut reg_out, &reg);
            for ((x, got), want) in reg.iter().zip(reg_out).zip(reg_want) {
                let d = ulps64(got, want);
                assert!(
                    d <= 1,
                    "{tier:?} tanh({x:e}): got {got:e} ({:#x}), want {want:e} ({:#x}), {d} ULP",
                    got.to_bits(),
                    want.to_bits()
                );
            }
        });
    }
}

#[test]
fn exact_special_values() {
    for tier in Tier::available() {
        with_tier(tier, || {
            let src = [0.0_f32, -0.0, 1.0, 2.0, 8.0, 0.25, f32::INFINITY, -1.0];
            let mut out = [0.0_f32; 8];
            math::log2_block(&mut out, &src);
            assert_eq!(
                &out[..6],
                &[f32::NEG_INFINITY, f32::NEG_INFINITY, 0.0, 1.0, 3.0, -2.0]
            );
            assert_eq!(out[6], f32::INFINITY);
            assert!(out[7].is_nan());
            let src = [
                0.0_f32,
                -0.0,
                1.0,
                -3.0,
                f32::INFINITY,
                f32::NEG_INFINITY,
                127.0,
                -149.0,
            ];
            math::exp2_block(&mut out, &src);
            assert_eq!(
                out,
                [
                    1.0,
                    1.0,
                    2.0,
                    0.125,
                    f32::INFINITY,
                    0.0,
                    2f32.powi(127),
                    f32::from_bits(1)
                ]
            );
            let src = [
                0.0_f32,
                20.0,
                -20.0,
                40.0,
                f32::INFINITY,
                f32::NEG_INFINITY,
                -1000.0,
                1000.0,
            ];
            math::db_to_linear_block(&mut out, &src);
            assert_eq!(
                out,
                [
                    1.0,
                    10.0,
                    0.1,
                    100.0,
                    f32::INFINITY,
                    0.0,
                    0.0,
                    f32::INFINITY
                ]
            );
            let src = [1.0_f32, 10.0, 0.0, -0.0, f32::INFINITY, -1.0, 100.0, 0.1];
            math::linear_to_db_block(&mut out, &src);
            assert_eq!(
                &out[..5],
                &[
                    0.0,
                    20.0,
                    f32::NEG_INFINITY,
                    f32::NEG_INFINITY,
                    f32::INFINITY
                ]
            );
            assert!(out[5].is_nan());
            let src = [
                f32::INFINITY,
                f32::NEG_INFINITY,
                50.0,
                -50.0,
                1e30,
                -0.0,
                0.0,
                10.0,
            ];
            math::tanh_block(&mut out, &src);
            assert_eq!(out[..5], [1.0, -1.0, 1.0, -1.0, 1.0]);
            assert_eq!(out[5].to_bits(), (-0.0_f32).to_bits());
            assert_eq!(out[6].to_bits(), 0);
        });
    }
}

/// Bitwise-exact against the scalar references (no rounding differences
/// exist for a single multiply).
#[test]
fn gain_scale_mul_are_bit_exact() {
    for tier in Tier::available() {
        with_tier(tier, || {
            for n in LENGTHS {
                let mut a = noise32(n, n as u64, 4.0);
                let b = noise32(n, n as u64 + 99, 4.0);
                if n > 2 {
                    a[n / 2] = f32::from_bits(NANS_32[0]);
                    a[n - 1] = f32::INFINITY;
                }
                let (mut want, mut got) = (a.clone(), a.clone());
                ops::gain_block_scalar(&mut want, 0.37);
                ops::gain_block(&mut got, 0.37);
                assert_eq!(bits32(&want), bits32(&got), "gain {tier:?} n={n}");
                let (mut want, mut got) = (vec![0.0; n], vec![0.0; n]);
                ops::scale_block_scalar(&mut want, &a, -1.5);
                ops::scale_block(&mut got, &a, -1.5);
                assert_eq!(bits32(&want), bits32(&got), "scale {tier:?} n={n}");
                ops::mul_block_scalar(&mut want, &a, &b);
                ops::mul_block(&mut got, &a, &b);
                assert_eq!(bits32(&want), bits32(&got), "mul {tier:?} n={n}");

                let a = noise64(n, n as u64, 4.0);
                let b = noise64(n, n as u64 + 99, 4.0);
                let (mut want, mut got) = (a.clone(), a.clone());
                ops64::gain_block_scalar(&mut want, 0.37);
                ops64::gain_block(&mut got, 0.37);
                assert_eq!(want, got, "gain64 {tier:?} n={n}");
                let (mut want, mut got) = (vec![0.0; n], vec![0.0; n]);
                ops64::scale_block_scalar(&mut want, &a, -1.5);
                ops64::scale_block(&mut got, &a, -1.5);
                assert_eq!(want, got, "scale64 {tier:?} n={n}");
                ops64::mul_block_scalar(&mut want, &a, &b);
                ops64::mul_block(&mut got, &a, &b);
                assert_eq!(want, got, "mul64 {tier:?} n={n}");
            }
        });
    }
}

fn bits32(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

/// Lanes in the vector part fuse on FMA tiers (one rounding, exactly
/// `mul_add`); SSE2 and the scalar tail multiply and add. Both are checked
/// bit-for-bit, so a tier that silently stops fusing fails.
#[test]
fn mac_and_mix_fuse_exactly_where_documented() {
    for tier in Tier::available() {
        let fused = fused_at(tier);
        let (l32, l64) = (lanes_at::<f32>(tier), lanes_at::<f64>(tier));
        let mut saw_difference = false;
        with_tier(tier, || {
            for n in LENGTHS {
                let src = noise32(n, 7 + n as u64, 3.0);
                let acc = noise32(n, 11 + n as u64, 3.0);
                let other = noise32(n, 13 + n as u64, 3.0);
                let (k, ga, gb) = (0.123_456_79_f32, 0.707_106_77, -0.333_333_34);
                let vec_end = if n < crate::DISPATCH_MIN_CHEAP {
                    0
                } else {
                    n - n % l32
                };
                let mut out = acc.clone();
                ops::mac_block(&mut out, &src, k);
                for i in 0..n {
                    let want = if fused && i < vec_end {
                        src[i].mul_add(k, acc[i])
                    } else {
                        acc[i] + src[i] * k
                    };
                    saw_difference |= want != acc[i] + src[i] * k;
                    assert_eq!(out[i].to_bits(), want.to_bits(), "mac {tier:?} n={n} i={i}");
                }
                ops::mix_block(&mut out, &src, ga, &other, gb);
                for i in 0..n {
                    let want = if fused && i < vec_end {
                        src[i].mul_add(ga, other[i] * gb)
                    } else {
                        src[i] * ga + other[i] * gb
                    };
                    assert_eq!(out[i].to_bits(), want.to_bits(), "mix {tier:?} n={n} i={i}");
                }

                let src = noise64(n, 7 + n as u64, 3.0);
                let acc = noise64(n, 11 + n as u64, 3.0);
                let other = noise64(n, 13 + n as u64, 3.0);
                let (k, ga, gb) = (
                    0.123_456_789_012_345_67_f64,
                    core::f64::consts::FRAC_1_SQRT_2,
                    -0.333_333_333,
                );
                let vec_end = if n < crate::DISPATCH_MIN_CHEAP {
                    0
                } else {
                    n - n % l64
                };
                let mut out = acc.clone();
                ops64::mac_block(&mut out, &src, k);
                for i in 0..n {
                    let want = if fused && i < vec_end {
                        src[i].mul_add(k, acc[i])
                    } else {
                        acc[i] + src[i] * k
                    };
                    assert_eq!(
                        out[i].to_bits(),
                        want.to_bits(),
                        "mac64 {tier:?} n={n} i={i}"
                    );
                }
                ops64::mix_block(&mut out, &src, ga, &other, gb);
                for i in 0..n {
                    let want = if fused && i < vec_end {
                        src[i].mul_add(ga, other[i] * gb)
                    } else {
                        src[i] * ga + other[i] * gb
                    };
                    assert_eq!(
                        out[i].to_bits(),
                        want.to_bits(),
                        "mix64 {tier:?} n={n} i={i}"
                    );
                }
            }
        });
        if fused {
            assert!(
                saw_difference,
                "test data never separates fused from unfused"
            );
        }
    }
}

#[test]
fn abs_max_finds_peak_and_propagates_nan() {
    for tier in Tier::available() {
        with_tier(tier, || {
            assert_eq!(ops::abs_max_block(&[]).to_bits(), 0);
            assert_eq!(ops64::abs_max_block(&[]).to_bits(), 0);
            for n in LENGTHS.into_iter().filter(|&n| n > 0) {
                let mut v = noise32(n, n as u64, 2.0);
                let want = v
                    .iter()
                    .map(|x| x.abs())
                    .fold(0.0_f32, |m, x| if x > m { x } else { m });
                assert_eq!(ops::abs_max_block(&v), want, "{tier:?} n={n}");
                // The peak as -0.0 / 0.0 only: +0.0.
                let zeros: Vec<f32> = (0..n)
                    .map(|i| if i % 2 == 0 { -0.0 } else { 0.0 })
                    .collect();
                assert_eq!(ops::abs_max_block(&zeros).to_bits(), 0, "{tier:?} n={n}");
                // A negative peak in every position.
                for i in [0, n / 2, n - 1] {
                    let mut w = v.clone();
                    w[i] = -9.0;
                    assert_eq!(ops::abs_max_block(&w), 9.0, "{tier:?} n={n} i={i}");
                }
                // NaN anywhere, vector part or tail, wins over any peak.
                for i in [0, n / 2, n - 1] {
                    let keep = v[i];
                    v[i] = f32::from_bits(NANS_32[1]);
                    assert!(ops::abs_max_block(&v).is_nan(), "{tier:?} n={n} i={i}");
                    v[i] = f32::INFINITY;
                    assert_eq!(ops::abs_max_block(&v), f32::INFINITY);
                    v[i] = keep;
                }

                let mut v = noise64(n, n as u64, 2.0);
                let want = v
                    .iter()
                    .map(|x| x.abs())
                    .fold(0.0_f64, |m, x| if x > m { x } else { m });
                assert_eq!(ops64::abs_max_block(&v), want, "{tier:?} n={n}");
                for i in [0, n / 2, n - 1] {
                    let keep = v[i];
                    v[i] = f64::from_bits(NANS_64[0]);
                    assert!(ops64::abs_max_block(&v).is_nan(), "{tier:?} n={n} i={i}");
                    v[i] = keep;
                }
            }
        });
    }
}

#[test]
fn lengths_are_the_minimum_and_the_rest_is_untouched() {
    for tier in Tier::available() {
        with_tier(tier, || {
            for n in LENGTHS {
                let src = noise32(n, 3, 1.0);
                let other = noise32(n + 9, 4, 1.0);
                let sentinel = 42.0;
                let check = |out: &[f32], what: &str| {
                    assert!(
                        out[n..].iter().all(|&x| x == sentinel),
                        "{what} {tier:?} n={n}"
                    );
                };
                let mut out = vec![sentinel; n + 9];
                ops::scale_block(&mut out, &src, 2.0);
                check(&out, "scale");
                ops::mul_block(&mut out, &src, &other);
                check(&out, "mul");
                ops::mac_block(&mut out, &src, 2.0);
                check(&out, "mac");
                ops::mix_block(&mut out, &src, 1.0, &other, 1.0);
                check(&out, "mix");
                ops::copy_block(&mut out, &src);
                check(&out, "copy");
                assert_eq!(&out[..n], &src[..]);
                for f in [
                    math::exp2_block,
                    math::log2_block,
                    math::tanh_block,
                    math::db_to_linear_block,
                    math::linear_to_db_block,
                    math::exp_block,
                    math::ln_block,
                    math::rsqrt_block,
                    math::softplus_block,
                ] {
                    f(&mut out, &src);
                    check(&out, "math");
                }
                let mut cos = vec![sentinel; n + 9];
                math::sin_cos_block(&mut out, &mut cos, &src);
                check(&out, "sin");
                check(&cos, "cos");
                let src = noise64(n, 3, 1.0);
                let mut out = vec![42.0; n + 9];
                for f in [
                    math64::exp2_block,
                    math64::log2_block,
                    math64::tanh_block,
                    math64::db_to_linear_block,
                    math64::linear_to_db_block,
                    math64::exp_block,
                    math64::ln_block,
                    math64::rsqrt_block,
                    math64::softplus_block,
                ] {
                    f(&mut out, &src);
                    assert!(out[n..].iter().all(|&x| x == 42.0), "math64 {tier:?} n={n}");
                }
                let mut z = vec![1.0_f32; n];
                ops::zero_block(&mut z);
                assert!(z.iter().all(|&x| x.to_bits() == 0));
            }
        });
    }
}

#[test]
fn lane_counts_match_the_tier() {
    for tier in Tier::available() {
        let (l32, l64) = (lanes_at::<f32>(tier), lanes_at::<f64>(tier));
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            assert_eq!(l32, tier.f32_lanes(), "{tier:?}");
            assert_eq!(l64, tier.f64_lanes(), "{tier:?}");
        } else {
            assert_eq!((l32, l64), (1, 1));
        }
    }
}

#[test]
fn round_trip_db() {
    for tier in Tier::available() {
        with_tier(tier, || {
            let db: Vec<f32> = grid32(-120.0, 24.0, 1441).collect();
            let mut lin = vec![0.0; db.len()];
            let mut back = vec![0.0; db.len()];
            math::db_to_linear_block(&mut lin, &db);
            math::linear_to_db_block(&mut back, &lin);
            for (d, b) in db.iter().zip(&back) {
                assert!((d - b).abs() <= 2e-5, "{tier:?} {d} -> {b}");
            }
        });
    }
}
