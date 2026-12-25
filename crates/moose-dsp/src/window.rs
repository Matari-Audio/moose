//! Analysis windows. These allocate: build them when the plan is made.

use core::f32::consts::TAU;

/// Sample-grid alignment for cosine-sum analysis windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSymmetry {
    /// Periodic DFT-even (`2π·i / n`), whose hop-`n/2` copies sum to unity.
    Periodic,
    /// Endpoint-symmetric (`2π·i / (n - 1)`), zero at both ends.
    Symmetric,
    /// Half-sample centered (`2π·(i + 0.5) / n`), symmetric without zero endpoints.
    Centered,
}

/// The periodic Hann window, `0.5 - 0.5·cos(2πi/n)`: the STFT window whose
/// hop-`n/2` copies sum to one.
#[must_use]
pub fn hann(n: usize) -> Vec<f32> {
    let nf = n as f32;
    (0..n)
        .map(|i| 0.5 - 0.5 * (TAU * i as f32 / nf).cos())
        .collect()
}

/// The symmetric Hann window, `0.5 - 0.5·cos(2πi/(n-1))`: zero at both ends.
/// A window of one sample is `[1]`.
#[must_use]
pub fn hann_symmetric(n: usize) -> Vec<f32> {
    if n <= 1 {
        return vec![1.0; n];
    }
    let denom = (n - 1) as f32;
    (0..n)
        .map(|i| 0.5 - 0.5 * (TAU * i as f32 / denom).cos())
        .collect()
}

/// The periodic 4-term Blackman-Harris window. Its side lobes are 92 dB down.
#[must_use]
pub fn blackman_harris(n: usize) -> Vec<f32> {
    let step = TAU / n as f32;
    (0..n)
        .map(|i| {
            let at = i as f32;
            0.358_72 - 0.488_32 * (at * step).cos() + 0.141_28 * (at * 2.0 * step).cos()
                - 0.011_68 * (at * 3.0 * step).cos()
        })
        .collect()
}

/// Double-precision Hann window with the requested [`WindowSymmetry`].
#[must_use]
pub fn hann_f64(n: usize, symmetry: WindowSymmetry) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    if matches!(symmetry, WindowSymmetry::Symmetric) && n == 1 {
        return vec![1.0];
    }
    let nf = n as f64;
    let denom = (n - 1) as f64;
    (0..n)
        .map(|i| {
            let phase = match symmetry {
                WindowSymmetry::Periodic => core::f64::consts::TAU * i as f64 / nf,
                WindowSymmetry::Symmetric => core::f64::consts::TAU * i as f64 / denom,
                WindowSymmetry::Centered => core::f64::consts::TAU * (i as f64 + 0.5) / nf,
            };
            0.5 - 0.5 * phase.cos()
        })
        .collect()
}

/// Double-precision 4-term exact Blackman-Harris window (-92 dB peak sidelobes)
/// with the requested [`WindowSymmetry`].
#[must_use]
pub fn blackman_harris_f64(n: usize, symmetry: WindowSymmetry) -> Vec<f64> {
    const A0: f64 = 0.358_75;
    const A1: f64 = 0.488_29;
    const A2: f64 = 0.141_28;
    const A3: f64 = 0.011_68;
    if n == 0 {
        return Vec::new();
    }
    if matches!(symmetry, WindowSymmetry::Symmetric) && n == 1 {
        return vec![1.0];
    }
    let nf = n as f64;
    let denom = (n - 1) as f64;
    (0..n)
        .map(|i| {
            let t = match symmetry {
                WindowSymmetry::Periodic => core::f64::consts::TAU * i as f64 / nf,
                WindowSymmetry::Symmetric => core::f64::consts::TAU * i as f64 / denom,
                WindowSymmetry::Centered => core::f64::consts::TAU * (i as f64 + 0.5) / nf,
            };
            A0 - A1 * t.cos() + A2 * (2.0 * t).cos() - A3 * (3.0 * t).cos()
        })
        .collect()
}

/// The modified Bessel function of the first kind and order zero, `I0(x)`: what a Kaiser window
/// is made of. Exact to the last bits up to an `x` of about 30.
#[inline]
#[must_use]
pub fn bessel_i0(x: f64) -> f64 {
    let half = 0.5 * x;
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..=64 {
        let ratio = half / f64::from(k);
        term *= ratio * ratio;
        sum += term;
        if term <= sum * 1.0e-16 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periodic_hann_overlap_adds_to_one_at_half_hop() {
        let w = hann(64);
        assert!(w[0].abs() < 1e-7);
        assert!((w[32] - 1.0).abs() < 1e-6);
        for i in 0..32 {
            assert!((w[i] + w[i + 32] - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn symmetric_hann_is_zero_at_both_ends() {
        let w = hann_symmetric(9);
        assert!(w[0].abs() < 1e-7 && w[8].abs() < 1e-7);
        assert!((w[4] - 1.0).abs() < 1e-6);
        assert_eq!(hann_symmetric(1), [1.0]);
        assert!(hann(0).is_empty() && hann_symmetric(0).is_empty());
    }

    #[test]
    fn centered_f64_windows_are_symmetric_and_positive() {
        let h = hann_f64(64, WindowSymmetry::Centered);
        let bh = blackman_harris_f64(64, WindowSymmetry::Centered);
        for i in 0..32 {
            assert!((h[i] - h[63 - i]).abs() < 1e-15);
            assert!((bh[i] - bh[63 - i]).abs() < 1e-15);
            assert!(h[i] > 0.0 && bh[i] > 0.0);
        }
    }
}
