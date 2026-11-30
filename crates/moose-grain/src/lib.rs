//! A realtime-safe granular core.
//!
//! - [`Pool`]: a fixed, inline grain pool. A full pool skips a spawn; it
//!   never steals or cuts a grain that plays.
//! - [`Scheduler`]: spawns on exact frames. The same seed and parameters
//!   give bit-identical output at any block size.
//! - [`level_norm`]: level correction from the grains that can play, not
//!   from the density asked for.
//! - Envelopes ([`Hann`], [`Shape`], [`Drawn`]), [`Scatter`] and a
//!   xorshift32 [`Rng`].
//! - [`GrainSource`]: the caller's reader. It fills a grain's source frames
//!   (interpolation, paging and wrap are the caller's choice).
//!
//! Nothing here allocates, locks or panics on the render path.

// Sample counts and positions convert between integers and floats on purpose.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::f32::consts::TAU;

// ---------------------------------------------------------------- envelopes

/// A grain envelope over phase `0..=1`. It is monomorphized into the render
/// loop, so the choice of shape costs no branch per frame.
pub trait Envelope: Copy {
    fn level(self, phase: f32) -> f32;
}

/// `0.5 · (1 − cos 2πp)`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hann;

impl Envelope for Hann {
    #[inline]
    fn level(self, phase: f32) -> f32 {
        0.5 - 0.5 * (TAU * phase.clamp(0.0, 1.0)).cos()
    }
}

/// A trig-free polynomial envelope: a smoothstep bell `r²(3 − 2r)` over a
/// skewed, possibly asymmetric ramp `r`, optionally sharpened by `r²`
/// and `r⁸`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    /// Peak position in `0.02..=0.98` (`0.5` symmetric).
    pub rise: f32,
    /// Plateau warp in `0..=0.95`: `u → (1 − skew)·u + skew·u⁷`.
    pub skew: f32,
    /// Blend toward `r²`: `1` bypasses it, `0` applies it fully.
    pub quad_w: f32,
    /// Blend toward `r⁸`: `1` bypasses it, `0` applies it fully.
    pub oct_w: f32,
}

impl Default for Shape {
    /// The plain smoothstep bell.
    fn default() -> Self {
        Self {
            rise: 0.5,
            skew: 0.0,
            quad_w: 1.0,
            oct_w: 1.0,
        }
    }
}

impl Shape {
    /// From three musician controls:
    /// - `attack` (`0..1`): peak position (`< 0.5` percussive, `> 0.5` swell);
    /// - `plateau` (`0..1`): flattens the centre (the `u⁷` skew);
    /// - `curve` (`-1..=1`): `-1` sharpens toward `r²·r⁸` (a pluck), `0` is
    ///   the smoothstep bell, `+1` widens the bell by adding up to `0.5` of
    ///   plateau skew.
    ///
    /// The bell is already the full smoothstep at `0`, so `curve > 0` can
    /// only widen it through the plateau. Blending the smoothstep toward
    /// bypass would lift the envelope's ends off zero: every grain would
    /// start and end with a step.
    #[must_use]
    pub fn from_controls(attack: f32, plateau: f32, curve: f32) -> Self {
        let c = curve.clamp(-1.0, 1.0);
        let sharp = (-c).max(0.0);
        Self {
            rise: attack.clamp(0.02, 0.98),
            skew: (plateau.clamp(0.0, 1.0) + c.max(0.0) * 0.5).clamp(0.0, 0.95),
            quad_w: 1.0 - sharp,
            oct_w: 1.0 - sharp * sharp,
        }
    }

    /// The level at `phase`, shared by the render loop and editor graphs.
    #[inline]
    #[must_use]
    pub fn eval(self, phase: f32) -> f32 {
        let u = 2.0 * phase.clamp(0.0, 1.0) - 1.0;
        let u2 = u * u;
        let u7 = u * (u2 * (u2 * u2));
        let t = ((1.0 - self.skew) * u + self.skew * u7 + 1.0) * 0.5;
        let rise = self.rise.clamp(0.02, 0.98);
        let fall = 1.0 - rise;
        let r = (t.min(rise) / rise - (t - rise).max(0.0) / fall).clamp(0.0, 1.0);
        let r2 = r * r;
        let r4 = r2 * r2;
        let r8 = r4 * r4;
        let bell = r2 * (3.0 - 2.0 * r);
        let t2 = r2 * (1.0 - self.quad_w) + self.quad_w;
        let t8 = r8 * (1.0 - self.oct_w) + self.oct_w;
        bell * t2 * t8
    }
}

impl Envelope for Shape {
    #[inline]
    fn level(self, phase: f32) -> f32 {
        self.eval(phase)
    }
}

/// Steps of a drawn envelope; its table holds one more point.
pub const DRAWN_STEPS: usize = 256;
/// A drawn envelope sampled at `DRAWN_STEPS + 1` points over `0..=1`.
pub type DrawnTable = [f32; DRAWN_STEPS + 1];

/// A drawn envelope, read by linear interpolation.
#[derive(Clone, Copy, Debug)]
pub struct Drawn<'a>(pub &'a DrawnTable);

impl Envelope for Drawn<'_> {
    #[inline]
    fn level(self, phase: f32) -> f32 {
        let x = phase.clamp(0.0, 1.0) * DRAWN_STEPS as f32;
        let i = (x as usize).min(DRAWN_STEPS - 1);
        let (a, b) = (self.0[i], self.0[i + 1]);
        a + (b - a) * (x - i as f32)
    }
}

/// Frames between exact envelope evaluations; the render loop interpolates
/// linearly in between. A function of the grain length only, so the
/// envelope a frame gets does not depend on where a block starts.
#[inline]
fn env_step(len: u32) -> u32 {
    (len / 64).clamp(1, 16)
}

// --------------------------------------------------------------------- rng

/// A cheap `xorshift32` generator for grain scatter.
#[derive(Clone, Copy, Debug)]
pub struct Rng(u32);

impl Default for Rng {
    fn default() -> Self {
        Self(0x9e37_79b9)
    }
}

impl Rng {
    /// Restart from `seed` (`0` maps to the default seed: xorshift has no
    /// zero state).
    #[inline]
    pub fn seed(&mut self, seed: u32) {
        self.0 = if seed == 0 { 0x9e37_79b9 } else { seed };
    }

    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    /// Uniform in `0..1`.
    #[inline]
    pub fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 * (1.0 / 16_777_216.0)
    }

    /// Uniform in `-1..1`.
    #[inline]
    pub fn bipolar(&mut self) -> f32 {
        self.unit() * 2.0 - 1.0
    }
}

// ----------------------------------------------------------------- scatter

/// Per-grain random variation. Every amount `0` gives an unvaried grain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scatter {
    /// Start offset range, in whatever unit the caller scales it by.
    pub spray: f32,
    /// Pitch range in semitones, `±pitch_semis`.
    pub pitch_semis: f32,
    /// Level drop range in `0..=1`: a grain plays at `1 − level·u`.
    pub level: f32,
    /// Pan range in `0..=1`.
    pub pan: f32,
    /// Probability in `0..=1` that a grain plays backwards.
    pub reverse_prob: f32,
}

/// One grain's draw from a [`Scatter`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scattered {
    /// In `-spray..spray`.
    pub offset: f32,
    /// In `-pitch_semis..pitch_semis`.
    pub semitones: f32,
    /// In `1 − level ..= 1`.
    pub level: f32,
    /// In `-pan..pan`.
    pub pan: f32,
    pub reverse: bool,
}

impl Scatter {
    /// Draws one grain's variation. It always takes five numbers from
    /// `rng`, so the sequence does not depend on which amounts are zero.
    #[inline]
    pub fn draw(&self, rng: &mut Rng) -> Scattered {
        let offset = rng.bipolar() * self.spray;
        let reverse = rng.unit() < self.reverse_prob;
        let semitones = rng.bipolar() * self.pitch_semis;
        let level = 1.0 - self.level * rng.unit();
        let pan = rng.bipolar() * self.pan;
        Scattered {
            offset,
            semitones,
            level,
            pan,
            reverse,
        }
    }
}

/// Equal-power gains for `pan` in `-1..=1`; a centred grain gets
/// `√½` on each side.
#[inline]
#[must_use]
pub fn pan_gains(pan: f32) -> [f32; 2] {
    let p = pan.clamp(-1.0, 1.0);
    [f32::midpoint(1.0, -p).sqrt(), f32::midpoint(1.0, p).sqrt()]
}

// ------------------------------------------------------------------ level

/// The spawn rate a pool of `capacity` can keep up with for grains of
/// `len` frames: no faster than grains free their slots.
#[inline]
#[must_use]
pub fn capped_rate(rate_per_frame: f32, len: u32, capacity: usize) -> f32 {
    rate_per_frame.min(capacity as f32 / (len as f32 + 1.0))
}

/// Level correction `1/√overlap` for a cloud of uncorrelated grains, from
/// the grains that can play (`capped_rate · len`, at most `capacity`), not
/// the ones asked for: a capped cloud keeps its level.
#[inline]
#[must_use]
pub fn level_norm(rate_per_frame: f32, len: u32, capacity: usize) -> f32 {
    let overlap = capped_rate(rate_per_frame, len, capacity) * len as f32;
    overlap.clamp(1.0, capacity.max(1) as f32).sqrt().recip()
}

// ------------------------------------------------------------------- grain

/// One grain. `X` is the reader's own per-grain state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Grain<X: Copy> {
    /// Source position in frames (the reader keeps it current).
    pub pos: f64,
    /// Source frames per output frame; negative plays backwards.
    pub step: f64,
    /// Output frames already played.
    pub age: u32,
    /// Length in output frames.
    pub len: u32,
    /// Stereo gain (level × pan).
    pub gain: [f32; 2],
    pub extra: X,
}

impl<X: Copy> Grain<X> {
    /// Envelope phase in `0..1`.
    #[inline]
    #[must_use]
    pub fn phase(&self) -> f32 {
        self.age as f32 / self.len.max(1) as f32
    }
}

/// The reader behind a cloud.
pub trait GrainSource<X: Copy> {
    /// Fills `out` with `grain`'s next `out.len()` source frames, advances
    /// it (`pos`, and anything in `extra`), and returns how many frames were
    /// not in memory. Past the source's end it gives silence, unless the
    /// source wraps.
    fn read(&mut self, grain: &mut Grain<X>, out: &mut [[f32; 2]]) -> u32;
}

// -------------------------------------------------------------------- pool

/// Frames a grain reads from its source at a time.
const READ_CHUNK: usize = 64;

/// A fixed pool of up to `N` grains, inline. Grains stay in spawn order, so
/// the mix sums them in the same order at any block size.
///
/// All-zero memory is a valid empty pool when `X` is valid zeroed, so a
/// caller can place it in a zeroed heap box.
#[derive(Clone, Copy, Debug)]
pub struct Pool<X: Copy, const N: usize> {
    grains: [Grain<X>; N],
    active: usize,
}

impl<X: Copy + Default, const N: usize> Default for Pool<X, N> {
    fn default() -> Self {
        Self {
            grains: [Grain::default(); N],
            active: 0,
        }
    }
}

impl<X: Copy, const N: usize> Pool<X, N> {
    pub const CAPACITY: usize = N;

    /// Drops every grain.
    #[inline]
    pub fn reset(&mut self) {
        self.active = 0;
    }

    #[inline]
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.active >= N
    }

    /// Adds `grain`, or skips it when the pool is full (or the grain has no
    /// length): a playing grain is never stolen or cut.
    #[inline]
    pub fn spawn(&mut self, grain: Grain<X>) -> bool {
        if grain.len == 0 || grain.age >= grain.len {
            return false;
        }
        let Some(slot) = self.grains.get_mut(self.active) else {
            return false;
        };
        *slot = grain;
        self.active += 1;
        true
    }

    /// The grains that play, oldest first.
    #[inline]
    #[must_use]
    pub fn active(&self) -> &[Grain<X>] {
        &self.grains[..self.active]
    }

    #[inline]
    pub fn active_mut(&mut self) -> &mut [Grain<X>] {
        &mut self.grains[..self.active]
    }

    /// Adds every grain's next `out.len()` frames into `out` under `env`,
    /// then drops the grains that finished. Returns the frames the source
    /// did not have in memory.
    pub fn render<S: GrainSource<X>, E: Envelope>(
        &mut self,
        src: &mut S,
        env: E,
        out: &mut [[f32; 2]],
    ) -> u32 {
        let mut missing = 0;
        let mut buf = [[0.0_f32; 2]; READ_CHUNK];
        for g in &mut self.grains[..self.active] {
            let step = env_step(g.len);
            let mut seg = u32::MAX;
            let (mut e0, mut de, mut a) = (0.0_f32, 0.0_f32, 0_u32);
            let mut done = 0;
            while done < out.len() && g.age < g.len {
                let k = (out.len() - done)
                    .min((g.len - g.age) as usize)
                    .min(READ_CHUNK);
                let src_frames = &mut buf[..k];
                missing += src.read(g, src_frames);
                for (o, s) in out[done..done + k].iter_mut().zip(src_frames.iter()) {
                    let at = g.age / step;
                    if at != seg {
                        // Exact at grid points, linear between: the level
                        // depends on (age, len) only.
                        seg = at;
                        a = at * step;
                        let b = (a + step).min(g.len);
                        let len = g.len as f32;
                        e0 = env.level(a as f32 / len);
                        de = (env.level(b as f32 / len) - e0) / (b - a) as f32;
                    }
                    let e = e0 + de * (g.age - a) as f32;
                    o[0] += s[0] * (e * g.gain[0]);
                    o[1] += s[1] * (e * g.gain[1]);
                    g.age += 1;
                }
                done += k;
            }
        }
        // Stable compaction keeps spawn order.
        let mut kept = 0;
        for i in 0..self.active {
            if self.grains[i].age < self.grains[i].len {
                self.grains[kept] = self.grains[i];
                kept += 1;
            }
        }
        self.active = kept;
        missing
    }
}

// --------------------------------------------------------------- scheduler

/// Spawns grains on exact frames. It counts down in frames to the next
/// spawn; the caller sets each interval, so the rate (and any jitter) can
/// change per grain. The first grain spawns on frame 0.
///
/// The countdown only ever loses whole frames, which `f64` subtracts
/// exactly, so splitting a block anywhere gives the same spawn frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scheduler {
    countdown: f64,
}

impl Scheduler {
    #[must_use]
    pub const fn new() -> Self {
        Self { countdown: 0.0 }
    }

    /// Spawn on the next frame again.
    #[inline]
    pub fn reset(&mut self) {
        self.countdown = 0.0;
    }

    /// Frames until the next spawn within the next `n` frames, and moves to
    /// that frame; `None` (moving past all `n` frames) when it comes later.
    /// After `Some`, call [`Self::spawned`].
    #[inline]
    pub fn next_spawn(&mut self, n: usize) -> Option<usize> {
        let wait = if self.countdown <= 0.0 {
            0
        } else {
            self.countdown.ceil() as usize
        };
        if wait < n {
            self.countdown -= wait as f64;
            Some(wait)
        } else {
            self.countdown -= n as f64;
            None
        }
    }

    /// Schedules the spawn after this one, `interval` frames on.
    #[inline]
    pub fn spawned(&mut self, interval: f64) {
        // A NaN or tiny interval would spawn without end on one frame.
        self.countdown += interval.max(1.0e-3);
    }
}

/// Renders one cloud into `out` (adding to it): `pool`'s grains play, split
/// at the exact frames `sched` spawns on. On each spawn frame `spawn` gets
/// the source and the frame's offset in `out`, and returns the grain to add
/// (`None` to add none) and the frames until the next spawn. Returns the
/// frames the source did not have in memory.
///
/// Level is the caller's: multiply by [`level_norm`] where it fits.
pub fn render_cloud<X, S, E, const N: usize>(
    pool: &mut Pool<X, N>,
    sched: &mut Scheduler,
    src: &mut S,
    env: E,
    out: &mut [[f32; 2]],
    mut spawn: impl FnMut(&mut S, usize) -> (Option<Grain<X>>, f64),
) -> u32
where
    X: Copy,
    S: GrainSource<X>,
    E: Envelope,
{
    let mut missing = 0;
    let mut at = 0;
    while at < out.len() {
        let Some(wait) = sched.next_spawn(out.len() - at) else {
            missing += pool.render(src, env, &mut out[at..]);
            break;
        };
        if wait > 0 {
            missing += pool.render(src, env, &mut out[at..at + wait]);
            at += wait;
        }
        let (grain, interval) = spawn(src, at);
        if let Some(g) = grain {
            pool.spawn(g);
        }
        // At most N spawns a frame: more could not fit in the pool.
        sched.spawned(interval.max(1.0 / N.max(1) as f64));
    }
    missing
}

#[cfg(test)]
mod tests;
