//! Pre-vectorization vs. post-vectorization benchmarks for the
//! moose SIMD-friendly DSP work.
//!
//! Five benchmark groups (zero-dependency `std::time::Instant` harness):
//!
//! 1. **`smoother_traffic`** - measures the cost of reading a smoothed
//!    parameter per-sample ([`ParamSmoother::next`]) vs. per-block
//!    ([`ParamSmoother::next_into`]) across N in {8, 16, 32, 64, 128}.
//!
//! 2. **`gain_inner_loop`** - end-to-end "single audio block of a gain
//!    plugin". Pre-vec walks samples in the outer loop with
//!    per-sample smoothing and a per-channel scalar multiply. Post-vec uses
//!    [`AudioBuffer::chunks_mut`] + [`ParamSmoother::next_into`] +
//!    [`moose_simd::ops::mul_block`].
//!
//! 3. **`trim_block`** - pure-trim single smoothed scalar across a block.
//!
//! 4. **`simd_ops_scalar_vs_dispatched`** - apples-to-apples for the
//!    `moose_simd` ops themselves (`*_scalar` vs runtime-dispatched).
//!
//! 5. **`gain_vs_gain_simd`** - `gain` vs `gain_simd_fast` vs
//!    `gain_simd_slow` mirrored from the example plugins.
//!
//! Run with `cargo bench -p moose-simd` (or `cargo test -p moose-simd
//! --benches` for smoke mode). `MOOSE_SIMD=baseline` (or
//! `avx2`) caps the dispatched tier to compare instruction sets.
#![allow(clippy::cast_precision_loss)]

use std::hint::black_box;
use std::time::{Duration, Instant};

use moose_core::buffer::{AudioBuffer, ChunkItem};
use moose_params::{
    FloatParam, FloatParamReadF32, ParamFlags, ParamInfo, ParamRange, ParamSmoother, ParamUnit,
    ParamValueKind, SmoothingStyle,
};
use moose_simd::{math, ops};

// ---------------------------------------------------------------------------
// Minimal zero-dep benchmark runner.
// ---------------------------------------------------------------------------

struct Runner {
    smoke: bool,
    filter: Option<String>,
    ran: usize,
}

impl Runner {
    fn from_args() -> Self {
        let mut bench_flag = false;
        let mut filter = None;
        for arg in std::env::args().skip(1) {
            if arg == "--bench" {
                bench_flag = true;
            } else if !arg.starts_with('-') && filter.is_none() {
                filter = Some(arg);
            }
        }
        // `cargo bench` compiles in release and passes `--bench`; `cargo test --benches`
        // omits `--bench` (and compiles debug), so run fast smoke mode unless benchmarking.
        let smoke = !bench_flag || cfg!(debug_assertions);
        Self {
            smoke,
            filter,
            ran: 0,
        }
    }

    fn bench(&mut self, group: &str, name: &str, elements: usize, mut f: impl FnMut()) {
        let full = format!("{group}/{name}");
        if let Some(ref flt) = self.filter
            && !full.contains(flt.as_str())
        {
            return;
        }
        self.ran += 1;

        if self.smoke {
            for _ in 0..2 {
                f();
            }
            return;
        }

        // Warmup for ~10 ms (bounded to avoid spinning on fast ops).
        let warm_start = Instant::now();
        let mut warm_iters: usize = 0;
        while warm_start.elapsed() < Duration::from_millis(10) && warm_iters < 50_000 {
            f();
            warm_iters += 1;
        }
        let warm_elapsed = warm_start.elapsed().as_secs_f64().max(1e-9);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to finite positive integer range 100..=2_000_000"
        )]
        let target_iters =
            ((0.15 / warm_elapsed) * warm_iters as f64).clamp(100.0, 2_000_000.0) as usize;

        let mut best_ns = f64::INFINITY;
        for _ in 0..5 {
            let t = Instant::now();
            for _ in 0..target_iters {
                f();
            }
            let ns_per_iter = t.elapsed().as_nanos() as f64 / target_iters as f64;
            best_ns = best_ns.min(ns_per_iter);
        }
        let gelem_s = if best_ns > 0.0 {
            elements as f64 / best_ns
        } else {
            f64::INFINITY
        };
        println!("{full:<52} {best_ns:>10.2} ns/iter  ({gelem_s:>6.3} Gelem/s)");
    }
}

// ---------------------------------------------------------------------------
// Helpers shared across groups.
// ---------------------------------------------------------------------------

const SR: f64 = 48_000.0;

fn make_param_and_smoother() -> (FloatParam, ParamSmoother) {
    let info = ParamInfo {
        id: 0,
        name: "test",
        short_name: "test",
        unit: ParamUnit::None,
        group: "",
        range: ParamRange::Linear {
            min: -60.0,
            max: 6.0,
        },
        default_plain: 0.0,
        flags: ParamFlags::AUTOMATABLE,
        kind: ParamValueKind::Float,
        midi_map: None,
        midi_channel: None,
    };
    let p = FloatParam::new(Box::leak(Box::new(info)), SmoothingStyle::Exponential(5.0));
    p.set_sample_rate(SR);
    let mut s = ParamSmoother::default();
    s.reset(&p, SR);
    // Walk the target off the default so reads aren't all
    // returning the snap value.
    p.set_value(3.0);
    (p, s)
}

// ---------------------------------------------------------------------------
// Group 1: smoother traffic (per-sample vs per-block).
// ---------------------------------------------------------------------------

fn bench_smoother_traffic(r: &mut Runner) {
    for &block in &[8_usize, 16, 32, 64, 128] {
        let (p, mut s) = make_param_and_smoother();
        r.bench(
            "smoother_traffic",
            &format!("per_sample_next/{block}"),
            block,
            || {
                let mut acc = 0.0_f32;
                for _ in 0..block {
                    acc += s.next(&p);
                }
                black_box(acc);
            },
        );

        let (p, mut s) = make_param_and_smoother();
        let mut buf = vec![0.0_f32; block];
        r.bench(
            "smoother_traffic",
            &format!("next_into/{block}"),
            block,
            || {
                s.next_into(&p, &mut buf);
                black_box(&buf);
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Group 2: gain inner loop (pre-vec vs post-vec).
// ---------------------------------------------------------------------------

const FRAMES: usize = 512;
const CHANS: usize = 2;

#[inline]
fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

fn pre_vec_gain(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    gain_p: &FloatParam,
    gain_s: &mut ParamSmoother,
    pan_p: &FloatParam,
    pan_s: &mut ParamSmoother,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);
    for i in 0..buf.num_samples() {
        let gain_db = gain_s.next(gain_p);
        let pan = pan_s.next(pan_p);
        let lin = db_to_linear(gain_db);
        let gl = lin * (1.0 - pan.max(0.0));
        let gr = lin * (1.0 + pan.min(0.0));
        for ch in 0..buf.channels() {
            let (inp, out) = buf.io(ch);
            let g = if ch == 0 { gl } else { gr };
            out[i] = inp[i] * g;
        }
    }
}

const POST_VEC_N: usize = 32;

fn post_vec_gain(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    gain_p: &FloatParam,
    gain_s: &mut ParamSmoother,
    pan_p: &FloatParam,
    pan_s: &mut ParamSmoother,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);

    let mut gain_db = [0.0_f32; FRAMES];
    let mut pan = [0.0_f32; FRAMES];
    gain_s.next_into(gain_p, &mut gain_db);
    pan_s.next_into(pan_p, &mut pan);

    let mut g_l = [0.0_f32; FRAMES];
    let mut g_r = [0.0_f32; FRAMES];
    for i in 0..FRAMES {
        let lin = db_to_linear(gain_db[i]);
        g_l[i] = lin * (1.0 - pan[i].max(0.0));
        g_r[i] = lin * (1.0 + pan[i].min(0.0));
    }

    let mut chunks = buf.chunks_mut::<POST_VEC_N>();
    while let Some(chunk) = chunks.next() {
        match chunk {
            ChunkItem::Full {
                ch,
                sample,
                inp,
                out,
            } => {
                let g = if ch == 0 {
                    &g_l[sample..sample + POST_VEC_N]
                } else {
                    &g_r[sample..sample + POST_VEC_N]
                };
                ops::mul_block(out, inp, g);
            }
            ChunkItem::Tail {
                ch,
                sample,
                inp,
                out,
            } => {
                let len = inp.len();
                let g = if ch == 0 {
                    &g_l[sample..sample + len]
                } else {
                    &g_r[sample..sample + len]
                };
                ops::mul_block(out, inp, g);
            }
        }
    }
}

fn bench_gain_inner_loop(r: &mut Runner) {
    let elems = FRAMES * CHANS;
    let inp: Vec<Vec<f32>> = (0..CHANS)
        .map(|_| (0..FRAMES).map(|i| (i as f32) * 1e-4).collect())
        .collect();

    let (gain_p, mut gain_s) = make_param_and_smoother();
    let (pan_p, mut pan_s) = make_param_and_smoother();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("gain_inner_loop", "pre_vec", elems, || {
        pre_vec_gain(&inp, &mut out, &gain_p, &mut gain_s, &pan_p, &mut pan_s);
        black_box(&out);
    });

    let (gain_p, mut gain_s) = make_param_and_smoother();
    let (pan_p, mut pan_s) = make_param_and_smoother();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("gain_inner_loop", "post_vec", elems, || {
        post_vec_gain(&inp, &mut out, &gain_p, &mut gain_s, &pan_p, &mut pan_s);
        black_box(&out);
    });
}

// ---------------------------------------------------------------------------
// Group 3: moose-simd ops, scalar vs dispatched.
// ---------------------------------------------------------------------------

fn bench_simd_ops_scalar_vs_dispatched(r: &mut Runner) {
    moose_simd::initialize();
    for &n in &[32_usize, 128, 512] {
        let a: Vec<f32> = (0..n).map(|i| (i as f32) * 0.001).collect();
        let b: Vec<f32> = (0..n).map(|i| (i as f32) * -0.002).collect();

        let mut buf = vec![0.0_f32; n];
        r.bench(
            "simd_ops_scalar_vs_dispatched",
            &format!("gain_block_scalar/{n}"),
            n,
            || {
                buf.copy_from_slice(&a[..n]);
                ops::gain_block_scalar(&mut buf, 0.75);
                black_box(&buf);
            },
        );
        r.bench(
            "simd_ops_scalar_vs_dispatched",
            &format!("gain_block_dispatched/{n}"),
            n,
            || {
                buf.copy_from_slice(&a[..n]);
                ops::gain_block(&mut buf, 0.75);
                black_box(&buf);
            },
        );

        let mut out = vec![0.0_f32; n];
        r.bench(
            "simd_ops_scalar_vs_dispatched",
            &format!("mul_block_scalar/{n}"),
            n,
            || {
                ops::mul_block_scalar(&mut out, &a[..n], &b[..n]);
                black_box(&out);
            },
        );
        r.bench(
            "simd_ops_scalar_vs_dispatched",
            &format!("mul_block_dispatched/{n}"),
            n,
            || {
                ops::mul_block(&mut out, &a[..n], &b[..n]);
                black_box(&out);
            },
        );

        r.bench(
            "simd_ops_scalar_vs_dispatched",
            &format!("mix_block_scalar/{n}"),
            n,
            || {
                ops::mix_block_scalar(&mut out, &a[..n], 0.5, &b[..n], 0.25);
                black_box(&out);
            },
        );
        r.bench(
            "simd_ops_scalar_vs_dispatched",
            &format!("mix_block_dispatched/{n}"),
            n,
            || {
                ops::mix_block(&mut out, &a[..n], 0.5, &b[..n], 0.25);
                black_box(&out);
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Group 4: pure-trim gain (single smoothed scalar across a block).
// ---------------------------------------------------------------------------

fn pre_vec_trim(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    trim_p: &FloatParam,
    trim_s: &mut ParamSmoother,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);
    for i in 0..buf.num_samples() {
        let g = trim_s.next(trim_p);
        for ch in 0..buf.channels() {
            let (inp, out) = buf.io(ch);
            out[i] = inp[i] * g;
        }
    }
}

fn post_vec_trim(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    trim_p: &FloatParam,
    trim_s: &mut ParamSmoother,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);
    let mut g_env = [0.0_f32; FRAMES];
    trim_s.next_into(trim_p, &mut g_env);
    let mut chunks = buf.chunks_mut::<POST_VEC_N>();
    while let Some(chunk) = chunks.next() {
        match chunk {
            ChunkItem::Full {
                sample, inp, out, ..
            } => {
                ops::mul_block(out, inp, &g_env[sample..sample + POST_VEC_N]);
            }
            ChunkItem::Tail {
                sample, inp, out, ..
            } => {
                let len = inp.len();
                ops::mul_block(out, inp, &g_env[sample..sample + len]);
            }
        }
    }
}

fn bench_trim_block(r: &mut Runner) {
    let elems = FRAMES * CHANS;
    let inp: Vec<Vec<f32>> = (0..CHANS)
        .map(|_| (0..FRAMES).map(|i| (i as f32) * 1e-4).collect())
        .collect();

    let (trim, mut trim_s) = make_param_and_smoother();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("trim_block", "pre_vec", elems, || {
        pre_vec_trim(&inp, &mut out, &trim, &mut trim_s);
        black_box(&out);
    });

    let (trim, mut trim_s) = make_param_and_smoother();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("trim_block", "post_vec", elems, || {
        post_vec_trim(&inp, &mut out, &trim, &mut trim_s);
        black_box(&out);
    });
}

// ---------------------------------------------------------------------------
// Group 5: gain vs gain-simd, mirrored from the actual plugin code.
// ---------------------------------------------------------------------------

fn naive_gain_process(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    gain_p: &FloatParam,
    gain_s: &mut ParamSmoother,
    pan_p: &FloatParam,
    pan_s: &mut ParamSmoother,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);
    for i in 0..buf.num_samples() {
        let gain_db = gain_s.next(gain_p);
        let pan = pan_s.next(pan_p);
        let gain_linear = db_to_linear(gain_db);
        let gain_l = gain_linear * (1.0 - pan.max(0.0));
        let gain_r = gain_linear * (1.0 + pan.min(0.0));
        for ch in 0..buf.channels() {
            let (inp, out) = buf.io(ch);
            let g = if ch == 0 { gain_l } else { gain_r };
            out[i] = inp[i] * g;
        }
    }
}

fn simd_fast_gain_process(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    gain_p: &FloatParam,
    pan_p: &FloatParam,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);
    let gain_db = gain_p.value();
    let pan = pan_p.value();
    let lin = db_to_linear(gain_db);
    let gl = lin * (1.0 - pan.max(0.0));
    let gr = lin * (1.0 + pan.min(0.0));
    for ch in 0..buf.channels() {
        let g = if ch == 0 { gl } else { gr };
        let (inp_ch, out_ch) = buf.io(ch);
        ops::scale_block(out_ch, inp_ch, g);
    }
}

fn simd_slow_gain_process(
    inp: &[Vec<f32>],
    out: &mut [Vec<f32>],
    gain_p: &FloatParam,
    gain_s: &mut ParamSmoother,
    pan_p: &FloatParam,
    pan_s: &mut ParamSmoother,
) {
    let input_refs: Vec<&[f32]> = inp.iter().map(Vec::as_slice).collect();
    let mut output_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buf = AudioBuffer::from_slices_checked(&input_refs[..], &mut output_refs[..], FRAMES);
    let n = buf.num_samples();
    let mut gain_db = [0.0_f32; FRAMES];
    let mut pan = [0.0_f32; FRAMES];
    gain_s.next_into(gain_p, &mut gain_db);
    pan_s.next_into(pan_p, &mut pan);

    let mut lin = [0.0_f32; FRAMES];
    math::db_to_linear_block(&mut lin[..n], &gain_db[..n]);

    let mut g_l = [0.0_f32; FRAMES];
    let mut g_r = [0.0_f32; FRAMES];
    for i in 0..n {
        g_l[i] = lin[i] * (1.0 - pan[i].max(0.0));
        g_r[i] = lin[i] * (1.0 + pan[i].min(0.0));
    }

    let mut chunks = buf.chunks_mut::<POST_VEC_N>();
    while let Some(chunk) = chunks.next() {
        match chunk {
            ChunkItem::Full {
                ch,
                sample,
                inp,
                out,
            } => {
                let g = if ch == 0 {
                    &g_l[sample..sample + POST_VEC_N]
                } else {
                    &g_r[sample..sample + POST_VEC_N]
                };
                ops::mul_block(out, inp, g);
            }
            ChunkItem::Tail {
                ch,
                sample,
                inp,
                out,
            } => {
                let len = inp.len();
                let g = if ch == 0 {
                    &g_l[sample..sample + len]
                } else {
                    &g_r[sample..sample + len]
                };
                ops::mul_block(out, inp, g);
            }
        }
    }
}

fn make_converged_param() -> FloatParam {
    let (p, _) = make_param_and_smoother();
    p.snap_smoother();
    p
}

fn bench_gain_vs_gain_simd(r: &mut Runner) {
    let elems = FRAMES * CHANS;
    let inp: Vec<Vec<f32>> = (0..CHANS)
        .map(|_| (0..FRAMES).map(|i| (i as f32) * 1e-4).collect())
        .collect();

    let (gain_p, mut gain_s) = make_param_and_smoother();
    let (pan_p, mut pan_s) = make_param_and_smoother();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("gain_vs_gain_simd", "gain", elems, || {
        naive_gain_process(&inp, &mut out, &gain_p, &mut gain_s, &pan_p, &mut pan_s);
        black_box(&out);
    });

    let gain_p = make_converged_param();
    let pan_p = make_converged_param();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("gain_vs_gain_simd", "gain_simd_fast", elems, || {
        simd_fast_gain_process(&inp, &mut out, &gain_p, &pan_p);
        black_box(&out);
    });

    let (gain_p, mut gain_s) = make_param_and_smoother();
    let (pan_p, mut pan_s) = make_param_and_smoother();
    let mut out: Vec<Vec<f32>> = (0..CHANS).map(|_| vec![0.0; FRAMES]).collect();
    r.bench("gain_vs_gain_simd", "gain_simd_slow", elems, || {
        simd_slow_gain_process(&inp, &mut out, &gain_p, &mut gain_s, &pan_p, &mut pan_s);
        black_box(&out);
    });
}

fn main() {
    let mut runner = Runner::from_args();
    bench_smoother_traffic(&mut runner);
    bench_gain_inner_loop(&mut runner);
    bench_trim_block(&mut runner);
    bench_simd_ops_scalar_vs_dispatched(&mut runner);
    bench_gain_vs_gain_simd(&mut runner);
    if runner.smoke {
        println!("audio_ops bench smoke: {} benchmarks ok", runner.ran);
    }
}
