//! Audio tap: stream interleaved frames off the audio thread to a
//! background consumer.
//!
//! The audio thread pushes frames wait-free from `process`; a background
//! consumer drains them. This is the *stream + analyze* half of the
//! worker pattern (a spectrum analyzer, a loudness meter, an
//! oscilloscope), where [`crate::tasks`]'s discrete task pool is the
//! *construction offload* half.
//!
//! Two ways to drain:
//! - a `BackgroundTask` handler (in `moose_plugin`) on the shared pool,
//!   woken by a coalescing task each block - bounded threads, best when
//!   analysis is bursty or coalescable.
//! - a dedicated [`StreamWorker`] via [`AudioTap::spawn_worker`] - one
//!   owned thread that parks on the tap and drains sequentially. Consumer
//!   state lives thread-local (no lock), and it never stalls on unrelated
//!   pool work, at the cost of one thread per worker.
//!
//! The tap is a plain `#[skip]` field the plugin owns (usually
//! `Arc<AudioTap<S>>`), so both `process` (via `&params`) and the
//! handler (via `&params`) reach it - the same shared-`Arc` mechanism as
//! any audio -> worker channel. It composes with the pool rather than
//! introducing new threading:
//!
//! ```ignore
//! #[derive(Params)]
//! struct AnalyzerParams {
//!     #[skip]
//!     tap: Arc<AudioTap<f32>>,        // Default: a stereo tap at the default capacity
//!     // ... published spectrum atoms (also #[skip]) ...
//! }
//!
//! // process (audio thread):
//! params.tap.push_frames(&interleaved);
//! if let Some(t) = ctx.tasks::<Analyze>() { t.spawn_coalescing(Analyze); }
//!
//! // run (pool thread):
//! params.tap.drain_with(|chunk| { /* run the FFT, publish */ });
//! ```

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::Duration;

use crossbeam_utils::CachePadded;

/// Safety-net wake interval for a dedicated [`StreamWorker`]. Normal
/// wakeups come from `push_frames` unparking the thread; this only bounds
/// how long a missed unpark or a pending shutdown can go unnoticed.
const WORKER_PARK_TIMEOUT: Duration = Duration::from_millis(100);

/// Frame capacity [`AudioTap::default`] builds: 32768 stereo frames, a
/// generous consumer-scheduling margin (~170 ms at 192 kHz, ~740 ms at
/// 44.1 kHz). Call [`AudioTap::new`] for a different size or channel count.
const DEFAULT_TAP_FRAMES: usize = 32 * 1024;
/// Channel count [`AudioTap::default`] builds. Stereo is the common case;
/// call [`AudioTap::new`] for mono or higher channel counts.
const DEFAULT_TAP_CHANNELS: usize = 2;

/// A lock-free audio tap. The audio thread is the sole producer
/// ([`Self::push_frames`], wait-free); a background consumer drains it
/// ([`Self::drain_with`]).
///
/// A single-producer single-consumer sample ring: the producer copies a
/// whole block of frames in bulk and publishes it with one `Release` store
/// of `tail`, so a consumer only ever sees whole frames. Drop-on-full drops
/// whole frames. `head` and `tail` sit on their own cache lines so producer
/// and consumer never false-share.
///
/// Gate it with [`Self::set_active`]: while inactive (no editor open, no
/// analyzer listening) `push_frames` is one `Relaxed` load and returns.
pub struct AudioTap<S> {
    buf: Box<[UnsafeCell<MaybeUninit<S>>]>,
    channels: usize,
    /// Consumer position (samples, monotonic; index = pos % len).
    head: CachePadded<AtomicUsize>,
    /// Producer position (samples, monotonic; always frame-aligned).
    tail: CachePadded<AtomicUsize>,
    active: AtomicBool,
    /// Set by a dedicated worker just before it parks; the producer only
    /// pays the unpark syscall when this is set.
    parked: AtomicBool,
    /// Reused contiguous drain buffer. Its lock also serializes consumers:
    /// with a shared pool a second worker could pick up a coalesced drain
    /// while the first is still running, and the ring has one consumer at
    /// a time. `try_lock` makes the second worker bow out. Never locked on
    /// the audio thread.
    scratch: Mutex<Vec<S>>,
    /// The dedicated [`StreamWorker`] thread, if one drains this tap.
    waker: OnceLock<Thread>,
}

// SAFETY: slots in `buf` are written only by the single producer in the
// free region `[tail, head + len)` and read only by the consumer (serialized
// by `scratch`) in the published region `[head, tail)`. `tail` is published
// with Release after the writes and `head` with Release after the reads, so
// a slot is never accessed by both sides at once. `S: Send` moves values.
unsafe impl<S: Send> Sync for AudioTap<S> {}
// SAFETY: owning the ring owns its `S` values.
unsafe impl<S: Send> Send for AudioTap<S> {}

/// Builds a stereo tap at a default capacity (32768 frames, ~170 ms at
/// 192 kHz), so a plugin can hold an `Arc<AudioTap<S>>` as a `#[skip]`
/// field and still `#[derive(Default)]` its params. Use [`AudioTap::new`]
/// when the size or channel count needs to differ from the default.
impl<S: Copy + Send + 'static> Default for AudioTap<S> {
    fn default() -> Self {
        Self::new(DEFAULT_TAP_FRAMES, DEFAULT_TAP_CHANNELS)
    }
}

impl<S: Copy + Send + 'static> AudioTap<S> {
    /// Build a tap holding up to `frame_capacity` interleaved frames of
    /// `channels` each. Size `frame_capacity` for the worst realistic
    /// consumer-scheduling gap; drop-on-full is the safety net beyond it
    /// (e.g. the analyzer uses ~32k frames, ~170 ms at 192 kHz). Starts
    /// active.
    ///
    /// # Panics
    ///
    /// Panics if `channels` is zero.
    #[must_use]
    pub fn new(frame_capacity: usize, channels: usize) -> Self {
        assert!(channels > 0, "AudioTap needs at least one channel");
        let len = frame_capacity.max(1) * channels;
        Self {
            buf: (0..len)
                .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
                .collect(),
            channels,
            head: CachePadded::new(AtomicUsize::new(0)),
            tail: CachePadded::new(AtomicUsize::new(0)),
            active: AtomicBool::new(true),
            parked: AtomicBool::new(false),
            scratch: Mutex::new(Vec::with_capacity(len)),
            waker: OnceLock::new(),
        }
    }

    /// Channel count each frame carries.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Turn the tap on or off (e.g. on editor open/close). While off,
    /// [`Self::push_frames`] costs one `Relaxed` load and buffers nothing.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    /// Whether [`Self::push_frames`] currently buffers frames.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Push interleaved frames from the audio thread. Wait-free: one bulk
    /// copy and one `Release` store per call. Drops whole frames (never a
    /// partial one, so a drop can't desync channels) once the ring is full;
    /// a trailing partial frame in `interleaved` is ignored.
    pub fn push_frames(&self, interleaved: &[S]) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let len = self.buf.len();
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let free = len - (tail - head);
        let n = (interleaved.len().min(free) / self.channels) * self.channels;
        if n > 0 {
            let (first_span, second_span) = ring_spans(tail, n, len);
            let split = first_span.len();
            self.write_slots(first_span.start, &interleaved[..split]);
            self.write_slots(second_span.start, &interleaved[split..n]);
            self.tail.store(tail + n, Ordering::Release);
        }
        if let Some(worker) = self.waker.get() {
            // Dekker pair with the worker's `parked` store + ring re-check:
            // either we see it parked, or it sees the new tail.
            fence(Ordering::SeqCst);
            if self.parked.load(Ordering::Relaxed) && self.parked.swap(false, Ordering::AcqRel) {
                worker.unpark();
            }
        }
    }

    fn write_slots(&self, start: usize, src: &[S]) {
        for (slot, &sample) in self.buf[start..start + src.len()].iter().zip(src) {
            // SAFETY: producer-only region `[tail, head + len)` (see the
            // `Sync` impl); no reader touches these slots until `tail` moves.
            unsafe { (*slot.get()).write(sample) };
        }
    }

    /// Discard everything buffered. Called off the audio thread (e.g.
    /// from `reset` on a sample-rate change, so frames captured at the
    /// old rate aren't analyzed against the new one). Serialized with
    /// [`Self::drain_with`]; if a drain is mid-flight this is a no-op and
    /// the drain finishes the stale frames - `reset` should follow with
    /// the consumer's own state reset.
    pub fn clear(&self) {
        let Ok(_guard) = self.scratch.try_lock() else {
            return;
        };
        let tail = self.tail.load(Ordering::Acquire);
        self.head.store(tail, Ordering::Release);
    }

    /// Drain the buffered frames and hand them to `f` as one interleaved
    /// slice - always a whole number of frames. Runs on the consumer (a
    /// pool worker); safe to call from a `BackgroundTask::run`. If another
    /// worker is already draining this tap it returns without
    /// double-draining - that worker sees the same data. `f` is not called
    /// when nothing is buffered.
    pub fn drain_with(&self, mut f: impl FnMut(&[S])) {
        let Ok(mut scratch) = self.scratch.try_lock() else {
            return;
        };
        let len = self.buf.len();
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let n = tail - head;
        if n == 0 {
            return;
        }
        scratch.clear();
        let (first_span, second_span) = ring_spans(head, n, len);
        for slot in self.buf[first_span].iter().chain(&self.buf[second_span]) {
            // SAFETY: consumer-only region `[head, tail)`, published by the
            // producer's Release store of `tail` (Acquire above) and fully
            // initialized by it.
            scratch.push(unsafe { (*slot.get()).assume_init() });
        }
        self.head.store(tail, Ordering::Release);
        f(&scratch);
    }

    fn has_pending(&self) -> bool {
        self.tail.load(Ordering::Acquire) != self.head.load(Ordering::Acquire)
    }

    /// Spawn a dedicated thread that drains this tap sequentially. The
    /// thread parks until [`Self::push_frames`] unparks it, then hands
    /// every buffered frame to `on_drain` as one interleaved slice, in
    /// order. Consumer state lives inside the closure - a single owner,
    /// so no lock. The returned [`StreamWorker`] joins the thread on drop.
    ///
    /// This is the dedicated-thread alternative to draining on the shared
    /// task pool: pick it when the consumer runs continuously and would
    /// otherwise contend with unrelated pool work. It spends one thread
    /// per worker, so unlike the pool it does not bound thread growth.
    ///
    /// Attach **at most one** worker per tap: the per-sample ring has a
    /// single consumer, and only one thread can be registered for the
    /// wake-on-push. Drain a tap with either a `StreamWorker` or the shared
    /// pool, not both.
    ///
    /// # Panics
    ///
    /// Panics if a worker is already attached to this tap, or if the OS
    /// refuses to spawn the worker thread.
    #[must_use]
    pub fn spawn_worker(
        self: Arc<Self>,
        name: &str,
        mut on_drain: impl FnMut(&[S]) + Send + 'static,
    ) -> StreamWorker {
        // Fail loud on a second attach rather than silently registering no
        // waker (which would fall back to the park timeout and race the
        // first worker on the drain lock). Checked before spawning so a
        // rejected call leaks no thread.
        assert!(
            self.waker.get().is_none(),
            "AudioTap already has a StreamWorker; attach at most one worker per tap",
        );
        let tap = Arc::clone(&self);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                while !shutdown_thread.load(Ordering::Acquire) {
                    tap.drain_with(&mut on_drain);
                    tap.parked.store(true, Ordering::Relaxed);
                    fence(Ordering::SeqCst);
                    if tap.has_pending() || shutdown_thread.load(Ordering::Acquire) {
                        tap.parked.store(false, Ordering::Relaxed);
                        continue;
                    }
                    thread::park_timeout(WORKER_PARK_TIMEOUT);
                    tap.parked.store(false, Ordering::Relaxed);
                }
            })
            .expect("spawn moose stream worker");
        // Publish the thread so `push_frames` can unpark it. Set from the
        // spawner (not the worker itself) so it is in place before the
        // first push; a push before it lands just relies on the timeout.
        let _ = self.waker.set(handle.thread().clone());
        StreamWorker {
            shutdown,
            thread: handle.thread().clone(),
            handle: Some(handle),
        }
    }
}

/// Handle to a dedicated [`AudioTap`] consumer thread spawned by
/// [`AudioTap::spawn_worker`]. Dropping it asks the thread to stop and
/// joins it, so the worker's lifetime is tied to whatever owns the handle
/// (typically a `#[skip]` field alongside the tap).
pub struct StreamWorker {
    shutdown: Arc<AtomicBool>,
    thread: Thread,
    handle: Option<JoinHandle<()>>,
}

impl Drop for StreamWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Wake the thread out of its park so it sees the flag now rather
        // than after the timeout.
        self.thread.unpark();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Split a circular-buffer span `[pos, pos + count)` on a ring of length `len`
/// into two contiguous in-bounds physical ranges (the second is empty when no
/// wrap occurs). Shared by [`AudioTap::push_frames`] and [`AudioTap::drain_with`].
#[inline]
fn ring_spans(pos: usize, count: usize, len: usize) -> (Range<usize>, Range<usize>) {
    let start = pos % len;
    let first = count.min(len - start);
    (start..start + first, 0..count - first)
}

/// Triple-buffer index bit marking the middle slot as holding a frame the
/// reader has not taken yet.
const TELEMETRY_FRESH: u8 = 0b100;
const TELEMETRY_INDEX: u8 = 0b011;

/// Wake callback a [`TelemetrySlot`] fires on the first publish after a read.
pub type TelemetryWake = Box<dyn Fn() + Send + Sync>;

/// Wait-free latest-value mailbox for meters, scopes and spectra: the audio
/// (or analysis) thread publishes whole frames of `T`, the GUI reads the
/// newest one. Three slots - one being written, one being read, one
/// published - so neither side ever waits or sees a torn frame, and nothing
/// allocates after construction.
///
/// Idle costs nothing: [`Self::read_with`] returns `None` when no new frame
/// arrived, and the optional wake callback fires once per read cycle (the
/// first publish after a read), so a silent plugin drives a 0 Hz repaint.
///
/// Single writer, single reader: a second concurrent writer (or reader) is
/// refused (`false` / `None`) instead of racing.
pub struct TelemetrySlot<T> {
    slots: [UnsafeCell<T>; 3],
    /// Index of the published slot, plus [`TELEMETRY_FRESH`].
    middle: AtomicU8,
    /// Writer-owned slot index (touched only under `writing`).
    back: AtomicU8,
    /// Reader-owned slot index (touched only under `reading`).
    front: AtomicU8,
    writing: AtomicBool,
    reading: AtomicBool,
    seq: AtomicU64,
    wake_armed: AtomicBool,
    wake: Option<TelemetryWake>,
}

// SAFETY: the writer only touches `slots[back]`, the reader only
// `slots[front]`, and the swap through `middle` (AcqRel) hands a slot from
// one side to the other with a happens-before edge. `writing`/`reading`
// keep each side single-threaded. `T: Send` lets values cross threads.
unsafe impl<T: Send> Sync for TelemetrySlot<T> {}
// SAFETY: owning the slot owns its `T` values.
unsafe impl<T: Send> Send for TelemetrySlot<T> {}

impl<T: Default> Default for TelemetrySlot<T> {
    fn default() -> Self {
        Self::new(T::default)
    }
}

impl<T> TelemetrySlot<T> {
    /// Three slots built by `init` (e.g. a zeroed spectrum of the right
    /// length), so publishing never allocates.
    #[must_use]
    pub fn new(mut init: impl FnMut() -> T) -> Self {
        Self {
            slots: [
                UnsafeCell::new(init()),
                UnsafeCell::new(init()),
                UnsafeCell::new(init()),
            ],
            middle: AtomicU8::new(1),
            back: AtomicU8::new(0),
            front: AtomicU8::new(2),
            writing: AtomicBool::new(false),
            reading: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            wake_armed: AtomicBool::new(true),
            wake: None,
        }
    }

    /// Call `wake` on the first publish after each read (coalesced), e.g.
    /// to request one editor repaint.
    #[must_use]
    pub fn with_wake(mut self, wake: TelemetryWake) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Writer: fill the back slot in place and publish it. Wait-free.
    /// Returns `false` (publishing nothing) if another writer is mid-publish.
    pub fn publish_with(&self, write: impl FnOnce(&mut T)) -> bool {
        if self.writing.swap(true, Ordering::Acquire) {
            return false;
        }
        let back = self.back.load(Ordering::Relaxed);
        // SAFETY: `back` is owned by the writer, which `writing` makes unique.
        write(unsafe { &mut *self.slots[usize::from(back)].get() });
        let old = self.middle.swap(back | TELEMETRY_FRESH, Ordering::AcqRel);
        self.back.store(old & TELEMETRY_INDEX, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
        self.writing.store(false, Ordering::Release);
        if let Some(wake) = &self.wake
            && self.wake_armed.swap(false, Ordering::AcqRel)
        {
            wake();
        }
        true
    }

    /// Reader: run `read` on the newest frame if one arrived since the last
    /// read, else `None`. Wait-free.
    pub fn read_with<R>(&self, read: impl FnOnce(&T) -> R) -> Option<R> {
        if self.reading.swap(true, Ordering::Acquire) {
            return None;
        }
        self.wake_armed.store(true, Ordering::Release);
        let result = if self.middle.load(Ordering::Acquire) & TELEMETRY_FRESH == 0 {
            None
        } else {
            let front = self.front.load(Ordering::Relaxed);
            let fresh = self.middle.swap(front, Ordering::AcqRel) & TELEMETRY_INDEX;
            self.front.store(fresh, Ordering::Relaxed);
            // SAFETY: `fresh` is now reader-owned, and `reading` makes the
            // reader unique.
            Some(read(unsafe { &*self.slots[usize::from(fresh)].get() }))
        };
        self.reading.store(false, Ordering::Release);
        result
    }

    /// Frames published so far.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }
}

impl<T: Copy> TelemetrySlot<T> {
    /// Writer: publish `value`. See [`Self::publish_with`].
    pub fn publish(&self, value: T) -> bool {
        self.publish_with(|slot| *slot = value)
    }

    /// Reader: the newest value, if one arrived since the last read.
    #[must_use]
    pub fn read(&self) -> Option<T> {
        self.read_with(|v| *v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_frames() {
        let tap = AudioTap::<f32>::new(16, 2);
        tap.push_frames(&[1.0, 2.0, 3.0, 4.0]); // two stereo frames
        let mut got = Vec::new();
        tap.drain_with(|chunk| got.extend_from_slice(chunk));
        assert_eq!(got, vec![1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn drop_on_full_stays_frame_aligned() {
        // Capacity 2 frames (4 samples). Push 4 frames; the last 2 drop.
        let tap = AudioTap::<i32>::new(2, 2);
        tap.push_frames(&[1, 1, 2, 2, 3, 3, 4, 4]);
        let mut got = Vec::new();
        tap.drain_with(|chunk| got.extend_from_slice(chunk));
        // Whatever survived is a whole number of frames (even length),
        // and never a split frame.
        assert_eq!(got.len() % 2, 0);
        assert_eq!(got, vec![1, 1, 2, 2]);
    }

    #[test]
    fn drain_of_empty_tap_does_not_call_f() {
        let tap = AudioTap::<f32>::new(4, 1);
        let mut called = false;
        tap.drain_with(|_| called = true);
        assert!(!called, "no callback when nothing is buffered");
    }

    #[test]
    fn stream_worker_drains_in_order() {
        use std::sync::mpsc;

        let tap = Arc::new(AudioTap::<i32>::new(64, 2));
        let (tx, rx) = mpsc::channel();
        let worker = tap
            .clone()
            .spawn_worker("test-stream-worker", move |chunk| {
                for &sample in chunk {
                    let _ = tx.send(sample);
                }
            });
        tap.push_frames(&[1, 2, 3, 4]);

        // The worker drains FIFO, so the samples arrive in push order.
        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("worker drained the pushed frames"),
            );
        }
        assert_eq!(got, vec![1, 2, 3, 4]);
        drop(worker);
    }

    #[test]
    fn default_is_a_usable_stereo_tap() {
        let tap = AudioTap::<f32>::default();
        assert_eq!(tap.channels(), DEFAULT_TAP_CHANNELS);
        tap.push_frames(&[1.0, 2.0]);
        let mut got = Vec::new();
        tap.drain_with(|chunk| got.extend_from_slice(chunk));
        assert_eq!(got, vec![1.0, 2.0]);
    }

    /// The producer pushes a frame's channels one at a time, so a drain
    /// running concurrently routinely lands between them. Every chunk
    /// handed to `f` must still be a whole number of frames - otherwise a
    /// consumer deinterleaving with `chunks_exact(2)` gets a channel-swapped
    /// chunk. Sizing the ring for the whole run rules out drops, so the
    /// reassembled stream must also be the exact FIFO sequence.
    ///
    /// Several independent rounds: each producer/consumer start is its own
    /// race, so a regressed drain (handing off partial frames) is caught
    /// with high probability, while the correct one always passes.
    ///
    /// Skipped under Miri: 400k pushes across two threads per round are
    /// hour-scale in the interpreter, and the mid-frame race it soaks for
    /// depends on real thread timing Miri's scheduler doesn't reproduce.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    #[cfg_attr(
        miri,
        ignore = "concurrency soak - too slow under Miri, no timing repro"
    )]
    #[test]
    fn concurrent_drain_hands_out_whole_frames() {
        use std::time::Instant;

        let frames = 100_000usize;
        for _round in 0..4 {
            let tap = Arc::new(AudioTap::<i32>::new(frames, 2));

            let producer = {
                let tap = Arc::clone(&tap);
                thread::spawn(move || {
                    // Frame i is [2i, 2i+1]: L even, R odd, values consecutive
                    // across the stream, so any split or swap is visible.
                    for i in 0..frames as i32 {
                        tap.push_frames(&[2 * i, 2 * i + 1]);
                    }
                })
            };

            let mut got: Vec<i32> = Vec::with_capacity(frames * 2);
            let start = Instant::now();
            while got.len() < frames * 2 {
                tap.drain_with(|chunk| {
                    assert_eq!(
                        chunk.len() % 2,
                        0,
                        "drain handed a partial frame (len {})",
                        chunk.len()
                    );
                    got.extend_from_slice(chunk);
                });
                assert!(start.elapsed() < Duration::from_secs(30), "drain stalled");
            }
            producer.join().unwrap();

            // No drops (ring sized for the run) means strict FIFO: sample j is j.
            assert_eq!(got.len(), frames * 2);
            for (j, &v) in got.iter().enumerate() {
                assert_eq!(v, j as i32, "sample {j} out of place - frame misaligned");
            }
        }
    }

    #[test]
    #[should_panic(expected = "at most one worker per tap")]
    fn second_worker_panics() {
        let tap = Arc::new(AudioTap::<i32>::new(16, 2));
        let _first = tap.clone().spawn_worker("first", |_| {});
        // A second worker on the same tap is misuse and must fail loudly.
        let _second = tap.clone().spawn_worker("second", |_| {});
    }

    #[test]
    fn inactive_tap_buffers_nothing() {
        let tap = AudioTap::<f32>::new(16, 2);
        tap.set_active(false);
        assert!(!tap.is_active());
        for _ in 0..100 {
            tap.push_frames(&[1.0, 2.0, 3.0, 4.0]);
        }
        let mut calls = 0;
        tap.drain_with(|_| calls += 1);
        assert_eq!(calls, 0, "an inactive tap must buffer nothing");
        tap.set_active(true);
        tap.push_frames(&[5.0, 6.0]);
        let mut got = Vec::new();
        tap.drain_with(|c| got.extend_from_slice(c));
        assert_eq!(got, vec![5.0, 6.0]);
    }

    #[test]
    fn bulk_push_wraps_and_ignores_trailing_partial_frame() {
        let tap = AudioTap::<i32>::new(4, 2); // 8 samples
        tap.push_frames(&[1, 1, 2, 2, 3, 3]);
        let mut got = Vec::new();
        tap.drain_with(|c| got.extend_from_slice(c));
        assert_eq!(got, vec![1, 1, 2, 2, 3, 3]);
        // Wraps the ring end; the dangling 9 is not a whole frame.
        tap.push_frames(&[4, 4, 5, 5, 6, 6, 9]);
        got.clear();
        tap.drain_with(|c| got.extend_from_slice(c));
        assert_eq!(got, vec![4, 4, 5, 5, 6, 6]);
    }

    #[test]
    fn clear_discards_buffered_frames() {
        let tap = AudioTap::<i32>::new(4, 1);
        tap.push_frames(&[1, 2, 3]);
        tap.clear();
        let mut called = false;
        tap.drain_with(|_| called = true);
        assert!(!called);
    }

    #[test]
    fn telemetry_slot_returns_only_new_frames() {
        let slot = TelemetrySlot::<u32>::default();
        assert_eq!(slot.read(), None, "nothing published yet");
        assert!(slot.publish(1));
        assert!(slot.publish(2));
        assert_eq!(slot.read(), Some(2), "newest wins");
        assert_eq!(slot.read(), None, "idle: no new frame");
        assert_eq!(slot.seq(), 2);
    }

    #[test]
    fn telemetry_wake_is_coalesced_per_read() {
        use std::sync::atomic::AtomicU32;
        let wakes = Arc::new(AtomicU32::new(0));
        let w = Arc::clone(&wakes);
        let slot = TelemetrySlot::<u8>::default().with_wake(Box::new(move || {
            w.fetch_add(1, Ordering::Relaxed);
        }));
        for v in 0..10 {
            slot.publish(v);
        }
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        let _ = slot.read();
        slot.publish(1);
        slot.publish(2);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    /// Every frame is `[k; 64]`; a torn read would mix two `k`s.
    #[cfg_attr(miri, ignore = "concurrency soak")]
    #[test]
    fn telemetry_slot_never_tears() {
        let slot = Arc::new(TelemetrySlot::new(|| [0u64; 64]));
        let writer = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                for k in 1..=200_000u64 {
                    slot.publish_with(|f| f.fill(k));
                }
            })
        };
        let mut last = 0;
        let mut drain = || {
            if let Some(k) = slot.read_with(|f| {
                assert!(f.iter().all(|&v| v == f[0]), "torn frame");
                f[0]
            }) {
                assert!(k >= last, "frames go backwards");
                last = k;
                true
            } else {
                false
            }
        };
        while !writer.is_finished() {
            if !drain() {
                std::hint::spin_loop();
            }
        }
        writer.join().unwrap();
        // Writer published 200_000 before exiting; drain once after join in case
        // the final publish landed after the last poll above.
        let _ = drain();
        assert_eq!(last, 200_000);
    }
}

/// Surgical Kani formal proofs (`cargo kani -p moose-core`) for the unsafe
/// ring-buffer span math in [`AudioTap`] and the wait-free triple-buffer slot
/// ownership invariants in [`TelemetrySlot`].
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn span_contains(span: &Range<usize>, idx: usize) -> bool {
        idx >= span.start && idx < span.end
    }

    /// Proves that [`AudioTap`]'s `ring_spans` wrap-around indexing always
    /// stays strictly in bounds, never self-overlaps, preserves exact length,
    /// keeps producer writes `[tail, tail + push_n)` disjoint from consumer
    /// reads `[head, tail)` in physical ring space, and preserves frame
    /// alignment. Contains zero `kani::assume` calls (non-vacuous).
    #[kani::proof]
    #[kani::unwind(18)]
    fn audio_tap_ring_spans_in_bounds_and_disjoint() {
        let channels = usize::from(kani::any::<u8>() & 3) + 1; // 1..=4
        let frame_cap = usize::from(kani::any::<u8>() & 3) + 1; // 1..=4
        let len = frame_cap * channels; // 1..=16

        let head = usize::from(kani::any::<u8>() & 0x3f); // 0..=63
        let buffered_frames = usize::from(kani::any::<u8>()) % (frame_cap + 1);
        let buffered = buffered_frames * channels;
        let tail = head + buffered;
        let free = len - (tail - head);

        let avail = usize::from(kani::any::<u8>() & 0x1f); // 0..=31
        let push_n = (avail.min(free) / channels) * channels;
        assert!(push_n <= free);
        assert!(push_n <= avail);
        assert_eq!(push_n % channels, 0);

        let (p1, p2) = ring_spans(tail, push_n, len);
        let (c1, c2) = ring_spans(head, buffered, len);

        // Strict in-bounds and exact total length for both producer and consumer spans.
        assert!(p1.start <= p1.end && p1.end <= len);
        assert!(p2.start == 0 && p2.end <= len);
        assert_eq!(p1.len() + p2.len(), push_n);
        if !p2.is_empty() {
            assert!(p2.end <= p1.start);
        }

        assert!(c1.start <= c1.end && c1.end <= len);
        assert!(c2.start == 0 && c2.end <= len);
        assert_eq!(c1.len() + c2.len(), buffered);
        if !c2.is_empty() {
            assert!(c2.end <= c1.start);
        }

        // Physical disjointness: no slot index is simultaneously written by the
        // producer and read by the consumer.
        for idx in 0..len {
            let in_prod = span_contains(&p1, idx) || span_contains(&p2, idx);
            let in_cons = span_contains(&c1, idx) || span_contains(&c2, idx);
            assert!(!(in_prod && in_cons));
        }
    }

    /// Proves that [`TelemetrySlot`] keeps `back`, `middle & TELEMETRY_INDEX`,
    /// and `front` as a pairwise-distinct permutation of `{0, 1, 2}` across all
    /// bounded symbolic publish/read sequences, and that every `read()` returns
    /// the exact latest published payload with monotonic sequence numbers.
    #[kani::proof]
    #[kani::unwind(8)]
    fn telemetry_slot_disjoint_ownership_and_latest_value() {
        let slot = TelemetrySlot::<u32>::new(|| 0);
        let mut has_unread = false;
        let mut latest: u32 = 0;
        let mut expected_seq: u64 = 0;

        for _ in 0..6 {
            if kani::any::<bool>() {
                let val: u32 = kani::any();
                assert!(slot.publish(val));
                latest = val;
                has_unread = true;
                expected_seq += 1;
            } else {
                let got = slot.read();
                if has_unread {
                    assert_eq!(got, Some(latest));
                    has_unread = false;
                } else {
                    assert_eq!(got, None);
                }
            }

            let back = slot.back.load(Ordering::Relaxed);
            let mid = slot.middle.load(Ordering::Relaxed) & TELEMETRY_INDEX;
            let front = slot.front.load(Ordering::Relaxed);
            assert!(back < 3 && mid < 3 && front < 3);
            assert!(back != mid && back != front && mid != front);
            assert_eq!(slot.seq(), expected_seq);
        }
    }
}
