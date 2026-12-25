//! Analysis windows. These allocate: build them when the plan is made.

use core::f32::consts::TAU;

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
}
