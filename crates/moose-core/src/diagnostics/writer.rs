//! Bounded non-blocking background writer for non-fatal diagnostics persistence.
//!
//! Fatal paths (caught Rust panics and native OS crash/VEH dumps) remain synchronous so
//! crash evidence is never lost on abrupt termination. Non-fatal lifecycle milestones,
//! sentinel updates, metadata refreshes, GPU fallback notices, hangs, and recoverable
//! errors enqueue onto a bounded in-memory queue drained by a single background thread
//! (`moose-diag-writer`), ensuring UI and host callbacks never block on disk I/O or
//! `stat()`/`read()` calls.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
#[cfg(test)]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{DiagnosticsReport, ReportKind};

/// Default maximum number of pending non-fatal jobs buffered in memory.
pub(crate) const ASYNC_QUEUE_CAPACITY: usize = 64;
/// Maximum fraction of queue capacity usable by non-fatal `ui_health` reports (75%).
/// The remaining 25% of queue slots stay reserved for sentinels and crash/hang/error reports.
pub(crate) const UI_HEALTH_QUEUE_LIMIT_NUM: usize = 3;
pub(crate) const UI_HEALTH_QUEUE_LIMIT_DEN: usize = 4;
/// Default timeout used when flushing queued non-fatal jobs for inspection or teardown.
pub(crate) const DEFAULT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of submitting a non-fatal persistence job to [`AsyncDiagWriter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmitOutcome {
    Enqueued,
    Coalesced,
    Dropped,
}

impl SubmitOutcome {
    /// Returns `true` when the job was accepted into the writer queue.
    #[must_use]
    pub(crate) const fn is_accepted(self) -> bool {
        matches!(self, Self::Enqueued | Self::Coalesced)
    }
}

/// Point-in-time counters for observability and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AsyncWriterStats {
    pub(crate) enqueued: u64,
    pub(crate) written: u64,
    pub(crate) coalesced: u64,
    pub(crate) dropped: u64,
    pub(crate) pending_len: usize,
}

/// One non-fatal filesystem/dispatch task executed off the caller thread.
pub(crate) enum DiagIoJob {
    /// Atomically writes or refreshes a session's active freeze sentinel.
    /// Multiple queued updates for the same `path` coalesce in-place (latest wins).
    WriteSentinel {
        base_dir: PathBuf,
        path: PathBuf,
        body: Vec<u8>,
        host_process: String,
        allow_test_harness: bool,
    },
    /// Removes a session's active freeze sentinel.
    /// Replaces any queued `WriteSentinel` for the same `path`.
    RemoveSentinel { path: PathBuf },
    /// Writes a non-fatal incident report (`gpu_failure`, `hang`, `error`, `ui_health`),
    /// rotates pending files to `MAX_PENDING_REPORTS`, and triggers live dispatch.
    WriteReport {
        base_dir: PathBuf,
        dir: PathBuf,
        path: PathBuf,
        body: Vec<u8>,
        report: Box<DiagnosticsReport>,
        allow_test_harness: bool,
        consent_epoch: u64,
    },
}

struct QueueState {
    /// Queued `(monotonic_seq, job)` pairs, always sorted strictly ascending by `seq`.
    queue: VecDeque<(u64, DiagIoJob)>,
    enqueued_seq: u64,
    in_flight_seq: Option<u64>,
    flush_waiters: usize,
    shutdown: bool,
    stopped: bool,
}

impl QueueState {
    fn next_seq(&mut self) -> u64 {
        self.enqueued_seq = self.enqueued_seq.saturating_add(1);
        self.enqueued_seq
    }

    fn is_flushed(&self, target: u64) -> bool {
        self.in_flight_seq.is_none_or(|s| s > target)
            && self.queue.front().is_none_or(|(s, _)| *s > target)
    }
}

struct Shared {
    capacity: usize,
    state: Mutex<QueueState>,
    work_cv: Condvar,
    done_cv: Condvar,
    enqueued: AtomicU64,
    written: AtomicU64,
    coalesced: AtomicU64,
    dropped: AtomicU64,
    has_started: AtomicBool,
}

impl Shared {
    #[cfg(test)]
    pub(crate) fn run_default_job(job: DiagIoJob) {
        Self::execute_default(job);
    }

    fn execute_default(job: DiagIoJob) {
        match job {
            DiagIoJob::WriteSentinel {
                base_dir,
                path,
                body,
                host_process,
                allow_test_harness,
            } => {
                // Re-evaluate opt-out on the writer thread so caller threads perform
                // zero `stat()`/`read()` syscalls while cross-dylib config.json updates
                // still take effect immediately.
                if !super::report_allowed_for_host_in(&base_dir, &host_process, allow_test_harness)
                {
                    return;
                }
                let _ = super::write_unsynced(&path, &body);
            }
            DiagIoJob::RemoveSentinel { path } => {
                let _ = fs::remove_file(&path);
            }
            DiagIoJob::WriteReport {
                base_dir,
                dir,
                path,
                body,
                report,
                allow_test_harness,
                consent_epoch,
            } => {
                let allowed = if report.kind == ReportKind::UiHealth {
                    consent_epoch == super::transport::ui_health_consent_epoch()
                        && super::ui_health_allowed_for_host_in(
                            &base_dir,
                            &report.host_process,
                            allow_test_harness,
                        )
                        && !super::transport::is_ui_health_stale_for_watermark(
                            &base_dir,
                            report.detected_at_ms,
                        )
                } else {
                    super::report_allowed_for_host_in(
                        &base_dir,
                        &report.host_process,
                        allow_test_harness,
                    )
                };
                if !allowed {
                    return;
                }
                if super::write_unsynced(&path, &body).is_ok() {
                    if report.kind == ReportKind::UiHealth
                        && (consent_epoch != super::transport::ui_health_consent_epoch()
                            || !super::ui_health_allowed_for_host_in(
                                &base_dir,
                                &report.host_process,
                                allow_test_harness,
                            )
                            || super::transport::is_ui_health_stale_for_watermark(
                                &base_dir,
                                report.detected_at_ms,
                            ))
                    {
                        let _ = fs::remove_file(&path);
                        return;
                    }
                    super::prune_pending_reports(&dir);
                    super::dispatch_live_report(
                        &base_dir,
                        &path,
                        &report,
                        allow_test_harness,
                        consent_epoch,
                    );
                }
            }
        }
    }
}

/// Bounded, coalescing background writer for non-fatal diagnostic I/O.
pub(crate) struct AsyncDiagWriter {
    shared: std::sync::Arc<Shared>,
    #[cfg(test)]
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncDiagWriter {
    /// Creates a writer backed by a single worker thread (no-op thread under Miri).
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_executor(capacity, true, Shared::execute_default)
    }

    #[cfg(test)]
    pub(crate) fn new_with_executor(
        capacity: usize,
        executor: impl Fn(DiagIoJob) + Send + 'static,
    ) -> Self {
        Self::with_executor(capacity, false, executor)
    }

    fn with_executor(
        capacity: usize,
        pin_module: bool,
        executor: impl Fn(DiagIoJob) + Send + 'static,
    ) -> Self {
        let shared = std::sync::Arc::new(Shared {
            capacity: capacity.max(1),
            state: Mutex::new(QueueState {
                queue: VecDeque::with_capacity(capacity.max(1)),
                enqueued_seq: 0,
                in_flight_seq: None,
                flush_waiters: 0,
                shutdown: false,
                stopped: cfg!(miri),
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
            enqueued: AtomicU64::new(0),
            written: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            has_started: AtomicBool::new(false),
        });

        let handle = if cfg!(miri) {
            None
        } else {
            if pin_module && !cfg!(test) {
                // Global writer outlives plugin instances; pin module so host unload
                // cannot unmap code while the thread is active.
                crate::tasks::pin_module_for_shared_workers();
            }
            let worker_shared = std::sync::Arc::clone(&shared);
            if let Ok(h) = std::thread::Builder::new()
                .name("moose-diag-writer".into())
                .spawn(move || Self::worker_loop(&worker_shared, executor))
            {
                shared.has_started.store(true, Ordering::Release);
                Some(h)
            } else {
                let mut st = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.stopped = true;
                shared.done_cv.notify_all();
                None
            }
        };

        #[cfg(not(test))]
        drop(handle);

        Self {
            shared,
            #[cfg(test)]
            thread: Mutex::new(handle),
        }
    }

    fn worker_loop(shared: &std::sync::Arc<Shared>, executor: impl Fn(DiagIoJob)) {
        loop {
            let job = {
                let mut st = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while st.queue.is_empty() && !st.shutdown {
                    st = shared
                        .work_cv
                        .wait(st)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if let Some((seq, job)) = st.queue.pop_front() {
                    st.in_flight_seq = Some(seq);
                    Some(job)
                } else {
                    st.in_flight_seq = None;
                    st.stopped = true;
                    shared.done_cv.notify_all();
                    return;
                }
            };

            if let Some(job) = job {
                executor(job);
                shared.written.fetch_add(1, Ordering::Relaxed);
                let mut st = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.in_flight_seq = None;
                if st.flush_waiters > 0 || st.queue.is_empty() {
                    shared.done_cv.notify_all();
                }
            }
        }
    }

    /// Enqueues a non-fatal job without blocking on disk I/O.
    ///
    /// Sentinel updates coalesce in-place by path; when the queue is full, incoming
    /// jobs that cannot coalesce are dropped and counted in [`AsyncWriterStats::dropped`].
    pub(crate) fn submit(&self, job: DiagIoJob) -> SubmitOutcome {
        if cfg!(miri) {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return SubmitOutcome::Dropped;
        }
        let outcome = {
            let mut st = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.shutdown || st.stopped {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                return SubmitOutcome::Dropped;
            }

            // Coalesce sentinel jobs targeting the same path so rapid lifecycle or
            // pacer-mode flaps consume at most 1 queue slot and 1 disk write.
            // Coalesced entries move to the back with a fresh monotonic `seq` so the
            // deque stays strictly sorted and a subsequent `flush()` waits for the
            // newest content.
            let coalesced = match &job {
                DiagIoJob::WriteSentinel { path, .. } => {
                    // Only coalesce into an existing queued WriteSentinel if there is no
                    // later RemoveSentinel for the same path.
                    let mut last_idx = None;
                    for (idx, (_, existing)) in st.queue.iter().enumerate() {
                        match existing {
                            DiagIoJob::WriteSentinel { path: ep, .. } if ep == path => {
                                last_idx = Some(idx);
                            }
                            DiagIoJob::RemoveSentinel { path: ep } if ep == path => {
                                last_idx = None;
                            }
                            _ => {}
                        }
                    }
                    if let Some(idx) = last_idx {
                        let _ = st.queue.remove(idx);
                        let seq = st.next_seq();
                        st.queue.push_back((seq, job));
                        true
                    } else {
                        if st.queue.len() >= self.shared.capacity {
                            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                            return SubmitOutcome::Dropped;
                        }
                        let seq = st.next_seq();
                        st.queue.push_back((seq, job));
                        false
                    }
                }
                DiagIoJob::RemoveSentinel { path } => {
                    // Replace a trailing queued WriteSentinel or RemoveSentinel for the
                    // same path, preserving close-then-reopen ordering.
                    let replace_pos = st.queue.iter().rposition(|(_, existing)| match existing {
                        DiagIoJob::WriteSentinel { path: ep, .. }
                        | DiagIoJob::RemoveSentinel { path: ep } => ep == path,
                        DiagIoJob::WriteReport { .. } => false,
                    });
                    if let Some(pos) = replace_pos {
                        let _ = st.queue.remove(pos);
                        let seq = st.next_seq();
                        st.queue.push_back((seq, job));
                        true
                    } else {
                        // Never drop `RemoveSentinel`: leaving an active sentinel on disk
                        // produces a false `freeze_or_crash` report on the next launch.
                        // If full, prefer evicting the oldest `UiHealth` job first, then
                        // the oldest `WriteReport`; if no report is queued, bypass cap.
                        if st.queue.len() >= self.shared.capacity
                            && let Some(evict_pos) = st
                                .queue
                                .iter()
                                .position(|(_, existing)| {
                                    matches!(
                                        existing,
                                        DiagIoJob::WriteReport { report, .. }
                                            if report.kind == ReportKind::UiHealth
                                    )
                                })
                                .or_else(|| {
                                    st.queue.iter().position(|(_, existing)| {
                                        matches!(existing, DiagIoJob::WriteReport { .. })
                                    })
                                })
                        {
                            let _ = st.queue.remove(evict_pos);
                            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        let seq = st.next_seq();
                        st.queue.push_back((seq, job));
                        false
                    }
                }
                DiagIoJob::WriteReport { report, .. } => {
                    if report.kind == ReportKind::UiHealth {
                        let ui_health_limit = (self.shared.capacity * UI_HEALTH_QUEUE_LIMIT_NUM)
                            / UI_HEALTH_QUEUE_LIMIT_DEN;
                        if st.queue.len() >= ui_health_limit {
                            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                            return SubmitOutcome::Dropped;
                        }
                    } else if st.queue.len() >= self.shared.capacity {
                        // Reserve capacity for crash/hang/error reports by evicting the
                        // oldest queued `UiHealth` report before rejecting a higher-priority
                        // report.
                        if let Some(evict_pos) = st.queue.iter().position(|(_, existing)| {
                            matches!(
                                existing,
                                DiagIoJob::WriteReport { report, .. }
                                    if report.kind == ReportKind::UiHealth
                            )
                        }) {
                            let _ = st.queue.remove(evict_pos);
                            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                        } else {
                            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                            return SubmitOutcome::Dropped;
                        }
                    }
                    let seq = st.next_seq();
                    st.queue.push_back((seq, job));
                    false
                }
            };

            if coalesced {
                self.shared.coalesced.fetch_add(1, Ordering::Relaxed);
                SubmitOutcome::Coalesced
            } else {
                self.shared.enqueued.fetch_add(1, Ordering::Relaxed);
                SubmitOutcome::Enqueued
            }
        };
        self.shared.work_cv.notify_one();
        outcome
    }

    /// Waits up to `timeout` for all currently queued jobs to finish executing.
    /// Returns `true` if flushed before the deadline (or when already idle).
    pub(crate) fn flush(&self, timeout: Duration) -> bool {
        if cfg!(miri) {
            return true;
        }
        let deadline = Instant::now() + timeout;
        let mut st = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target = st.enqueued_seq;
        st.flush_waiters = st.flush_waiters.saturating_add(1);
        let flushed = loop {
            if st.is_flushed(target) || st.stopped {
                break st.is_flushed(target);
            }
            let now = Instant::now();
            if now >= deadline {
                break false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, wait_res) = self
                .shared
                .done_cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st = guard;
            if wait_res.timed_out() && !st.is_flushed(target) && !st.stopped {
                break false;
            }
        };
        st.flush_waiters = st.flush_waiters.saturating_sub(1);
        flushed
    }

    /// Signals the worker to drain pending jobs and exit, waiting up to `timeout`.
    /// Never hangs if the worker is stuck on slow storage; only joins once stopped.
    #[cfg(test)]
    pub(crate) fn shutdown(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let stopped = {
            let mut st = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.shutdown = true;
            self.shared.work_cv.notify_all();
            while !st.stopped {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let remaining = deadline.saturating_duration_since(now);
                let (guard, wait_res) = self
                    .shared
                    .done_cv
                    .wait_timeout(st, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st = guard;
                if wait_res.timed_out() && !st.stopped {
                    return false;
                }
            }
            true
        };
        if stopped
            && let Some(handle) = self
                .thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        {
            let _ = handle.join();
        }
        stopped
    }

    /// Number of threads currently waiting inside [`Self::flush`].
    #[cfg(test)]
    pub(crate) fn flush_waiter_count(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush_waiters
    }

    /// Removes any queued `ReportKind::UiHealth` write jobs matching `base_dir` (or all
    /// queued `UiHealth` jobs when `base_dir` is `None`). Returns the number dropped.
    pub(crate) fn drop_queued_ui_health(&self, base_dir: Option<&Path>) -> usize {
        let mut st = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = st.queue.len();
        st.queue.retain(|(_, job)| {
            !matches!(
                job,
                DiagIoJob::WriteReport {
                    base_dir: job_base,
                    report,
                    ..
                } if report.kind == ReportKind::UiHealth
                    && base_dir.is_none_or(|target| job_base == target)
            )
        });
        let removed = before.saturating_sub(st.queue.len());
        if removed > 0 {
            self.shared
                .dropped
                .fetch_add(removed as u64, Ordering::Relaxed);
            if st.flush_waiters > 0 || st.queue.is_empty() {
                self.shared.done_cv.notify_all();
            }
        }
        removed
    }

    /// Snapshot of queue counters and current pending depth.
    #[allow(dead_code)]
    pub(crate) fn stats(&self) -> AsyncWriterStats {
        let pending_len = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue
            .len();
        AsyncWriterStats {
            enqueued: self.shared.enqueued.load(Ordering::Relaxed),
            written: self.shared.written.load(Ordering::Relaxed),
            coalesced: self.shared.coalesced.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            pending_len,
        }
    }
}

fn global_writer() -> &'static AsyncDiagWriter {
    static WRITER: OnceLock<AsyncDiagWriter> = OnceLock::new();
    WRITER.get_or_init(|| AsyncDiagWriter::new(ASYNC_QUEUE_CAPACITY))
}

/// Enqueues a non-fatal diagnostic I/O job on the process-wide background writer.
pub(crate) fn submit(job: DiagIoJob) -> SubmitOutcome {
    global_writer().submit(job)
}

/// Flushes queued non-fatal diagnostic jobs on the process-wide writer up to `timeout`.
pub(crate) fn flush(timeout: Duration) -> bool {
    global_writer().flush(timeout)
}

/// Drops queued `ReportKind::UiHealth` jobs on the process-wide writer for `base_dir`.
pub(crate) fn drop_queued_ui_health(base_dir: Option<&Path>) -> usize {
    global_writer().drop_queued_ui_health(base_dir)
}

#[cfg(test)]
pub(crate) fn execute_default_job(job: DiagIoJob) {
    Shared::run_default_job(job);
}
