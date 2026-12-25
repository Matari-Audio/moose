//! Generic slice-based DSP audio metrics and assertions.
//!
//! Complements [`crate::assertions`] (which operates on [`crate::DriverResult`])
//! by working directly on raw `&[f32]` buffers so unit tests, offline oracle
//! tests, and format-wrapper tests can share one consistent metric toolkit.

/// Peak absolute sample amplitude.
///
/// Returns `0.0` for an empty slice. Propagates `NaN` rather than hiding it.
#[must_use]
pub fn peak(samples: &[f32]) -> f32 {
    let mut max = 0.0_f32;
    for &s in samples {
        if s.is_nan() {
            return f32::NAN;
        }
        let abs = s.abs();
        if abs > max {
            max = abs;
        }
    }
    max
}

/// Root-mean-square amplitude accumulated in `f64` for precision on long
/// buffers.
///
/// Returns `0.0` for an empty slice.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let x = f64::from(s);
            x * x
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Convert a linear amplitude ratio to decibels (`20 * log10(linear)`).
///
/// Returns `-inf` for non-positive values (`<= 0.0`) and `NaN` for `NaN`.
#[must_use]
pub fn linear_to_db(linear: f64) -> f64 {
    if linear.is_nan() {
        return f64::NAN;
    }
    if linear <= 0.0 {
        return f64::NEG_INFINITY;
    }
    20.0 * linear.log10()
}

/// Peak sample level in dBFS (`20 * log10(peak(samples))`).
#[must_use]
pub fn peak_db(samples: &[f32]) -> f64 {
    linear_to_db(f64::from(peak(samples)))
}

/// RMS sample level in dBFS (`20 * log10(rms(samples))`).
#[must_use]
pub fn rms_db(samples: &[f32]) -> f64 {
    linear_to_db(f64::from(rms(samples)))
}

/// Maximum sample-wise absolute difference between two equal-length buffers.
///
/// # Panics
///
/// Panics if `a.len() != b.len()`.
#[must_use]
pub fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(
        a.len(),
        b.len(),
        "buffer length mismatch: {} vs {}",
        a.len(),
        b.len()
    );
    let mut max = 0.0_f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let d = (x - y).abs();
        if d.is_nan() {
            return f32::NAN;
        }
        if d > max {
            max = d;
        }
    }
    max
}

/// RMS level of the null difference (`reference - candidate`) in dBFS.
///
/// Returns `-inf` when both buffers are identical (or empty).
///
/// # Panics
///
/// Panics if `reference.len() != candidate.len()`.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn null_rms_db(reference: &[f32], candidate: &[f32]) -> f64 {
    assert_eq!(
        reference.len(),
        candidate.len(),
        "buffer length mismatch: {} vs {}",
        reference.len(),
        candidate.len()
    );
    if reference.is_empty() {
        return f64::NEG_INFINITY;
    }
    let err_sq: f64 = reference
        .iter()
        .zip(candidate.iter())
        .map(|(&r, &c)| {
            let d = f64::from(r) - f64::from(c);
            d * d
        })
        .sum();
    linear_to_db((err_sq / reference.len() as f64).sqrt())
}

/// Signal-to-noise ratio in dB comparing `candidate` against `reference`:
/// `20 * log10(rms(reference) / rms(reference - candidate))`.
///
/// Returns `+inf` when `candidate == reference` and `rms(reference) > 0`, and
/// `-inf` when `rms(reference) == 0` with non-zero error.
///
/// # Panics
///
/// Panics if `reference.len() != candidate.len()`.
#[must_use]
pub fn snr_db(reference: &[f32], candidate: &[f32]) -> f64 {
    assert_eq!(
        reference.len(),
        candidate.len(),
        "buffer length mismatch: {} vs {}",
        reference.len(),
        candidate.len()
    );
    let mut sig_sq = 0.0_f64;
    let mut err_sq = 0.0_f64;
    for (&r, &c) in reference.iter().zip(candidate.iter()) {
        let rf = f64::from(r);
        let d = rf - f64::from(c);
        sig_sq += rf * rf;
        err_sq += d * d;
    }
    if sig_sq.is_nan() || err_sq.is_nan() {
        return f64::NAN;
    }
    if err_sq == 0.0 {
        return if sig_sq > 0.0 {
            f64::INFINITY
        } else {
            f64::NAN
        };
    }
    if sig_sq == 0.0 {
        return f64::NEG_INFINITY;
    }
    10.0 * (sig_sq / err_sq).log10()
}

/// Assert every sample in `samples` is finite (neither `NaN` nor `±inf`).
///
/// # Panics
///
/// Panics on the first non-finite sample, reporting its index and value.
pub fn assert_finite(samples: &[f32]) {
    if let Some((idx, &val)) = samples.iter().enumerate().find(|(_, s)| !s.is_finite()) {
        panic!("non-finite sample at index {idx}: {val}");
    }
}

/// Assert every sample in `samples` is finite and non-subnormal (no denormals).
///
/// # Panics
///
/// Panics on the first non-finite or subnormal sample, reporting its index and
/// value.
pub fn assert_no_denormals(samples: &[f32]) {
    if let Some((idx, &val)) = samples
        .iter()
        .enumerate()
        .find(|(_, s)| !s.is_finite() || s.is_subnormal())
    {
        panic!(
            "denormal or non-finite sample at index {idx}: {val} (bits: {:#010x})",
            val.to_bits()
        );
    }
}

/// Assert `candidate` nulls against `reference` at or below `max_null_db`
/// (e.g. `-100.0` dBFS).
///
/// # Panics
///
/// Panics if lengths differ, any sample is non-finite, or
/// `null_rms_db(reference, candidate) > max_null_db`.
pub fn assert_null_below_db(reference: &[f32], candidate: &[f32], max_null_db: f64) {
    assert_finite(reference);
    assert_finite(candidate);
    let null_db = null_rms_db(reference, candidate);
    assert!(
        null_db <= max_null_db,
        "null RMS {null_db:.2} dBFS exceeded threshold {max_null_db:.2} dBFS (max_abs_diff = {})",
        max_abs_diff(reference, candidate)
    );
}

/// Assert `snr_db(reference, candidate)` is at least `min_snr_db`.
///
/// # Panics
///
/// Panics if lengths differ, any sample is non-finite, or
/// `snr_db(reference, candidate) < min_snr_db`.
pub fn assert_snr_above_db(reference: &[f32], candidate: &[f32], min_snr_db: f64) {
    assert_finite(reference);
    assert_finite(candidate);
    let snr = snr_db(reference, candidate);
    assert!(
        snr >= min_snr_db,
        "SNR {snr:.2} dB below threshold {min_snr_db:.2} dB (max_abs_diff = {})",
        max_abs_diff(reference, candidate)
    );
}

/// Sample-level divergence threshold used by [`null_report`] to populate
/// [`NullReport::first_bad_frame`].
const FIRST_BAD_FRAME_TOLERANCE: f64 = 1e-5;

/// Diagnostic null comparison between a reference signal and a candidate signal.
///
/// Pass/fail gates should always inspect [`Self::raw_db`]; [`Self::lag`],
/// [`Self::gain_db`], [`Self::aligned_db`], and [`Self::first_bad_frame`] are
/// diagnostic aids that explain *why* a null failed (pure delay, pure gain
/// offset, or structural divergence) without masking latency or gain bugs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NullReport {
    /// Integer sample shift in `-max_lag..=max_lag` maximizing positive
    /// correlation between `reference` and `candidate`, where `reference[i]`
    /// is paired with `candidate[i + lag]` (so `lag > 0` means `candidate` is
    /// delayed relative to `reference`, and `lag < 0` means `candidate` leads).
    pub lag: isize,
    /// Optimal positive scalar gain in dB applied to `candidate` at [`Self::lag`]
    /// to best match `reference`. Always finite (`0.0` when degenerate, silent,
    /// non-finite, or when no lag in `-max_lag..=max_lag` has positive
    /// correlation).
    pub gain_db: f64,
    /// Raw unaligned null RMS level in dBFS, matching [`null_rms_db`] semantics
    /// (zero-padding the shorter slice if lengths differ).
    pub raw_db: f64,
    /// Null RMS level in dBFS on the overlapping region after shifting by
    /// [`Self::lag`] and scaling `candidate` by [`Self::gain_db`].
    pub aligned_db: f64,
    /// First sample index where `reference` and `candidate` diverge by more
    /// than `1e-5`, contain a non-finite sample, or end early due to a length
    /// mismatch.
    pub first_bad_frame: Option<usize>,
}

impl std::fmt::Display for NullReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NullReport {{ raw_db: {:.2}, aligned_db: {:.2}, lag: {}, gain_db: {:.2}, first_bad_frame: {:?} }}",
            self.raw_db, self.aligned_db, self.lag, self.gain_db, self.first_bad_frame
        )
    }
}

fn find_first_bad_frame(reference: &[f32], candidate: &[f32]) -> Option<usize> {
    let common = reference.len().min(candidate.len());
    for i in 0..common {
        let r = reference[i];
        let c = candidate[i];
        if !r.is_finite()
            || !c.is_finite()
            || (f64::from(r) - f64::from(c)).abs() > FIRST_BAD_FRAME_TOLERANCE
        {
            return Some(i);
        }
    }
    if reference.len() == candidate.len() {
        None
    } else {
        Some(common)
    }
}

#[allow(clippy::cast_precision_loss)]
fn raw_null_db_len_tolerant(reference: &[f32], candidate: &[f32]) -> f64 {
    let max_len = reference.len().max(candidate.len());
    if max_len == 0 {
        return f64::NEG_INFINITY;
    }
    let common = reference.len().min(candidate.len());
    let mut err_sq = 0.0_f64;
    for i in 0..common {
        let d = f64::from(reference[i]) - f64::from(candidate[i]);
        err_sq += d * d;
    }
    for &r in &reference[common..] {
        let x = f64::from(r);
        err_sq += x * x;
    }
    for &c in &candidate[common..] {
        let x = f64::from(c);
        err_sq += x * x;
    }
    linear_to_db((err_sq / max_len as f64).sqrt())
}

#[derive(Clone, Copy)]
struct LagEval {
    lag: isize,
    corr: f64,
    gain: f64,
    gain_db: f64,
}

fn overlap_slices<'a>(
    reference: &'a [f32],
    candidate: &'a [f32],
    lag: isize,
) -> (&'a [f32], &'a [f32]) {
    let shift = lag.unsigned_abs();
    if lag >= 0 {
        let c_tail = &candidate[shift..];
        let n = reference.len().min(c_tail.len());
        (&reference[..n], &c_tail[..n])
    } else {
        let r_tail = &reference[shift..];
        let n = r_tail.len().min(candidate.len());
        (&r_tail[..n], &candidate[..n])
    }
}

fn eval_lag_stats(r_slice: &[f32], c_slice: &[f32], lag: isize) -> LagEval {
    let mut ref_sq = 0.0_f64;
    let mut cand_sq = 0.0_f64;
    let mut dot = 0.0_f64;
    for (&r, &c) in r_slice.iter().zip(c_slice.iter()) {
        let rf = f64::from(r);
        let cf = f64::from(c);
        ref_sq += rf * rf;
        cand_sq += cf * cf;
        dot += rf * cf;
    }
    let denom = (ref_sq * cand_sq).sqrt();
    let corr = if dot > 0.0 && denom > 0.0 && denom.is_finite() {
        (dot / denom).min(1.0)
    } else {
        0.0
    };
    let (gain, gain_db) = if dot > 0.0 && cand_sq > 0.0 && ref_sq > 0.0 {
        let g = dot / cand_sq;
        let db = 20.0 * g.log10();
        if g.is_finite() && db.is_finite() {
            (g, if db == 0.0 { 0.0 } else { db })
        } else {
            (1.0, 0.0)
        }
    } else {
        (1.0, 0.0)
    };
    LagEval {
        lag,
        corr,
        gain,
        gain_db,
    }
}

#[allow(clippy::cast_precision_loss)]
fn exact_aligned_mse(r_slice: &[f32], c_slice: &[f32], gain: f64) -> f64 {
    if r_slice.is_empty() {
        return 0.0;
    }
    let err_sq: f64 = r_slice
        .iter()
        .zip(c_slice.iter())
        .map(|(&r, &c)| {
            let d = f64::from(r) - gain * f64::from(c);
            d * d
        })
        .sum();
    err_sq / r_slice.len() as f64
}

/// Compute a diagnostic [`NullReport`] comparing `candidate` against
/// `reference` across integer sample lags in `-max_lag..=max_lag`.
///
/// Never panics on empty, silent, mismatched-length, or non-finite buffers.
/// When `reference` and `candidate` have equal lengths, [`NullReport::raw_db`]
/// matches [`null_rms_db`]. [`NullReport::first_bad_frame`] reports the first
/// sample index where `|reference[i] - candidate[i]| > 1e-5`, either sample is
/// non-finite, or the shorter buffer ends.
#[must_use]
pub fn null_report(reference: &[f32], candidate: &[f32], max_lag: usize) -> NullReport {
    let first_bad_frame = find_first_bad_frame(reference, candidate);
    let raw_db = raw_null_db_len_tolerant(reference, candidate);

    if reference.is_empty()
        || candidate.is_empty()
        || reference.iter().any(|s| !s.is_finite())
        || candidate.iter().any(|s| !s.is_finite())
    {
        return NullReport {
            lag: 0,
            gain_db: 0.0,
            raw_db,
            aligned_db: raw_db,
            first_bad_frame,
        };
    }

    let ref_total_sq: f64 = reference
        .iter()
        .map(|&s| {
            let x = f64::from(s);
            x * x
        })
        .sum();
    let cand_total_sq: f64 = candidate
        .iter()
        .map(|&s| {
            let x = f64::from(s);
            x * x
        })
        .sum();
    if ref_total_sq == 0.0
        || cand_total_sq == 0.0
        || !ref_total_sq.is_finite()
        || !cand_total_sq.is_finite()
    {
        return NullReport {
            lag: 0,
            gain_db: 0.0,
            raw_db,
            aligned_db: raw_db,
            first_bad_frame,
        };
    }

    let (r0, c0) = overlap_slices(reference, candidate, 0);
    let mut best = eval_lag_stats(r0, c0, 0);
    let mut best_mse = exact_aligned_mse(r0, c0, best.gain);

    if best_mse == 0.0 {
        return NullReport {
            lag: 0,
            gain_db: best.gain_db,
            raw_db,
            aligned_db: f64::NEG_INFINITY,
            first_bad_frame,
        };
    }

    let min_len = reference.len().min(candidate.len());
    // Require at least 2 overlapping samples when the buffer has >= 3 samples
    // so a single-sample edge overlap cannot overfit the scalar gain parameter.
    let min_overlap = if min_len >= 3 { 2 } else { 1 };
    let max_isize = usize::try_from(isize::MAX).unwrap_or(usize::MAX);
    let pos_max = candidate
        .len()
        .saturating_sub(min_overlap)
        .min(max_lag)
        .min(max_isize);
    let neg_max = reference
        .len()
        .saturating_sub(min_overlap)
        .min(max_lag)
        .min(max_isize);
    let search_limit = pos_max.max(neg_max);

    let mut consider = |lag: isize| -> bool {
        let (rs, cs) = overlap_slices(reference, candidate, lag);
        let eval = eval_lag_stats(rs, cs, lag);
        if eval.corr <= 0.0 {
            return false;
        }
        let clearly_better = eval.corr > best.corr + 1e-12;
        let tied = (eval.corr - best.corr).abs() <= 1e-12;
        if clearly_better || tied {
            let mse = exact_aligned_mse(rs, cs, eval.gain);
            if clearly_better || mse < best_mse {
                best = eval;
                best_mse = mse;
                if best_mse == 0.0 {
                    return true;
                }
            }
        }
        false
    };

    for d in 1..=search_limit {
        let Ok(d_isize) = isize::try_from(d) else {
            break;
        };
        if d <= pos_max && consider(d_isize) {
            break;
        }
        if d <= neg_max && consider(-d_isize) {
            break;
        }
    }

    NullReport {
        lag: best.lag,
        gain_db: best.gain_db,
        raw_db,
        aligned_db: linear_to_db(best_mse.sqrt()),
        first_bad_frame,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_excitation(len: usize) -> Vec<f32> {
        let mut state = 0x1234_5678_9ABC_DEF0_u64;
        (0..len)
            .map(|i| {
                // Deterministic xorshift64* broadband component + impulse + tone.
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                let bits = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
                #[allow(clippy::cast_precision_loss)]
                let noise = ((bits >> 40) as f32 / ((1_u32 << 24) as f32)) * 2.0 - 1.0;
                #[allow(clippy::cast_precision_loss)]
                let tone = (i as f32 * 0.073).sin() * 0.35;
                let impulse = if i == 32 { 0.5 } else { 0.0 };
                (tone + noise * 0.15 + impulse).clamp(-1.0, 1.0)
            })
            .collect()
    }

    #[test]
    fn peak_and_rms_basic_identities() {
        assert_eq!(peak(&[]), 0.0);
        assert_eq!(rms(&[]), 0.0);
        assert!(peak(&[0.5, f32::NAN, 1.0]).is_nan());

        let dc = [0.5_f32; 64];
        assert!((peak(&dc) - 0.5).abs() < 1e-6);
        assert!((rms(&dc) - 0.5).abs() < 1e-6);
        assert!((peak_db(&dc) - (-6.020_599_9)).abs() < 1e-4);
        assert!((rms_db(&dc) - (-6.020_599_9)).abs() < 1e-4);
    }

    #[test]
    fn null_and_snr_metrics() {
        let reference: Vec<f32> = (0_u16..1024).map(|i| (f32::from(i) * 0.1).sin()).collect();
        assert_eq!(null_rms_db(&reference, &reference), f64::NEG_INFINITY);
        assert_eq!(snr_db(&reference, &reference), f64::INFINITY);
        assert_null_below_db(&reference, &reference, -120.0);
        assert_snr_above_db(&reference, &reference, 120.0);

        let noisy: Vec<f32> = reference.iter().map(|&s| s + 1e-3).collect();
        let null_db = null_rms_db(&reference, &noisy);
        assert!((null_db - (-60.0)).abs() < 0.05, "got {null_db}");
        assert_null_below_db(&reference, &noisy, -59.0);
        assert_snr_above_db(&reference, &noisy, 55.0);
    }

    #[test]
    fn null_report_identical_signal() {
        let sig = test_excitation(1024);
        let rep = null_report(&sig, &sig, 64);
        assert_eq!(rep.lag, 0);
        assert_eq!(rep.gain_db, 0.0);
        assert_eq!(rep.raw_db, f64::NEG_INFINITY);
        assert_eq!(rep.aligned_db, f64::NEG_INFINITY);
        assert_eq!(rep.first_bad_frame, None);
    }

    #[test]
    fn null_report_positive_and_negative_integer_delay() {
        let sig = test_excitation(1024);

        // Positive lag: candidate is delayed by +7 samples relative to reference.
        let mut delayed = vec![0.0_f32; sig.len()];
        delayed[7..].copy_from_slice(&sig[..sig.len() - 7]);
        let pos = null_report(&sig, &delayed, 32);
        assert_eq!(pos.lag, 7, "report: {pos}");
        assert!(pos.gain_db.abs() < 1e-6, "report: {pos}");
        assert!(
            (pos.raw_db - null_rms_db(&sig, &delayed)).abs() < 1e-12,
            "raw_db must match null_rms_db: {pos}"
        );
        assert!(
            pos.raw_db > -20.0,
            "raw_db must reflect unaligned error: {pos}"
        );
        assert_eq!(pos.aligned_db, f64::NEG_INFINITY, "report: {pos}");
        assert!(pos.first_bad_frame.is_some());

        // Negative lag: candidate leads reference by 5 samples.
        let mut early = vec![0.0_f32; sig.len()];
        early[..sig.len() - 5].copy_from_slice(&sig[5..]);
        let neg = null_report(&sig, &early, 32);
        assert_eq!(neg.lag, -5, "report: {neg}");
        assert!(neg.gain_db.abs() < 1e-6, "report: {neg}");
        assert!(neg.raw_db > -20.0, "report: {neg}");
        assert_eq!(neg.aligned_db, f64::NEG_INFINITY, "report: {neg}");
    }

    #[test]
    fn null_report_pure_scalar_gain_mismatch() {
        let sig = test_excitation(1024);

        // Candidate is half amplitude (-6.0206 dB) -> optimal gain to match reference is +6.0206 dB.
        let quieter: Vec<f32> = sig.iter().map(|&s| s * 0.5).collect();
        let rep = null_report(&sig, &quieter, 32);
        assert_eq!(rep.lag, 0, "report: {rep}");
        assert!((rep.gain_db - 6.020_599_9).abs() < 1e-3, "report: {rep}");
        assert!(rep.raw_db > -25.0, "report: {rep}");
        assert!(rep.aligned_db < -130.0, "report: {rep}");

        // Candidate is double amplitude (+6.0206 dB) -> optimal gain is -6.0206 dB.
        let louder: Vec<f32> = sig.iter().map(|&s| s * 2.0).collect();
        let rep2 = null_report(&sig, &louder, 32);
        assert_eq!(rep2.lag, 0, "report: {rep2}");
        assert!(
            (rep2.gain_db - (-6.020_599_9)).abs() < 1e-3,
            "report: {rep2}"
        );
        assert!(rep2.aligned_db < -130.0, "report: {rep2}");
    }

    #[test]
    fn null_report_delay_and_gain_combined() {
        let sig = test_excitation(1024);
        let mut shifted_scaled = vec![0.0_f32; sig.len()];
        for i in 11..sig.len() {
            shifted_scaled[i] = sig[i - 11] * 0.25;
        }
        let rep = null_report(&sig, &shifted_scaled, 32);
        assert_eq!(rep.lag, 11, "report: {rep}");
        assert!((rep.gain_db - 12.041_199_8).abs() < 1e-3, "report: {rep}");
        assert!(rep.raw_db > -20.0, "report: {rep}");
        assert!(rep.aligned_db < -130.0, "report: {rep}");
    }

    #[test]
    fn null_report_first_bad_frame_and_edge_cases() {
        // Exact divergence index.
        let reference = vec![0.25_f32; 64];
        let mut candidate = reference.clone();
        candidate[42] += 1e-3;
        let rep = null_report(&reference, &candidate, 16);
        assert_eq!(rep.first_bad_frame, Some(42));

        // Length mismatch after matching prefix.
        let short = &reference[..10];
        let rep_len = null_report(&reference, short, 16);
        assert_eq!(rep_len.first_bad_frame, Some(10));
        assert!(rep_len.gain_db.is_finite());

        // Empty & silent buffers.
        let empty = null_report(&[], &[], 16);
        assert_eq!(empty.lag, 0);
        assert_eq!(empty.gain_db, 0.0);
        assert_eq!(empty.raw_db, f64::NEG_INFINITY);
        assert_eq!(empty.aligned_db, f64::NEG_INFINITY);
        assert_eq!(empty.first_bad_frame, None);

        let one_empty = null_report(&reference, &[], 16);
        assert_eq!(one_empty.lag, 0);
        assert_eq!(one_empty.gain_db, 0.0);
        assert_eq!(one_empty.first_bad_frame, Some(0));

        let zeros = vec![0.0_f32; 64];
        let silent = null_report(&zeros, &zeros, 16);
        assert_eq!(silent.lag, 0);
        assert_eq!(silent.gain_db, 0.0);
        assert_eq!(silent.raw_db, f64::NEG_INFINITY);
        assert_eq!(silent.aligned_db, f64::NEG_INFINITY);
        assert_eq!(silent.first_bad_frame, None);

        // One silent, one non-silent must not cheat by shifting off-edge.
        let mut pulse = vec![0.0_f32; 64];
        pulse[0] = 1.0;
        let vs_silent = null_report(&pulse, &zeros, 32);
        assert_eq!(vs_silent.lag, 0);
        assert_eq!(vs_silent.gain_db, 0.0);
        assert!(vs_silent.aligned_db.is_finite());
        assert_eq!(vs_silent.first_bad_frame, Some(0));

        // Non-finite samples: zero panics, finite gain_db, bad frame reported.
        let mut with_nan = reference.clone();
        with_nan[17] = f32::NAN;
        let rep_nan = null_report(&reference, &with_nan, 16);
        assert_eq!(rep_nan.lag, 0);
        assert_eq!(rep_nan.gain_db, 0.0);
        assert!(rep_nan.raw_db.is_nan());
        assert!(rep_nan.aligned_db.is_nan());
        assert_eq!(rep_nan.first_bad_frame, Some(17));

        let mut with_inf = reference.clone();
        with_inf[5] = f32::INFINITY;
        let rep_inf = null_report(&reference, &with_inf, 16);
        assert_eq!(rep_inf.lag, 0);
        assert_eq!(rep_inf.gain_db, 0.0);
        assert_eq!(rep_inf.first_bad_frame, Some(5));

        // Huge max_lag & zero max_lag never panic.
        let huge = null_report(&reference, &reference, usize::MAX);
        assert_eq!(huge.lag, 0);
        assert_eq!(huge.aligned_db, f64::NEG_INFINITY);
        let zero_lag = null_report(&reference, &candidate, 0);
        assert_eq!(zero_lag.lag, 0);

        // Strictly non-positive correlation across all lags yields lag=0, gain_db=0.0.
        let neg_dc = vec![-0.25_f32; 64];
        let rep_neg_dc = null_report(&reference, &neg_dc, 16);
        assert_eq!(rep_neg_dc.lag, 0);
        assert_eq!(rep_neg_dc.gain_db, 0.0);
        assert!(rep_neg_dc.raw_db > -10.0);

        // Polarity-inverted broadband/tone: at lag=0 gain_db is 0.0, and across
        // nonzero lags gain_db stays finite while raw_db exposes the inversion.
        let sig = test_excitation(256);
        let inverted: Vec<f32> = sig.iter().map(|&s| -s).collect();
        let inverted_zero_lag = null_report(&sig, &inverted, 0);
        assert_eq!(inverted_zero_lag.lag, 0);
        assert_eq!(inverted_zero_lag.gain_db, 0.0);
        assert!(inverted_zero_lag.raw_db > -10.0);

        let inverted_report = null_report(&sig, &inverted, 16);
        assert!(inverted_report.gain_db.is_finite());
        assert!(inverted_report.raw_db > -10.0);
    }

    #[test]
    #[should_panic(expected = "denormal")]
    fn detects_subnormal_samples() {
        let sub = f32::from_bits(1);
        assert!(sub.is_subnormal());
        assert_no_denormals(&[0.0, 0.25, sub]);
    }

    #[test]
    #[should_panic(expected = "non-finite")]
    fn detects_nan_samples() {
        assert_finite(&[0.0, f32::NAN]);
    }
}
