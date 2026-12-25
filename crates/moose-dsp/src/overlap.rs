//! Real-time overlap-add: takes a sound apart into spectra, lets them be changed, and puts it back
//! together.

use crate::fft::{Complex, RealFft};
use crate::window::hann;

/// One channel through Hann windows that overlap four times or more.
///
/// Without a change the sound comes out as it went in, [`Self::latency`] samples later. Only
/// [`Self::new`] allocates.
#[derive(Debug)]
pub struct OverlapAdd {
    fft: RealFft<f32>,
    hop: usize,
    /// The window, scaled so that all of them together come out at 1.
    window: Vec<f32>,
    /// The last sounds, twice in a row, so that any window of them is in one piece.
    input: Vec<f32>,
    /// What comes out from `at` on, around the end.
    output: Vec<f32>,
    at: usize,
    since: usize,
    time: Vec<f32>,
    bins: Vec<Complex<f32>>,
}

impl OverlapAdd {
    /// Windows of `len` samples, a new one every `hop` samples. `len` is a multiple of `hop`, by
    /// four or more.
    #[must_use]
    pub fn new(len: usize, hop: usize) -> Self {
        let mut window = hann(len);
        // Both the way in and the way out take a window: those add up to 3/8 per overlap.
        let gain = (0.375 * len as f32 / hop as f32).recip().sqrt();
        for x in &mut window {
            *x *= gain;
        }
        Self {
            fft: RealFft::new(len),
            hop,
            window,
            input: vec![0.0; 2 * len],
            output: vec![0.0; len],
            at: 0,
            since: 0,
            time: vec![0.0; len],
            bins: vec![Complex::new(0.0, 0.0); len / 2 + 1],
        }
    }

    /// How many samples later the sound comes out.
    #[must_use]
    pub fn latency(&self) -> usize {
        self.output.len()
    }

    /// Forgets every sound.
    pub fn reset(&mut self) {
        self.input.fill(0.0);
        self.output.fill(0.0);
        (self.at, self.since) = (0, 0);
    }

    /// Processes as many samples as both have. `change` gets every spectrum, from 0 Hz to half the
    /// sample rate.
    pub fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        mut change: impl FnMut(&mut [Complex<f32>]),
    ) {
        let len = self.output.len();
        for (out, &x) in output.iter_mut().zip(input) {
            *out = std::mem::take(&mut self.output[self.at]);
            self.input[self.at] = x;
            self.input[self.at + len] = x;
            self.at = (self.at + 1) % len;
            self.since += 1;
            if self.since == self.hop {
                self.since = 0;
                self.frame(&mut change);
            }
        }
    }

    fn frame(&mut self, change: &mut impl FnMut(&mut [Complex<f32>])) {
        let len = self.output.len();
        let sound = &self.input[self.at..self.at + len];
        for ((time, x), w) in self.time.iter_mut().zip(sound).zip(&self.window) {
            *time = x * w;
        }
        self.fft.forward(&mut self.time, &mut self.bins);
        change(&mut self.bins);
        self.fft.inverse(&mut self.bins, &mut self.time);
        let (first, second) = self.output.split_at_mut(self.at);
        let out = second.iter_mut().chain(first);
        for ((out, x), w) in out.zip(&self.time).zip(&self.window) {
            *out += x * w;
        }
    }
}
