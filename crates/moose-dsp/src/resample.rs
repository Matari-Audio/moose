//! Kaiser-windowed polyphase sinc resampler for offline and realtime audio.
//!
//! Provides both whole-buffer helpers ([`resample_mono`], [`resample_planar`])
//! and a streaming block processor ([`PolyphaseResampler`]) backed by the same
//! precomputed polyphase filter bank.
//!
//! - **Realtime safety**: [`PolyphaseResampler::new`] and
//!   [`PolyphaseResampler::prepare`] perform all allocations upfront;
//!   [`PolyphaseResampler::process_mono`], [`PolyphaseResampler::process_planar`],
//!   [`PolyphaseResampler::flush_mono`], [`PolyphaseResampler::flush_planar`],
//!   and [`PolyphaseResampler::reset`] never allocate, lock, or panic.
//! - **Exact rational stepping**: the stream cursor advances in integer
//!   rational arithmetic `(down, up) = (in_rate / gcd, out_rate / gcd)`, so
//!   long-running streams accumulate zero floating-point phase drift.
//! - **Chunking invariance**: feeding any input through [`PolyphaseResampler`]
//!   in arbitrary chunk sizes followed by flushing produces bit-for-bit the
//!   same output as [`resample_mono`] / [`resample_planar`].
//! - **SIMD dispatch**: polyphase convolutions run once per block under
//!   [`moose_simd::vectorize`] so inner dot products auto-vectorize at the
//!   CPU's best SIMD tier without `unsafe`.

use core::f64::consts::PI;
use core::fmt;

use crate::window::bessel_i0;

/// Maximum supported rate conversion factor in either direction (`256x`),
/// preventing runaway filter-table allocations from malformed sample rates
/// while comfortably covering every audio rate pair (e.g. 8 kHz <-> 192 kHz).
const MAX_RATIO: f64 = 256.0;

/// Maximum Kaiser window `beta` parameter where [`bessel_i0`] remains accurate
/// to full double precision.
const MAX_KAISER_BETA: f64 = 30.0;

/// Error returned when constructing, reconfiguring, or running a resampler.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResampleError {
    /// Either the input or output sample rate was zero.
    ZeroSampleRate {
        /// Input sample rate in Hz.
        in_rate: u32,
        /// Output sample rate in Hz.
        out_rate: u32,
    },
    /// A streaming resampler was requested with zero channels.
    ZeroChannels,
    /// A [`ResampleConfig`] parameter was out of its valid domain.
    InvalidConfig(&'static str),
    /// The conversion ratio exceeds the supported `256x` bound.
    UnsupportedRatio {
        /// Input sample rate in Hz.
        in_rate: u32,
        /// Output sample rate in Hz.
        out_rate: u32,
    },
    /// Caller supplied a different channel count than the resampler was prepared for.
    ChannelCountMismatch {
        /// Channel count configured in the resampler.
        expected: usize,
        /// Channel count passed by the caller.
        actual: usize,
    },
}

impl fmt::Display for ResampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::ZeroSampleRate { in_rate, out_rate } => {
                write!(
                    f,
                    "sample rates must be non-zero (in_rate={in_rate}, out_rate={out_rate})"
                )
            }
            Self::ZeroChannels => f.write_str("channel count must be at least 1"),
            Self::InvalidConfig(msg) => write!(f, "invalid resample configuration: {msg}"),
            Self::UnsupportedRatio { in_rate, out_rate } => write!(
                f,
                "unsupported sample rate ratio {in_rate} -> {out_rate} (max {MAX_RATIO}x)"
            ),
            Self::ChannelCountMismatch { expected, actual } => write!(
                f,
                "channel count mismatch: resampler expects {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for ResampleError {}

/// Quality and kernel parameters for Kaiser-windowed polyphase sinc resampling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResampleConfig {
    /// Half-width of the prototype kernel in input samples at unity or
    /// upsampling. Automatically scales proportionally when downsampling so
    /// the anti-aliasing transition bandwidth stays constant as a fraction of
    /// output Nyquist.
    ///
    /// Must be at least `1`. Default: `32`.
    pub half_taps: usize,
    /// Low-pass cutoff as a fraction of the lower Nyquist frequency, in
    /// `(0.0, 1.0]`. Values slightly below `1.0` leave room for the Kaiser
    /// transition band before Nyquist.
    ///
    /// Default: `0.91`.
    pub cutoff: f64,
    /// Kaiser window shape parameter `beta` in `[0.0, 30.0]`. Larger values
    /// trade transition sharpness for deeper stopband rejection (`7.5` ≈ 77 dB,
    /// `9.5` ≈ 95 dB, `11.5` ≈ 113 dB).
    ///
    /// Default: `9.5`.
    pub kaiser_beta: f64,
    /// Maximum reduced rational interpolation factor `L = out_rate / gcd` that
    /// receives an exact polyphase branch per phase. Ratios with `L` above
    /// this threshold linearly interpolate across `oversampling_phases`
    /// precomputed branches.
    ///
    /// Default: `512` (exact for `44.1k <-> 48k`, `44.1k <-> 96k`,
    /// `44.1k <-> 88.2k`, `48k <-> 96k`, `48k <-> 192k`, etc.).
    pub max_exact_phases: u32,
    /// Number of oversampled polyphase intervals used for linear phase
    /// interpolation when `out_rate / gcd > max_exact_phases`.
    ///
    /// Default: `256`.
    pub oversampling_phases: usize,
}

impl ResampleConfig {
    /// Low-latency / low-CPU profile (~77 dB stopband, 34 taps at unity).
    #[must_use]
    pub const fn fast() -> Self {
        Self {
            half_taps: 16,
            cutoff: 0.90,
            kaiser_beta: 7.5,
            max_exact_phases: 512,
            oversampling_phases: 256,
        }
    }

    /// Default general-purpose audio profile (~95 dB stopband, 66 taps at unity).
    #[must_use]
    pub const fn balanced() -> Self {
        Self {
            half_taps: 32,
            cutoff: 0.91,
            kaiser_beta: 9.5,
            max_exact_phases: 512,
            oversampling_phases: 256,
        }
    }

    /// Mastering-grade profile (~113 dB stopband, 130 taps at unity, flat
    /// passband past 20 kHz at 44.1 kHz).
    #[must_use]
    pub const fn high() -> Self {
        Self {
            half_taps: 64,
            cutoff: 0.94,
            kaiser_beta: 11.5,
            max_exact_phases: 512,
            oversampling_phases: 256,
        }
    }

    /// Validate all fields before building a filter table.
    ///
    /// # Errors
    ///
    /// Returns [`ResampleError::InvalidConfig`] if any field is outside its
    /// valid range.
    pub fn validate(&self) -> Result<(), ResampleError> {
        if self.half_taps == 0 {
            return Err(ResampleError::InvalidConfig("half_taps must be >= 1"));
        }
        if !self.cutoff.is_finite() || self.cutoff <= 0.0 || self.cutoff > 1.0 {
            return Err(ResampleError::InvalidConfig(
                "cutoff must be finite and in (0.0, 1.0]",
            ));
        }
        if !self.kaiser_beta.is_finite()
            || self.kaiser_beta < 0.0
            || self.kaiser_beta > MAX_KAISER_BETA
        {
            return Err(ResampleError::InvalidConfig(
                "kaiser_beta must be finite and in [0.0, 30.0]",
            ));
        }
        if self.max_exact_phases == 0 {
            return Err(ResampleError::InvalidConfig(
                "max_exact_phases must be >= 1",
            ));
        }
        if self.oversampling_phases == 0 {
            return Err(ResampleError::InvalidConfig(
                "oversampling_phases must be >= 1",
            ));
        }
        Ok(())
    }
}

impl Default for ResampleConfig {
    fn default() -> Self {
        Self::balanced()
    }
}

/// Frame counts returned by a single streaming [`PolyphaseResampler`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessCounts {
    /// Number of input frames consumed from the caller's input slices.
    pub input_frames: usize,
    /// Number of output frames written to the caller's output slices.
    pub output_frames: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseTableMode {
    /// Unity `1:1` pass-through (zero latency, bit-exact copy).
    Unity,
    /// One exact polyphase row per rational phase `0..up`.
    Exact,
    /// Linearly interpolated across `oversampling_phases` intervals (`+ 1` endpoint rows).
    Interpolated { intervals: usize },
}

/// Realtime-safe streaming Kaiser-windowed polyphase sinc resampler.
///
/// All tables and history buffers are allocated in [`Self::new`] or
/// [`Self::prepare`]. Once constructed, processing, flushing, and resetting
/// perform zero heap allocations.
///
/// # Timeline and Flushing
///
/// Output sample `n` evaluates the continuous input signal at time
/// `t_n = n * (in_rate / out_rate)` with zero-padded stream boundaries:
///
/// - During [`Self::process_planar`] / [`Self::process_mono`], an output sample
///   is emitted as soon as all of its required future lookahead samples
///   (`latency_input_frames()`) have arrived.
/// - At end-of-stream, call [`Self::flush_planar`] / [`Self::flush_mono`]
///   repeatedly until it returns `Ok(0)` to emit the remaining zero-padded
///   tail frames. The concatenated output matches [`resample_mono`] /
///   [`resample_planar`] bit for bit regardless of input or output chunk sizes.
#[derive(Clone, Debug)]
pub struct PolyphaseResampler {
    in_rate: u32,
    out_rate: u32,
    /// Reduced rational input advance per output sample (`in_rate / gcd`).
    down: u64,
    /// Reduced rational phase modulus (`out_rate / gcd`).
    up: u64,
    channels: usize,
    mode: PhaseTableMode,
    /// Kernel half-length `H` in input samples (`0` for unity).
    /// Taps span integer offsets `k in [-H, H + 1]`, so `taps = 2 * H + 2`.
    half_len: usize,
    /// Taps per polyphase row (`0` for unity, else `2 * half_len + 2`).
    taps: usize,
    /// Flattened polyphase filter table (`num_rows * taps`).
    table: Vec<f32>,
    /// Per-channel sliding input history (`channels * taps`), always holding
    /// the last `taps` input samples `[total_in - taps, total_in)`.
    history: Vec<f32>,
    /// Single-row scratch buffer (`taps`) used on boundary-straddling windows
    /// so every convolution executes the exact same contiguous dot product.
    scratch: Vec<f32>,
    /// Total input frames consumed since construction or the last [`Self::reset`].
    total_in: u64,
    /// Integer input index `floor(t_n)` of the next output sample to produce.
    base: u64,
    /// Exact rational remainder in `0..up` of the next output sample (`frac = phase / up`).
    phase: u64,
}

impl PolyphaseResampler {
    /// Construct a new resampler, pre-allocating its polyphase filter bank and
    /// per-channel history buffers.
    ///
    /// # Errors
    ///
    /// Returns an error if either rate is zero, `channels == 0`, the ratio
    /// exceeds `256x`, or `config` is invalid.
    pub fn new(
        in_rate: u32,
        out_rate: u32,
        channels: usize,
        config: ResampleConfig,
    ) -> Result<Self, ResampleError> {
        let mut resampler = Self {
            in_rate: 1,
            out_rate: 1,
            down: 1,
            up: 1,
            channels: 1,
            mode: PhaseTableMode::Unity,
            half_len: 0,
            taps: 0,
            table: Vec::new(),
            history: Vec::new(),
            scratch: Vec::new(),
            total_in: 0,
            base: 0,
            phase: 0,
        };
        resampler.prepare(in_rate, out_rate, channels, config)?;
        Ok(resampler)
    }

    /// Reconfigure rates, channel count, and filter quality off the audio
    /// thread (e.g. inside `activate`), resetting all internal state.
    ///
    /// # Errors
    ///
    /// Returns an error if either rate is zero, `channels == 0`, the ratio
    /// exceeds `256x`, or `config` is invalid.
    pub fn prepare(
        &mut self,
        in_rate: u32,
        out_rate: u32,
        channels: usize,
        config: ResampleConfig,
    ) -> Result<(), ResampleError> {
        validate_rates_and_config(in_rate, out_rate, config)?;
        if channels == 0 {
            return Err(ResampleError::ZeroChannels);
        }

        let g = gcd_u32(in_rate, out_rate);
        let down = u64::from(in_rate / g);
        let up = u64::from(out_rate / g);

        if in_rate == out_rate {
            self.in_rate = in_rate;
            self.out_rate = out_rate;
            self.down = 1;
            self.up = 1;
            self.channels = channels;
            self.mode = PhaseTableMode::Unity;
            self.half_len = 0;
            self.taps = 0;
            self.table.clear();
            self.history.clear();
            self.scratch.clear();
            self.reset();
            return Ok(());
        }

        let ratio = f64::from(in_rate) / f64::from(out_rate);
        let cutoff_cycles = 0.5 * config.cutoff / ratio.max(1.0);
        // Scale half-support with downsampling factor so transition width stays
        // proportional to output Nyquist rather than input Nyquist.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let half_len = (config.half_taps as f64 * ratio.max(1.0)).ceil() as usize;
        let half_len = half_len.max(1);
        // Taps cover k in [-half_len, half_len + 1], guaranteeing exact mirror
        // symmetry for every phase frac in [0.0, 1.0] (including the 1.0
        // endpoint row needed for continuous linear interpolation).
        let taps = half_len
            .checked_mul(2)
            .and_then(|v| v.checked_add(2))
            .ok_or(ResampleError::InvalidConfig("kernel tap count overflow"))?;

        let (mode, num_rows) = if up <= u64::from(config.max_exact_phases) {
            let rows = usize::try_from(up)
                .map_err(|_| ResampleError::InvalidConfig("phase count overflow"))?;
            (PhaseTableMode::Exact, rows)
        } else {
            let rows = config
                .oversampling_phases
                .checked_add(1)
                .ok_or(ResampleError::InvalidConfig("oversampling_phases overflow"))?;
            (
                PhaseTableMode::Interpolated {
                    intervals: config.oversampling_phases,
                },
                rows,
            )
        };

        let table_len = num_rows
            .checked_mul(taps)
            .ok_or(ResampleError::InvalidConfig("filter table size overflow"))?;
        let history_len = channels
            .checked_mul(taps)
            .ok_or(ResampleError::InvalidConfig("history buffer size overflow"))?;

        let table = build_phase_table(
            mode,
            num_rows,
            table_len,
            up,
            taps,
            half_len,
            cutoff_cycles,
            config.kaiser_beta,
        );

        self.in_rate = in_rate;
        self.out_rate = out_rate;
        self.down = down;
        self.up = up;
        self.channels = channels;
        self.mode = mode;
        self.half_len = half_len;
        self.taps = taps;
        self.table = table;
        self.history = vec![0.0_f32; history_len];
        self.scratch = vec![0.0_f32; taps];
        self.reset();
        Ok(())
    }

    /// Clear all history buffers and rewind the stream phase to zero without
    /// allocating.
    pub fn reset(&mut self) {
        self.history.fill(0.0);
        self.scratch.fill(0.0);
        self.total_in = 0;
        self.base = 0;
        self.phase = 0;
    }

    /// Configured input sample rate in Hz.
    #[must_use]
    pub const fn in_rate(&self) -> u32 {
        self.in_rate
    }

    /// Configured output sample rate in Hz.
    #[must_use]
    pub const fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Configured channel count.
    #[must_use]
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// Number of filter taps per polyphase branch (`0` for unity `1:1`).
    #[must_use]
    pub const fn taps(&self) -> usize {
        self.taps
    }

    /// Lookahead in input frames required before output frame `0` is emitted
    /// during streaming (`0` for unity `1:1`, otherwise `half_len + 1`).
    #[must_use]
    pub const fn latency_input_frames(&self) -> usize {
        if self.taps == 0 { 0 } else { self.half_len + 1 }
    }

    /// Exact total number of output frames emitted for a finite stream of
    /// `input_frames` frames (after flushing).
    #[must_use]
    pub fn output_len_for(&self, input_frames: usize) -> usize {
        output_len(input_frames, self.in_rate, self.out_rate)
    }

    /// Safe upper bound on output frames that a single [`Self::process_planar`]
    /// call can write when given `input_frames` input frames. Useful for
    /// pre-allocating a caller's output buffer once in `activate`.
    #[must_use]
    pub fn max_output_frames(&self, input_frames: usize) -> usize {
        if self.mode == PhaseTableMode::Unity {
            return input_frames;
        }
        let step_ceiling = usize::try_from(self.up.div_ceil(self.down)).unwrap_or(usize::MAX);
        self.output_len_for(input_frames)
            .saturating_add(step_ceiling)
            .saturating_add(2)
    }

    /// Stream planar multi-channel audio through the resampler without
    /// allocating.
    ///
    /// Processes `min_ch(inputs[ch].len())` input frames into at most
    /// `min_ch(outputs[ch].len())` output frames and returns the exact number
    /// of input frames consumed and output frames written. If `outputs` fills
    /// before all input frames are consumed, drain `outputs` and call again
    /// with the remaining `&input[counts.input_frames..]`.
    ///
    /// # Errors
    ///
    /// Returns [`ResampleError::ChannelCountMismatch`] if `inputs.len()` or
    /// `outputs.len()` does not match [`Self::channels`].
    pub fn process_planar<I: AsRef<[f32]>, O: AsMut<[f32]>>(
        &mut self,
        inputs: &[I],
        outputs: &mut [O],
    ) -> Result<ProcessCounts, ResampleError> {
        if inputs.len() != self.channels {
            return Err(ResampleError::ChannelCountMismatch {
                expected: self.channels,
                actual: inputs.len(),
            });
        }
        if outputs.len() != self.channels {
            return Err(ResampleError::ChannelCountMismatch {
                expected: self.channels,
                actual: outputs.len(),
            });
        }

        let in_len = inputs.iter().map(|ch| ch.as_ref().len()).min().unwrap_or(0);
        let out_cap = outputs
            .iter_mut()
            .map(|ch| ch.as_mut().len())
            .min()
            .unwrap_or(0);

        if self.mode == PhaseTableMode::Unity {
            let n = in_len.min(out_cap);
            for (inp, out) in inputs.iter().zip(outputs.iter_mut()) {
                out.as_mut()[..n].copy_from_slice(&inp.as_ref()[..n]);
            }
            self.total_in += n as u64;
            self.base += n as u64;
            return Ok(ProcessCounts {
                input_frames: n,
                output_frames: n,
            });
        }

        let avail_end = self.total_in + in_len as u64;
        let lookahead = self.half_len as u64 + 2;
        let mut final_base = self.base;
        let mut final_phase = self.phase;
        let mut final_written = 0usize;

        moose_simd::vectorize(ProcessBlock {
            resampler: self,
            inputs,
            outputs,
            in_len,
            out_cap,
            avail_end,
            lookahead,
            final_base: &mut final_base,
            final_phase: &mut final_phase,
            final_written: &mut final_written,
        });

        self.base = final_base;
        self.phase = final_phase;

        // Advance `total_in` only as far as `base + half_len + 2` so the
        // sliding history invariant `total_in <= base + half_len + 2` holds
        // even when `out_cap` stopped output production early.
        let target_total_in = self.base.saturating_add(lookahead).min(avail_end);
        let in_consumed = usize::try_from(target_total_in - self.total_in).unwrap_or(in_len);
        let taps = self.taps;
        for (ch, inp) in inputs.iter().enumerate() {
            let hist = &mut self.history[ch * taps..(ch + 1) * taps];
            shift_history(hist, &inp.as_ref()[..in_consumed]);
        }
        self.total_in = target_total_in;

        Ok(ProcessCounts {
            input_frames: in_consumed,
            output_frames: final_written,
        })
    }

    /// Convenience wrapper around [`Self::process_planar`] for mono (`1`-channel)
    /// resamplers.
    ///
    /// # Errors
    ///
    /// Returns [`ResampleError::ChannelCountMismatch`] if `self.channels() != 1`.
    pub fn process_mono(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<ProcessCounts, ResampleError> {
        self.process_planar(&[input], &mut [output])
    }

    /// Emit remaining zero-padded tail frames at end-of-stream without
    /// allocating.
    ///
    /// Call repeatedly until `Ok(0)` is returned, then call [`Self::reset`] if
    /// reusing the resampler for another stream.
    ///
    /// # Errors
    ///
    /// Returns [`ResampleError::ChannelCountMismatch`] if `outputs.len()` does
    /// not match [`Self::channels`].
    pub fn flush_planar<O: AsMut<[f32]>>(
        &mut self,
        outputs: &mut [O],
    ) -> Result<usize, ResampleError> {
        if outputs.len() != self.channels {
            return Err(ResampleError::ChannelCountMismatch {
                expected: self.channels,
                actual: outputs.len(),
            });
        }
        if self.mode == PhaseTableMode::Unity || self.base >= self.total_in {
            return Ok(0);
        }

        let out_cap = outputs
            .iter_mut()
            .map(|ch| ch.as_mut().len())
            .min()
            .unwrap_or(0);
        if out_cap == 0 {
            return Ok(0);
        }

        let mut final_base = self.base;
        let mut final_phase = self.phase;
        let mut final_written = 0usize;

        moose_simd::vectorize(FlushBlock {
            resampler: self,
            outputs,
            out_cap,
            final_base: &mut final_base,
            final_phase: &mut final_phase,
            final_written: &mut final_written,
        });

        self.base = final_base;
        self.phase = final_phase;
        Ok(final_written)
    }

    /// Convenience wrapper around [`Self::flush_planar`] for mono (`1`-channel)
    /// resamplers.
    ///
    /// # Errors
    ///
    /// Returns [`ResampleError::ChannelCountMismatch`] if `self.channels() != 1`.
    pub fn flush_mono(&mut self, output: &mut [f32]) -> Result<usize, ResampleError> {
        self.flush_planar(&mut [output])
    }
}

struct ProcessBlock<'a, I, O> {
    resampler: &'a mut PolyphaseResampler,
    inputs: &'a [I],
    outputs: &'a mut [O],
    in_len: usize,
    out_cap: usize,
    avail_end: u64,
    lookahead: u64,
    final_base: &'a mut u64,
    final_phase: &'a mut u64,
    final_written: &'a mut usize,
}

impl<I: AsRef<[f32]>, O: AsMut<[f32]>> moose_simd::Vectorize for ProcessBlock<'_, I, O> {
    type Output = ();

    #[inline(always)]
    fn run(self) {
        let r = self.resampler;
        let taps = r.taps;
        let fast_threshold = r.total_in + r.half_len as u64;
        let down = r.down;
        let up = r.up;
        let mode = r.mode;
        let table = &r.table;
        let history = &r.history;
        let scratch = &mut r.scratch;

        let mut end_base = r.base;
        let mut end_phase = r.phase;
        let mut written = 0usize;

        for (ch, (inp_ref, out_ref)) in self.inputs.iter().zip(self.outputs.iter_mut()).enumerate()
        {
            let inp = &inp_ref.as_ref()[..self.in_len];
            let out = &mut out_ref.as_mut()[..self.out_cap];
            let hist = &history[ch * taps..(ch + 1) * taps];

            let mut base = r.base;
            let mut phase = r.phase;
            let mut out_idx = 0usize;

            while out_idx < self.out_cap && base + self.lookahead <= self.avail_end {
                let window: &[f32] = if base >= fast_threshold {
                    let offset = usize::try_from(base - fast_threshold).unwrap_or(0);
                    &inp[offset..offset + taps]
                } else {
                    let from_hist = usize::try_from(fast_threshold - base).unwrap_or(taps);
                    let from_in = taps - from_hist;
                    scratch[..from_hist].copy_from_slice(&hist[taps - from_hist..]);
                    scratch[from_hist..taps].copy_from_slice(&inp[..from_in]);
                    scratch.as_slice()
                };

                out[out_idx] = convolve_phase(mode, table, taps, phase, up, window);
                out_idx += 1;

                let next = phase + down;
                base += next / up;
                phase = next % up;
            }

            end_base = base;
            end_phase = phase;
            written = out_idx;
        }

        *self.final_base = end_base;
        *self.final_phase = end_phase;
        *self.final_written = written;
    }
}

struct FlushBlock<'a, O> {
    resampler: &'a mut PolyphaseResampler,
    outputs: &'a mut [O],
    out_cap: usize,
    final_base: &'a mut u64,
    final_phase: &'a mut u64,
    final_written: &'a mut usize,
}

impl<O: AsMut<[f32]>> moose_simd::Vectorize for FlushBlock<'_, O> {
    type Output = ();

    #[inline(always)]
    fn run(self) {
        let r = self.resampler;
        let taps = r.taps;
        let total_in = r.total_in;
        let hist_end = total_in + r.half_len as u64;
        let down = r.down;
        let up = r.up;
        let mode = r.mode;
        let table = &r.table;
        let history = &r.history;
        let scratch = &mut r.scratch;

        let mut end_base = r.base;
        let mut end_phase = r.phase;
        let mut written = 0usize;

        for (ch, out_ref) in self.outputs.iter_mut().enumerate() {
            let out = &mut out_ref.as_mut()[..self.out_cap];
            let hist = &history[ch * taps..(ch + 1) * taps];

            let mut base = r.base;
            let mut phase = r.phase;
            let mut out_idx = 0usize;

            while out_idx < self.out_cap && base < total_in {
                let from_hist = usize::try_from(hist_end - base).unwrap_or(taps);
                scratch[..from_hist].copy_from_slice(&hist[taps - from_hist..]);
                scratch[from_hist..taps].fill(0.0);

                out[out_idx] = convolve_phase(mode, table, taps, phase, up, scratch.as_slice());
                out_idx += 1;

                let next = phase + down;
                base += next / up;
                phase = next % up;
            }

            end_base = base;
            end_phase = phase;
            written = out_idx;
        }

        *self.final_base = end_base;
        *self.final_phase = end_phase;
        *self.final_written = written;
    }
}

/// Exact output frame count for a finite buffer of `input_frames` resampled
/// from `in_rate` to `out_rate`: `ceil(input_frames * out_rate / in_rate)`.
///
/// Returns `0` when `input_frames == 0`, `in_rate == 0`, or `out_rate == 0`.
#[must_use]
pub fn output_len(input_frames: usize, in_rate: u32, out_rate: u32) -> usize {
    if input_frames == 0 || in_rate == 0 || out_rate == 0 {
        return 0;
    }
    if in_rate == out_rate {
        return input_frames;
    }
    let g = gcd_u32(in_rate, out_rate);
    let up = u128::from(out_rate / g);
    let down = u128::from(in_rate / g);
    let frames = (input_frames as u128 * up).div_ceil(down);
    usize::try_from(frames).unwrap_or(usize::MAX)
}

/// Resample a complete mono `f32` buffer from `in_rate` to `out_rate`.
///
/// Output length is [`output_len`]`(input.len(), in_rate, out_rate)`. Output
/// matches streaming [`PolyphaseResampler`] over any chunk partitioning plus
/// flushing bit for bit.
///
/// # Errors
///
/// Returns an error if either sample rate is zero, the ratio exceeds `256x`,
/// or `config` is invalid.
pub fn resample_mono(
    input: &[f32],
    in_rate: u32,
    out_rate: u32,
    config: ResampleConfig,
) -> Result<Vec<f32>, ResampleError> {
    validate_rates_and_config(in_rate, out_rate, config)?;
    if input.is_empty() {
        return Ok(Vec::new());
    }
    if in_rate == out_rate {
        return Ok(input.to_vec());
    }
    let mut resampler = PolyphaseResampler::new(in_rate, out_rate, 1, config)?;
    let total_out = resampler.output_len_for(input.len());
    let mut out = vec![0.0_f32; total_out];
    let counts = resampler.process_mono(input, &mut out)?;
    let flushed = resampler.flush_mono(&mut out[counts.output_frames..])?;
    debug_assert_eq!(counts.input_frames, input.len());
    debug_assert_eq!(counts.output_frames + flushed, total_out);
    Ok(out)
}

/// Resample a complete planar multi-channel `f32` buffer from `in_rate` to
/// `out_rate`, sharing one polyphase filter table across all channels.
///
/// # Errors
///
/// Returns an error if either sample rate is zero, the ratio exceeds `256x`,
/// or `config` is invalid.
pub fn resample_planar<S: AsRef<[f32]>>(
    channels: &[S],
    in_rate: u32,
    out_rate: u32,
    config: ResampleConfig,
) -> Result<Vec<Vec<f32>>, ResampleError> {
    validate_rates_and_config(in_rate, out_rate, config)?;
    if channels.is_empty() {
        return Ok(Vec::new());
    }
    if in_rate == out_rate {
        return Ok(channels.iter().map(|ch| ch.as_ref().to_vec()).collect());
    }

    let first_len = channels[0].as_ref().len();
    let uniform_len = channels.iter().all(|ch| ch.as_ref().len() == first_len);
    if uniform_len {
        if first_len == 0 {
            return Ok(vec![Vec::new(); channels.len()]);
        }
        let mut resampler = PolyphaseResampler::new(in_rate, out_rate, channels.len(), config)?;
        let total_out = resampler.output_len_for(first_len);
        let mut outputs: Vec<Vec<f32>> = (0..channels.len())
            .map(|_| vec![0.0_f32; total_out])
            .collect();
        let counts = resampler.process_planar(channels, &mut outputs)?;
        let mut tail_slices: Vec<&mut [f32]> = outputs
            .iter_mut()
            .map(|ch| &mut ch[counts.output_frames..])
            .collect();
        let flushed = resampler.flush_planar(&mut tail_slices)?;
        debug_assert_eq!(counts.input_frames, first_len);
        debug_assert_eq!(counts.output_frames + flushed, total_out);
        return Ok(outputs);
    }

    // Unequal channel lengths: reuse one 1-channel filter table across channels.
    let mut resampler = PolyphaseResampler::new(in_rate, out_rate, 1, config)?;
    let mut outputs = Vec::with_capacity(channels.len());
    for ch in channels {
        let inp = ch.as_ref();
        if inp.is_empty() {
            outputs.push(Vec::new());
            continue;
        }
        resampler.reset();
        let total_out = resampler.output_len_for(inp.len());
        let mut out = vec![0.0_f32; total_out];
        let counts = resampler.process_mono(inp, &mut out)?;
        let flushed = resampler.flush_mono(&mut out[counts.output_frames..])?;
        debug_assert_eq!(counts.input_frames, inp.len());
        debug_assert_eq!(counts.output_frames + flushed, total_out);
        outputs.push(out);
    }
    Ok(outputs)
}

fn validate_rates_and_config(
    in_rate: u32,
    out_rate: u32,
    config: ResampleConfig,
) -> Result<(), ResampleError> {
    if in_rate == 0 || out_rate == 0 {
        return Err(ResampleError::ZeroSampleRate { in_rate, out_rate });
    }
    config.validate()?;
    let ratio = f64::from(in_rate) / f64::from(out_rate);
    if ratio > MAX_RATIO || ratio.recip() > MAX_RATIO {
        return Err(ResampleError::UnsupportedRatio { in_rate, out_rate });
    }
    Ok(())
}

const fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[allow(clippy::too_many_arguments)]
fn build_phase_table(
    mode: PhaseTableMode,
    num_rows: usize,
    table_len: usize,
    up: u64,
    taps: usize,
    half_len: usize,
    cutoff_cycles: f64,
    kaiser_beta: f64,
) -> Vec<f32> {
    let mut table = vec![0.0_f32; table_len];
    let mut row_f64 = vec![0.0_f64; taps];
    let radius = half_len as f64;
    let inv_i0_beta = bessel_i0(kaiser_beta).recip();
    let inv_step = match mode {
        PhaseTableMode::Exact => (up as f64).recip(),
        PhaseTableMode::Interpolated { intervals } => (intervals as f64).recip(),
        PhaseTableMode::Unity => unreachable!(),
    };
    for p in 0..num_rows {
        let frac = p as f64 * inv_step;
        fill_kaiser_sinc_row(
            frac,
            cutoff_cycles,
            radius,
            kaiser_beta,
            inv_i0_beta,
            &mut row_f64,
            &mut table[p * taps..(p + 1) * taps],
        );
    }
    table
}

#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
fn fill_kaiser_sinc_row(
    frac: f64,
    cutoff_cycles: f64,
    radius: f64,
    kaiser_beta: f64,
    inv_i0_beta: f64,
    scratch: &mut [f64],
    row: &mut [f32],
) {
    let mut sum = 0.0_f64;
    for (i, slot) in scratch.iter_mut().enumerate() {
        // Tap index `i` maps to signed offset `k = i - half_len`, and `radius == half_len`.
        let d = (i as f64 - radius) - frac;
        if d.abs() > radius {
            *slot = 0.0;
            continue;
        }
        let u = d / radius;
        let arg = (1.0 - u * u).max(0.0).sqrt();
        let window = bessel_i0(kaiser_beta * arg) * inv_i0_beta;
        let x = 2.0 * cutoff_cycles * d;
        let sinc = if x == 0.0 {
            1.0
        } else {
            let px = PI * x;
            px.sin() / px
        };
        let tap = 2.0 * cutoff_cycles * sinc * window;
        *slot = tap;
        sum += tap;
    }

    let inv_sum = if sum == 0.0 { 1.0 } else { sum.recip() };
    for (dst, &src) in row.iter_mut().zip(scratch.iter()) {
        *dst = (src * inv_sum) as f32;
    }
}

#[inline(always)]
fn convolve_phase(
    mode: PhaseTableMode,
    table: &[f32],
    taps: usize,
    phase: u64,
    up: u64,
    window: &[f32],
) -> f32 {
    match mode {
        PhaseTableMode::Exact => {
            let p = usize::try_from(phase).unwrap_or(0);
            let row = &table[p * taps..(p + 1) * taps];
            dot_f32(row, window)
        }
        PhaseTableMode::Interpolated { intervals } => {
            let scaled = (phase as f64 / up as f64) * intervals as f64;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let idx = (scaled as usize).min(intervals - 1);
            #[allow(clippy::cast_possible_truncation)]
            let alpha = (scaled - idx as f64).clamp(0.0, 1.0) as f32;
            let row0 = &table[idx * taps..(idx + 1) * taps];
            let row1 = &table[(idx + 1) * taps..(idx + 2) * taps];
            dot_interp_f32(row0, row1, alpha, window)
        }
        PhaseTableMode::Unity => unreachable!(),
    }
}

#[inline(always)]
fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0_f32; 8];
    let mut a_chunks = a.chunks_exact(8);
    let mut b_chunks = b.chunks_exact(8);
    for (ac, bc) in (&mut a_chunks).zip(&mut b_chunks) {
        for i in 0..8 {
            acc[i] += ac[i] * bc[i];
        }
    }
    let mut tail = 0.0_f32;
    for (&x, &y) in a_chunks.remainder().iter().zip(b_chunks.remainder()) {
        tail += x * y;
    }
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7])) + tail
}

#[inline(always)]
fn dot_interp_f32(row0: &[f32], row1: &[f32], alpha: f32, samples: &[f32]) -> f32 {
    let mut acc0 = [0.0_f32; 8];
    let mut acc1 = [0.0_f32; 8];
    let mut s_chunks = samples.chunks_exact(8);
    let mut r0_chunks = row0.chunks_exact(8);
    let mut r1_chunks = row1.chunks_exact(8);
    for ((sc, c0), c1) in (&mut s_chunks).zip(&mut r0_chunks).zip(&mut r1_chunks) {
        for i in 0..8 {
            let s = sc[i];
            acc0[i] += c0[i] * s;
            acc1[i] += c1[i] * s;
        }
    }
    let mut tail0 = 0.0_f32;
    let mut tail1 = 0.0_f32;
    for ((&s, &c0), &c1) in s_chunks
        .remainder()
        .iter()
        .zip(r0_chunks.remainder())
        .zip(r1_chunks.remainder())
    {
        tail0 += c0 * s;
        tail1 += c1 * s;
    }
    let sum0 = ((acc0[0] + acc0[4]) + (acc0[1] + acc0[5]))
        + ((acc0[2] + acc0[6]) + (acc0[3] + acc0[7]))
        + tail0;
    let sum1 = ((acc1[0] + acc1[4]) + (acc1[1] + acc1[5]))
        + ((acc1[2] + acc1[6]) + (acc1[3] + acc1[7]))
        + tail1;
    sum0 + alpha * (sum1 - sum0)
}

#[inline]
fn shift_history(history: &mut [f32], src: &[f32]) {
    let taps = history.len();
    let n = src.len();
    if n == 0 || taps == 0 {
        return;
    }
    if n >= taps {
        history.copy_from_slice(&src[n - taps..]);
    } else {
        history.copy_within(n..taps, 0);
        history[taps - n..].copy_from_slice(src);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_polyphase_branch_sums_to_unity_and_pairs_mirror_exactly() {
        for (in_rate, out_rate) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (48_000, 96_000),
            (96_000, 48_000),
            (44_101, 48_000), // fallback interpolated mode
        ] {
            let r = PolyphaseResampler::new(in_rate, out_rate, 1, ResampleConfig::balanced())
                .expect("valid resampler");
            let taps = r.taps;
            let rows = r.table.len() / taps;
            assert!(rows >= 1);
            for p in 0..rows {
                let row = &r.table[p * taps..(p + 1) * taps];
                let sum: f64 = row.iter().map(|&x| f64::from(x)).sum();
                assert!(
                    (sum - 1.0).abs() < 1e-6,
                    "{in_rate}->{out_rate} phase {p}: row sum {sum} != 1.0"
                );
            }
            // Exact mirror property: row(frac) reversed equals row(1 - frac).
            match r.mode {
                PhaseTableMode::Exact => {
                    // Phase 0 is symmetric around k = 0 (taps[0..taps-1] is palindromic, last tap is 0).
                    let phase_zero = &r.table[..taps];
                    assert_eq!(phase_zero[taps - 1], 0.0);
                    for j in 0..(taps - 1) / 2 {
                        assert!(
                            (phase_zero[j] - phase_zero[taps - 2 - j]).abs() < 1e-7,
                            "phase 0 asymmetry at {j}: {} vs {}",
                            phase_zero[j],
                            phase_zero[taps - 2 - j]
                        );
                    }
                    // Paired phases p and (rows - p) are exact reverses of each other.
                    for p in 1..rows {
                        let a = &r.table[p * taps..(p + 1) * taps];
                        let b = &r.table[(rows - p) * taps..(rows - p + 1) * taps];
                        for j in 0..taps {
                            assert!(
                                (a[j] - b[taps - 1 - j]).abs() < 1e-7,
                                "{in_rate}->{out_rate} phase {p}/{rows} tap {j}: {} vs {}",
                                a[j],
                                b[taps - 1 - j]
                            );
                        }
                    }
                }
                PhaseTableMode::Interpolated { intervals } => {
                    for p in 0..=intervals {
                        let a = &r.table[p * taps..(p + 1) * taps];
                        let b = &r.table[(intervals - p) * taps..(intervals - p + 1) * taps];
                        for j in 0..taps {
                            assert!(
                                (a[j] - b[taps - 1 - j]).abs() < 1e-7,
                                "interp phase {p}/{intervals} tap {j}: {} vs {}",
                                a[j],
                                b[taps - 1 - j]
                            );
                        }
                    }
                }
                PhaseTableMode::Unity => unreachable!(),
            }
        }
    }

    #[test]
    fn validates_rates_channels_and_config() {
        let cfg = ResampleConfig::default();
        assert!(matches!(
            PolyphaseResampler::new(0, 48_000, 1, cfg),
            Err(ResampleError::ZeroSampleRate {
                in_rate: 0,
                out_rate: 48_000
            })
        ));
        assert!(matches!(
            PolyphaseResampler::new(48_000, 0, 1, cfg),
            Err(ResampleError::ZeroSampleRate {
                in_rate: 48_000,
                out_rate: 0
            })
        ));
        assert!(matches!(
            PolyphaseResampler::new(48_000, 44_100, 0, cfg),
            Err(ResampleError::ZeroChannels)
        ));
        assert!(matches!(
            PolyphaseResampler::new(1, 1000, 1, cfg),
            Err(ResampleError::UnsupportedRatio { .. })
        ));
        assert!(matches!(
            PolyphaseResampler::new(
                44_100,
                48_000,
                1,
                ResampleConfig {
                    half_taps: 0,
                    ..cfg
                }
            ),
            Err(ResampleError::InvalidConfig(_))
        ));
        assert!(matches!(
            PolyphaseResampler::new(
                44_100,
                48_000,
                1,
                ResampleConfig {
                    cutoff: 1.01,
                    ..cfg
                }
            ),
            Err(ResampleError::InvalidConfig(_))
        ));
        assert!(matches!(
            PolyphaseResampler::new(
                44_100,
                48_000,
                1,
                ResampleConfig {
                    kaiser_beta: -1.0,
                    ..cfg
                }
            ),
            Err(ResampleError::InvalidConfig(_))
        ));
    }
}
