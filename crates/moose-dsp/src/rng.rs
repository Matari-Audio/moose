//! Deterministic pseudo-random generators that produce the same sequence on
//! every machine.

/// A value that looks random for each `x`: one step of `SplitMix64`.
#[inline]
#[must_use]
pub const fn splitmix64(x: u64) -> u64 {
    mix64(x.wrapping_add(0x9e37_79b9_7f4a_7c15))
}

/// Spreads each bit of `x` over all 64, as the last step of `SplitMix64` does. 0 stays 0.
#[inline]
#[must_use]
pub const fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Marsaglia's 64-bit xorshift generator (`(13, 7, 17)`).
///
/// A zero seed is automatically mapped to `1` so the generator never stalls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xorshift64 {
    state: u64,
}

impl Xorshift64 {
    /// Creates a new generator from `seed` (mapping `0` to `1`).
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 1 } else { seed },
        }
    }

    /// Returns the internal state word.
    #[inline]
    #[must_use]
    pub const fn state(&self) -> u64 {
        self.state
    }

    /// Advances the state and returns the next 64-bit word.
    #[inline]
    pub const fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// Uniform `f32` in `[0, 1)` from the top 24 bits.
    #[inline]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "top 24 bits fit exactly in f32 mantissa"
    )]
    pub fn next_f32_unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 * (1.0 / 16_777_216.0)
    }

    /// Uniform `f32` in `[-1, 1)` from the top 24 bits.
    #[inline]
    pub fn next_f32_bipolar(&mut self) -> f32 {
        self.next_f32_unit() * 2.0 - 1.0
    }

    /// Uniform `f64` in `[0, 1)` from the top 53 bits.
    #[inline]
    pub fn next_f64_unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1_u64 << 53) as f64))
    }

    /// Uniform `f64` in `[-1, 1)`.
    #[inline]
    pub fn next_f64_bipolar(&mut self) -> f64 {
        self.next_f64_unit() * 2.0 - 1.0
    }
}

/// Vigna's `xorshift64*` generator (`(12, 25, 27)` multiplied by
/// `0x2545_f491_4f6c_dd1d`): passes `BigCrush` with higher low-bit quality than
/// plain `xorshift64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    /// Creates a new generator from `seed` (mapping `0` to `1`).
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 1 } else { seed },
        }
    }

    /// Returns the internal state word.
    #[inline]
    #[must_use]
    pub const fn state(&self) -> u64 {
        self.state
    }

    /// Advances the state and returns the next 64-bit word.
    #[inline]
    pub const fn next_u64(&mut self) -> u64 {
        let mut s = self.state;
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        self.state = s;
        s.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform `f32` in `[0, 1)` from the top 24 bits.
    #[inline]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "top 24 bits fit exactly in f32 mantissa"
    )]
    pub fn next_f32_unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 * (1.0 / 16_777_216.0)
    }

    /// Uniform `f32` in `[-1, 1)`.
    #[inline]
    pub fn next_f32_bipolar(&mut self) -> f32 {
        self.next_f32_unit() * 2.0 - 1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xorshift64_is_deterministic_and_bounded() {
        let mut a = Xorshift64::new(0);
        let mut b = Xorshift64::new(1);
        for _ in 0..1024 {
            assert_eq!(a.next_u64(), b.next_u64());
            let u = a.next_f32_unit();
            assert!((0.0..1.0).contains(&u), "out of range: {u}");
            let bi = b.next_f32_bipolar();
            assert!((-1.0..1.0).contains(&bi), "out of range: {bi}");
        }
    }

    #[test]
    fn xorshift64_star_matches_reference_step() {
        let mut rng = Xorshift64Star::new(0x1234_5678_9abc_def0);
        let mut s = 0x1234_5678_9abc_def0_u64;
        for _ in 0..512 {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            let want = (s.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32 * (1.0 / 16_777_216.0);
            assert_eq!(rng.next_f32_unit().to_bits(), want.to_bits());
        }
    }
}
