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

#[cfg(test)]
mod tests {
    use super::*;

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
