//! Concurrent cold-start regression test for [`moose_core::tasks::spawn_job`].
//!
//! Kept in its own integration-test binary so the process enters the test with
//! the task pool uninitialized (`job_slots() == 0`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

use moose_core::tasks::{job_slots, spawn_job};

const CALLERS: usize = if cfg!(miri) { 4 } else { 16 };

#[test]
fn concurrent_cold_spawn_job_succeeds_for_every_caller() {
    assert_eq!(job_slots(), 0, "test must start with a cold pool");

    let barrier = Arc::new(Barrier::new(CALLERS));
    let completed = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();

    let handles: Vec<_> = (0..CALLERS)
        .map(|id| {
            let barrier = Arc::clone(&barrier);
            let completed = Arc::clone(&completed);
            let tx = tx.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let res = spawn_job(move || {
                    completed.fetch_add(1, Ordering::Relaxed);
                    let _ = tx.send(id);
                });
                (id, res)
            })
        })
        .collect();
    drop(tx);

    let mut rejected = Vec::new();
    for handle in handles {
        let (id, res) = handle.join().expect("caller thread panicked");
        if res.is_err() {
            rejected.push(id);
        }
    }
    assert!(
        rejected.is_empty(),
        "spawn_job rejected concurrent cold-start callers: {rejected:?}"
    );

    let mut ids = Vec::with_capacity(CALLERS);
    for _ in 0..CALLERS {
        ids.push(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("every accepted job runs"),
        );
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..CALLERS).collect::<Vec<_>>());
    assert_eq!(completed.load(Ordering::Relaxed), CALLERS);
}
