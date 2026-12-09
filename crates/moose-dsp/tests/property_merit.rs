//! Property tests for the SIMD kernels and the filter banks built on them,
//! run on every CPU tier this machine supports.
//!
//! - Transcendentals: arbitrary bit patterns (NaN payloads, `±inf`, `-0`,
//!   subnormals, extreme exponents, dense `[0, 1]`) at arbitrary lengths up
//!   to 550, so values land in vector bodies and scalar tails, checked
//!   element by element in integer ULPs against `f64` `libm` (rounded to
//!   `f32` for the `f32` kernels). The bounds are the ones `moose_simd::math`
//!   documents.
//! - Block ops: against one-line scalar definitions.
//! - Banks: every lane equals its scalar filter bit for bit.

#![allow(
    clippy::cast_possible_truncation,
    reason = "f32 references are the f64 result rounded to f32"
)]

use moose_dsp::biquad::{Biquad, BiquadBank, Coeffs};
use moose_dsp::follower::{Follower, FollowerBank};
use moose_dsp::smooth::{OnePole, OnePoleBank};
use moose_dsp::svf::{Svf, SvfBank, SvfCoeffs};
use moose_simd::{Tier, math, math64, ops, ops64, with_tier};
use proptest::prelude::*;

const MAX_LEN: usize = 550;

fn ulps32(a: f32, b: f32) -> u64 {
    let ord = |x: f32| {
        let i = x.to_bits().cast_signed();
        i64::from(if i < 0 { i32::MIN.wrapping_sub(i) } else { i })
    };
    (ord(a) - ord(b)).unsigned_abs()
}

fn ulps64(a: f64, b: f64) -> u64 {
    let ord = |x: f64| {
        let i = x.to_bits().cast_signed();
        i128::from(if i < 0 { i64::MIN.wrapping_sub(i) } else { i })
    };
    u64::try_from((ord(a) - ord(b)).unsigned_abs()).unwrap_or(u64::MAX)
}

/// `Err` describing the first element outside the contract: NaN inputs keep
/// their payload, NaN results stay NaN, infinities and zeros are exact (with
/// sign), everything else is within `bound` ULPs.
macro_rules! check_elems {
    ($ulps:ident, $name:expr, $tier:expr, $xs:expr, $got:expr, $want:expr, $bound:expr) => {
        check_elems!($ulps, $name, $tier, $xs, $got, $want, $bound, 0.0)
    };
    // `$abs`: an absolute error that also passes (for results next to a zero).
    ($ulps:ident, $name:expr, $tier:expr, $xs:expr, $got:expr, $want:expr, $bound:expr, $abs:expr) => {{
        let mut res: Result<(), String> = Ok(());
        for (i, (&x, &got)) in $xs.iter().zip($got.iter()).enumerate() {
            let want = $want(x);
            let ok = if x.is_nan() {
                got.to_bits() == x.to_bits()
            } else if want.is_nan() {
                got.is_nan()
            } else if want.is_infinite() || want == 0.0 {
                got.to_bits() == want.to_bits()
            } else {
                !got.is_nan() && ($ulps(got, want) <= $bound || (got - want).abs() <= $abs)
            };
            if !ok {
                res = Err(format!(
                    "{} {:?} [{i}/{}] x={x:e} ({:#x}): got {got:e}, want {want:e}",
                    $name,
                    $tier,
                    $xs.len(),
                    x.to_bits()
                ));
                break;
            }
        }
        res
    }};
}

fn f32_pattern() -> impl Strategy<Value = f32> {
    prop_oneof![
        3 => any::<u32>().prop_map(f32::from_bits),
        2 => 0.0..=1.0f32,
        1 => -100.0..100.0f32,
        1 => (0u32..0x0080_0000).prop_map(f32::from_bits),            // +subnormals
        1 => (0x8000_0000u32..0x8080_0000).prop_map(f32::from_bits),  // -subnormals
        1 => prop_oneof![
            Just(0.0f32), Just(-0.0), Just(f32::INFINITY), Just(f32::NEG_INFINITY),
            Just(f32::MAX), Just(f32::MIN_POSITIVE), Just(1.0), Just(-1.0),
        ],
        1 => (0x7f80_0001u32..=0x7fff_ffff, any::<bool>())             // NaN payloads
            .prop_map(|(b, s)| f32::from_bits(b | if s { 0x8000_0000 } else { 0 })),
    ]
}

fn f64_pattern() -> impl Strategy<Value = f64> {
    prop_oneof![
        3 => any::<u64>().prop_map(f64::from_bits),
        2 => 0.0..=1.0f64,
        1 => -800.0..800.0f64,
        1 => (0u64..0x0010_0000_0000_0000).prop_map(f64::from_bits),
        1 => prop_oneof![
            Just(0.0f64), Just(-0.0), Just(f64::INFINITY), Just(f64::NEG_INFINITY),
            Just(f64::MAX), Just(f64::MIN_POSITIVE),
        ],
        1 => (0x7ff0_0000_0000_0001u64..=0x7fff_ffff_ffff_ffff).prop_map(f64::from_bits),
    ]
}

fn vec32() -> impl Strategy<Value = Vec<f32>> {
    proptest::collection::vec(f32_pattern(), 0..=MAX_LEN)
}

fn vec64() -> impl Strategy<Value = Vec<f64>> {
    proptest::collection::vec(f64_pattern(), 0..=MAX_LEN)
}

fn softplus_ref(x: f64) -> f64 {
    x.max(0.0) + (-x.abs()).exp().ln_1p()
}

/// `10^(x/20)` with `x * log2(10)/20` carried as a double-double, so the
/// reference has no exponent error of its own (same as the unit sweep).
fn db_to_linear_ref(x: f64) -> f64 {
    // Beyond +-7000 dB the result over/underflows even f64; the split below
    // would then compute `inf * negative`.
    if !x.is_finite() || x.abs() > 7000.0 {
        return 10f64.powf(x / 20.0);
    }
    let c = f64::from_bits(0x3fc5_42a5_a12e_1c5b);
    let tail = f64::from_bits(0xbc63_3e2b_b36c_d142);
    let hi = x * c;
    let lo = x.mul_add(c, -hi) + x * tail;
    hi.exp2() * lo.mul_add(core::f64::consts::LN_2, 1.0)
}

macro_rules! unary32 {
    ($xs:expr, $($name:literal, $op:path, $ref:expr, $bound:expr;)+) => {{
        for tier in Tier::available() {
            with_tier(tier, || -> Result<(), TestCaseError> {
                let mut out = vec![0.0f32; $xs.len()];
                $(
                    $op(&mut out, &$xs);
                    let r: fn(f32) -> f32 = $ref;
                    check_elems!(ulps32, $name, tier, $xs, out, r, $bound)
                        .map_err(TestCaseError::fail)?;
                )+
                Ok(())
            })?;
        }
    }};
}

macro_rules! unary64 {
    ($xs:expr, $($name:literal, $op:path, $ref:expr, $bound:expr;)+) => {{
        for tier in Tier::available() {
            with_tier(tier, || -> Result<(), TestCaseError> {
                let mut out = vec![0.0f64; $xs.len()];
                $(
                    $op(&mut out, &$xs);
                    let r: fn(f64) -> f64 = $ref;
                    check_elems!(ulps64, $name, tier, $xs, out, r, $bound)
                        .map_err(TestCaseError::fail)?;
                )+
                Ok(())
            })?;
        }
    }};
}

/// `|x|` up to which `sin_cos_block` holds its bound (`math` module docs).
const SIN_COS_RANGE_32: f32 = 6000.0;
const SIN_COS_RANGE_64: f64 = 1e6;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    #[test]
    fn math_f32_within_documented_ulp(xs in vec32()) {
        unary32!(xs,
            "exp2", math::exp2_block, |x| f64::from(x).exp2() as f32, 1;
            "exp", math::exp_block, |x| f64::from(x).exp() as f32, 1;
            "log2", math::log2_block, |x| f64::from(x).log2() as f32, 3;
            "ln", math::ln_block, |x| f64::from(x).ln() as f32, 2;
            "db_to_linear", math::db_to_linear_block, |x| db_to_linear_ref(f64::from(x)) as f32, 1;
            "linear_to_db", math::linear_to_db_block, |x| (20.0 * f64::from(x).log10()) as f32, 3;
            "tanh", math::tanh_block, |x| f64::from(x).tanh() as f32, 2;
            "rsqrt", math::rsqrt_block, |x| (1.0 / f64::from(x).sqrt()) as f32, 1;
            "softplus", math::softplus_block, |x| softplus_ref(f64::from(x)) as f32, 3;
        );
    }

    #[test]
    fn math_f64_within_documented_ulp(xs in vec64()) {
        unary64!(xs,
            "exp2", math64::exp2_block, f64::exp2, 1;
            "exp", math64::exp_block, f64::exp, 1;
            "log2", math64::log2_block, f64::log2, 3;
            "ln", math64::ln_block, f64::ln, 2;
            "db_to_linear", math64::db_to_linear_block, db_to_linear_ref, 2;
            "linear_to_db", math64::linear_to_db_block, |x| 20.0 * x.log10(), 4;
            "tanh", math64::tanh_block, f64::tanh, 2;
            "rsqrt", math64::rsqrt_block, |x| 1.0 / x.sqrt(), 1;
            "softplus", math64::softplus_block, softplus_ref, 3;
        );
    }

    /// Inside the documented range: 2 ULP, or the documented absolute floor
    /// next to a zero (e.g. cos(-64.40265) = 4.7e-7). Outside it: finite and in
    /// `[-1, 1]` (phase is documented as lost there).
    #[test]
    fn sin_cos_within_documented_ulp(xs in vec32(), ys in vec64()) {
        for tier in Tier::available() {
            with_tier(tier, || -> Result<(), TestCaseError> {
                let (mut s, mut c) = (vec![0.0f32; xs.len()], vec![0.0f32; xs.len()]);
                math::sin_cos_block(&mut s, &mut c, &xs);
                let inside: Vec<usize> = (0..xs.len()).filter(|&i| !xs[i].is_finite() || xs[i].abs() <= SIN_COS_RANGE_32).collect();
                let pick = |v: &[f32]| inside.iter().map(|&i| v[i]).collect::<Vec<_>>();
                let xi = pick(&xs);
                check_elems!(ulps32, "sin", tier, xi, pick(&s), |x: f32| f64::from(x).sin() as f32, 2, 2f32.powi(-24)).map_err(TestCaseError::fail)?;
                check_elems!(ulps32, "cos", tier, xi, pick(&c), |x: f32| f64::from(x).cos() as f32, 2, 2f32.powi(-24)).map_err(TestCaseError::fail)?;
                for i in (0..xs.len()).filter(|&i| xs[i].is_finite() && xs[i].abs() > SIN_COS_RANGE_32) {
                    prop_assert!(s[i].abs() <= 1.0 && c[i].abs() <= 1.0, "{tier:?} x={}: sin {} cos {}", xs[i], s[i], c[i]);
                }

                let (mut s, mut c) = (vec![0.0f64; ys.len()], vec![0.0f64; ys.len()]);
                math64::sin_cos_block(&mut s, &mut c, &ys);
                let inside: Vec<usize> = (0..ys.len()).filter(|&i| !ys[i].is_finite() || ys[i].abs() <= SIN_COS_RANGE_64).collect();
                let pick = |v: &[f64]| inside.iter().map(|&i| v[i]).collect::<Vec<_>>();
                let yi = pick(&ys);
                check_elems!(ulps64, "sin f64", tier, yi, pick(&s), f64::sin, 2, 2f64.powi(-53)).map_err(TestCaseError::fail)?;
                check_elems!(ulps64, "cos f64", tier, yi, pick(&c), f64::cos, 2, 2f64.powi(-53)).map_err(TestCaseError::fail)?;
                for i in (0..ys.len()).filter(|&i| ys[i].is_finite() && ys[i].abs() > SIN_COS_RANGE_64) {
                    prop_assert!(s[i].abs() <= 1.0 && c[i].abs() <= 1.0);
                }
                Ok(())
            })?;
        }
    }

    /// `abs_max`: NaN if any NaN, else the exact max of `|x|` (0 when empty).
    /// `clamp_finite`: NaN -> 0, beyond `±limit` (incl. inf) -> `±limit`,
    /// subnormal -> +0, everything else untouched.
    #[test]
    fn abs_max_and_clamp_finite_match_definitions(xs in vec32(), ys in vec64(), limit in 1e-3..1e6f32) {
        let clamp32 = |x: f32| if x.is_nan() || x.is_subnormal() { 0.0 } else { x.clamp(-limit, limit) };
        let clamp64 = |x: f64| if x.is_nan() || x.is_subnormal() { 0.0 } else { x.clamp(-f64::from(limit), f64::from(limit)) };
        for tier in Tier::available() {
            with_tier(tier, || -> Result<(), TestCaseError> {
                let got = ops::abs_max_block(&xs);
                if xs.iter().any(|x| x.is_nan()) {
                    prop_assert!(got.is_nan(), "{tier:?}: abs_max missed a NaN");
                } else {
                    let want = xs.iter().fold(0.0f32, |m, x| if x.abs() > m { x.abs() } else { m });
                    prop_assert_eq!(got.to_bits(), want.to_bits(), "{:?}", tier);
                }
                let got = ops64::abs_max_block(&ys);
                if ys.iter().any(|x| x.is_nan()) {
                    prop_assert!(got.is_nan());
                } else {
                    let want = ys.iter().fold(0.0f64, |m, x| if x.abs() > m { x.abs() } else { m });
                    prop_assert_eq!(got.to_bits(), want.to_bits(), "{:?}", tier);
                }

                let mut buf = xs.clone();
                ops::clamp_finite_block(&mut buf, limit);
                for (i, (&x, &g)) in xs.iter().zip(&buf).enumerate() {
                    let w = clamp32(x);
                    // Normal values keep their bits; zeros may lose their sign.
                    prop_assert!(g.to_bits() == w.to_bits() || (w == 0.0 && g == 0.0),
                        "{tier:?} [{i}] x={x:e}: got {g:e} want {w:e}");
                    prop_assert!(g.is_finite());
                }
                let mut buf = ys.clone();
                ops64::clamp_finite_block(&mut buf, f64::from(limit));
                for (&x, &g) in ys.iter().zip(&buf) {
                    let w = clamp64(x);
                    prop_assert!(g.to_bits() == w.to_bits() || (w == 0.0 && g == 0.0),
                        "{tier:?} x={x:e}: got {g:e} want {w:e}");
                }
                Ok(())
            })?;
        }
    }

    /// Interleave then deinterleave returns both channels bit for bit, and
    /// the interleaved layout is `[l0, r0, l1, r1, ...]`.
    #[test]
    fn stereo_interleave_round_trips(l in vec32(), r in vec32()) {
        let n = l.len().min(r.len());
        let mut inter = vec![0.0f32; 2 * n];
        ops::interleave_stereo(&mut inter, &l, &r);
        for i in 0..n {
            prop_assert_eq!(inter[2 * i].to_bits(), l[i].to_bits());
            prop_assert_eq!(inter[2 * i + 1].to_bits(), r[i].to_bits());
        }
        let (mut l2, mut r2) = (vec![0.0f32; n], vec![0.0f32; n]);
        ops::deinterleave_stereo(&mut l2, &mut r2, &inter);
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        prop_assert_eq!(bits(&l2), bits(&l[..n]));
        prop_assert_eq!(bits(&r2), bits(&r[..n]));
    }
}

// --------------------------------------------------------------------- banks

const LANES: usize = 4;

fn same(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

fn audio() -> impl Strategy<Value = Vec<f32>> {
    proptest::collection::vec(
        prop_oneof![8 => -1.0..1.0f32, 1 => -1e6..1e6f32, 1 => Just(0.0f32)],
        0..=MAX_LEN,
    )
}

fn channels() -> impl Strategy<Value = [Vec<f32>; LANES]> {
    audio().prop_flat_map(|a| {
        let n = a.len();
        (
            Just(a),
            proptest::collection::vec(-1.0..1.0f32, n),
            proptest::collection::vec(-1.0..1.0f32, n),
            proptest::collection::vec(-1.0..1.0f32, n),
        )
            .prop_map(|(a, b, c, d)| [a, b, c, d])
    })
}

/// A stable biquad: poles inside the unit circle (`|a2| < 1`, `|a1| < 1 + a2`).
fn biquad_coeffs() -> impl Strategy<Value = Coeffs<f32>> {
    (
        -2.0..2.0f32,
        -2.0..2.0f32,
        -2.0..2.0f32,
        -0.99..0.99f32,
        0.0..0.99f32,
    )
        .prop_map(|(b0, b1, b2, a2, t)| {
            let a1 = (2.0 * t - 1.0) * (1.0 + a2);
            Coeffs { b0, b1, b2, a1, a2 }
        })
}

/// Runs `body` on every tier and on the planar block path, comparing each
/// lane with the scalar reference.
fn on_tiers(mut body: impl FnMut(Tier) -> Result<(), TestCaseError>) -> Result<(), TestCaseError> {
    for tier in Tier::available() {
        with_tier(tier, || body(tier))?;
    }
    Ok(())
}

fn as_planar(ch: &mut [Vec<f32>; LANES]) -> [&mut [f32]; LANES] {
    let [a, b, c, d] = ch;
    [a, b, c, d]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn biquad_bank_lanes_equal_scalar_biquads(
        coeffs in proptest::array::uniform4(biquad_coeffs()),
        input in channels(),
    ) {
        let want: Vec<Vec<f32>> = (0..LANES).map(|l| {
            let mut f = Biquad::new(coeffs[l]);
            input[l].iter().map(|&x| f.process(x)).collect()
        }).collect();
        on_tiers(|tier| {
            let mut bank = BiquadBank::<f32, LANES>::new(coeffs);
            let mut ch = input.clone();
            bank.process_block_planar(&mut as_planar(&mut ch));
            for l in 0..LANES {
                for (i, (&g, &w)) in ch[l].iter().zip(&want[l]).enumerate() {
                    prop_assert!(same(g, w), "{tier:?} lane {l} [{i}]: {g:e} != {w:e}");
                }
            }
            // Summed: the lane-order sum of the same sections fed one input.
            let mut bank = BiquadBank::<f32, LANES>::new(coeffs);
            let mut out = vec![0.0f32; input[0].len()];
            bank.process_block_summed(&input[0], &mut out);
            let mut fs: Vec<Biquad<f32>> = coeffs.iter().map(|&c| Biquad::new(c)).collect();
            for (i, (&x, &g)) in input[0].iter().zip(&out).enumerate() {
                let mut sum = 0.0f32;
                for f in &mut fs {
                    sum += f.process(x);
                }
                prop_assert!(same(g, sum), "{tier:?} summed [{i}]: {g:e} != {sum:e}");
            }
            Ok(())
        })?;
    }

    #[test]
    fn svf_bank_lanes_equal_scalar_svfs(
        tune in proptest::array::uniform4((1e-3..3.0f32, 0.05..4.0f32)),
        input in channels(),
    ) {
        let coeffs = tune.map(|(g, k)| SvfCoeffs::from_g(g, k));
        let low = |o: moose_dsp::svf::SvfOut<f32>| o.low;
        let want: Vec<Vec<f32>> = (0..LANES).map(|l| {
            let mut f = Svf::default();
            input[l].iter().map(|&x| f.tick(x, &coeffs[l]).low).collect()
        }).collect();
        on_tiers(|tier| {
            let mut bank = SvfBank::<f32, LANES>::new(coeffs);
            let mut ch = input.clone();
            bank.process_block_planar(&mut as_planar(&mut ch), low);
            for l in 0..LANES {
                for (i, (&g, &w)) in ch[l].iter().zip(&want[l]).enumerate() {
                    prop_assert!(same(g, w), "{tier:?} lane {l} [{i}]: {g:e} != {w:e}");
                }
            }
            Ok(())
        })?;
    }

    #[test]
    fn one_pole_and_follower_banks_equal_scalar(
        coeff in proptest::array::uniform4(1e-4..1.0f32),
        release in proptest::array::uniform4(1e-4..1.0f32),
        init in proptest::array::uniform4(-1.0..1.0f32),
        input in channels(),
    ) {
        let smooth: Vec<Vec<f32>> = (0..LANES).map(|l| {
            let mut f = OnePole::new(init[l]);
            input[l].iter().map(|&x| f.step(x, coeff[l])).collect()
        }).collect();
        let follow: Vec<Vec<f32>> = (0..LANES).map(|l| {
            let mut f = Follower::new(coeff[l], release[l]);
            input[l].iter().map(|&x| f.process(x.abs())).collect()
        }).collect();
        on_tiers(|tier| {
            let mut bank = OnePoleBank::<f32, LANES>::new(init);
            let mut ch = input.clone();
            bank.process_block_planar(&mut as_planar(&mut ch), coeff);
            for l in 0..LANES {
                for (i, (&g, &w)) in ch[l].iter().zip(&smooth[l]).enumerate() {
                    prop_assert!(same(g, w), "{tier:?} one-pole lane {l} [{i}]: {g:e} != {w:e}");
                }
            }
            let mut bank = FollowerBank::<f32, LANES>::new(coeff, release);
            let mut ch = input.clone().map(|v| v.into_iter().map(f32::abs).collect());
            bank.process_block_planar(&mut as_planar(&mut ch));
            for l in 0..LANES {
                for (i, (&g, &w)) in ch[l].iter().zip(&follow[l]).enumerate() {
                    prop_assert!(same(g, w), "{tier:?} follower lane {l} [{i}]: {g:e} != {w:e}");
                }
            }
            Ok(())
        })?;
    }
}

/// bolero drives the same bank contract from raw bytes (any `f32` bit
/// pattern, NaN and inf included), so a fuzz engine can explore it too.
#[test]
fn biquad_bank_bit_exact_on_arbitrary_bits() {
    bolero::check!()
        .with_type::<(Vec<u32>, [u8; LANES])>()
        .for_each(|(bits, pick)| {
            let xs: Vec<f32> = bits
                .iter()
                .take(MAX_LEN)
                .map(|&b| f32::from_bits(b))
                .collect();
            let presets = [
                Coeffs {
                    b0: 0.2,
                    b1: 0.4,
                    b2: 0.2,
                    a1: -0.5,
                    a2: 0.3,
                },
                Coeffs {
                    b0: 1.0,
                    b1: -1.9,
                    b2: 0.95,
                    a1: -1.8,
                    a2: 0.85,
                },
                Coeffs {
                    b0: 0.5,
                    b1: 0.0,
                    b2: -0.5,
                    a1: 0.1,
                    a2: -0.6,
                },
                Coeffs::default(),
            ];
            let coeffs: [Coeffs<f32>; LANES] =
                core::array::from_fn(|l| presets[usize::from(pick[l]) % presets.len()]);
            let want: Vec<Vec<f32>> = (0..LANES)
                .map(|l| {
                    let mut f = Biquad::new(coeffs[l]);
                    xs.iter().map(|&x| f.process(x)).collect()
                })
                .collect();
            for tier in Tier::available() {
                with_tier(tier, || {
                    let mut bank = BiquadBank::<f32, LANES>::new(coeffs);
                    let mut ch: [Vec<f32>; LANES] = core::array::from_fn(|_| xs.clone());
                    bank.process_block_planar(&mut as_planar(&mut ch));
                    for l in 0..LANES {
                        for (&g, &w) in ch[l].iter().zip(&want[l]) {
                            assert!(same(g, w), "{tier:?} lane {l}: {g:e} != {w:e}");
                        }
                    }
                });
            }
        });
}
