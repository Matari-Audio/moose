//! Envelope followers: the ballistics of level meters and detectors.

use crate::Float;

/// A one-pole follower with separate attack and release steps.
///
/// Feed it a detector value (`|x|`, `x²`, a band level); it rises with
/// `attack` while the input is above it and falls with `release` otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Follower<T> {
    /// Per-sample step while rising, from [`crate::time::coeff`].
    pub attack: T,
    /// Per-sample step while falling.
    pub release: T,
    /// The current envelope.
    pub env: T,
}

impl<T: Float> Follower<T> {
    #[must_use]
    pub fn new(attack: T, release: T) -> Self {
        Self {
            attack,
            release,
            env: T::ZERO,
        }
    }

    /// Follows one detector sample and returns the envelope.
    #[inline]
    pub fn process(&mut self, level: T) -> T {
        let c = if level > self.env {
            self.attack
        } else {
            self.release
        };
        self.env += c * (level - self.env);
        self.env
    }

    pub fn reset(&mut self) {
        self.env = T::ZERO;
    }
}

/// `LANES` independent [`Follower`]s stored lane by lane. Each lane
/// computes exactly what [`Follower::process`] does, bit for bit, on every
/// tier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FollowerBank<T, const LANES: usize> {
    pub attack: [T; LANES],
    pub release: [T; LANES],
    pub env: [T; LANES],
}

impl<T: Float, const LANES: usize> FollowerBank<T, LANES> {
    #[must_use]
    pub fn new(attack: [T; LANES], release: [T; LANES]) -> Self {
        Self {
            attack,
            release,
            env: [T::ZERO; LANES],
        }
    }

    /// Follows one detector sample per lane.
    #[inline(always)]
    pub fn process(&mut self, level: [T; LANES]) -> [T; LANES] {
        for l in 0..LANES {
            let c = if level[l] > self.env[l] {
                self.attack[l]
            } else {
                self.release[l]
            };
            self.env[l] += c * (level[l] - self.env[l]);
        }
        self.env
    }

    /// Replaces each detector sample of `channels[lane]` with `lane`'s
    /// envelope, over the shortest channel.
    pub fn process_block_planar(&mut self, channels: &mut [&mut [T]; LANES]) {
        moose_simd::vectorize(Planar(self, channels));
    }

    pub fn reset(&mut self) {
        self.env = [T::ZERO; LANES];
    }
}

struct Planar<'a, 'c, T, const LANES: usize>(
    &'a mut FollowerBank<T, LANES>,
    &'a mut [&'c mut [T]; LANES],
);

impl<T: Float, const LANES: usize> moose_simd::Vectorize for Planar<'_, '_, T, LANES> {
    type Output = ();
    #[inline(always)]
    fn run(self) {
        let Self(bank, channels) = self;
        for i in 0..crate::frames(&channels[..]) {
            let y = bank.process(core::array::from_fn(|l| channels[l][i]));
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
    use crate::time::coeff;
    use moose_simd::{Tier, with_tier};

    #[test]
    fn bank_matches_scalar_followers_bit_for_bit() {
        let (attack, release) = ([0.5_f32, 0.1, 0.01, 0.9], [0.01_f32, 0.001, 0.2, 0.5]);
        for tier in Tier::available() {
            with_tier(tier, || {
                for n in LENGTHS {
                    let mut chans: [Vec<f32>; 4] = core::array::from_fn(|l| {
                        noise(n, l as u64).iter().map(|x| x.abs()).collect()
                    });
                    let want: Vec<Vec<u32>> = chans
                        .iter()
                        .enumerate()
                        .map(|(l, c)| {
                            let mut f = Follower::new(attack[l], release[l]);
                            c.iter().map(|&x| f.process(x).to_bits()).collect()
                        })
                        .collect();
                    let mut bank = FollowerBank::new(attack, release);
                    let [a, b, c, d] = &mut chans;
                    bank.process_block_planar(&mut [a, b, c, d]);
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
    fn rises_with_attack_and_falls_with_release() {
        let mut f = Follower::new(coeff(10.0_f32), coeff(1_000.0));
        for _ in 0..100 {
            f.process(1.0);
        }
        assert!(f.env > 0.99, "attack: {}", f.env);
        for _ in 0..100 {
            f.process(0.0);
        }
        // 100 samples of a 1000-sample release lose about 10 %.
        assert!((0.88..0.92).contains(&f.env), "release: {}", f.env);
        f.reset();
        assert!(f.env.abs() < f32::EPSILON);
    }

    #[test]
    fn one_attack_step_is_the_coefficient() {
        let mut f = Follower::new(0.25_f64, 0.5);
        assert!((f.process(1.0) - 0.25).abs() < f64::EPSILON);
        assert!((f.process(0.0) - 0.125).abs() < f64::EPSILON);
    }
}
