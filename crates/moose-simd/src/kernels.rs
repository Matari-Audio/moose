//! The block kernels and transcendentals, written once over [`Backend`] and
//! shared by `f32` and `f64`. Every kernel runs its whole vectors on the
//! dispatched backend and the remainder on [`scalar`], with the same math.

#![allow(
    clippy::many_single_char_names,
    reason = "the math follows its textbook notation"
)]

use crate::backend::{Backend, Elem, Kernel, scalar};

/// Where the whole vectors of an `n`-element block end.
#[inline(always)]
fn split(n: usize, lanes: usize) -> usize {
    n - n % lanes
}

/// One step of a streaming kernel, `out = f(out, x, y)`, for any backend.
/// A trait method rather than a closure: `#[inline(always)]` guarantees it
/// inlines into the `#[target_feature]` dispatch, where a closure left out
/// of line would run its vector ops as calls without the tier's features.
pub(crate) trait Step<T: Elem>: Copy {
    fn step<B: Backend<T = T>>(self, b: B, out: B::V, x: B::V, y: B::V) -> B::V;
}

/// `out = f(out, x, y)` over whole vectors, [`Backend::UNROLL`] independent
/// vectors per iteration. A step that ignores an input costs no load for it.
#[inline(always)]
fn each<B: Backend, F: Step<B::T>>(b: B, out: &mut [B::T], x: &[B::T], y: &[B::T], f: F) {
    use core::slice::{from_mut, from_ref};
    if B::LANES == 1 {
        // A plain loop, which LLVM vectorizes and interleaves like
        // hand-written scalar code (a `chunks_exact(1)` loop it does not).
        for ((o, x), y) in out.iter_mut().zip(x).zip(y) {
            let v = f.step(
                b,
                b.load(from_ref(o)),
                b.load(from_ref(x)),
                b.load(from_ref(y)),
            );
            b.store(v, from_mut(o));
        }
        return;
    }
    let (l, u) = (B::LANES, B::UNROLL);
    let mut big = out.chunks_exact_mut(l * u);
    let (mut bx, mut by) = (x.chunks_exact(l * u), y.chunks_exact(l * u));
    for ((o, x), y) in (&mut big).zip(&mut bx).zip(&mut by) {
        for j in 0..u {
            let r = j * l..(j + 1) * l;
            let v = f.step(
                b,
                b.load(&o[r.clone()]),
                b.load(&x[r.clone()]),
                b.load(&y[r.clone()]),
            );
            b.store(v, &mut o[r]);
        }
    }
    for ((o, x), y) in big
        .into_remainder()
        .chunks_exact_mut(l)
        .zip(bx.remainder().chunks_exact(l))
        .zip(by.remainder().chunks_exact(l))
    {
        b.store(f.step(b, b.load(o), b.load(x), b.load(y)), o);
    }
}

/// Runs `f` over the whole vectors of `out`/`x`/`y` with `b` and over the
/// rest with the scalar backend. Pass `x` (or `out`'s source) again as `y`
/// when the step has fewer inputs.
#[inline(always)]
fn zip3<T: Elem, B: Backend<T = T>, F: Step<T>>(b: B, out: &mut [T], x: &[T], y: &[T], f: F) {
    let n = out.len().min(x.len()).min(y.len());
    let s = split(n, B::LANES);
    let (head, tail) = out[..n].split_at_mut(s);
    each(b, head, &x[..s], &y[..s], f);
    each(scalar::<T>(), tail, &x[s..n], &y[s..n], f);
}

/// `buf = f(buf)`: the vector part with `b`, unrolled like [`each`], and
/// the rest with the scalar backend.
#[inline(always)]
fn in_place<T: Elem, B: Backend<T = T>, F: Step<T>>(b: B, buf: &mut [T], f: F) {
    #[inline(always)]
    fn run<B: Backend, F: Step<B::T>>(b: B, buf: &mut [B::T], f: F) {
        if B::LANES == 1 {
            // As in `each`.
            for o in buf {
                let x = b.load(core::slice::from_ref(o));
                b.store(f.step(b, x, x, x), core::slice::from_mut(o));
            }
            return;
        }
        let (l, u) = (B::LANES, B::UNROLL);
        let mut big = buf.chunks_exact_mut(l * u);
        for chunk in &mut big {
            for j in 0..u {
                let v = &mut chunk[j * l..(j + 1) * l];
                let x = b.load(v);
                b.store(f.step(b, x, x, x), v);
            }
        }
        for v in big.into_remainder().chunks_exact_mut(l) {
            let x = b.load(v);
            b.store(f.step(b, x, x, x), v);
        }
    }
    let (head, tail) = buf.split_at_mut(split(buf.len(), B::LANES));
    run(b, head, f);
    run(scalar::<T>(), tail, f);
}

/// `buf[i] *= k`.
#[derive(Clone, Copy)]
struct GainStep<T>(T);
impl<T: Elem> Step<T> for GainStep<T> {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, o: B::V, _: B::V, _: B::V) -> B::V {
        b.mul(o, b.splat(self.0))
    }
}

pub(crate) struct Gain<'a, T>(pub &'a mut [T], pub T);

impl<T: Elem> Kernel<T> for Gain<'_, T> {
    type Out = ();
    const BASELINE_SCALAR: bool = true;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        in_place(b, self.0, GainStep(self.1));
    }
}

/// `out[i] = src[i] * k`.
#[derive(Clone, Copy)]
struct ScaleStep<T>(T);
impl<T: Elem> Step<T> for ScaleStep<T> {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, _: B::V, x: B::V, _: B::V) -> B::V {
        b.mul(x, b.splat(self.0))
    }
}

pub(crate) struct Scale<'a, T>(pub &'a mut [T], pub &'a [T], pub T);

impl<T: Elem> Kernel<T> for Scale<'_, T> {
    type Out = ();
    const BASELINE_SCALAR: bool = true;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        let Self(out, src, k) = self;
        zip3(b, out, src, src, ScaleStep(k));
    }
}

/// `out[i] = a[i] * b[i]`.
#[derive(Clone, Copy)]
struct MulStep;
impl<T: Elem> Step<T> for MulStep {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, _: B::V, x: B::V, y: B::V) -> B::V {
        b.mul(x, y)
    }
}

pub(crate) struct Mul<'a, T>(pub &'a mut [T], pub &'a [T], pub &'a [T]);

impl<T: Elem> Kernel<T> for Mul<'_, T> {
    type Out = ();
    const BASELINE_SCALAR: bool = true;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        let Self(out, x, y) = self;
        zip3(b, out, x, y, MulStep);
    }
}

/// `out[i] += src[i] * k`.
#[derive(Clone, Copy)]
struct MacStep<T>(T);
impl<T: Elem> Step<T> for MacStep<T> {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, o: B::V, x: B::V, _: B::V) -> B::V {
        b.fma(x, b.splat(self.0), o)
    }
}

pub(crate) struct Mac<'a, T>(pub &'a mut [T], pub &'a [T], pub T);

impl<T: Elem> Kernel<T> for Mac<'_, T> {
    type Out = ();
    const BASELINE_SCALAR: bool = true;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        let Self(out, src, k) = self;
        zip3(b, out, src, src, MacStep(k));
    }
}

/// `out[i] = a[i] * ga + b[i] * gb`.
#[derive(Clone, Copy)]
struct MixStep<T>(T, T);
impl<T: Elem> Step<T> for MixStep<T> {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, _: B::V, x: B::V, y: B::V) -> B::V {
        b.fma(x, b.splat(self.0), b.mul(y, b.splat(self.1)))
    }
}

pub(crate) struct Mix<'a, T>(pub &'a mut [T], pub &'a [T], pub T, pub &'a [T], pub T);

impl<T: Elem> Kernel<T> for Mix<'_, T> {
    type Out = ();
    const BASELINE_SCALAR: bool = true;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        let Self(out, x, gx, y, gy) = self;
        zip3(b, out, x, y, MixStep(gx, gy));
    }
}

/// `max |buf[i]|`: `0` when empty, NaN when any element is NaN.
pub(crate) struct AbsMax<'a, T>(pub &'a [T]);

impl<T: Elem> Kernel<T> for AbsMax<'_, T> {
    type Out = T;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) -> T {
        let (head, tail) = self.0.split_at(split(self.0.len(), B::LANES));
        match (abs_max(b, head), abs_max(scalar::<T>(), tail)) {
            (Some(x), Some(y)) => {
                if x > y {
                    x
                } else {
                    y
                }
            }
            _ => T::NAN,
        }
    }
}

/// `None` when a lane is NaN. Four independent accumulators hide the
/// `max` latency; NaN is tracked apart from them, so `max` may be either
/// IEEE form, and `abs` maps `-0.0` to `+0.0`.
#[inline(always)]
fn abs_max<B: Backend>(b: B, buf: &[B::T]) -> Option<B::T> {
    let l = B::LANES;
    let zero = b.splat(B::T::ZERO);
    let mut peak = [zero; 4];
    let mut nan = [b.nan(zero); 4];
    let mut big = buf.chunks_exact(4 * l);
    for chunk in &mut big {
        for j in 0..4 {
            let v = b.load(&chunk[j * l..]);
            nan[j] = b.mask_or(nan[j], b.nan(v));
            peak[j] = b.max(peak[j], b.abs(v));
        }
    }
    for v in big.remainder().chunks_exact(l) {
        let v = b.load(v);
        nan[0] = b.mask_or(nan[0], b.nan(v));
        peak[0] = b.max(peak[0], b.abs(v));
    }
    let nan = b.mask_or(b.mask_or(nan[0], nan[1]), b.mask_or(nan[2], nan[3]));
    if b.any(nan) {
        return None;
    }
    let peak = b.max(b.max(peak[0], peak[1]), b.max(peak[2], peak[3]));
    let mut lanes = [B::T::ZERO; 16];
    b.store(peak, &mut lanes);
    Some(
        lanes[..l]
            .iter()
            .fold(B::T::ZERO, |m, &x| if x > m { x } else { m }),
    )
}

/// `buf[i]` with NaN as `0`, `±inf` and anything past `limit` as `±limit`,
/// and subnormals as `+0`.
pub(crate) struct ClampFinite<'a, T>(pub &'a mut [T], pub T);

impl<T: Elem> Kernel<T> for ClampFinite<'_, T> {
    type Out = ();
    const BASELINE_SCALAR: bool = true;
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        in_place(b, self.0, ClampStep(self.1));
    }
}

#[derive(Clone, Copy)]
struct ClampStep<T>(T);
impl<T: Elem> Step<T> for ClampStep<T> {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, o: B::V, _: B::V, _: B::V) -> B::V {
        clamp_finite(b, o, self.0)
    }
}

#[inline(always)]
fn clamp_finite<B: Backend>(b: B, x: B::V, limit: B::T) -> B::V {
    let zero = b.splat(B::T::ZERO);
    let x = b.select(b.nan(x), zero, x);
    let neg = b.xor(b.splat(limit), b.splat(B::T::SIGN));
    let x = b.min(b.max(x, neg), b.splat(limit));
    b.select(b.lt(b.abs(x), b.splat(B::T::MIN_POSITIVE)), zero, x)
}

/// An element-wise function, applied by [`Map`].
pub(crate) trait Unary {
    fn apply<B: Backend>(b: B, x: B::V) -> B::V;
}

/// `out[i] = F(src[i])`.
pub(crate) struct Map<'a, T, F>(pub &'a mut [T], pub &'a [T], pub F);

impl<T: Elem, F: Unary> Kernel<T> for Map<'_, T, F> {
    type Out = ();
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        let Self(out, src, _) = self;
        zip3(b, out, src, src, MapStep::<F>(core::marker::PhantomData));
    }
}

struct MapStep<F>(core::marker::PhantomData<F>);
impl<F> Clone for MapStep<F> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<F> Copy for MapStep<F> {}
impl<T: Elem, F: Unary> Step<T> for MapStep<F> {
    #[inline(always)]
    fn step<B: Backend<T = T>>(self, b: B, _: B::V, x: B::V, _: B::V) -> B::V {
        F::apply(b, x)
    }
}

/// Horner's rule, `c[0] + x (c[1] + x (...))`.
#[inline(always)]
fn poly<B: Backend>(b: B, x: B::V, c: &[B::T]) -> B::V {
    let mut acc = b.splat(c[c.len() - 1]);
    for &k in c[..c.len() - 1].iter().rev() {
        acc = b.fma(acc, x, b.splat(k));
    }
    acc
}

/// The same polynomial as Estrin's first split, `E(x²) + x O(x²)`: two
/// independent Horner chains of half the length, so the long sine and
/// cosine series take half the FMA latency. No scratch array, so nothing
/// spills.
#[inline(always)]
fn estrin<B: Backend>(b: B, x: B::V, c: &[B::T]) -> B::V {
    let x2 = b.mul(x, x);
    let half = |first: usize| {
        let mut ks = c.iter().skip(first).step_by(2).rev();
        let mut acc = b.splat(*ks.next().unwrap_or(&B::T::ZERO));
        for &k in ks {
            acc = b.fma(acc, x2, b.splat(k));
        }
        acc
    };
    b.fma(half(1), x, half(0))
}

/// `2^n` for an integer-valued `n` in the normal exponent range.
#[inline(always)]
fn pow2i<B: Backend>(b: B, n: B::V) -> B::V {
    b.shl_mant(b.add(n, b.splat(B::T::POW2)))
}

/// `p·2^n` in two halves that each stay normal, so results that overflow
/// give `inf` and subnormal results round once.
#[inline(always)]
fn scale_pow2<B: Backend>(b: B, p: B::V, n: B::V) -> B::V {
    let n1 = b.round(b.mul(n, b.splat(B::T::HALF)));
    let n2 = b.sub(n, n1);
    b.mul(b.mul(p, pow2i(b, n1)), pow2i(b, n2))
}

#[inline(always)]
fn clamp<B: Backend>(b: B, x: B::V, lo: B::T, hi: B::T) -> B::V {
    b.min(b.max(x, b.splat(lo)), b.splat(hi))
}

/// `x` itself, payload and all, in NaN lanes; `r` elsewhere.
#[inline(always)]
fn keep_nan<B: Backend>(b: B, x: B::V, r: B::V) -> B::V {
    b.select(b.nan(x), x, r)
}

/// `2^(hi + lo)` for `hi` within the clamp range and `|lo|` far below one.
#[inline(always)]
fn exp2_parts<B: Backend>(b: B, hi: B::V, lo: B::V) -> B::V {
    let n = b.round(hi);
    // Exact: `n` is the integer nearest `hi`.
    let f = b.add(b.sub(hi, n), lo);
    scale_pow2(b, poly(b, f, B::T::EXP2_POLY), n)
}

pub(crate) struct Exp2;
impl Unary for Exp2 {
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        let xc = clamp(b, x, B::T::EXP2_MIN, B::T::EXP2_MAX);
        keep_nan(b, x, exp2_parts(b, xc, b.splat(B::T::ZERO)))
    }
}

pub(crate) struct DbToLinear;
impl Unary for DbToLinear {
    /// `2^(x log2(10)/20)`, with the product carried to twice the working
    /// precision so large dB values keep a sub-ULP exponent.
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        let xc = clamp(b, x, B::T::DB_MIN, B::T::DB_MAX);
        let x_hi = b.and(xc, b.splat(B::T::DB_SPLIT));
        let x_lo = b.sub(xc, x_hi);
        let c_hi = b.splat(B::T::DB_HI);
        // Both halves have few enough bits that these products are exact.
        let y_hi = b.mul(x_hi, c_hi);
        let y_lo = b.fma(x_lo, c_hi, b.mul(xc, b.splat(B::T::DB_LO)));
        keep_nan(b, x, exp2_parts(b, y_hi, y_lo))
    }
}

/// `x = n ln2 + r` with `|r| <= ln2/2` (Cody-Waite); both products are
/// exact for the clamped range.
#[inline(always)]
fn reduce_ln2<B: Backend>(b: B, x: B::V) -> (B::V, B::V) {
    let n = b.round(b.mul(x, b.splat(B::T::INV_LN_2)));
    let r = b.sub(
        b.sub(x, b.mul(n, b.splat(B::T::LN_2_HI))),
        b.mul(n, b.splat(B::T::LN_2_LO)),
    );
    (n, r)
}

/// `expm1(r) = r + r² P(r)` for `|r| <= ln2/2`.
#[inline(always)]
fn expm1_reduced<B: Backend>(b: B, r: B::V) -> B::V {
    b.fma(b.mul(r, r), poly(b, r, B::T::EXPM1_POLY), r)
}

/// `e^x` for a non-NaN `x`.
#[inline(always)]
fn exp_core<B: Backend>(b: B, x: B::V) -> B::V {
    let xc = clamp(b, x, B::T::EXP_MIN, B::T::EXP_MAX);
    let (n, r) = reduce_ln2(b, xc);
    let p = b.add(b.splat(B::T::ONE), expm1_reduced(b, r));
    scale_pow2(b, p, n)
}

pub(crate) struct Exp;
impl Unary for Exp {
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        keep_nan(b, x, exp_core(b, x))
    }
}

/// `log2(x) * k`, as `fma(s, ln_scale, e * k)` with `ln m = 2 s`, so the
/// scale costs no extra rounding. `-inf` for `±0`, NaN for `x < 0`, `inf`
/// for `inf`; `ln_scale` is `2k / ln 2`.
#[inline(always)]
fn log2_scaled<B: Backend>(b: B, x: B::V, k: B::T, ln_scale: B::T) -> B::V {
    let zero = b.splat(B::T::ZERO);
    let one = b.splat(B::T::ONE);
    let subnormal = b.lt(x, b.splat(B::T::MIN_POSITIVE));
    let xs = b.select(subnormal, b.mul(x, b.splat(B::T::SUBNORMAL_SCALE)), x);
    // Biased exponent field, as an integer-valued float.
    let int = b.splat(B::T::INT);
    let biased = b.sub(b.or(b.shr_mant(xs), int), int);
    let bias = b.select(
        subnormal,
        b.splat(B::T::SUBNORMAL_BIAS),
        b.splat(B::T::BIAS),
    );
    let e = b.sub(biased, bias);
    // Mantissa in [1, 2), then folded to [sqrt(1/2), sqrt(2)].
    let m = b.or(b.and(xs, b.splat(B::T::MANT)), one);
    let big = b.lt(b.splat(B::T::SQRT_2), m);
    let m = b.select(big, b.mul(m, b.splat(B::T::HALF)), m);
    let e = b.select(big, b.add(e, one), e);
    // ln m = 2 atanh(t): no cancellation as m -> 1.
    let t = b.div(b.sub(m, one), b.add(m, one));
    let z = b.mul(t, t);
    let s = b.fma(b.mul(t, z), poly(b, z, B::T::LOG_POLY), t);
    let r = b.fma(s, b.splat(ln_scale), b.mul(e, b.splat(k)));
    let r = b.select(b.lt(x, zero), b.splat(B::T::NAN), r);
    let r = b.select(b.eq(x, zero), b.splat(B::T::NEG_INF), r);
    let r = b.select(b.eq(x, b.splat(B::T::INF)), x, r);
    keep_nan(b, x, r)
}

pub(crate) struct Log2;
impl Unary for Log2 {
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        log2_scaled(b, x, B::T::ONE, B::T::TWO_OVER_LN_2)
    }
}

pub(crate) struct Ln;
impl Unary for Ln {
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        log2_scaled(b, x, B::T::LN_2, B::T::TWO)
    }
}

pub(crate) struct LinearToDb;
impl Unary for LinearToDb {
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        log2_scaled(b, x, B::T::DB_PER_LOG2, B::T::DB_PER_LN)
    }
}

pub(crate) struct Softplus;
impl Unary for Softplus {
    /// `max(x, 0) + log1p(e^-|x|)`. Carrying `u = e^-|x|` and `ln(1 + u)` in
    /// double-double form (folding `[1, 2]` into `[sqrt(1/2), sqrt(2)]` and
    /// refining `t = (m - 1) / (m + 1)` with one exact-residual step) keeps
    /// error `<= 1 ULP` against mathematical `softplus` on all backends, even
    /// without hardware FMA, so it stays within the 3 ULP contract against
    /// non-correctly-rounded `libm` implementations. Large positive `x`
    /// returns `x` exactly; large negative `x` underflows cleanly to `e^x`,
    /// then `0`.
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        let zero = b.splat(B::T::ZERO);
        let one = b.splat(B::T::ONE);
        let two = b.splat(B::T::TWO);
        let half = b.splat(B::T::HALF);
        let a = clamp(
            b,
            b.xor(b.abs(x), b.splat(B::T::SIGN)),
            B::T::EXP_MIN,
            B::T::EXP_MAX,
        );
        let n = b.round(b.mul(a, b.splat(B::T::INV_LN_2)));
        let (r, r_lo) = two_sum(
            b,
            b.sub(a, b.mul(n, b.splat(B::T::LN_2_HI))),
            b.sub(zero, b.mul(n, b.splat(B::T::LN_2_LO))),
        );
        let er_lo = b.fma(b.mul(r, r), poly(b, r, B::T::EXPM1_POLY), r_lo);
        let (exp_r, exp_r_lo) = two_sum(b, one, r);
        let (p_hi, p_lo) = two_sum(b, exp_r, b.add(er_lo, exp_r_lo));
        // Scale in two normal halves so subnormals round cleanly once.
        let n1 = b.round(b.mul(n, half));
        let n2 = b.sub(n, n1);
        let s1 = pow2i(b, n1);
        let s2 = pow2i(b, n2);
        let u_hi = b.mul(b.mul(p_hi, s1), s2);
        let u_lo = b.mul(b.mul(p_lo, s1), s2);
        let (w_hi, w_lo) = two_sum(b, one, u_hi);
        let w_lo = b.add(w_lo, u_lo);
        let big = b.lt(b.splat(B::T::SQRT_2), w_hi);
        let m_hi = b.select(big, b.mul(w_hi, half), w_hi);
        let m_lo = b.select(big, b.mul(w_lo, half), w_lo);
        let e = b.select(big, one, zero);
        // `ln(m) = 2 atanh(t)` with `t = (m - 1) / (m + 1)` refined once.
        let (num_hi, num_lo) = two_sum(b, b.sub(m_hi, one), m_lo);
        let (den_hi, den_lo) = two_sum(b, b.add(m_hi, one), m_lo);
        let inv = b.div(one, den_hi);
        let t = b.mul(num_hi, inv);
        let (prod_hi, prod_lo) = two_prod(b, t, den_hi);
        let t_lo = b.mul(
            b.add(
                b.sub(b.sub(num_hi, prod_hi), prod_lo),
                b.sub(num_lo, b.mul(t, den_lo)),
            ),
            inv,
        );
        let z = b.mul(t, t);
        let s_lo = b.fma(b.mul(t, z), poly(b, z, B::T::LOG_POLY), t_lo);
        let (l_hi, l_lo) = two_sum(b, b.mul(e, b.splat(B::T::LN_2_HI)), b.mul(two, t));
        let log1p = b.add(
            l_hi,
            b.add(b.fma(two, s_lo, l_lo), b.mul(e, b.splat(B::T::LN_2_LO))),
        );
        let r = b.add(b.max(x, zero), log1p);
        keep_nan(b, x, r)
    }
}

pub(crate) struct Rsqrt;
impl Unary for Rsqrt {
    /// `1 / sqrt(x)`: two correctly rounded steps. `inf` for `+0`, `-inf`
    /// for `-0`, NaN for `x < 0`, `0` for `inf`.
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        keep_nan(b, x, b.div(b.splat(B::T::ONE), b.sqrt(x)))
    }
}

/// Error-free sum (Knuth's TwoSum): `a + b == s + e` with `|e| <= 0.5 ulp(s)`.
#[inline(always)]
fn two_sum<B: Backend>(b: B, a: B::V, c: B::V) -> (B::V, B::V) {
    let s = b.add(a, c);
    let bb = b.sub(s, a);
    let e = b.add(b.sub(a, b.sub(s, bb)), b.sub(c, bb));
    (s, e)
}

/// Product `a * c ≈ p + e` using Veltkamp splitting via `Elem::DB_SPLIT`,
/// avoiding hardware-FMA dependence so non-FMA tiers match FMA tiers.
#[inline(always)]
fn two_prod<B: Backend>(b: B, a: B::V, c: B::V) -> (B::V, B::V) {
    let p = b.mul(a, c);
    let mask = b.splat(B::T::DB_SPLIT);
    let a_hi = b.and(a, mask);
    let a_lo = b.sub(a, a_hi);
    let c_hi = b.and(c, mask);
    let c_lo = b.sub(c, c_hi);
    let err = b.add(
        b.add(
            b.add(b.sub(b.mul(a_hi, c_hi), p), b.mul(a_hi, c_lo)),
            b.mul(a_lo, c_hi),
        ),
        b.mul(a_lo, c_lo),
    );
    (p, err)
}

pub(crate) struct Tanh;
impl Unary for Tanh {
    /// `tanh |x| = expm1(2|x|) / (expm1(2|x|) + 2)`, sign restored. `expm1`
    /// keeps full relative precision as `x -> 0`; below `TANH_TINY` the
    /// correctly rounded result is `x` itself.
    ///
    /// Carrying `expm1(2|x|)` in double-double form plus one exact-residual
    /// step for the quotient keeps error `<= 1 ULP` against mathematical `tanh`
    /// on all backends (so it stays within the 2 ULP contract even against
    /// non-correctly-rounded `libm` implementations).
    #[inline(always)]
    fn apply<B: Backend>(b: B, x: B::V) -> B::V {
        let zero = b.splat(B::T::ZERO);
        let one = b.splat(B::T::ONE);
        let abs = b.abs(x);
        let tiny = b.lt(abs, b.splat(B::T::TANH_TINY));
        let a = b.min(abs, b.splat(B::T::TANH_MAX));
        let y = b.add(a, a);
        let n = b.round(b.mul(y, b.splat(B::T::INV_LN_2)));
        let (r, r_lo) = two_sum(
            b,
            b.sub(y, b.mul(n, b.splat(B::T::LN_2_HI))),
            b.sub(zero, b.mul(n, b.splat(B::T::LN_2_LO))),
        );
        let scale = pow2i(b, n);
        // `expm1(r + r_lo) ≈ r + r_lo + r² P(r)`.
        let p = b.fma(b.mul(r, r), poly(b, r, B::T::EXPM1_POLY), r_lo);
        // `expm1(y) = (scale - 1) + scale * r + scale * p`; both products are exact.
        let (s_hi, s_lo) = two_sum(b, b.sub(scale, one), b.mul(scale, r));
        let (e_hi, e_lo) = two_sum(b, s_hi, b.fma(scale, p, s_lo));
        // One division plus one exact-residual refinement step.
        let (d_hi, d_lo) = two_sum(b, b.splat(B::T::TWO), e_hi);
        let d_lo = b.add(d_lo, e_lo);
        let inv = b.div(one, d_hi);
        let q = b.mul(e_hi, inv);
        let (p_hi, p_lo) = two_prod(b, q, d_hi);
        let rem = b.add(b.sub(b.sub(e_hi, p_hi), p_lo), b.sub(e_lo, b.mul(q, d_lo)));
        let t = b.fma(rem, inv, q);
        let t = b.or(t, b.and(x, b.splat(B::T::SIGN)));
        keep_nan(b, x, b.select(tiny, x, t))
    }
}

/// `sin[i], cos[i] = sin(src[i]), cos(src[i])`.
pub(crate) struct SinCos<'a, T>(pub &'a mut [T], pub &'a mut [T], pub &'a [T]);

impl<T: Elem> Kernel<T> for SinCos<'_, T> {
    type Out = ();
    #[inline(always)]
    fn run<B: Backend<T = T>>(self, b: B) {
        let Self(sin, cos, src) = self;
        let n = sin.len().min(cos.len()).min(src.len());
        let s = split(n, B::LANES);
        let (sin_head, sin_tail) = sin[..n].split_at_mut(s);
        let (cos_head, cos_tail) = cos[..n].split_at_mut(s);
        sin_cos_each(b, sin_head, cos_head, &src[..s]);
        sin_cos_each(scalar::<T>(), sin_tail, cos_tail, &src[s..n]);
    }
}

#[inline(always)]
fn sin_cos_each<B: Backend>(b: B, sin: &mut [B::T], cos: &mut [B::T], src: &[B::T]) {
    let l = B::LANES;
    for ((s, c), x) in sin
        .chunks_exact_mut(l)
        .zip(cos.chunks_exact_mut(l))
        .zip(src.chunks_exact(l))
    {
        let (sv, cv) = sin_cos(b, b.load(x));
        b.store(sv, s);
        b.store(cv, c);
    }
}

/// `(sin x, cos x)`: `x = n π/2 + r` in three parts (Cody-Waite), Taylor
/// series on `|r| <= π/4` by Estrin's split, then the quadrant `n mod 4`
/// swaps and negates. `x` is first clamped to `±SIN_COS_MAX`, where the
/// reduction is exact, so every finite input gives results in `[-1, 1]`.
#[inline(always)]
fn sin_cos<B: Backend>(b: B, x: B::V) -> (B::V, B::V) {
    let one = b.splat(B::T::ONE);
    let xc = clamp(b, x, B::T::NEG_SIN_COS_MAX, B::T::SIN_COS_MAX);
    let n = b.round(b.mul(xc, b.splat(B::T::TWO_OVER_PI)));
    let r = b.sub(
        b.sub(xc, b.mul(n, b.splat(B::T::PIO2_1))),
        b.mul(n, b.splat(B::T::PIO2_2)),
    );
    // `x - x` is NaN for `±inf` and 0 otherwise: the clamp must not turn an
    // infinity into a finite result.
    let r = b.add(b.sub(r, b.mul(n, b.splat(B::T::PIO2_3))), b.sub(x, x));
    let z = b.mul(r, r);
    let s = b.fma(b.mul(r, z), estrin(b, z, B::T::SIN_POLY), r);
    let c = b.fma(z, estrin(b, z, B::T::COS_POLY), one);
    let biased = b.add(n, b.splat(B::T::ROUND));
    let even = bit_clear(b, biased, B::T::BIT0);
    // sin: [s, c, -s, -c][n mod 4]; cos: [c, -s, -c, s][n mod 4].
    let sin = negate_unless(b, bit_clear(b, biased, B::T::BIT1), b.select(even, s, c));
    // `r + r z S` rounds `-0` to `+0`; sin(±0) is ±0.
    let sin = b.select(b.eq(x, b.splat(B::T::ZERO)), x, sin);
    let cos = negate_unless(
        b,
        bit_clear(b, b.add(biased, one), B::T::BIT1),
        b.select(even, c, s),
    );
    (keep_nan(b, x, sin), keep_nan(b, x, cos))
}

/// Lanes of a `ROUND`-biased integer whose `bit` is clear. The bit is OR'd
/// into `INT` and read back as a normal float, so DAZ cannot hide it.
#[inline(always)]
fn bit_clear<B: Backend>(b: B, biased: B::V, bit: B::T) -> B::M {
    let int = b.splat(B::T::INT);
    b.eq(b.or(b.and(biased, b.splat(bit)), int), int)
}

#[inline(always)]
fn negate_unless<B: Backend>(b: B, keep: B::M, v: B::V) -> B::V {
    b.select(keep, v, b.xor(v, b.splat(B::T::SIGN)))
}
