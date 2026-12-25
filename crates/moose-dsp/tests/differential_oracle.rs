//! Differential DSP Oracle: independent textbook `f64` scalar references vs
//! `moose-dsp` / `moose-simd` runtime-dispatched SIMD kernels.
//!
//! Covers every available CPU `Tier`, non-lane-multiple lengths (`0, 1, 3, 7,
//! 13, 15, 16, 17, 64, 257`), edge sample rates (`8 kHz .. 192 kHz`), and
//! subnormal/denormal bursts with zero randomness flakes (seeded `SplitMix64`).

#![allow(
    clippy::cast_possible_truncation,
    reason = "f32 differential references explicitly round independent f64 oracle outputs"
)]

use core::f64::consts::{FRAC_1_SQRT_2, SQRT_2, TAU};

use moose_dsp::biquad::{BiquadBank, Coeffs, Side, cookbook};
use moose_dsp::svf::{SvfBank, SvfCoeffs};
use moose_simd::{Tier, math, ops, with_tier};

const LENGTHS: &[usize] = &[0, 1, 3, 7, 13, 15, 16, 17, 64, 257];
const SAMPLE_RATES: &[f64] = &[8_000.0, 22_050.0, 44_100.0, 48_000.0, 96_000.0, 192_000.0];

/// Deterministic seeded PRNG (`SplitMix64`) so oracle suites never flake.
struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[-1.0, 1.0]` with periodic denormal/subnormal injections.
    fn next_audio_sample(&mut self, idx: usize) -> f32 {
        match idx % 29 {
            5 => f32::from_bits(1),
            11 => -f32::from_bits(1),
            17 => f32::MIN_POSITIVE * 0.5,
            23 => -f32::MIN_POSITIVE * 0.25,
            _ => {
                // 24-bit mantissa precision in [-1, 1]
                let bits = (self.next_u64() >> 40) as u32;
                let unit = f64::from(bits) / f64::from((1u32 << 24) - 1);
                (unit * 2.0 - 1.0) as f32
            }
        }
    }
}

fn ulps32(a: f32, b: f32) -> u64 {
    let ord = |x: f32| {
        let i = x.to_bits().cast_signed();
        i64::from(if i < 0 { i32::MIN.wrapping_sub(i) } else { i })
    };
    (ord(a) - ord(b)).unsigned_abs()
}

/// Independent textbook `f64` Direct-Form II Transposed biquad reference.
fn oracle_biquad_df2t_f64(c: Coeffs<f64>, input: &[f32]) -> Vec<f64> {
    let (mut z1, mut z2) = (0.0_f64, 0.0_f64);
    let mut out = Vec::with_capacity(input.len());
    for &sample in input {
        let x = f64::from(sample);
        let y = c.b0 * x + z1;
        z1 = c.b1 * x - c.a1 * y + z2;
        z2 = c.b2 * x - c.a2 * y;
        out.push(y);
    }
    out
}

/// Independent textbook `f64` Zavalishin/Cytomic TPT SVF lowpass reference.
fn oracle_svf_lowpass_f64(hz: f64, k: f64, sr: f64, input: &[f32]) -> Vec<f64> {
    let g = (core::f64::consts::PI * hz / sr).tan();
    let a1 = 1.0 / (1.0 + g * (g + k));
    let a2 = g * a1;
    let a3 = g * a2;
    let (mut ic1, mut ic2) = (0.0_f64, 0.0_f64);
    let mut out = Vec::with_capacity(input.len());
    for &sample in input {
        let x = f64::from(sample);
        let v3 = x - ic2;
        let v1 = a1 * ic1 + a2 * v3;
        let v2 = ic2 + a2 * ic1 + a3 * v3;
        ic1 = 2.0 * v1 - ic1;
        ic2 = 2.0 * v2 - ic2;
        out.push(v2);
    }
    out
}

fn coeffs_f64_to_f32(c: Coeffs<f64>) -> Coeffs<f32> {
    Coeffs {
        b0: c.b0 as f32,
        b1: c.b1 as f32,
        b2: c.b2 as f32,
        a1: c.a1 as f32,
        a2: c.a2 as f32,
    }
}

#[test]
fn biquad_bank_simd_matches_f64_scalar_oracle_across_rates_lengths_and_denormals() {
    for &sr in SAMPLE_RATES {
        // Four distinct cookbook filter designs well below Nyquist across 8..192 kHz.
        let freqs = [sr * 0.04, sr * 0.12, sr * 0.25, sr * 0.36];
        let qs = [FRAC_1_SQRT_2, 1.5, 2.0, 0.9];
        let mut c64 = [Coeffs::<f64>::default(); 4];
        for lane in 0..4 {
            let w = TAU * freqs[lane] / sr;
            let cos = w.cos();
            let sin = w.sin();
            let alpha = sin / (2.0 * qs[lane]);
            c64[lane] = match lane {
                0 => cookbook::low_pass(cos, alpha),
                1 => cookbook::high_pass(cos, alpha),
                2 => cookbook::bell(cos, alpha, 10f64.powf(4.5 / 40.0)),
                _ => cookbook::shelf(cos, alpha, 10f64.powf(-3.0 / 40.0), Side::Low),
            };
        }
        let c32: [Coeffs<f32>; 4] = core::array::from_fn(|l| coeffs_f64_to_f32(c64[l]));

        for &len in LENGTHS {
            let mut rng = SplitMix64::new(0xB10A_D000 ^ (sr.to_bits()) ^ (len as u64));
            let inputs: [Vec<f32>; 4] =
                core::array::from_fn(|_| (0..len).map(|i| rng.next_audio_sample(i)).collect());
            let oracle: [Vec<f64>; 4] =
                core::array::from_fn(|l| oracle_biquad_df2t_f64(c64[l], &inputs[l]));

            let mut scalar_baseline: Option<[Vec<u32>; 4]> = None;
            for tier in Tier::available() {
                with_tier(tier, || {
                    let mut bank = BiquadBank::<f32, 4>::new(c32);
                    let mut ch = inputs.clone();
                    let [ch0, ch1, ch2, ch3] = &mut ch;
                    bank.process_block_planar(&mut [ch0, ch1, ch2, ch3]);

                    for lane in 0..4 {
                        for (i, (&got, &want)) in ch[lane].iter().zip(&oracle[lane]).enumerate() {
                            assert!(
                                got.is_finite(),
                                "non-finite biquad output: tier={tier:?} sr={sr} len={len} lane={lane} i={i}"
                            );
                            let err = (f64::from(got) - want).abs();
                            assert!(
                                err <= 5e-5,
                                "biquad oracle drift: tier={tier:?} sr={sr} len={len} lane={lane} i={i} got={got} want={want} err={err:e}"
                            );
                        }
                    }

                    let bits: [Vec<u32>; 4] =
                        core::array::from_fn(|l| ch[l].iter().map(|v| v.to_bits()).collect());
                    if let Some(ref base) = scalar_baseline {
                        assert_eq!(
                            &bits, base,
                            "SIMD tier {tier:?} diverged from baseline bits at sr={sr} len={len}"
                        );
                    } else {
                        scalar_baseline = Some(bits);
                    }
                });
            }
        }
    }
}

#[test]
fn svf_bank_simd_matches_f64_scalar_oracle_across_rates_lengths_and_denormals() {
    for &sr in SAMPLE_RATES {
        let tune: [(f64, f64); 4] = [
            (sr * 0.03, SQRT_2),
            (sr * 0.11, FRAC_1_SQRT_2),
            (sr * 0.22, 0.5),
            (sr * 0.35, 1.0),
        ];
        let coeffs: [SvfCoeffs<f32>; 4] =
            core::array::from_fn(|l| SvfCoeffs::new(tune[l].0 as f32, tune[l].1 as f32, sr as f32));

        for &len in LENGTHS {
            let mut rng = SplitMix64::new(0x5F00_1234 ^ sr.to_bits() ^ (len as u64));
            let inputs: [Vec<f32>; 4] =
                core::array::from_fn(|_| (0..len).map(|i| rng.next_audio_sample(i)).collect());
            let oracle: [Vec<f64>; 4] = core::array::from_fn(|l| {
                oracle_svf_lowpass_f64(tune[l].0, tune[l].1, sr, &inputs[l])
            });

            for tier in Tier::available() {
                with_tier(tier, || {
                    let mut bank = SvfBank::<f32, 4>::new(coeffs);
                    let mut ch = inputs.clone();
                    let [ch0, ch1, ch2, ch3] = &mut ch;
                    bank.process_block_planar(&mut [ch0, ch1, ch2, ch3], |o| o.low);

                    for lane in 0..4 {
                        for (i, (&got, &want)) in ch[lane].iter().zip(&oracle[lane]).enumerate() {
                            assert!(
                                got.is_finite(),
                                "non-finite svf output: tier={tier:?} sr={sr} len={len} lane={lane} i={i}"
                            );
                            let err = (f64::from(got) - want).abs();
                            assert!(
                                err <= 1e-4,
                                "svf oracle drift: tier={tier:?} sr={sr} len={len} lane={lane} i={i} got={got} want={want} err={err:e}"
                            );
                        }
                    }
                });
            }
        }
    }
}

#[test]
fn simd_math_and_block_ops_match_f64_oracle_on_non_lane_lengths_and_subnormals() {
    const SENTINEL: f32 = -1234.5;
    let gain_f32: f32 = 0.375;
    let gain_f64 = f64::from(gain_f32);

    for &len in LENGTHS {
        let mut rng = SplitMix64::new(0xD590_0001 ^ (len as u64));
        let mut db_in = Vec::with_capacity(len);
        let mut audio_in = Vec::with_capacity(len);
        let mut base_dst = Vec::with_capacity(len + 3);
        for i in 0..len {
            let s = rng.next_audio_sample(i);
            audio_in.push(s);
            db_in.push(if i % 13 == 0 { s } else { s * 48.0 });
            base_dst.push(rng.next_audio_sample(i + 7));
        }
        // Guard tail elements past `len` to verify SIMD kernels never over-write tails.
        base_dst.extend_from_slice(&[SENTINEL, SENTINEL, SENTINEL]);

        let ref_db: Vec<f32> = db_in
            .iter()
            .map(|&x| 10f64.powf(f64::from(x) / 20.0) as f32)
            .collect();
        let ref_tanh: Vec<f32> = audio_in
            .iter()
            .map(|&x| f64::from(x).tanh() as f32)
            .collect();
        let ref_scale: Vec<f32> = audio_in
            .iter()
            .map(|&x| (f64::from(x) * gain_f64) as f32)
            .collect();
        let ref_mac_f64: Vec<f64> = base_dst[..len]
            .iter()
            .zip(&audio_in)
            .map(|(&d, &s)| f64::from(s).mul_add(gain_f64, f64::from(d)))
            .collect();

        for tier in Tier::available() {
            with_tier(tier, || {
                // db_to_linear_block (<= 2 ULP bound across exp2(db * log2(10)/20) tiers)
                let mut out = vec![SENTINEL; len + 3];
                math::db_to_linear_block(&mut out[..len], &db_in);
                for (i, (&got, &want)) in out[..len].iter().zip(&ref_db).enumerate() {
                    assert!(
                        ulps32(got, want) <= 2,
                        "db_to_linear {tier:?} len={len} [{i}] x={}: got={got:e} want={want:e}",
                        db_in[i]
                    );
                }
                assert_eq!(&out[len..], &[SENTINEL, SENTINEL, SENTINEL]);

                // tanh_block (<= 2 ULP documented bound)
                let mut out_tanh = vec![SENTINEL; len + 3];
                math::tanh_block(&mut out_tanh[..len], &audio_in);
                for (i, (&got, &want)) in out_tanh[..len].iter().zip(&ref_tanh).enumerate() {
                    assert!(
                        ulps32(got, want) <= 2,
                        "tanh {tier:?} len={len} [{i}] x={}: got={got:e} want={want:e}",
                        audio_in[i]
                    );
                }
                assert_eq!(&out_tanh[len..], &[SENTINEL, SENTINEL, SENTINEL]);

                // scale_block (bit-exact IEEE multiplication)
                let mut out_scale = vec![SENTINEL; len + 3];
                ops::scale_block(&mut out_scale[..len], &audio_in, gain_f32);
                for (i, (&got, &want)) in out_scale[..len].iter().zip(&ref_scale).enumerate() {
                    assert_eq!(
                        got.to_bits(),
                        want.to_bits(),
                        "scale {tier:?} len={len} [{i}]"
                    );
                }
                assert_eq!(&out_scale[len..], &[SENTINEL, SENTINEL, SENTINEL]);

                // mac_block: exact IEEE-754 error bound accounting for unfused SSE2 vs FMA cancellation
                let mut out_mac = base_dst.clone();
                ops::mac_block(&mut out_mac[..len], &audio_in, gain_f32);
                for (i, (&got, &want_f64)) in out_mac[..len].iter().zip(&ref_mac_f64).enumerate() {
                    let scale = (f64::from(base_dst[i]).abs()
                        + f64::from(audio_in[i]).abs() * gain_f64)
                        .max(f64::from(f32::MIN_POSITIVE));
                    let bound = f64::from(f32::EPSILON) * scale;
                    let err = (f64::from(got) - want_f64).abs();
                    assert!(
                        err <= bound,
                        "mac {tier:?} len={len} [{i}]: got={got:e} want={want_f64:e} err={err:e} bound={bound:e}"
                    );
                }
                assert_eq!(&out_mac[len..], &[SENTINEL, SENTINEL, SENTINEL]);
            });
        }
    }
}
