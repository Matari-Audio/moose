//! One-pole DC blocking high-pass filter:
//! `y[n] = x[n] - x[n - 1] + R · y[n - 1]`.

use crate::Float;

/// First-order DC blocker with pole `R` in `[0, 1)`.
///
/// The transfer function is `H(z) = (1 - z⁻¹) / (1 - R·z⁻¹)`, which places a
/// zero at DC (`z = 1`) and a pole at `z = R`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DcBlocker<T> {
    pole: T,
    x1: T,
    y1: T,
}

impl<T: Float> Default for DcBlocker<T> {
    /// Pole `0.995` (~38 Hz at 48 kHz), at rest.
    fn default() -> Self {
        Self {
            pole: T::from_f64(0.995),
            x1: T::ZERO,
            y1: T::ZERO,
        }
    }
}

impl<T: Float> DcBlocker<T> {
    /// Creates a DC blocker with an explicit pole `r` (clamped by caller to `[0, 1)`).
    #[must_use]
    pub const fn with_pole(pole: T) -> Self {
        Self {
            pole,
            x1: T::ZERO,
            y1: T::ZERO,
        }
    }

    /// Creates a DC blocker for corner frequency `cutoff_hz` at `sample_rate` Hz
    /// (`pole = exp(-2π · cutoff_hz / sample_rate)`).
    #[must_use]
    pub fn from_cutoff(cutoff_hz: T, sample_rate: T) -> Self {
        let pole = (-T::TWO * T::PI * cutoff_hz / sample_rate)
            .exp()
            .clamp(T::ZERO, T::from_f64(0.999_99));
        Self::with_pole(pole)
    }

    /// Returns the pole `R`.
    #[inline]
    #[must_use]
    pub const fn pole(&self) -> T {
        self.pole
    }

    /// Updates the pole while preserving filter state.
    #[inline]
    pub fn set_pole(&mut self, pole: T) {
        self.pole = pole;
    }

    /// Updates the pole from `cutoff_hz` and `sample_rate` while preserving state.
    #[inline]
    pub fn set_cutoff(&mut self, cutoff_hz: T, sample_rate: T) {
        self.pole = (-T::TWO * T::PI * cutoff_hz / sample_rate)
            .exp()
            .clamp(T::ZERO, T::from_f64(0.999_99));
    }

    /// Filters one sample: `y = pole * y1 + (x - x1)`.
    #[inline]
    pub fn process(&mut self, x: T) -> T {
        let y = self.pole.mul_add(self.y1, x - self.x1);
        self.x1 = x;
        self.y1 = y;
        y
    }

    /// Filters a slice in place.
    #[inline]
    pub fn process_block(&mut self, buf: &mut [T]) {
        for sample in buf {
            *sample = self.process(*sample);
        }
    }

    /// Zeroes state words that have decayed below `floor`.
    #[inline]
    pub fn flush(&mut self, floor: T) {
        crate::flush(&mut self.x1, floor);
        crate::flush(&mut self.y1, floor);
    }

    /// Resets filter memory to zero while keeping the configured pole.
    #[inline]
    pub fn reset(&mut self) {
        self.x1 = T::ZERO;
        self.y1 = T::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_constant_dc_and_passes_high_frequency() {
        let mut dc = DcBlocker::<f64>::from_cutoff(20.0, 48_000.0);
        let mut last = 1.0;
        for _ in 0..48_000 {
            last = dc.process(1.0);
        }
        assert!(last.abs() < 1e-6, "DC residual too large: {last}");

        dc.reset();
        let mut peak = 0.0_f64;
        for i in 0_u32..4_800 {
            let x = (core::f64::consts::TAU * 1_000.0 * f64::from(i) / 48_000.0).sin();
            let y = dc.process(x);
            if i >= 2_400 {
                peak = peak.max(y.abs());
            }
        }
        assert!((peak - 1.0).abs() < 2e-3, "1 kHz gain drifted: {peak}");
    }

    #[test]
    fn matches_manual_mul_add_bit_for_bit() {
        let mut dc = DcBlocker::<f32>::with_pole(0.995);
        let (mut rx, mut ry) = (0.0_f32, 0.0_f32);
        for i in 0..512 {
            let x = (i as f32 * 0.17).sin() + 0.35;
            let want = 0.995_f32.mul_add(ry, x - rx);
            rx = x;
            ry = want;
            let got = dc.process(x);
            assert_eq!(got.to_bits(), want.to_bits(), "sample {i}");
        }
    }
}
