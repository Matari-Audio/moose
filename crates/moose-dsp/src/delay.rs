//! Power-of-two ring-buffer delay lines with integer, linear, and 4-point
//! Catmull-Rom (cubic Hermite) fractional interpolation.
//!
//! All reads and writes are zero-allocation and realtime-safe; [`DelayLine`]
//! allocates only in [`DelayLine::new`] or [`DelayLine::resize`], and
//! [`FixedRing`] lives inline without heap allocation.

use crate::Float;

/// Linear interpolation between `y0` (at `frac = 0`) and `y1` (at `frac = 1`).
#[inline]
#[must_use]
pub fn lerp<T: Float>(frac: T, y0: T, y1: T) -> T {
    y0 + (y1 - y0) * frac
}

/// 4-point Catmull-Rom (cubic Hermite) weights `[w_m1, w_0, w_1, w_2]` for
/// fractional offset `frac` in `[0, 1)`.
#[inline]
#[must_use]
pub fn hermite_weights<T: Float>(frac: T) -> [T; 4] {
    let half = T::from_f64(0.5);
    let one_five = T::from_f64(1.5);
    let two_five = T::from_f64(2.5);
    let t = frac;
    let t2 = t * t;
    let t3 = t2 * t;
    let w0 = -half * t + t2 - half * t3;
    let w1 = T::ONE - two_five * t2 + one_five * t3;
    let w2 = half * t + T::TWO * t2 - one_five * t3;
    let w3 = -half * t2 + half * t3;
    [w0, w1, w2, w3]
}

/// 4-point Catmull-Rom (cubic Hermite) interpolation at `frac` in `[0, 1)`
/// across four consecutive samples `(ym1, y0, y1, y2)`.
#[inline]
#[must_use]
pub fn hermite<T: Float>(frac: T, ym1: T, y0: T, y1: T, y2: T) -> T {
    let half = T::from_f64(0.5);
    let one_five = T::from_f64(1.5);
    let two_five = T::from_f64(2.5);
    let c0 = y0;
    let c1 = half * (y1 - ym1);
    let c2 = half.mul_add(-y2, T::TWO.mul_add(y1, two_five.mul_add(-y0, ym1)));
    let c3 = one_five.mul_add(y0 - y1, half * (y2 - ym1));
    c3.mul_add(frac, c2).mul_add(frac, c1).mul_add(frac, c0)
}

/// Dynamically sized power-of-two ring-buffer delay line.
///
/// Use [`DelayLine::empty`] for `const` construction before `prepare()` /
/// `activate()`, then call [`DelayLine::resize`] once with the maximum delay
/// in samples. Per-sample and per-block calls never allocate.
#[derive(Clone, Debug)]
pub struct DelayLine<T> {
    buf: Vec<T>,
    mask: usize,
    write: usize,
}

impl<T: Float> Default for DelayLine<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T: Float> DelayLine<T> {
    /// An empty (zero-capacity) delay line. Call [`Self::resize`] before use.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            buf: Vec::new(),
            mask: 0,
            write: 0,
        }
    }

    /// Allocates a power-of-two ring buffer holding at least `min_samples`
    /// of delay plus 4-point Hermite headroom.
    #[must_use]
    pub fn new(min_samples: usize) -> Self {
        let cap = (min_samples + 8).next_power_of_two().max(64);
        Self {
            buf: vec![T::ZERO; cap],
            mask: cap - 1,
            write: 0,
        }
    }

    /// Reallocates (if needed) to hold at least `min_samples` of delay and
    /// zeroes all state. Call off the audio thread (`prepare` / `activate`).
    pub fn resize(&mut self, min_samples: usize) {
        let cap = (min_samples + 8).next_power_of_two().max(64);
        self.buf.clear();
        self.buf.resize(cap, T::ZERO);
        self.mask = cap - 1;
        self.write = 0;
    }

    /// Zeroes all stored samples and resets the write cursor to 0.
    pub fn clear(&mut self) {
        self.buf.fill(T::ZERO);
        self.write = 0;
    }

    /// Power-of-two backing buffer length (0 if empty).
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Bitmask `capacity - 1` (0 if empty).
    #[inline]
    #[must_use]
    pub const fn mask(&self) -> usize {
        self.mask
    }

    /// Current write cursor (index where the next pushed sample will land).
    #[inline]
    #[must_use]
    pub const fn write_pos(&self) -> usize {
        self.write
    }

    /// Maximum safe Hermite delay in samples (`capacity - 5`, or 0 if empty).
    #[inline]
    #[must_use]
    pub fn max_delay(&self) -> usize {
        self.buf.len().saturating_sub(5)
    }

    /// Pushes one sample into the delay line and advances the write cursor.
    #[inline]
    pub fn push(&mut self, x: T) {
        if self.buf.is_empty() {
            return;
        }
        self.buf[self.write] = x;
        self.write = (self.write + 1) & self.mask;
    }

    /// Pushes a contiguous slice of samples into the delay line with at most
    /// two `copy_from_slice` calls.
    #[inline]
    pub fn push_block(&mut self, src: &[T]) {
        let cap = self.buf.len();
        if cap == 0 || src.is_empty() {
            return;
        }
        // If `src` is longer than the ring, only the final `cap` samples remain.
        let src = if src.len() > cap {
            &src[src.len() - cap..]
        } else {
            src
        };
        let len = src.len();
        let w = self.write;
        let first = len.min(cap - w);
        self.buf[w..w + first].copy_from_slice(&src[..first]);
        let rem = len - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&src[first..]);
        }
        self.write = (w + len) & self.mask;
    }

    /// Reads the sample written `delay_samples` ago relative to [`Self::write_pos`].
    #[inline]
    #[must_use]
    pub fn read_int(&self, delay_samples: usize) -> T {
        if self.buf.is_empty() {
            return T::ZERO;
        }
        let d = delay_samples.min(self.mask);
        self.buf[self.write.wrapping_sub(d) & self.mask]
    }

    /// Linearly interpolated read relative to an explicit `write_pos`.
    #[inline]
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped positive delay fits in usize"
    )]
    pub fn read_linear_at(&self, write_pos: usize, delay_samples: f64) -> T {
        if self.buf.len() < 4 {
            return T::ZERO;
        }
        let max_d = (self.mask - 2) as f64;
        let d = delay_samples.clamp(0.0, max_d);
        let d_int = d.floor() as usize;
        let frac = T::from_f64(d - d_int as f64);
        let i0 = write_pos.wrapping_sub(d_int) & self.mask;
        let i1 = write_pos.wrapping_sub(d_int + 1) & self.mask;
        lerp(frac, self.buf[i0], self.buf[i1])
    }

    /// Linearly interpolated read relative to [`Self::write_pos`].
    #[inline]
    #[must_use]
    pub fn read_linear(&self, delay_samples: f64) -> T {
        self.read_linear_at(self.write, delay_samples)
    }

    /// 4-point Catmull-Rom (cubic Hermite) read relative to an explicit `write_pos`.
    #[inline]
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped delay >= 1.0 fits in usize"
    )]
    pub fn read_hermite_at(&self, write_pos: usize, delay_samples: f64) -> T {
        if self.buf.len() < 8 {
            return T::ZERO;
        }
        let max_d = (self.mask - 4) as f64;
        let d = delay_samples.clamp(1.0, max_d);
        let d_int = d.floor() as usize;
        let frac = T::from_f64(d - d_int as f64);
        let i0 = write_pos.wrapping_sub(d_int) & self.mask;
        let im1 = write_pos.wrapping_sub(d_int.saturating_sub(1)) & self.mask;
        let i1 = write_pos.wrapping_sub(d_int + 1) & self.mask;
        let i2 = write_pos.wrapping_sub(d_int + 2) & self.mask;
        hermite(
            frac,
            self.buf[im1],
            self.buf[i0],
            self.buf[i1],
            self.buf[i2],
        )
    }

    /// 4-point Catmull-Rom (cubic Hermite) read relative to [`Self::write_pos`].
    #[inline]
    #[must_use]
    pub fn read_hermite(&self, delay_samples: f64) -> T {
        self.read_hermite_at(self.write, delay_samples)
    }

    /// Contiguous block Hermite read starting at write cursor `w0` with linearly
    /// ramped delay `d[k] = d0 + k * d_step`.
    ///
    /// When the integer delay is constant and the read window does not wrap
    /// around the ring boundary, this runs over a contiguous slice without
    /// per-sample bitmasking so LLVM auto-vectorizes the loop.
    #[inline]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped delay >= 1.0 fits in usize"
    )]
    pub fn read_block_hermite(&self, w0: usize, d0: f64, d_step: f64, out: &mut [T]) {
        if self.buf.len() < 8 || out.is_empty() {
            out.fill(T::ZERO);
            return;
        }
        let seg = out.len();
        let cap = self.buf.len();
        let max_d = (self.mask - 4) as f64;
        let d_end_raw = d0 + ((seg.saturating_sub(1)) as f64) * d_step;
        let d_first = d0.clamp(1.0, max_d);
        let d_last = d_end_raw.clamp(1.0, max_d);
        let i_first = d_first.floor() as usize;
        let i_last = d_last.floor() as usize;

        if i_first == i_last && (1.0..=max_d).contains(&d0) && (1.0..=max_d).contains(&d_end_raw) {
            let start = w0.wrapping_sub(i_first + 2) & self.mask;
            if start + seg + 3 <= cap {
                let s = &self.buf[start..start + seg + 3];
                if d_step.abs() < 1.0e-12 {
                    let [wt0, wt1, wt2, wt3] =
                        hermite_weights(T::from_f64(d_first - i_first as f64));
                    for k in 0..seg {
                        out[k] = wt0 * s[k + 3] + wt1 * s[k + 2] + wt2 * s[k + 1] + wt3 * s[k];
                    }
                } else {
                    let mut frac = T::from_f64(d_first - i_first as f64);
                    let fstep = T::from_f64(d_step);
                    for k in 0..seg {
                        let [wt0, wt1, wt2, wt3] = hermite_weights(frac);
                        out[k] = wt0 * s[k + 3] + wt1 * s[k + 2] + wt2 * s[k + 1] + wt3 * s[k];
                        frac += fstep;
                    }
                }
                return;
            }
        }
        for (k, dst) in out.iter_mut().enumerate() {
            *dst = self.read_hermite_at(w0.wrapping_add(k), d0 + (k as f64) * d_step);
        }
    }
}

/// Fixed-capacity power-of-two ring buffer living inline (zero heap allocation).
///
/// `CAP` must be a power of two and at least 8 (enforced at compile time).
#[derive(Clone, Copy, Debug)]
pub struct FixedRing<T, const CAP: usize> {
    buf: [T; CAP],
    write: usize,
}

impl<T: Float, const CAP: usize> Default for FixedRing<T, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Float, const CAP: usize> FixedRing<T, CAP> {
    const MASK: usize = {
        assert!(
            CAP >= 8 && CAP.is_power_of_two(),
            "FixedRing CAP must be a power of two >= 8"
        );
        CAP - 1
    };

    /// Creates a zero-initialized fixed ring buffer.
    #[must_use]
    pub const fn new() -> Self {
        let _ = Self::MASK;
        Self {
            buf: [T::ZERO; CAP],
            write: 0,
        }
    }

    /// Zeroes all samples and resets the write cursor to 0.
    pub fn clear(&mut self) {
        self.buf = [T::ZERO; CAP];
        self.write = 0;
    }

    /// Current write cursor.
    #[inline]
    #[must_use]
    pub const fn write_pos(&self) -> usize {
        self.write
    }

    /// Pushes one sample and advances the write cursor.
    #[inline]
    pub fn push(&mut self, x: T) {
        self.buf[self.write] = x;
        self.write = (self.write + 1) & Self::MASK;
    }

    /// Reads the sample written `delay_samples` ago.
    #[inline]
    #[must_use]
    pub fn read_int(&self, delay_samples: usize) -> T {
        self.buf[self.write.wrapping_sub(delay_samples.min(Self::MASK)) & Self::MASK]
    }

    /// Linearly interpolated read relative to [`Self::write_pos`].
    #[inline]
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped positive delay fits in usize"
    )]
    pub fn read_linear(&self, delay_samples: f64) -> T {
        let max_d = (Self::MASK - 2) as f64;
        let d = delay_samples.clamp(0.0, max_d);
        let d_int = d.floor() as usize;
        let frac = T::from_f64(d - d_int as f64);
        let i0 = self.write.wrapping_sub(d_int) & Self::MASK;
        let i1 = self.write.wrapping_sub(d_int + 1) & Self::MASK;
        lerp(frac, self.buf[i0], self.buf[i1])
    }

    /// 4-point Catmull-Rom (cubic Hermite) read relative to [`Self::write_pos`].
    #[inline]
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped delay >= 1.0 fits in usize"
    )]
    pub fn read_hermite(&self, delay_samples: f64) -> T {
        let max_d = (Self::MASK - 4) as f64;
        let d = delay_samples.clamp(1.0, max_d);
        let d_int = d.floor() as usize;
        let frac = T::from_f64(d - d_int as f64);
        let i0 = self.write.wrapping_sub(d_int) & Self::MASK;
        let im1 = self.write.wrapping_sub(d_int.saturating_sub(1)) & Self::MASK;
        let i1 = self.write.wrapping_sub(d_int + 1) & Self::MASK;
        let i2 = self.write.wrapping_sub(d_int + 2) & Self::MASK;
        hermite(
            frac,
            self.buf[im1],
            self.buf[i0],
            self.buf[i1],
            self.buf[i2],
        )
    }

    /// Direct view of the backing ring storage.
    #[inline]
    #[must_use]
    pub const fn as_slice(&self) -> &[T; CAP] {
        &self.buf
    }

    /// Mutable view of the backing ring storage.
    #[inline]
    #[must_use]
    pub const fn as_mut_slice(&mut self) -> &mut [T; CAP] {
        &mut self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermite_and_weights_agree_and_reproduce_quadratics() {
        for step in 0..100 {
            let t = f64::from(step) / 100.0;
            // f(x) = 2x^2 - 3x + 5 sampled at x = -1, 0, 1, 2.
            let f = |x: f64| 2.0 * x * x - 3.0 * x + 5.0;
            let (ym1, y0, y1, y2) = (f(-1.0), f(0.0), f(1.0), f(2.0));
            let want = f(t);
            let got = hermite(t, ym1, y0, y1, y2);
            let [w0, w1, w2, w3] = hermite_weights(t);
            let got_w = w0 * ym1 + w1 * y0 + w2 * y1 + w3 * y2;
            assert!((got - want).abs() < 1e-12, "t={t}: {got} vs {want}");
            assert!((got_w - want).abs() < 1e-12, "t={t}: {got_w} vs {want}");
        }
    }

    #[test]
    fn delay_line_block_hermite_matches_scalar_reads_across_wrap() {
        let mut dl = DelayLine::<f32>::new(64);
        let input: Vec<f32> = (0..256).map(|i| (i as f32 * 0.13).sin()).collect();
        let mut block_out = [0.0_f32; 32];
        for chunk in input.chunks(32) {
            let w0 = dl.write_pos();
            dl.read_block_hermite(w0, 17.35, 0.02, &mut block_out);
            for (k, &got) in block_out.iter().enumerate() {
                let want = dl.read_hermite_at(w0.wrapping_add(k), 17.35 + k as f64 * 0.02);
                assert!((got - want).abs() <= 1e-6, "k={k}: {got} vs {want}");
            }
            dl.push_block(chunk);
        }
    }

    #[test]
    fn fixed_ring_integer_and_fractional_reads() {
        let mut ring = FixedRing::<f32, 32>::new();
        for i in 0..40 {
            ring.push(i as f32);
        }
        assert!((ring.read_int(1) - 39.0).abs() < f32::EPSILON);
        assert!((ring.read_int(5) - 35.0).abs() < f32::EPSILON);
        assert!((ring.read_linear(2.5) - 37.5).abs() < 1e-6);
        assert!((ring.read_hermite(4.25) - 35.75).abs() < 1e-5);
    }

    #[test]
    fn delay_line_block_hermite_clamped_ramp_matches_scalar() {
        let mut dl = DelayLine::<f32>::new(64);
        let input: Vec<f32> = (0..128).map(|i| (i as f32 * 0.21).sin()).collect();
        dl.push_block(&input);
        let w0 = dl.write_pos();
        let max_d = (dl.capacity() - 5) as f64;
        for (d0, d_step) in [(0.2, 0.01), (max_d, 0.2), (max_d + 2.0, -0.05)] {
            let mut block_out = [0.0_f32; 32];
            dl.read_block_hermite(w0, d0, d_step, &mut block_out);
            for (k, &got) in block_out.iter().enumerate() {
                let want = dl.read_hermite_at(w0.wrapping_add(k), d0 + k as f64 * d_step);
                assert!(
                    (got - want).abs() <= 1e-6,
                    "d0={d0} d_step={d_step} k={k}: {got} vs {want}"
                );
            }
        }
    }
}
