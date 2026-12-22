//! Cold-start regression test for [`moose_core::tasks::run_all`].
//!
//! Kept in its own integration-test binary so the process enters the test with
//! the task pool uninitialized (`job_slots() == 0`).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use moose_core::tasks::{BatchTask, job_slots, run_all};

// With 3 tasks, a cold `job_slots()` clamped to 1 spawns only one helper
// (peak concurrency <= 2). Warming before reading `job_slots()` spawns two
// helpers so the caller and both helpers can overlap (peak concurrency == 3).
const TASKS: usize = 3;

#[test]
fn cold_run_all_warms_pool_before_reading_job_slots() {
    assert_eq!(job_slots(), 0, "test must start with a cold pool");

    let workers =
        std::thread::available_parallelism().map_or(1, |p| p.get().saturating_sub(1).max(1));
    let expected_slots = workers.saturating_sub(1).max(1);
    if expected_slots < 2 {
        // silent-skip-ok: requires at least two job slots to distinguish >1 helper from clamp-to-1
        return;
    }

    let state = Arc::new((Mutex::new((0_usize, 0_usize)), Condvar::new()));
    let tasks: Vec<BatchTask<usize>> = (0..TASKS)
        .map(|i| {
            let state = Arc::clone(&state);
            Box::new(move || {
                let (lock, cvar) = &*state;
                let mut guard = lock.lock().expect("state lock");
                guard.0 += 1;
                guard.1 = guard.1.max(guard.0);
                cvar.notify_all();
                let deadline = Instant::now() + Duration::from_secs(2);
                while guard.1 < TASKS && Instant::now() < deadline {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    guard = cvar.wait_timeout(guard, remaining).expect("condvar wait").0;
                }
                guard.0 -= 1;
                i
            }) as BatchTask<usize>
        })
        .collect();

    let results = run_all(tasks);
    assert_eq!(results, vec![0, 1, 2]);
    assert_eq!(job_slots(), expected_slots);
    assert_eq!(
        state.0.lock().expect("state lock").1,
        TASKS,
        "cold run_all should use all available job slots up to count - 1"
    );
}
