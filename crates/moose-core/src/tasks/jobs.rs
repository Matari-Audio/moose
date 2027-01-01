//! One-shot jobs and fork-join batches on the shared task pool.
//!
//! [`spawn_job`] runs a boxed closure off-thread with no instance context;
//! [`run_all`] runs a batch of closures and returns their results in order.
//! Both run on the same workers as instance `BackgroundTask` lanes, so a
//! plug-in needs no pool of its own.
//!
//! The pool owns one job lane per job slot ([`job_slots`], one fewer than the
//! workers, floored at one). A lane runs one job at a time: its `scheduled`
//! flag stays set from injection until the job returns, so no second worker
//! can pick it up. At most [`job_slots`] jobs run at once, and on a machine
//! with two or more workers an instance lane always finds a free worker.
//! A lane with more queued jobs goes back to the global injector, not to the
//! worker's local queue, so a long job never holds another lane's work.
//!
//! Jobs may run for seconds. They must not block on I/O: blocking work
//! belongs on a plug-in's own thread. Not for the audio thread: a job is a
//! boxed closure, so spawning one allocates. A hot-reload generation's
//! shutdown waits for running jobs to return.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use crossbeam_queue::ArrayQueue;

use super::{
    Drain, DrainOutcome, POOL_COLD, POOL_STARTING, POOL_STATE, RETRY_PENDING, TASK_QUEUE_PREALLOC,
    WakeSignal, notify_scheduler, register_lane, schedule, warm_pool,
};

/// A one-shot job for [`spawn_job`].
pub type Job = Box<dyn FnOnce() + Send + 'static>;
/// One task of a [`run_all`] batch.
pub type BatchTask<T> = Box<dyn FnOnce() -> T + Send>;

/// [`spawn_job`] could not queue the job: no pool worker could start, the
/// pool is shutting down, or every lane's queue is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobRejected;

impl std::fmt::Display for JobRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the task pool rejected the job")
    }
}

impl std::error::Error for JobRejected {}

struct JobLane {
    me: std::sync::Weak<JobLane>,
    wake: Arc<WakeSignal>,
    queue: ArrayQueue<Job>,
    /// Set while the lane is in the injector, retried, or running a job.
    scheduled: AtomicBool,
    retry_requested: AtomicBool,
}

impl JobLane {
    fn push(&self, job: Job) -> Result<(), JobRejected> {
        self.queue.push(job).map_err(|_| JobRejected)?;
        // The same StoreLoad handshake as `TaskSpawner::arm` / `Sink::drain`.
        fence(Ordering::SeqCst);
        if !self.scheduled.swap(true, Ordering::SeqCst) {
            self.inject();
        }
        Ok(())
    }

    /// Hand the lane to the pool. The caller owns `scheduled == true`.
    fn inject(&self) {
        let scheduled = self
            .me
            .upgrade()
            .is_some_and(|lane| schedule(lane as Arc<dyn Drain>));
        if !scheduled {
            self.scheduled.store(false, Ordering::SeqCst);
            self.retry_requested.store(true, Ordering::Release);
            RETRY_PENDING.store(true, Ordering::SeqCst);
        }
        notify_scheduler();
        self.wake.notify();
    }
}

impl Drain for JobLane {
    fn drain(&self) -> DrainOutcome {
        if let Some(job) = self.queue.pop() {
            let _call = crate::diagnostics::veh::PluginCall::enter();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
        self.scheduled.store(false, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if !self.queue.is_empty() && !self.scheduled.swap(true, Ordering::SeqCst) {
            self.inject();
        }
        DrainOutcome::Done
    }

    fn claim_retry(&self) -> bool {
        if !self.retry_requested.swap(false, Ordering::AcqRel) {
            return false;
        }
        fence(Ordering::SeqCst);
        !self.scheduled.swap(true, Ordering::SeqCst)
    }

    fn retry_failed(&self) {
        self.scheduled.store(false, Ordering::SeqCst);
        self.retry_requested.store(true, Ordering::Release);
    }
}

struct JobLanes {
    lanes: Box<[Arc<JobLane>]>,
    cursor: AtomicUsize,
}

/// The running generation's job lanes. Producers hold the read lock across
/// one push and injection; hot shutdown takes the write lock first, so no
/// producer is inside when the pool is freed.
static JOB_LANES: RwLock<Option<JobLanes>> = RwLock::new(None);

/// Called by `start_pool` with the worker count, before the pool runs.
pub(super) fn install(workers: usize, wake: &Arc<WakeSignal>) {
    let lanes: Box<[Arc<JobLane>]> = (0..workers.saturating_sub(1).max(1))
        .map(|_| {
            Arc::new_cyclic(|me| JobLane {
                me: me.clone(),
                wake: Arc::clone(wake),
                queue: ArrayQueue::new(TASK_QUEUE_PREALLOC),
                scheduled: AtomicBool::new(false),
                retry_requested: AtomicBool::new(false),
            })
        })
        .collect();
    for lane in &lanes {
        register_lane(&(Arc::clone(lane) as Arc<dyn Drain>));
    }
    *JOB_LANES.write().unwrap_or_else(PoisonError::into_inner) = Some(JobLanes {
        lanes,
        cursor: AtomicUsize::new(0),
    });
}

/// Called by hot shutdown before it waits for handlers: later jobs are
/// rejected, queued ones drop with the pool's injector.
pub(super) fn close() {
    *JOB_LANES.write().unwrap_or_else(PoisonError::into_inner) = None;
}

/// How many jobs can run at once: one fewer than the pool's workers, at
/// least one. 0 before the pool starts or after a hot generation stops.
#[must_use]
pub fn job_slots() -> usize {
    JOB_LANES
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map_or(0, |jobs| jobs.lanes.len())
}

fn ensure_pool_started() {
    if matches!(
        POOL_STATE.load(Ordering::Acquire),
        POOL_COLD | POOL_STARTING
    ) {
        warm_pool();
    }
}

/// Runs `job` on the shared pool, starting the pool on first use. An idle
/// lane takes it when there is one, so a free slot never waits behind a busy
/// one. A panicking job is caught and dropped. Not for the audio thread.
///
/// # Errors
///
/// [`JobRejected`] when no worker could start, the pool is stopping, or the
/// chosen lane's queue ([`TASK_QUEUE_PREALLOC`] jobs) is full.
pub fn spawn_job(job: impl FnOnce() + Send + 'static) -> Result<(), JobRejected> {
    ensure_pool_started();
    let jobs = JOB_LANES.read().unwrap_or_else(PoisonError::into_inner);
    let Some(jobs) = jobs.as_ref() else {
        return Err(JobRejected);
    };
    let start = jobs.cursor.fetch_add(1, Ordering::Relaxed);
    let count = jobs.lanes.len();
    let lane = (0..count)
        .map(|offset| &jobs.lanes[(start + offset) % count])
        .find(|lane| !lane.scheduled.load(Ordering::Relaxed) && lane.queue.is_empty())
        .unwrap_or(&jobs.lanes[start % count]);
    lane.push(Box::new(job))
}

type Claim<T> = Mutex<Vec<(usize, BatchTask<T>)>>;
type Done<T> = std::sync::mpsc::Sender<(usize, std::thread::Result<T>)>;

/// Claims and runs batch tasks until none is left, sending each result with
/// its index.
fn drain_batch<T>(claim: &Claim<T>, done: &Done<T>) {
    loop {
        let Some((index, task)) = claim.lock().unwrap_or_else(PoisonError::into_inner).pop() else {
            return;
        };
        let call = crate::diagnostics::veh::PluginCall::enter();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
        drop(call);
        let _ = done.send((index, result));
    }
}

/// Runs every task and returns the results in order. The caller runs tasks
/// too, so the batch finishes when every worker is busy, and a job may call
/// this. After the batch, the panic of the lowest-index panicking task
/// resumes on the caller. Not for the audio thread.
#[must_use]
pub fn run_all<T: Send + 'static>(tasks: Vec<BatchTask<T>>) -> Vec<T> {
    let count = tasks.len();
    let claim: Arc<Claim<T>> = Arc::new(Mutex::new(tasks.into_iter().enumerate().collect()));
    let (done, results) = std::sync::mpsc::channel();
    if count > 1 {
        ensure_pool_started();
        for _ in 0..(count - 1).min(job_slots().max(1)) {
            let (claim, done) = (Arc::clone(&claim), done.clone());
            if spawn_job(move || drain_batch(&claim, &done)).is_err() {
                break;
            }
        }
    }
    drain_batch(&claim, &done);
    drop(done);
    // Every claimed task is running on the caller or on a live job, so these
    // `count` results all arrive.
    let mut slots: Vec<Option<std::thread::Result<T>>> = (0..count).map(|_| None).collect();
    for (index, result) in results.iter().take(count) {
        slots[index] = Some(result);
    }
    let mut out = Vec::with_capacity(count);
    for result in slots.into_iter().flatten() {
        out.push(result.unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
    }
    out
}

#[cfg(all(test, not(feature = "loom")))]
#[allow(clippy::unwrap_used, reason = "tests panic on failure")]
mod tests {
    use super::*;
    use std::sync::{Condvar, mpsc};
    use std::time::{Duration, Instant};

    /// Job tests block every lane, so they take turns inside one process.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Occupies every job slot until dropped; `occupy` returns once each
    /// slot's job is running.
    struct SlotBlocker {
        open: Arc<(Mutex<bool>, Condvar)>,
    }

    impl SlotBlocker {
        fn occupy(slots: usize) -> Self {
            let open = Arc::new((Mutex::new(false), Condvar::new()));
            let (send, started) = mpsc::channel();
            for _ in 0..slots {
                let (open, send) = (Arc::clone(&open), send.clone());
                spawn_job(move || {
                    send.send(()).unwrap();
                    let mut is_open = open.0.lock().unwrap();
                    while !*is_open {
                        is_open = open.1.wait(is_open).unwrap();
                    }
                })
                .unwrap();
            }
            for _ in 0..slots {
                started
                    .recv_timeout(Duration::from_secs(5))
                    .expect("every slot starts its job");
            }
            Self { open }
        }
    }

    impl Drop for SlotBlocker {
        fn drop(&mut self) {
            *self.open.0.lock().unwrap() = true;
            self.open.1.notify_all();
        }
    }

    fn squares(count: usize) -> Vec<BatchTask<(usize, std::thread::ThreadId)>> {
        (0..count)
            .map(|i| Box::new(move || (i * i, std::thread::current().id())) as BatchTask<_>)
            .collect()
    }

    #[test]
    fn run_all_keeps_order_for_any_batch_size() {
        let _serial = serial();
        warm_pool();
        for count in [0, 1, 2, 3, 7, 64] {
            let got: Vec<usize> = run_all(squares(count)).into_iter().map(|r| r.0).collect();
            let want: Vec<usize> = (0..count).map(|i| i * i).collect();
            assert_eq!(got, want, "batch of {count}");
        }
    }

    /// With every slot busy, the caller runs the whole batch itself; a
    /// pool-only join would hang here.
    #[test]
    fn run_all_finishes_on_the_caller_while_every_slot_is_busy() {
        let _serial = serial();
        warm_pool();
        let blocker = SlotBlocker::occupy(job_slots());
        let caller = std::thread::current().id();
        let results = run_all(squares(9));
        assert_eq!(
            results.iter().map(|r| r.0).collect::<Vec<_>>(),
            (0..9).map(|i| i * i).collect::<Vec<_>>()
        );
        assert!(results.iter().all(|r| r.1 == caller));
        drop(blocker);
    }

    #[test]
    fn run_all_from_inside_a_job_finishes() {
        let _serial = serial();
        warm_pool();
        let (send, receive) = mpsc::channel();
        spawn_job(move || {
            let sums: Vec<usize> = run_all(squares(16)).into_iter().map(|r| r.0).collect();
            send.send(sums).unwrap();
        })
        .unwrap();
        let got = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, (0..16).map(|i| i * i).collect::<Vec<_>>());
    }

    #[test]
    fn run_all_resumes_the_first_panic_after_every_task_ran() {
        let _serial = serial();
        warm_pool();
        let ran = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<BatchTask<u8>> = (0..8_u8)
            .map(|i| {
                let ran = Arc::clone(&ran);
                Box::new(move || {
                    ran.fetch_add(1, Ordering::SeqCst);
                    assert!(i != 3 && i != 6, "task {i} failed");
                    i
                }) as BatchTask<u8>
            })
            .collect();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_all(tasks)))
            .expect_err("a task panicked");
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert_eq!(message, "task 3 failed");
        assert_eq!(ran.load(Ordering::SeqCst), 8);
    }

    /// `job_slots` jobs run at once, and never more.
    #[test]
    fn jobs_fill_every_slot_and_never_more() {
        let _serial = serial();
        warm_pool();
        let slots = job_slots();
        assert!(slots >= 1);
        let state = Arc::new((Mutex::new((0_usize, 0_usize)), Condvar::new()));
        let (send, receive) = mpsc::channel();
        for _ in 0..slots * 3 {
            let (state, send) = (Arc::clone(&state), send.clone());
            spawn_job(move || {
                let (lock, cvar) = &*state;
                let mut guard = lock.lock().unwrap();
                guard.0 += 1;
                guard.1 = guard.1.max(guard.0);
                cvar.notify_all();
                // Hold the slot for 300 ms, so every job that can overlap
                // does; stop early only once the cap is already broken.
                let deadline = Instant::now() + Duration::from_millis(300);
                while guard.1 <= slots && Instant::now() < deadline {
                    guard = cvar
                        .wait_timeout(guard, deadline.saturating_duration_since(Instant::now()))
                        .unwrap()
                        .0;
                }
                guard.0 -= 1;
                send.send(()).unwrap();
            })
            .unwrap();
        }
        for _ in 0..slots * 3 {
            receive.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert_eq!(state.0.lock().unwrap().1, slots, "peak jobs in flight");
    }

    /// The cap leaves a worker for instance lanes while every slot is busy,
    /// and the notifier wakes that idle worker, not a busy one. Repeated so
    /// the wake lands at every point of the idle worker's park.
    #[test]
    fn instance_lanes_run_while_every_job_slot_is_busy() {
        let _serial = serial();
        warm_pool();
        let workers = super::super::running_pool().unwrap().workers.len();
        if workers < 2 {
            return;
        }
        let blocker = SlotBlocker::occupy(job_slots());
        let (send, receive) = mpsc::channel();
        let spawner = super::super::TaskSpawner::new_managed_waking(
            move |value: u32| {
                send.send(value).unwrap();
                None
            },
            false,
        );
        for value in 0..if cfg!(miri) { 4 } else { 200 } {
            spawner.try_spawn(value).unwrap();
            assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), value);
        }
        drop(blocker);
    }

    #[test]
    fn a_panicking_job_leaves_its_lane_working() {
        let _serial = serial();
        warm_pool();
        let slots = job_slots();
        let (send, receive) = mpsc::channel();
        for _ in 0..slots {
            spawn_job(|| panic!("intentional job panic")).unwrap();
        }
        for i in 0..slots * 2 {
            let send = send.clone();
            spawn_job(move || send.send(i).unwrap()).unwrap();
        }
        let mut got: Vec<usize> = (0..slots * 2)
            .map(|_| receive.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        got.sort_unstable();
        assert_eq!(got, (0..slots * 2).collect::<Vec<_>>());
    }

    /// Pool threads make no context switches while only job lanes exist and
    /// no job is queued. Skipped when another test holds a polling lane.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn idle_job_lanes_cost_no_wakeups() {
        fn pool_switches() -> u64 {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .flatten()
                .filter(|task| {
                    std::fs::read_to_string(task.path().join("comm"))
                        .is_ok_and(|name| name.starts_with("moose-task-"))
                })
                .filter_map(|task| std::fs::read_to_string(task.path().join("status")).ok())
                .flat_map(|status| {
                    status
                        .lines()
                        .filter(|line| line.contains("ctxt_switches"))
                        .filter_map(|line| line.split_whitespace().last()?.parse::<u64>().ok())
                        .collect::<Vec<_>>()
                })
                .sum()
        }
        let _serial = serial();
        warm_pool();
        let (send, receive) = mpsc::channel();
        spawn_job(move || send.send(()).unwrap()).unwrap();
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let polling = || {
            super::super::wake_signal()
                .polling_lanes
                .load(Ordering::Acquire)
        };
        let before = (polling(), pool_switches());
        std::thread::sleep(Duration::from_millis(500));
        let after = (polling(), pool_switches());
        // A polling lane from another test in the same process makes idle wakeups expected;
        // nextest runs each test in its own process, so this only skips under `cargo test`.
        if before.0 != 0 || after.0 != 0 {
            // silent-skip-ok: another test in this process holds a polling lane
            crate::log_line!("skipped: another test holds a polling lane");
            return;
        }
        assert_eq!(after.1 - before.1, 0, "pool context switches while idle");
    }
}

/// Model check of the job-lane handshake. A worker running the lane's last
/// job races a producer pushing one more. Assert: never two workers in the
/// lane at once, and no job left queued with `scheduled == false`.
///
/// ```text
/// cargo test -p moose-core --features loom --lib loom_job_lane
/// ```
#[cfg(all(test, feature = "loom"))]
mod loom_tests {
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
    use loom::thread;

    struct Lane {
        scheduled: AtomicBool,
        queued: AtomicUsize,
        running: AtomicUsize,
    }

    /// `JobLane::drain`, with the re-injection running inline (bounded to the
    /// one extra job a single producer can add).
    fn drain(lane: &Lane) {
        for _ in 0..2 {
            if lane.queued.load(Ordering::Acquire) > 0 {
                lane.queued.fetch_sub(1, Ordering::AcqRel);
                assert_eq!(
                    lane.running.fetch_add(1, Ordering::AcqRel),
                    0,
                    "two runners"
                );
                lane.running.fetch_sub(1, Ordering::AcqRel);
            }
            lane.scheduled.store(false, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if lane.queued.load(Ordering::Acquire) == 0
                || lane.scheduled.swap(true, Ordering::SeqCst)
            {
                return;
            }
        }
    }

    #[test]
    fn loom_job_lane_runs_one_at_a_time_and_strands_nothing() {
        loom::model(|| {
            let lane = Arc::new(Lane {
                scheduled: AtomicBool::new(true),
                queued: AtomicUsize::new(1),
                running: AtomicUsize::new(0),
            });
            let worker = {
                let lane = Arc::clone(&lane);
                thread::spawn(move || drain(&lane))
            };
            // `JobLane::push`: queue, fence, claim; a won claim injects a
            // drain on a second worker.
            lane.queued.fetch_add(1, Ordering::AcqRel);
            fence(Ordering::SeqCst);
            let second = (!lane.scheduled.swap(true, Ordering::SeqCst)).then(|| {
                let lane = Arc::clone(&lane);
                thread::spawn(move || drain(&lane))
            });
            worker.join().unwrap();
            if let Some(second) = second {
                second.join().unwrap();
            }
            let pending = lane.queued.load(Ordering::SeqCst);
            assert!(
                pending == 0 || lane.scheduled.load(Ordering::SeqCst),
                "job stranded"
            );
        });
    }
}
