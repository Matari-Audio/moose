//! The render path allocates nothing (run with `--features rt-paranoid`).
#![cfg(feature = "rt-paranoid")]

use moose_grain::{Grain, GrainSource, Pool, Rng, Scheduler, Shape, render_cloud};

#[global_allocator]
static ALLOC: moose_core::RtCheckAlloc = moose_core::RtCheckAlloc::new();

struct Ramp;

impl GrainSource<()> for Ramp {
    fn read(&mut self, g: &mut Grain<()>, out: &mut [[f32; 2]]) -> u32 {
        for o in out {
            let v = (g.pos * 1e-3).sin() as f32;
            *o = [v, v];
            g.pos += g.step;
        }
        0
    }
}

#[test]
fn rendering_a_cloud_allocates_nothing() {
    let mut pool = Box::new(Pool::<(), 256>::default());
    let mut sched = Scheduler::new();
    let mut rng = Rng::default();
    let mut out = vec![[0.0_f32; 2]; 512];
    let ((), allocs) = moose_core::rt::audit(|| {
        let _rt = moose_core::RtSection::enter();
        for _ in 0..100 {
            render_cloud(
                &mut *pool,
                &mut sched,
                &mut Ramp,
                Shape::default(),
                &mut out,
                |_, _| {
                    let g = Grain {
                        pos: f64::from(rng.unit()) * 1e4,
                        step: 1.0,
                        age: 0,
                        len: 4_000,
                        gain: [0.1; 2],
                        extra: (),
                    };
                    (Some(g), 7.5)
                },
            );
        }
    });
    assert_eq!(allocs, 0);
}
