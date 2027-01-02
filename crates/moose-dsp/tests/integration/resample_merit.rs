//! Merit-based integration tests for [`moose_dsp::resample`].
//!
//! Validates observable signal-processing properties against independent
//! continuous-time analytic formulas (never circular):
//! - DC conservation (`1.0 -> 1.0`, arbitrary constant `c -> c`)
//! - Impulse symmetry and exact peak alignment
//! - Analytic sine & chirp sweep SNR, amplitude/frequency accuracy, THD+N
//! - Anti-aliasing stopband rejection when downsampling
//! - Bit-for-bit chunking invariance (`streaming + flush == whole-buffer`),
//!   including tiny output-buffer backpressure
//! - Empty / tiny inputs, `reset` / `prepare`, error paths
//! - Zero heap allocation on all streaming processing methods
//! - Cross-SIMD-tier consistency across every available `moose_simd::Tier`

#![allow(
    clippy::cast_precision_loss,
    reason = "sample indices and lengths stay far below 2^23"
)]

use core::f64::consts::TAU;

use moose_dsp::resample::{
    PolyphaseResampler, ResampleConfig, ResampleError, output_len, resample_mono, resample_planar,
};
use moose_simd::{Tier, with_tier};

const STANDARD_RATIOS: &[(u32, u32)] = &[
    (44_100, 48_000),
    (48_000, 44_100),
    (48_000, 96_000),
    (96_000, 48_000),
    (44_100, 88_200),
    (88_200, 44_100),
    (48_000, 48_000),
];

/// Compute steady-state SNR in dB comparing `actual` against `expected` over
/// `[margin .. len - margin]`.
fn snr_db(actual: &[f32], expected: &[f64], margin: usize) -> f64 {
    assert_eq!(actual.len(), expected.len());
    assert!(actual.len() > 2 * margin + 16);
    let mut sig_pow = 0.0_f64;
    let mut err_pow = 0.0_f64;
    for i in margin..(actual.len() - margin) {
        let e = expected[i];
        let d = f64::from(actual[i]) - e;
        sig_pow += e * e;
        err_pow += d * d;
    }
    if err_pow == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (sig_pow / err_pow).log10()
}

/// Measure fundamental amplitude, exact peak frequency via parabolic-interpolated
/// DFT around `target_hz`, and THD+N (dB) on a Hann-windowed steady-state slice.
fn measure_tone_metrics(samples: &[f32], sample_rate: f64, target_hz: f64) -> (f64, f64, f64) {
    let n = samples.len();
    assert!(n >= 512);
    // Exact continuous-time sine/cosine projection over a Hann window for
    // fundamental amplitude, plus residual power after subtracting the exact
    // least-squares sinusoid at `target_hz` (gives true THD+N without window
    // leakage bias).
    let mut a_cos = 0.0_f64;
    let mut a_sin = 0.0_f64;
    let mut w_sum = 0.0_f64;
    let omega = TAU * target_hz / sample_rate;
    for (i, &x) in samples.iter().enumerate() {
        let w = 0.5 - 0.5 * (TAU * i as f64 / n as f64).cos();
        let angle = omega * i as f64;
        a_cos += w * f64::from(x) * angle.cos();
        a_sin += w * f64::from(x) * angle.sin();
        w_sum += w;
    }
    // For a real sinusoid A*sin(w*i + phi), windowed projections have mean 0.5*A.
    let c = 2.0 * a_cos / w_sum;
    let s = 2.0 * a_sin / w_sum;
    let amp = c.hypot(s);

    // Measure residual error (THD + noise + any amplitude/phase error vs pure tone at target_hz).
    let mut sig_pow = 0.0_f64;
    let mut res_pow = 0.0_f64;
    for (i, &x) in samples.iter().enumerate() {
        let w = 0.5 - 0.5 * (TAU * i as f64 / n as f64).cos();
        let angle = omega * i as f64;
        let fitted = c * angle.cos() + s * angle.sin();
        let err = f64::from(x) - fitted;
        sig_pow += w * fitted * fitted;
        res_pow += w * err * err;
    }
    let thd_n_db = if res_pow == 0.0 {
        f64::NEG_INFINITY
    } else {
        10.0 * (res_pow / sig_pow).log10()
    };

    // Locate peak frequency on a fine grid around target_hz (+/- 20 Hz, 0.25 Hz step).
    let mut best_hz = target_hz;
    let mut best_mag = -1.0_f64;
    for step in -80..=80 {
        let f = target_hz + f64::from(step) * 0.25;
        let w_f = TAU * f / sample_rate;
        let mut re = 0.0_f64;
        let mut im = 0.0_f64;
        for (i, &x) in samples.iter().enumerate() {
            let win = 0.5 - 0.5 * (TAU * i as f64 / n as f64).cos();
            let ang = w_f * i as f64;
            re += win * f64::from(x) * ang.cos();
            im += win * f64::from(x) * ang.sin();
        }
        let mag = re.hypot(im);
        if mag > best_mag {
            best_mag = mag;
            best_hz = f;
        }
    }
    (amp, best_hz, thd_n_db)
}

/// Stream `inputs` in `in_chunks` through `resampler` into fixed `out_cap`
/// output slices, then flush until exhausted.
fn stream_planar_chunked(
    resampler: &mut PolyphaseResampler,
    inputs: &[Vec<f32>],
    in_chunks: &[usize],
    out_cap: usize,
) -> Vec<Vec<f32>> {
    let ch_count = inputs.len();
    let total_len = inputs[0].len();
    let mut collected: Vec<Vec<f32>> = (0..ch_count).map(|_| Vec::new()).collect();
    let mut out_bufs: Vec<Vec<f32>> = (0..ch_count).map(|_| vec![0.0_f32; out_cap]).collect();

    let mut pos = 0usize;
    let mut chunk_idx = 0usize;
    while pos < total_len {
        let step = in_chunks[chunk_idx % in_chunks.len()];
        chunk_idx += 1;
        let end = (pos + step).min(total_len);
        let mut sub_pos = pos;
        while sub_pos < end {
            let in_slices: Vec<&[f32]> = inputs.iter().map(|ch| &ch[sub_pos..end]).collect();
            let counts = resampler
                .process_planar(&in_slices, &mut out_bufs)
                .expect("process_planar");
            assert!(
                counts.input_frames > 0 || counts.output_frames > 0,
                "streaming stalled at sub_pos={sub_pos}, end={end}, out_cap={out_cap}"
            );
            for (dst, src) in collected.iter_mut().zip(out_bufs.iter()) {
                dst.extend_from_slice(&src[..counts.output_frames]);
            }
            sub_pos += counts.input_frames;
        }
        pos = end;
    }

    loop {
        let flushed = resampler.flush_planar(&mut out_bufs).expect("flush_planar");
        if flushed == 0 {
            break;
        }
        for (dst, src) in collected.iter_mut().zip(out_bufs.iter()) {
            dst.extend_from_slice(&src[..flushed]);
        }
    }
    collected
}

#[test]
fn dc_conservation_exact_across_standard_and_fallback_ratios() {
    let ratios = [
        (44_100, 48_000),
        (48_000, 44_100),
        (48_000, 96_000),
        (96_000, 48_000),
        (44_100, 88_200),
        (88_200, 44_100),
        (48_000, 48_000),
        (44_101, 48_000), // interpolated fallback
        (96_000, 44_100),
    ];

    for (in_rate, out_rate) in ratios {
        for level in [1.0_f32, -0.73_f32] {
            let input = vec![level; 4096];
            let out = resample_mono(&input, in_rate, out_rate, ResampleConfig::balanced())
                .expect("resample_mono");
            assert_eq!(out.len(), output_len(input.len(), in_rate, out_rate));

            let margin = if in_rate == out_rate {
                0
            } else {
                let scale = f64::from(out_rate) / f64::from(in_rate);
                let in_margin = (32.0 * (f64::from(in_rate) / f64::from(out_rate)).max(1.0)).ceil();
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    (in_margin * scale).ceil() as usize + 8
                }
            };
            let max_err = out[margin..out.len() - margin]
                .iter()
                .map(|&y| (y - level).abs())
                .fold(0.0_f32, f32::max);
            assert!(
                max_err < 1e-5,
                "{in_rate}->{out_rate} DC({level}): steady-state max err {max_err:e}"
            );
        }
    }
}

#[test]
fn impulse_response_is_symmetric_and_aligned() {
    // Integer upsampling and downsampling ratios place an interior impulse peak
    // on an exact integer output sample, so mirror pairs y[center - d] and
    // y[center + d] must match to floating-point precision.
    for (in_rate, out_rate, n0) in [
        (48_000, 96_000, 256usize),
        (44_100, 88_200, 256usize),
        (96_000, 48_000, 512usize),
        (48_000, 48_000, 256usize),
        (44_100, 48_000, 147 * 2), // exact rational alignment: 294 * 160 / 147 = 320
        (48_000, 44_100, 160 * 2), // exact rational alignment: 320 * 147 / 160 = 294
    ] {
        let len = 1024;
        let mut impulse = vec![0.0_f32; len];
        impulse[n0] = 1.0;

        let out = resample_mono(&impulse, in_rate, out_rate, ResampleConfig::balanced())
            .expect("impulse resample");
        let center =
            usize::try_from(u64::try_from(n0).unwrap() * u64::from(out_rate) / u64::from(in_rate))
                .unwrap();

        // Peak sits at the exact zero-phase aligned sample `center`.
        let (peak_idx, &peak_val) = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        assert_eq!(
            peak_idx, center,
            "{in_rate}->{out_rate}: impulse peak at {peak_idx}, expected {center}"
        );
        // Ideal low-pass impulse peak at t=0 is `2 * f_c = cutoff / max(1, in_rate / out_rate)`
        // (and 1.0 for unity pass-through).
        let expected_peak = if in_rate == out_rate {
            1.0
        } else {
            let ratio = f64::from(in_rate) / f64::from(out_rate);
            ResampleConfig::balanced().cutoff / ratio.max(1.0)
        };
        assert!(
            (f64::from(peak_val) - expected_peak).abs() < 0.01,
            "{in_rate}->{out_rate}: peak {peak_val} vs theoretical {expected_peak:.4}"
        );

        let span = 64.min(center).min(out.len() - 1 - center);
        let mut max_asym = 0.0_f32;
        for d in 1..=span {
            let asym = (out[center - d] - out[center + d]).abs();
            max_asym = max_asym.max(asym);
        }
        assert!(
            max_asym < 1e-6,
            "{in_rate}->{out_rate}: impulse asymmetry {max_asym:e} around center {center}"
        );
    }
}

#[test]
fn analytic_sine_snr_thd_and_frequency_accuracy_across_ratios() {
    let freqs = [197.0_f64, 1_000.0, 6_350.0, 14_500.0];
    let phase0 = 0.37_f64;

    for &(in_rate, out_rate) in STANDARD_RATIOS
        .iter()
        .chain([(44_101_u32, 48_000_u32)].iter())
    {
        let in_len = 8192_usize;
        let in_sr = f64::from(in_rate);
        let out_sr = f64::from(out_rate);

        for &hz in &freqs {
            #[allow(clippy::cast_possible_truncation)]
            let input: Vec<f32> = (0..in_len)
                .map(|i| (TAU * hz * (i as f64 / in_sr) + phase0).sin() as f32)
                .collect();

            let out = resample_mono(&input, in_rate, out_rate, ResampleConfig::balanced())
                .expect("resample_mono");
            let expected: Vec<f64> = (0..out.len())
                .map(|i| (TAU * hz * (i as f64 / out_sr) + phase0).sin())
                .collect();

            let margin = 160;
            let snr = snr_db(&out, &expected, margin);
            let min_snr = if in_rate == out_rate {
                130.0
            } else if in_rate == 44_101 {
                75.0 // linear phase interpolation over 256 oversampled phases
            } else {
                88.0
            };
            assert!(
                snr > min_snr,
                "{in_rate}->{out_rate} @ {hz} Hz: SNR {snr:.2} dB <= {min_snr} dB"
            );

            let steady = &out[margin..out.len() - margin];
            let (amp, peak_hz, thd_n_db) = measure_tone_metrics(steady, out_sr, hz);
            assert!(
                (amp - 1.0).abs() < 0.002,
                "{in_rate}->{out_rate} @ {hz} Hz: amplitude {amp} drifted from 1.0"
            );
            assert!(
                (peak_hz - hz).abs() <= 0.5,
                "{in_rate}->{out_rate} @ {hz} Hz: peak frequency {peak_hz} Hz"
            );
            let max_thd = if in_rate == 44_101 { -75.0 } else { -88.0 };
            assert!(
                thd_n_db < max_thd,
                "{in_rate}->{out_rate} @ {hz} Hz: THD+N {thd_n_db:.2} dB >= {max_thd} dB"
            );
        }
    }
}

#[test]
fn analytic_sine_sweep_chirp_tracks_continuous_phase_accurately() {
    // Linear chirp from f0 = 250 Hz to f1 = 15_000 Hz over T = 0.5 s:
    // instantaneous phase phi(t) = 2*pi*(f0*t + 0.5*(f1 - f0)/T * t^2).
    let f0 = 250.0_f64;
    let f1 = 15_000.0_f64;
    let dur = 0.5_f64;
    let chirp = |t: f64| (TAU * (f0 * t + 0.5 * (f1 - f0) / dur * t * t)).sin();

    for &(in_rate, out_rate) in STANDARD_RATIOS {
        let in_sr = f64::from(in_rate);
        let out_sr = f64::from(out_rate);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let in_len = (dur * in_sr).round() as usize;

        #[allow(clippy::cast_possible_truncation)]
        let input: Vec<f32> = (0..in_len)
            .map(|i| chirp(i as f64 / in_sr) as f32)
            .collect();

        let out = resample_mono(&input, in_rate, out_rate, ResampleConfig::balanced())
            .expect("chirp resample");
        let expected: Vec<f64> = (0..out.len()).map(|i| chirp(i as f64 / out_sr)).collect();

        let snr = snr_db(&out, &expected, 200);
        assert!(
            snr > 85.0,
            "{in_rate}->{out_rate} chirp 250..15000 Hz: SNR {snr:.2} dB <= 85 dB"
        );
    }

    // Quality tier ordering: high > balanced > fast on a challenging 17 kHz tone.
    let in_len = 8192;
    let hz = 17_000.0_f64;
    #[allow(clippy::cast_possible_truncation)]
    let input: Vec<f32> = (0..in_len)
        .map(|i| (TAU * hz * i as f64 / 44_100.0).sin() as f32)
        .collect();
    let expected: Vec<f64> = (0..output_len(in_len, 44_100, 48_000))
        .map(|i| (TAU * hz * i as f64 / 48_000.0).sin())
        .collect();

    let snr_fast = snr_db(
        &resample_mono(&input, 44_100, 48_000, ResampleConfig::fast()).unwrap(),
        &expected,
        256,
    );
    let snr_bal = snr_db(
        &resample_mono(&input, 44_100, 48_000, ResampleConfig::balanced()).unwrap(),
        &expected,
        256,
    );
    let snr_high = snr_db(
        &resample_mono(&input, 44_100, 48_000, ResampleConfig::high()).unwrap(),
        &expected,
        256,
    );
    assert!(
        snr_high > snr_bal && snr_bal > snr_fast,
        "quality tiers must improve monotonically at 17 kHz: fast={snr_fast:.1} dB, balanced={snr_bal:.1} dB, high={snr_high:.1} dB"
    );
    assert!(snr_high > 100.0, "high quality SNR {snr_high:.1} dB");
}

#[test]
fn downsampling_rejects_above_nyquist_aliasing() {
    // Frequencies strictly above output Nyquist must be attenuated to the
    // Kaiser stopband floor rather than folding back into the passband.
    for (in_rate, out_rate, stop_hz) in [
        (96_000_u32, 48_000_u32, 30_000.0_f64),
        (88_200, 44_100, 28_000.0),
        (96_000, 44_100, 27_000.0),
        (192_000, 48_000, 50_000.0),
    ] {
        let in_len = 16_384_usize;
        let in_sr = f64::from(in_rate);
        #[allow(clippy::cast_possible_truncation)]
        let input: Vec<f32> = (0..in_len)
            .map(|i| (TAU * stop_hz * i as f64 / in_sr).sin() as f32)
            .collect();

        let out = resample_mono(&input, in_rate, out_rate, ResampleConfig::balanced())
            .expect("downsample stopband");
        let margin = 256;
        let peak = out[margin..out.len() - margin]
            .iter()
            .map(|&y| y.abs())
            .fold(0.0_f32, f32::max);
        let atten_db = -20.0 * f64::from(peak.max(1e-12)).log10();
        assert!(
            atten_db > 85.0,
            "{in_rate}->{out_rate} stopband @ {stop_hz} Hz: attenuation {atten_db:.1} dB (peak {peak:e})"
        );
    }
}

#[test]
fn streaming_chunking_invariance_is_bit_exact_against_whole_buffer() {
    let len = 2048;
    // Deterministic stereo broadband signal (mixed sines + pseudo-noise).
    #[allow(clippy::cast_possible_truncation)]
    let left: Vec<f32> = (0..len)
        .map(|i| {
            let t = i as f64 / 44_100.0;
            let v = 0.5 * (TAU * 440.0 * t).sin() + 0.3 * (TAU * 5_123.0 * t).cos();
            v as f32
        })
        .collect();
    #[allow(clippy::cast_possible_truncation)]
    let right: Vec<f32> = (0..len)
        .map(|i| {
            let t = i as f64 / 44_100.0;
            let v = -0.4 * (TAU * 1_234.0 * t).sin() + 0.4 * (TAU * 9_876.0 * t).cos();
            v as f32
        })
        .collect();
    let stereo = vec![left, right];

    let chunk_patterns: &[(&str, &[usize], usize)] = &[
        ("1-sample", &[1], 64),
        ("prime-small", &[7, 13, 3, 29, 1], 128),
        ("backpressure-out-1", &[64, 17, 128], 1),
        ("backpressure-out-5", &[257, 53], 5),
        ("host-blocks", &[64, 128, 256, 512], 1024),
        ("whole-single-call", &[len], len * 4),
    ];

    for &(in_rate, out_rate) in STANDARD_RATIOS
        .iter()
        .chain([(44_101_u32, 48_000_u32)].iter())
    {
        let whole = resample_planar(&stereo, in_rate, out_rate, ResampleConfig::balanced())
            .expect("resample_planar");
        let mut resampler =
            PolyphaseResampler::new(in_rate, out_rate, 2, ResampleConfig::balanced())
                .expect("resampler");

        for &(label, in_chunks, out_cap) in chunk_patterns {
            resampler.reset();
            let streamed = stream_planar_chunked(&mut resampler, &stereo, in_chunks, out_cap);
            assert_eq!(
                streamed.len(),
                whole.len(),
                "{in_rate}->{out_rate} {label}: channel count mismatch"
            );
            for ch in 0..2 {
                assert_eq!(
                    streamed[ch].len(),
                    whole[ch].len(),
                    "{in_rate}->{out_rate} {label} ch {ch}: length mismatch"
                );
                for (i, (&s, &w)) in streamed[ch].iter().zip(whole[ch].iter()).enumerate() {
                    assert_eq!(
                        s.to_bits(),
                        w.to_bits(),
                        "{in_rate}->{out_rate} {label} ch {ch} sample {i}: streamed={s} != whole={w}"
                    );
                }
            }
        }
    }
}

#[test]
fn empty_and_tiny_inputs_match_whole_buffer_and_stay_finite() {
    for &(in_rate, out_rate) in STANDARD_RATIOS {
        // Empty buffer
        let empty = resample_mono(&[], in_rate, out_rate, ResampleConfig::balanced()).unwrap();
        assert_eq!(empty, [] as [f32; 0]);

        let mut r =
            PolyphaseResampler::new(in_rate, out_rate, 1, ResampleConfig::balanced()).unwrap();
        let mut out_buf = [0.0_f32; 64];
        let c = r.process_mono(&[], &mut out_buf).unwrap();
        assert_eq!(c.input_frames, 0);
        assert_eq!(c.output_frames, 0);
        assert_eq!(r.flush_mono(&mut out_buf).unwrap(), 0);

        // Tiny inputs strictly smaller than half_taps
        for tiny_len in [1usize, 2, 3, 5, 15, 31, 33] {
            let input: Vec<f32> = (0..tiny_len)
                .map(|i| ((i as f32 + 1.0) / (tiny_len as f32 + 1.0)) * 2.0 - 1.0)
                .collect();
            let whole =
                resample_mono(&input, in_rate, out_rate, ResampleConfig::balanced()).unwrap();
            assert_eq!(whole.len(), output_len(tiny_len, in_rate, out_rate));
            assert!(
                whole.iter().all(|x| x.is_finite()),
                "{in_rate}->{out_rate} len={tiny_len}: non-finite output"
            );

            // Streaming 1 sample at a time + flush must match whole-buffer bit-for-bit.
            r.reset();
            let streamed = stream_planar_chunked(&mut r, &[input], &[1], 3);
            assert_eq!(
                streamed[0].len(),
                whole.len(),
                "{in_rate}->{out_rate} tiny len={tiny_len}"
            );
            for (i, (&s, &w)) in streamed[0].iter().zip(whole.iter()).enumerate() {
                assert_eq!(
                    s.to_bits(),
                    w.to_bits(),
                    "{in_rate}->{out_rate} tiny len={tiny_len} idx={i}: {s} vs {w}"
                );
            }
        }
    }

    // Empty planar channel list returns empty output after validating rates.
    let empty_planar: Vec<&[f32]> = Vec::new();
    assert_eq!(
        resample_planar(&empty_planar, 44_100, 48_000, ResampleConfig::default()).unwrap(),
        Vec::<Vec<f32>>::new()
    );
    assert!(matches!(
        resample_planar(&empty_planar, 0, 48_000, ResampleConfig::default()),
        Err(ResampleError::ZeroSampleRate { .. })
    ));
}

#[test]
fn prepare_and_channel_mismatch_checks_behave_cleanly() {
    let mut r = PolyphaseResampler::new(44_100, 48_000, 2, ResampleConfig::fast()).unwrap();
    let in1 = [0.25_f32; 64];
    let mut out1 = [0.0_f32; 128];
    assert!(matches!(
        r.process_mono(&in1, &mut out1),
        Err(ResampleError::ChannelCountMismatch {
            expected: 2,
            actual: 1
        })
    ));
    assert!(matches!(
        r.flush_mono(&mut out1),
        Err(ResampleError::ChannelCountMismatch {
            expected: 2,
            actual: 1
        })
    ));

    // Re-prepare to mono 48k -> 96k and confirm clean output with no stale state.
    r.prepare(48_000, 96_000, 1, ResampleConfig::balanced())
        .unwrap();
    assert_eq!(r.in_rate(), 48_000);
    assert_eq!(r.out_rate(), 96_000);
    assert_eq!(r.channels(), 1);
    let zeros = [0.0_f32; 128];
    let mut out = vec![1.0_f32; r.max_output_frames(zeros.len())];
    let c = r.process_mono(&zeros, &mut out).unwrap();
    assert!(out[..c.output_frames].iter().all(|&y| y == 0.0));
}

#[test]
fn streaming_process_flush_and_reset_perform_zero_allocations() {
    // Prime SIMD tier detection before measuring audio-thread allocations.
    moose_simd::initialize();

    for (in_rate, out_rate) in [
        (44_100_u32, 48_000_u32),
        (48_000, 44_100),
        (48_000, 96_000),
        (48_000, 48_000),
        (44_101, 48_000),
    ] {
        let mut stereo =
            PolyphaseResampler::new(in_rate, out_rate, 2, ResampleConfig::balanced()).unwrap();
        let mut mono =
            PolyphaseResampler::new(in_rate, out_rate, 1, ResampleConfig::balanced()).unwrap();

        let in_l = [0.25_f32; 128];
        let in_r = [-0.25_f32; 128];
        let max_out = stereo.max_output_frames(128);
        let mut out_l = vec![0.0_f32; max_out];
        let mut out_r = vec![0.0_f32; max_out];
        let mut out_m = vec![0.0_f32; max_out];

        let allocs = crate::count_allocs(|| {
            for _ in 0..8 {
                let c = stereo
                    .process_planar(
                        &[&in_l[..], &in_r[..]],
                        &mut [&mut out_l[..], &mut out_r[..]],
                    )
                    .unwrap();
                std::hint::black_box(c);
                let cm = mono.process_mono(&in_l, &mut out_m).unwrap();
                std::hint::black_box(cm);
            }
            while stereo
                .flush_planar(&mut [&mut out_l[..], &mut out_r[..]])
                .unwrap()
                > 0
            {}
            while mono.flush_mono(&mut out_m).unwrap() > 0 {}
            stereo.reset();
            mono.reset();
        });

        assert_eq!(
            allocs, 0,
            "{in_rate}->{out_rate}: streaming resampler allocated {allocs} time(s) on RT path"
        );
    }
}

#[test]
fn all_simd_tiers_agree_on_resampled_audio() {
    #[allow(clippy::cast_possible_truncation)]
    let input: Vec<f32> = (0..1024_usize)
        .map(|i| {
            let t = i as f64 / 44_100.0;
            let v = 0.6 * (TAU * 1_000.0 * t).sin() + 0.3 * (TAU * 7_500.0 * t).cos();
            v as f32
        })
        .collect();

    let baseline = with_tier(Tier::Baseline, || {
        resample_mono(&input, 44_100, 48_000, ResampleConfig::balanced()).unwrap()
    });
    let baseline_interp = with_tier(Tier::Baseline, || {
        resample_mono(&input, 44_101, 48_000, ResampleConfig::balanced()).unwrap()
    });

    for tier in Tier::available() {
        if tier == Tier::Baseline {
            continue;
        }
        let got = with_tier(tier, || {
            resample_mono(&input, 44_100, 48_000, ResampleConfig::balanced()).unwrap()
        });
        let max_diff = baseline
            .iter()
            .zip(&got)
            .map(|(&a, &b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_diff < 1e-6,
            "tier {tier:?} exact mode diverged from baseline by {max_diff:e}"
        );

        let got_interp = with_tier(tier, || {
            resample_mono(&input, 44_101, 48_000, ResampleConfig::balanced()).unwrap()
        });
        let max_diff_interp = baseline_interp
            .iter()
            .zip(&got_interp)
            .map(|(&a, &b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_diff_interp < 1e-6,
            "tier {tier:?} interp mode diverged from baseline by {max_diff_interp:e}"
        );
    }
}
