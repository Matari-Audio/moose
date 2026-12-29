//! Deterministic state-machine model + invariant test for `moose-params`
//! parameter smoothers (`SmoothState` and atomic `Smoother`).
//!
//! Uses an injected deterministic `SampleClock` and a seeded `SplitMix64` PRNG
//! (zero randomness flakes) to drive randomized sequences of transitions across
//! all four `SmoothingStyle` variants while checking every invariant after
//! every step:
//!   1. Zero NaN/Inf on finite state even under hostile NaN/±Inf target injection.
//!   2. Bypass (`SmoothingStyle::None`) == bit-exact identity on every step.
//!   3. Bounded & monotonic smoothing toward any held target (zero overshoot).
//!   4. Bit-exact equivalence between `SmoothState` vs atomic `Smoother`, and
//!      between per-sample `next_f64` vs block `next_into_f64` / `next_after_f64`.
//!   5. Idempotent `snap`, `set_sample_rate`, and settled fixed points.

use moose_params::{SmoothState, Smoother, SmoothingStyle};

/// Deterministic injected audio clock (no wall-clock dependency).
#[derive(Clone, Copy, Debug)]
struct SampleClock {
    sample_rate: f64,
    sample_index: u64,
}

impl SampleClock {
    const fn new(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            sample_index: 0,
        }
    }

    fn advance(&mut self, samples: usize) {
        self.sample_index += u64::try_from(samples).expect("usize fits u64");
    }

    fn set_sample_rate(&mut self, sr: f64) {
        self.sample_rate = sr;
    }
}

/// Deterministic seeded PRNG (`SplitMix64`).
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

    fn next_usize(&mut self, upper: usize) -> usize {
        let v = self.next_u64() % u64::try_from(upper).expect("upper fits u64");
        usize::try_from(v).expect("rem fits usize")
    }

    fn next_range(&mut self, lo: f64, hi: f64) -> f64 {
        let bits = u32::try_from(self.next_u64() >> 32).expect("shifted u64 fits u32");
        let unit = f64::from(bits) / f64::from(u32::MAX);
        lo + unit * (hi - lo)
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    StepOne,
    StepBlock(usize),
    SetTarget(f64),
    InjectHostileTarget(f64),
    Snap(f64),
    ChangeSampleRate(f64),
    IdempotentReset(f64),
}

const SAMPLE_RATES: &[f64] = &[8_000.0, 22_050.0, 44_100.0, 48_000.0, 96_000.0, 192_000.0];
const BLOCK_SIZES: &[usize] = &[1, 3, 7, 16, 64, 128];

fn next_op(rng: &mut SplitMix64, positive_only: bool) -> Op {
    let pick = rng.next_usize(100);
    let sample_val = |r: &mut SplitMix64| {
        if positive_only {
            r.next_range(20.0, 20_000.0)
        } else {
            r.next_range(-100.0, 100.0)
        }
    };
    match pick {
        0..=34 => Op::StepOne,
        35..=59 => Op::StepBlock(BLOCK_SIZES[rng.next_usize(BLOCK_SIZES.len())]),
        60..=74 => Op::SetTarget(sample_val(rng)),
        75..=82 => {
            let hostile = match rng.next_usize(3) {
                0 => f64::NAN,
                1 => f64::INFINITY,
                _ => f64::NEG_INFINITY,
            };
            Op::InjectHostileTarget(hostile)
        }
        83..=89 => Op::Snap(sample_val(rng)),
        90..=94 => Op::ChangeSampleRate(SAMPLE_RATES[rng.next_usize(SAMPLE_RATES.len())]),
        _ => Op::IdempotentReset(sample_val(rng)),
    }
}

fn run_state_machine_for_style(style: SmoothingStyle, seed: u64, positive_only: bool) {
    let mut rng = SplitMix64::new(seed);
    let mut clock = SampleClock::new(48_000.0);

    let mut plain = SmoothState::new(style, clock.sample_rate);
    let atomic = Smoother::new(style);
    atomic.set_sample_rate(clock.sample_rate);

    let init = if positive_only { 440.0 } else { 0.0 };
    plain.snap(init);
    atomic.snap(init);

    let mut target = if positive_only { 1_000.0 } else { 1.0 };

    for step_idx in 0..400 {
        let op = next_op(&mut rng, positive_only);
        match op {
            Op::StepOne => {
                let prev = plain.current_f64();
                let got_plain = plain.next_f64(target);
                let got_atomic = atomic.next_f64(target);
                clock.advance(1);

                assert_eq!(
                    got_plain.to_bits(),
                    got_atomic.to_bits(),
                    "style={style:?} step={step_idx} clock={clock:?}: SmoothState vs Smoother mismatch"
                );
                assert!(
                    got_plain.is_finite(),
                    "style={style:?} step={step_idx}: non-finite output {got_plain}"
                );
                assert_bounds_and_monotonic(style, prev, got_plain, target, step_idx);
            }
            Op::StepBlock(n) => {
                let prev = plain.current_f64();
                // Clone `plain` to verify `next_into_f64` and `next_after_f64`
                // match N calls to `next_f64` bit-for-bit.
                let mut ref_per_sample = plain;
                let mut ref_after = plain;
                let mut expected = Vec::with_capacity(n);
                let mut cursor = prev;
                for _ in 0..n {
                    let y = ref_per_sample.next_f64(target);
                    assert!(y.is_finite());
                    assert_bounds_and_monotonic(style, cursor, y, target, step_idx);
                    cursor = y;
                    expected.push(y);
                }

                let mut buf = vec![0.0_f64; n];
                plain.next_into_f64(target, &mut buf);
                let after_plain = ref_after.next_after_f64(target, n);
                let after_atomic = atomic.next_after_f64(target, n);
                clock.advance(n);

                for (i, (&got, &want)) in buf.iter().zip(&expected).enumerate() {
                    assert_eq!(
                        got.to_bits(),
                        want.to_bits(),
                        "style={style:?} step={step_idx} n={n} [{i}]: next_into_f64 != per-sample"
                    );
                }
                let last_want = *expected.last().expect("block size >= 1");
                assert_eq!(after_plain.to_bits(), last_want.to_bits());
                assert_eq!(after_atomic.to_bits(), last_want.to_bits());
                assert_eq!(
                    plain.current_f64().to_bits(),
                    atomic.current_f64().to_bits()
                );
            }
            Op::SetTarget(new_target) => {
                target = new_target;
            }
            Op::InjectHostileTarget(hostile) => {
                let before = plain.current_f64();
                let got_plain = plain.next_f64(hostile);
                let got_atomic = atomic.next_f64(hostile);
                clock.advance(1);

                // Non-finite targets must never poison state: state stays at `before`.
                assert_eq!(got_plain.to_bits(), before.to_bits());
                assert_eq!(got_atomic.to_bits(), before.to_bits());
                assert!(plain.current_f64().is_finite());
                assert!(atomic.current_f64().is_finite());
            }
            Op::Snap(v) => {
                plain.snap(v);
                atomic.snap(v);
                assert_eq!(plain.current_f64().to_bits(), v.to_bits());
                assert_eq!(atomic.current_f64().to_bits(), v.to_bits());
                // Idempotent double-snap
                plain.snap(v);
                atomic.snap(v);
                assert_eq!(plain.current_f64().to_bits(), v.to_bits());
                assert_eq!(atomic.current_f64().to_bits(), v.to_bits());
            }
            Op::ChangeSampleRate(sr) => {
                clock.set_sample_rate(sr);
                plain.set_sample_rate(sr);
                atomic.set_sample_rate(sr);
                // Idempotent double set_sample_rate
                let snap_before = plain.current_f64().to_bits();
                plain.set_sample_rate(sr);
                atomic.set_sample_rate(sr);
                assert_eq!(plain.current_f64().to_bits(), snap_before);
                assert_eq!(atomic.current_f64().to_bits(), snap_before);
            }
            Op::IdempotentReset(v) => {
                // Self-healing check: even if a corrupt NaN entered state via `snap`,
                // resetting/snapping to a finite value restores clean deterministic state.
                plain.snap(f64::NAN);
                let healed = plain.next_f64(v);
                assert_eq!(healed.to_bits(), v.to_bits());
                plain.snap(v);
                atomic.snap(v);
                target = v;
                // Settled fixed point: stepping at target stays bit-identical to `v`.
                let mut block = [0.0_f64; 8];
                plain.next_into_f64(v, &mut block);
                let after = atomic.next_after_f64(v, 8);
                clock.advance(8);
                assert!(block.iter().all(|&x| x.to_bits() == v.to_bits()));
                assert_eq!(after.to_bits(), v.to_bits());
                assert!(plain.is_converged(v));
                assert!(atomic.is_converged(v));
            }
        }
    }

    assert!(clock.sample_index > 0);
}

fn assert_bounds_and_monotonic(
    style: SmoothingStyle,
    prev: f64,
    next: f64,
    target: f64,
    step_idx: usize,
) {
    if matches!(style, SmoothingStyle::None) {
        assert_eq!(
            next.to_bits(),
            target.to_bits(),
            "bypass SmoothingStyle::None must be bit-exact identity at step={step_idx}"
        );
        return;
    }

    let lo = prev.min(target);
    let hi = prev.max(target);
    let eps = (hi.abs().max(lo.abs()) * 1e-12).max(1e-15);
    assert!(
        next >= lo - eps && next <= hi + eps,
        "style={style:?} step={step_idx}: overshoot prev={prev} next={next} target={target}"
    );
    if target >= prev {
        assert!(
            next >= prev - eps,
            "style={style:?} step={step_idx}: non-monotonic upward prev={prev} next={next} target={target}"
        );
    } else {
        assert!(
            next <= prev + eps,
            "style={style:?} step={step_idx}: non-monotonic downward prev={prev} next={next} target={target}"
        );
    }
}

#[test]
fn smoother_state_machine_invariants_all_styles() {
    run_state_machine_for_style(SmoothingStyle::None, 0xA110_0001, false);
    run_state_machine_for_style(SmoothingStyle::Linear(5.0), 0xA110_0002, false);
    run_state_machine_for_style(SmoothingStyle::Exponential(10.0), 0xA110_0003, false);
    run_state_machine_for_style(SmoothingStyle::Logarithmic(15.0), 0xA110_0004, true);
    // Also exercise Logarithmic with signed/non-positive transitions (snap fallback contract).
    run_state_machine_for_style(SmoothingStyle::Logarithmic(8.0), 0xA110_0005, false);
}
