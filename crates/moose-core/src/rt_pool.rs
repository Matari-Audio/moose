//! Opt-in real-time fork-join worker pool.
//!
//! For hosts without a thread-pool extension (everything but CLAP's
//! `clap.thread-pool`), a plugin with embarrassingly parallel per-block work
//! (voices, bands, channels) can split it across a small set of
//! pre-spawned workers:
//!
//! ```ignore
//! let pool = moose_core::rt_pool::RtWorkerPool::global();
//! pool.run(voices.len() as u32, ParallelHint::default(), |i| render(i));
//! ```
//!
//! - **Zero allocation per block.** The closure is borrowed for the
//!   synchronous region; workers read it through a pointer published with
//!   the job epoch.
//! - **No oversubscription.** One leader at a time: a `leader_busy` CAS makes
//!   a second caller (another DAW track sharing the module-wide pool) run its
//!   tasks inline instead of queueing behind the first.
//! - **Dynamic work stealing.** Leader and workers claim tasks from one
//!   atomic `next_task` counter, so a slow task never strands the rest.
//! - **No idle spin-burn.** Workers spin briefly after a job, then park; the
//!   leader unparks only workers that are actually parked.
//! - **Panic-safe join.** A `JoinGuard` waits for every worker to leave the
//!   job before the borrowed closure goes out of scope, also during unwind.
//!   Worker panics are caught and re-raised on the leader after the join.
//! - **RT hygiene on workers.** Each task runs under a
//!   [`DenormalGuard`](crate::denormal::DenormalGuard) and an
//!   [`RtSection::enter_worker`](crate::rt::RtSection::enter_worker) whose
//!   violations fold into the leader's `rt-paranoid` report.
//! - **Thread hook.** [`RtWorkerPool::with_thread_hook`] runs a callback on
//!   each worker at start, where a macOS wrapper joins the host's audio
//!   `os_workgroup_t`.
//!
//! ponytail: workers wake with one `Thread::unpark` each (one syscall per
//! parked worker), not a single futex broadcast; std exposes no futex and a
//! pool is at most a handful of threads.

use std::cell::UnsafeCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle, Thread};

/// Upper bound on pool workers. Audio fork-join beyond this rarely pays.
pub const MAX_RT_WORKERS: usize = 16;

/// Spin iterations a worker makes after finishing a job before it parks, so
/// back-to-back blocks don't pay a wake syscall each.
const WORKER_SPIN: u32 = 2_000;

/// When to split work across the pool instead of running it inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParallelHint {
    /// Run inline when fewer tasks than this are requested. Splitting tiny
    /// jobs costs more in wakeups than the work saves.
    pub min_tasks: u32,
}

impl Default for ParallelHint {
    fn default() -> Self {
        Self { min_tasks: 2 }
    }
}

impl ParallelHint {
    /// Always run inline on the caller.
    pub const INLINE: Self = Self {
        min_tasks: u32::MAX,
    };
}

type Task<'a> = &'a (dyn Fn(u32) + Sync);

struct Shared {
    leader_busy: AtomicBool,
    /// Bumped by the leader to publish a job.
    epoch: AtomicU64,
    /// The job is in flight; cleared by the leader before it joins.
    running: AtomicBool,
    next_task: AtomicU32,
    num_tasks: AtomicU32,
    done: AtomicU32,
    /// Workers currently inside a job.
    active: AtomicU32,
    panicked: AtomicBool,
    /// Worker `rt-paranoid` violations, folded into the leader's report.
    violations: AtomicU32,
    shutdown: AtomicBool,
    /// Lifetime-erased pointer to the leader's borrowed closure. Written only
    /// by the leader while it holds `leader_busy` and before `epoch` is bumped
    /// (Release); read by workers after observing the bump (Acquire) and
    /// registering in `active` while `running` is set.
    job: UnsafeCell<Option<Task<'static>>>,
    parked: Box<[AtomicBool]>,
    threads: OnceLock<Box<[Thread]>>,
}

// SAFETY: every field but `job` is atomic or immutable after construction.
// `job` is written only by the single leader (exclusive via `leader_busy`)
// while no worker can be inside a job (`running` false and `active` zero),
// and read only by workers between the leader's Release epoch bump and its
// join, which waits for `active` to drain. The closure it points to is `Sync`.
unsafe impl Sync for Shared {}
// SAFETY: as above; the raw closure pointer is only dereferenced under the
// `running`/`active` protocol, never after the leader's borrow ends.
unsafe impl Send for Shared {}

/// A bounded fork-join pool for audio-thread parallel regions.
pub struct RtWorkerPool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
}

impl RtWorkerPool {
    /// Spawn a pool with `workers` threads (clamped to
    /// [`MAX_RT_WORKERS`]). Zero workers is valid: every `run` is inline.
    ///
    /// # Panics
    /// Panics if the OS refuses to spawn a worker thread.
    #[must_use]
    pub fn new(workers: usize) -> Self {
        Self::spawn(workers, None)
    }

    /// [`Self::new`], running `hook(worker_index)` on each worker before it
    /// takes jobs (e.g. joining an Apple `os_workgroup_t` or raising thread
    /// priority).
    ///
    /// # Panics
    /// Panics if the OS refuses to spawn a worker thread.
    #[must_use]
    pub fn with_thread_hook(workers: usize, hook: impl Fn(usize) + Send + Sync + 'static) -> Self {
        Self::spawn(workers, Some(Arc::new(hook)))
    }

    #[allow(clippy::needless_pass_by_value)] // cloned into each worker
    fn spawn(workers: usize, hook: Option<Arc<dyn Fn(usize) + Send + Sync>>) -> Self {
        let workers = workers.min(MAX_RT_WORKERS);
        let shared = Arc::new(Shared {
            leader_busy: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            running: AtomicBool::new(false),
            next_task: AtomicU32::new(0),
            num_tasks: AtomicU32::new(0),
            done: AtomicU32::new(0),
            active: AtomicU32::new(0),
            panicked: AtomicBool::new(false),
            violations: AtomicU32::new(0),
            shutdown: AtomicBool::new(false),
            job: UnsafeCell::new(None),
            parked: (0..workers).map(|_| AtomicBool::new(false)).collect(),
            threads: OnceLock::new(),
        });
        let handles: Vec<JoinHandle<()>> = (0..workers)
            .map(|index| {
                let shared = Arc::clone(&shared);
                let hook = hook.clone();
                thread::Builder::new()
                    .name(format!("moose-rt-worker-{index}"))
                    .spawn(move || {
                        if let Some(hook) = hook {
                            hook(index);
                        }
                        worker_loop(&shared, index);
                    })
                    .expect("spawn moose rt worker")
            })
            .collect();
        let _ = shared
            .threads
            .set(handles.iter().map(|h| h.thread().clone()).collect());
        Self { shared, handles }
    }

    /// The module-wide shared pool, spawned on first use with one worker per
    /// spare core (capped at [`MAX_RT_WORKERS`]). Call it once off the audio
    /// thread (e.g. in `initialize`) so the spawn never lands in `process`.
    /// Its threads live for the process; the plugin module is pinned so
    /// they never run unmapped code after host teardown.
    #[must_use]
    pub fn global() -> &'static Self {
        static POOL: OnceLock<RtWorkerPool> = OnceLock::new();
        POOL.get_or_init(|| {
            crate::tasks::pin_module_for_shared_workers();
            let cores = thread::available_parallelism().map_or(1, std::num::NonZero::get);
            Self::new(cores.saturating_sub(1))
        })
    }

    /// Number of worker threads (the leader also runs tasks).
    #[must_use]
    pub fn workers(&self) -> usize {
        self.handles.len()
    }

    /// Run `f(0..num_tasks)` across the leader and the pool's workers and
    /// return once every task finished. Runs inline when the hint says so,
    /// the pool has no workers, or another leader holds the pool.
    ///
    /// # Panics
    /// Re-raises a panic from any task after every worker has left the job.
    pub fn run(&self, num_tasks: u32, hint: ParallelHint, f: impl Fn(u32) + Sync) {
        if !self.exec_with_hint(num_tasks, hint, &f) {
            (0..num_tasks).for_each(f);
        }
    }

    /// [`ThreadPoolExec`](crate::process::ThreadPoolExec)-shaped entry: run
    /// the tasks in parallel and return `true`, or `false` (running nothing)
    /// when the pool is busy or has no workers, so the caller falls back
    /// inline. Wire it with
    /// `ctx.with_thread_pool(&|n, f| pool.exec(n, f))`.
    pub fn exec(&self, num_tasks: u32, f: &(dyn Fn(u32) + Sync)) -> bool {
        self.exec_with_hint(num_tasks, ParallelHint::default(), f)
    }

    fn exec_with_hint(&self, num_tasks: u32, hint: ParallelHint, f: &(dyn Fn(u32) + Sync)) -> bool {
        let shared = &*self.shared;
        if num_tasks < hint.min_tasks.max(2) || self.handles.is_empty() {
            return false;
        }
        if shared
            .leader_busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        // SAFETY: we hold `leader_busy`, and the previous job's JoinGuard left
        // `running` false and `active` zero, so no worker reads `job` now. The
        // 'static erasure is undone by the join below, which outlives every
        // worker access (see `Shared::job`).
        unsafe {
            *shared.job.get() = Some(std::mem::transmute::<Task<'_>, Task<'static>>(f));
        }
        shared.next_task.store(0, Ordering::Relaxed);
        shared.done.store(0, Ordering::Relaxed);
        shared.num_tasks.store(num_tasks, Ordering::Relaxed);
        shared.running.store(true, Ordering::SeqCst);
        shared.epoch.fetch_add(1, Ordering::SeqCst);
        let guard = JoinGuard { shared };
        if let Some(threads) = shared.threads.get() {
            for (parked, thread) in shared.parked.iter().zip(threads.iter()) {
                if parked.swap(false, Ordering::AcqRel) {
                    thread.unpark();
                }
            }
        }
        // The leader steals work too.
        while let Some(i) = claim(shared, num_tasks) {
            f(i);
            shared.done.fetch_add(1, Ordering::AcqRel);
        }
        while shared.done.load(Ordering::Acquire) < num_tasks {
            std::hint::spin_loop();
        }
        drop(guard);
        crate::rt::note_worker_violations(shared.violations.swap(0, Ordering::Relaxed));
        assert!(
            !shared.panicked.swap(false, Ordering::Relaxed),
            "an RtWorkerPool task panicked on a worker"
        );
        true
    }
}

fn claim(shared: &Shared, num_tasks: u32) -> Option<u32> {
    let i = shared.next_task.fetch_add(1, Ordering::Relaxed);
    (i < num_tasks).then_some(i)
}

/// Ends a job: no worker may touch the leader's closure after this drops.
/// Runs on normal return and on unwind from a panicking leader task.
struct JoinGuard<'a> {
    shared: &'a Shared,
}

impl Drop for JoinGuard<'_> {
    fn drop(&mut self) {
        let shared = self.shared;
        // Late workers see `running` false and skip the job; the ones inside
        // finish any unclaimed tasks (only possible when a leader task
        // panicked) and leave. `next_task` only grows, so claims past the end
        // fail without wrapping.
        shared.running.store(false, Ordering::SeqCst);
        while shared.active.load(Ordering::SeqCst) != 0 {
            std::hint::spin_loop();
        }
        // SAFETY: `running` is false and `active` is zero, so no worker reads
        // `job`; we still hold `leader_busy`.
        unsafe {
            *shared.job.get() = None;
        }
        shared.leader_busy.store(false, Ordering::Release);
    }
}

fn worker_loop(shared: &Shared, index: usize) {
    let mut seen = shared.epoch.load(Ordering::Acquire);
    let mut spins = 0u32;
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let epoch = shared.epoch.load(Ordering::SeqCst);
        if epoch == seen {
            if spins < WORKER_SPIN {
                spins += 1;
                std::hint::spin_loop();
                continue;
            }
            // Announce the park, then re-check so a job published in between
            // is never slept through (the leader swaps `parked` after its
            // epoch bump).
            shared.parked[index].store(true, Ordering::SeqCst);
            if shared.epoch.load(Ordering::SeqCst) == seen
                && !shared.shutdown.load(Ordering::SeqCst)
            {
                thread::park();
            }
            shared.parked[index].store(false, Ordering::Relaxed);
            continue;
        }
        seen = epoch;
        spins = 0;
        shared.active.fetch_add(1, Ordering::SeqCst);
        if shared.running.load(Ordering::SeqCst) && shared.epoch.load(Ordering::SeqCst) == epoch {
            // SAFETY: registered in `active` while `running` is set for this
            // epoch, so the leader's JoinGuard waits for us before the
            // borrowed closure can go out of scope.
            let job = unsafe { *shared.job.get() };
            if let Some(job) = job {
                let num_tasks = shared.num_tasks.load(Ordering::Relaxed);
                let _denormal = crate::denormal::DenormalGuard::new();
                let _rt = crate::rt::RtSection::enter_worker(Some(&shared.violations));
                let _call = crate::diagnostics::veh::PluginCall::enter();
                while let Some(i) = claim(shared, num_tasks) {
                    if catch_unwind(AssertUnwindSafe(|| job(i))).is_err() {
                        shared.panicked.store(true, Ordering::Relaxed);
                    }
                    shared.done.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        shared.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for RtWorkerPool {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        for handle in &self.handles {
            handle.thread().unpark();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn runs_every_task_exactly_once_across_threads() {
        let pool = RtWorkerPool::new(3);
        for _ in 0..200 {
            let hits: Vec<AtomicU32> = (0..64).map(|_| AtomicU32::new(0)).collect();
            pool.run(64, ParallelHint::default(), |i| {
                hits[i as usize].fetch_add(1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
        }
    }

    #[test]
    fn uses_more_than_one_thread() {
        let pool = RtWorkerPool::new(2);
        let ids = std::sync::Mutex::new(std::collections::HashSet::new());
        for _ in 0..50 {
            pool.run(32, ParallelHint::default(), |_| {
                ids.lock().unwrap().insert(thread::current().id());
                std::thread::sleep(std::time::Duration::from_micros(200));
            });
            if ids.lock().unwrap().len() > 1 {
                return;
            }
        }
        panic!("pool never ran a task off the leader thread");
    }

    #[test]
    fn hint_and_busy_leader_run_inline() {
        let pool = RtWorkerPool::new(2);
        let leader = thread::current().id();
        pool.run(8, ParallelHint::INLINE, |_| {
            assert_eq!(thread::current().id(), leader);
        });
        // A nested run while this leader holds the pool falls back inline.
        let sum = AtomicU64::new(0);
        pool.run(4, ParallelHint::default(), |_| {
            pool.run(3, ParallelHint::default(), |j| {
                sum.fetch_add(u64::from(j) + 1, Ordering::Relaxed);
            });
        });
        assert_eq!(sum.load(Ordering::Relaxed), 4 * 6);
    }

    #[test]
    fn worker_tasks_run_with_denormals_flushed() {
        let pool = RtWorkerPool::new(2);
        let leader = thread::current().id();
        let on_worker = AtomicU32::new(0);
        let flushed = AtomicU32::new(0);
        for _ in 0..50 {
            pool.run(16, ParallelHint::default(), |_| {
                if thread::current().id() == leader {
                    std::thread::sleep(std::time::Duration::from_micros(50));
                    return;
                }
                on_worker.fetch_add(1, Ordering::Relaxed);
                let tiny = std::hint::black_box(f32::MIN_POSITIVE);
                if std::hint::black_box(tiny * 0.5) == 0.0 {
                    flushed.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(std::time::Duration::from_micros(50));
            });
        }
        let ran = on_worker.load(Ordering::Relaxed);
        assert!(ran > 0, "no task reached a worker");
        if cfg!(all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            not(miri)
        )) {
            assert_eq!(
                flushed.load(Ordering::Relaxed),
                ran,
                "worker ran without FTZ"
            );
        }
    }

    #[test]
    fn worker_panic_is_reraised_after_join_and_pool_stays_usable() {
        let pool = RtWorkerPool::new(2);
        let result = catch_unwind(AssertUnwindSafe(|| {
            pool.run(64, ParallelHint::default(), |i| {
                assert!(i != 7, "task 7 fails");
            });
        }));
        assert!(result.is_err());
        let count = AtomicU32::new(0);
        pool.run(10, ParallelHint::default(), |_| {
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(count.load(Ordering::Relaxed), 10);
    }

    #[test]
    fn exec_matches_thread_pool_contract() {
        use crate::events::{EventList, TransportInfo};
        use crate::process::ProcessContext;

        let pool = RtWorkerPool::new(2);
        let exec = |n: u32, f: &(dyn Fn(u32) + Sync)| pool.exec(n, f);
        let transport = TransportInfo::default();
        let mut out = EventList::with_capacity(1);
        let ctx = ProcessContext::new(&transport, 48_000.0, 64, &mut out).with_thread_pool(&exec);
        let sum = AtomicU32::new(0);
        ctx.parallel_for(8, |i| {
            sum.fetch_add(i, Ordering::Relaxed);
        });
        assert_eq!(sum.load(Ordering::Relaxed), 28);
    }

    #[cfg(feature = "rt-paranoid")]
    #[test]
    fn worker_allocation_is_reported_to_the_leader() {
        let pool = RtWorkerPool::new(2);
        let ((), n) = crate::rt::audit(|| {
            let _rt = crate::rt::RtSection::enter();
            pool.run(32, ParallelHint::default(), |_| {
                let v: Vec<u8> = Vec::with_capacity(1024);
                std::hint::black_box(v.as_ptr());
            });
        });
        assert!(n >= 1, "allocations inside pool tasks must be counted");
    }
}
