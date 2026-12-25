//! Prepared composition of `exp` and `ln_1p` for a stable `softplus` knee.
//!
//! The scalar source law remains `libm`; vector packets reconstruct the same
//! function from one immutable quintic Hermite family shared across threads.

use super::MulAdd;
use super::math::{clamp, exp, ln};
use core::simd::cmp::{SimdPartialEq, SimdPartialOrd};
use core::simd::num::SimdFloat;
use core::simd::{Select, Simd};
use std::simd::StdFloat;
use std::sync::OnceLock;

const CELLS: usize = 2048;
const LIMIT: f64 = 32.0;
#[allow(clippy::cast_precision_loss, reason = "CELLS (2048) is exact in f64")]
const SCALE: f64 = CELLS as f64 / LIMIT;
static COEFFICIENTS: OnceLock<Box<[[f64; 6]]>> = OnceLock::new();

/// Prepare the immutable `softplus` quintic table off the audio thread.
///
/// Without preparation, [`evaluate`] falls back to exact vector `exp`/`ln`
/// without allocating or locking on the audio thread.
pub fn prepare() {
    COEFFICIENTS.get_or_init(|| {
        let h = SCALE.recip();
        let endpoint = |i: usize| {
            #[allow(
                clippy::cast_precision_loss,
                reason = "cell index <= 2048 is exact in f64"
            )]
            let e = (-(i as f64) * h).exp();
            [
                e.ln_1p(),
                -h * e / (1.0 + e),
                0.5 * h * h * e / (1.0 + e).powi(2),
            ]
        };
        (0..CELLS)
            .map(|i| {
                let [y0, m0, s0] = endpoint(i);
                let [y1, m1, s1] = endpoint(i + 1);
                let d = y1 - y0;
                [
                    y0,
                    m0,
                    s0,
                    10.0 * d - 6.0 * m0 - 4.0 * m1 - 3.0 * s0 + s1,
                    -15.0 * d + 8.0 * m0 + 7.0 * m1 + 3.0 * s0 - 2.0 * s1,
                    6.0 * d - 3.0 * m0 - 3.0 * m1 - s0 + s1,
                ]
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
}

/// Evaluates `ln(1 + exp(x))` lane-wise over `Simd<f64, N>`.
///
/// When [`prepare`] has been called, uses the immutable quintic Hermite table
/// (absolute error `<= 1.5e-14`); otherwise computes `max(x, 0) + ln(1 + exp(-|x|))`.
#[inline(always)]
#[must_use]
pub fn evaluate<const N: usize>(x: Simd<f64, N>) -> Simd<f64, N> {
    let s = Simd::splat;
    let Some(table) = COEFFICIENTS
        .get()
        .and_then(|table| table.first_chunk::<CELLS>())
    else {
        // No lazy initialization, allocation or lock on an audio thread.
        let result = x.simd_gt(s(0.)).select(x, s(0.)) + ln(s(1.) + exp(-x.abs()));
        return x.simd_ne(x).select(s(f64::NAN), result);
    };
    let coordinate = clamp(x.abs(), s(0.), s(LIMIT)) * s(SCALE);
    #[allow(
        clippy::cast_precision_loss,
        reason = "CELLS - 1 (2047) is exact in f64"
    )]
    let cell = coordinate.simd_min(s((CELLS - 1) as f64)).floor();
    // SAFETY: clamped finite coordinates give indices in [0, CELLS - 1].
    let indices = unsafe { cell.to_int_unchecked::<i32>() }.to_array();
    let t = coordinate - cell;
    // A fixed-length view and power-of-two index mask remove repeated slice
    // bounds checks from the coefficient gathers without unchecked indexing.
    let column = |j: usize| {
        Simd::from_array(core::array::from_fn(|i| {
            #[allow(
                clippy::cast_sign_loss,
                reason = "clamped coordinates are non-negative"
            )]
            let idx = indices[i] as usize & (CELLS - 1);
            table[idx][j]
        }))
    };
    let mut value = column(5);
    for j in (0..5).rev() {
        value = value.madd(t, column(j));
    }
    // The omitted negative tail is <= exp(-32) < 1.27e-14 in absolute
    // softplus units; all finite high/low inputs retain the correct asymptote.
    let tail = x.abs().simd_lt(s(LIMIT)).select(value, s(0.));
    let result = x.simd_gt(s(0.)).select(x, s(0.)) + tail;
    x.simd_ne(x).select(s(f64::NAN), result)
}
