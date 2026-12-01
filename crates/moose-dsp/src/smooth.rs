//! The one-pole smoother.

use crate::Float;

/// A value gliding toward its target: `y += (x - y)·c` per sample, `c` from
/// [`crate::time::coeff`]. The coefficient is passed per step so one
/// smoother can follow a time constant the caller changes on the fly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OnePole<T> {
    pub value: T,
}

impl<T: Float> OnePole<T> {
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self { value }
    }

    /// Steps once toward `target` and returns the new value.
    #[inline]
    pub fn step(&mut self, target: T, coeff: T) -> T {
        self.value += (target - self.value) * coeff;
        self.value
    }
}

/// `LANES` independent [`OnePole`]s stored lane by lane. Each lane
/// computes exactly what [`OnePole::step`] does, bit for bit, on every tier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnePoleBank<T, const LANES: usize> {
    pub value: [T; LANES],
}

impl<T: Float, const LANES: usize> Default for OnePoleBank<T, LANES> {
    fn default() -> Self {
        Self::new([T::ZERO; LANES])
    }
}

impl<T: Float, const LANES: usize> OnePoleBank<T, LANES> {
    #[must_use]
    pub const fn new(value: [T; LANES]) -> Self {
        Self { value }
    }

    /// Steps every lane once toward its target.
    #[inline(always)]
    pub fn step(&mut self, target: [T; LANES], coeff: [T; LANES]) -> [T; LANES] {
        for l in 0..LANES {
            self.value[l] += (target[l] - self.value[l]) * coeff[l];
        }
        self.value
    }

    /// Replaces each sample of `channels[lane]`, read as a target, with
    /// `lane`'s smoothed value, over the shortest channel.
    pub fn process_block_planar(&mut self, channels: &mut [&mut [T]; LANES], coeff: [T; LANES]) {
        moose_simd::vectorize(Planar(self, channels, coeff));
    }
}

struct Planar<'a, 'c, T, const LANES: usize>(
    &'a mut OnePoleBank<T, LANES>,
    &'a mut [&'c mut [T]; LANES],
    [T; LANES],
);

impl<T: Float, const LANES: usize> moose_simd::Vectorize for Planar<'_, '_, T, LANES> {
    type Output = ();
    #[inline(always)]
    fn run(self) {
        let Self(bank, channels, coeff) = self;
        for i in 0..crate::frames(&channels[..]) {
            let y = bank.step(core::array::from_fn(|l| channels[l][i]), coeff);
            for l in 0..LANES {
                channels[l][i] = y[l];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{LENGTHS, noise};
    use crate::time::coeff_secs;
    use moose_simd::{Tier, with_tier};

    #[test]
    fn bank_matches_scalar_smoothers_bit_for_bit() {
        let coeff = [0.001_f32, 0.01, 0.1, 0.9];
        for tier in Tier::available() {
            with_tier(tier, || {
                for n in LENGTHS {
                    let mut chans: [Vec<f32>; 4] = core::array::from_fn(|l| noise(n, l as u64));
                    let want: Vec<Vec<u32>> = chans
                        .iter()
                        .zip(coeff)
                        .map(|(c, k)| {
                            let mut s = OnePole::new(0.25);
                            c.iter().map(|&x| s.step(x, k).to_bits()).collect()
                        })
                        .collect();
                    let mut bank = OnePoleBank::new([0.25; 4]);
                    let [a, b, c, d] = &mut chans;
                    bank.process_block_planar(&mut [a, b, c, d], coeff);
                    let got: Vec<Vec<u32>> = chans
                        .iter()
                        .map(|c| c.iter().map(|v| v.to_bits()).collect())
                        .collect();
                    assert_eq!(got, want, "{tier:?} n={n}");
                }
            });
        }
    }

    #[test]
    fn converges_on_the_target_and_never_overshoots() {
        let c = coeff_secs(0.005_f32, 48_000.0);
        let mut s = OnePole::new(0.0_f32);
        let mut last = 0.0;
        for _ in 0..48_000 / 10 {
            let y = s.step(1.0, c);
            assert!(y >= last && y <= 1.0);
            last = y;
        }
        // In f32 the step stalls once `(1 - y)·c` is under half an ulp of 1:
        // a one-pole lands near its target, never on it.
        assert!((1.0 - last) < 1e-4, "{last}");
    }

    #[test]
    fn a_unit_coefficient_jumps() {
        let mut s = OnePole::new(0.25_f64);
        assert!((s.step(-3.0, 1.0) + 3.0).abs() < f64::EPSILON);
    }
}
