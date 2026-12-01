#![allow(
    clippy::float_cmp,
    clippy::cast_lossless,
    clippy::many_single_char_names
)]

use super::*;

const RATE: f64 = 48_000.0;

/// A wrapping mono source read by linear interpolation.
struct Table(Vec<f32>);

impl GrainSource<()> for Table {
    fn read(&mut self, g: &mut Grain<()>, out: &mut [[f32; 2]]) -> u32 {
        let n = self.0.len() as f64;
        for o in out {
            let p = g.pos.rem_euclid(n);
            let i = p as usize % self.0.len();
            let j = (i + 1) % self.0.len();
            let t = (p - p.floor()) as f32;
            let v = self.0[i] + (self.0[j] - self.0[i]) * t;
            *o = [v, v];
            g.pos += g.step;
        }
        0
    }
}

/// White noise from a hash of the frame number, in `-1..1`.
fn noise(n: u64) -> f32 {
    let mut x = n.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x >> 40) as f32 / (1u64 << 23) as f32 - 1.0
}

fn noise_table() -> Table {
    Table((0..2 * RATE as u64).map(noise).collect())
}

struct Cloud<E> {
    rate_per_frame: f32,
    len: u32,
    scatter: Scatter,
    jitter: f32,
    env: E,
}

/// `frames` of a cloud over `src`, `block` frames at a time, at `level_norm`.
fn render<E: Envelope, const N: usize>(
    src: &mut Table,
    c: &Cloud<E>,
    block: usize,
    frames: usize,
) -> Vec<[f32; 2]> {
    let mut pool = Pool::<(), N>::default();
    let mut sched = Scheduler::new();
    let mut rng = Rng::default();
    rng.seed(0x5eed);
    let period = 1.0 / f64::from(capped_rate(c.rate_per_frame, c.len, N));
    let norm = level_norm(c.rate_per_frame, c.len, N);
    let span = src.0.len() as f64;
    let mut out = vec![[0.0; 2]; frames];
    for chunk in out.chunks_mut(block) {
        render_cloud(&mut pool, &mut sched, src, c.env, chunk, |_, _| {
            let s = c.scatter.draw(&mut rng);
            let dir = if s.reverse { -1.0 } else { 1.0 };
            let g = Grain {
                pos: span * (0.25 + f64::from(s.offset)),
                step: dir * 2f64.powf(f64::from(s.semitones) / 12.0),
                age: 0,
                len: c.len,
                gain: pan_gains(s.pan).map(|v| v * s.level * norm),
                extra: (),
            };
            let jitter = 1.0 + f64::from(c.jitter * rng.bipolar());
            (Some(g), period * jitter)
        });
    }
    out
}

#[test]
fn envelopes_open_and_close_at_zero_and_peak_in_the_middle() {
    let mut table = [0.0; DRAWN_STEPS + 1];
    for (i, v) in table.iter_mut().enumerate() {
        *v = 1.0 - (2.0 * i as f32 / DRAWN_STEPS as f32 - 1.0).abs();
    }
    let shapes: [(&str, &dyn Fn(f32) -> f32); 6] = [
        ("hann", &|p| Hann.level(p)),
        ("shape", &|p| Shape::default().level(p)),
        ("pluck", &|p| Shape::from_controls(0.5, 0.0, -1.0).level(p)),
        ("wide", &|p| Shape::from_controls(0.5, 0.0, 1.0).level(p)),
        ("plateau", &|p| Shape::from_controls(0.5, 1.0, 0.0).level(p)),
        ("drawn", &|p| Drawn(&table).level(p)),
    ];
    for (name, level) in shapes {
        assert!(level(0.0).abs() < 1e-6, "{name} opens at {}", level(0.0));
        assert!(
            (level(0.5) - 1.0).abs() < 1e-6,
            "{name} peaks at {}",
            level(0.5)
        );
        assert!(level(1.0).abs() < 1e-6, "{name} closes at {}", level(1.0));
    }
    // CURVE: -1 narrows the bell, +1 widens it.
    let bell = Shape::default().level(0.25);
    assert!(Shape::from_controls(0.5, 0.0, -1.0).level(0.25) < bell);
    assert!(Shape::from_controls(0.5, 0.0, 1.0).level(0.25) > bell);
    // ATTACK moves the peak.
    let early = Shape::from_controls(0.2, 0.0, 0.0);
    assert!((early.level(0.2) - 1.0).abs() < 1e-6);
}

#[test]
fn a_full_pool_skips_the_spawn_and_keeps_its_grains() {
    let g = Grain {
        pos: 0.0,
        step: 1.0,
        age: 0,
        len: 100,
        gain: [1.0; 2],
        extra: (),
    };
    let mut pool = Pool::<(), 4>::default();
    for _ in 0..4 {
        assert!(pool.spawn(g));
    }
    let mut src = noise_table();
    pool.render(&mut src, Hann, &mut [[0.0; 2]; 10]);
    assert!(!pool.spawn(g), "a full pool took a grain");
    assert_eq!(pool.active().len(), 4);
    assert!(pool.active().iter().all(|g| g.age == 10));
    // Once they finish, the slots free up.
    pool.render(&mut src, Hann, &mut [[0.0; 2]; 90]);
    assert_eq!(pool.active().len(), 0);
    assert!(pool.spawn(g));
}

#[test]
fn spawns_land_on_the_same_frames_at_any_block_size() {
    let frames = |block: usize| {
        let mut s = Scheduler::new();
        let mut at = Vec::new();
        let mut base = 0;
        while base < 10_000 {
            let n = block.min(10_000 - base);
            let mut off = 0;
            while let Some(w) = s.next_spawn(n - off) {
                off += w;
                at.push(base + off);
                s.spawned(37.3);
            }
            base += n;
        }
        at
    };
    let whole = frames(10_000);
    assert_eq!(whole[..3], [0, 38, 75]);
    for block in [1, 61, 256, 1000] {
        assert_eq!(frames(block), whole, "blocks of {block}");
    }
}

#[test]
fn a_cloud_is_bit_identical_at_any_block_size() {
    let c = Cloud {
        rate_per_frame: 0.05,
        len: 1_500,
        scatter: Scatter {
            spray: 0.2,
            pitch_semis: 7.0,
            level: 0.5,
            pan: 0.8,
            reverse_prob: 0.3,
        },
        // Jitter spawns faster than the cap now and then: those skip.
        jitter: 0.6,
        env: Shape::from_controls(0.3, 0.2, 0.4),
    };
    let mut src = noise_table();
    let whole = render::<_, 32>(&mut src, &c, 20_000, 20_000);
    assert!(whole.iter().any(|f| f[0] != 0.0), "the cloud is silent");
    for block in [1, 61, 256, 1000] {
        let split = render::<_, 32>(&mut src, &c, block, 20_000);
        let same = whole
            .iter()
            .zip(&split)
            .all(|(a, b)| a[0].to_bits() == b[0].to_bits() && a[1].to_bits() == b[1].to_bits());
        assert!(same, "blocks of {block} differ");
    }
}

/// Half-second grains at a hundred a second: fifty asked for at once,
/// more than the pool of sixteen holds.
fn crowded<E>(env: E) -> Cloud<E> {
    Cloud {
        rate_per_frame: (100.0 / RATE) as f32,
        len: (0.5 * RATE) as u32,
        scatter: Scatter::default(),
        jitter: 0.0,
        env,
    }
}

#[test]
fn a_crowded_cloud_cuts_no_grain_short() {
    // A sum of 110 Hz grains under half-second windows bends by about w²
    // times its level each frame; a grain cut short is a step.
    let w = std::f64::consts::TAU * 110.0 / RATE;
    let mut src = Table(
        (0..2 * RATE as usize)
            .map(|n| (w * n as f64).sin() as f32)
            .collect(),
    );
    let out = render::<_, 16>(&mut src, &crowded(Hann), 256, RATE as usize * 3 / 2);
    let left: Vec<f32> = out.iter().map(|f| f[0]).collect();
    let peak = left.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
    let bend = left
        .windows(3)
        .map(|x| (x[0] - 2.0 * x[1] + x[2]).abs())
        .fold(0.0_f32, f32::max);
    assert!(peak > 0.02, "the cloud is silent: peak {peak}");
    assert!(
        bend < 2.0 * peak * (w * w) as f32,
        "a grain was cut short: a bend of {bend:e} under a peak of {peak}"
    );
}

#[test]
fn a_crowded_cloud_keeps_the_level_of_a_sparse_one() {
    // Grains read white noise at different offsets, so they add in power.
    let level = |c: &Cloud<Hann>| {
        let out = render::<_, 16>(&mut noise_table(), c, 256, RATE as usize * 3 / 2);
        let held = &out[RATE as usize * 3 / 5..];
        let power = held
            .iter()
            .flatten()
            .map(|&v| f64::from(v).powi(2))
            .sum::<f64>()
            / (2 * held.len()) as f64;
        10.0 * power.log10()
    };
    let sparse = level(&Cloud {
        rate_per_frame: (10.0 / RATE) as f32,
        ..crowded(Hann)
    });
    for factor in [1.0, 4.0, 16.0] {
        let c = Cloud {
            rate_per_frame: (100.0 * factor / RATE) as f32,
            ..crowded(Hann)
        };
        let dense = level(&c);
        assert!(
            (dense - sparse).abs() < 1.0,
            "{} grains asked for play at {dense:.2} dB, five at {sparse:.2} dB",
            50.0 * factor
        );
    }
}
