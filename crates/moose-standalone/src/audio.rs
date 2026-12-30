//! Shared cpal audio setup + callback. One implementation used by
//! both `windowed` and `headless` runners.
//!
//! Both the input and output cpal streams are owned by dedicated
//! worker threads (cpal `Stream` is `!Send` on macOS, so it can't
//! cross threads). UI / menu / CLI callers manipulate them through
//! `Send + Sync` controllers (`InputController`, `OutputController`)
//! that talk to the workers via `mpsc` channels:
//!
//! - **Toggle / enable** for input (drop the cpal input stream when
//!   off - saves CPU and skips the OS mic permission prompt) and
//!   output (mute - keep the stream open so processing keeps ticking,
//!   just zero-fill the speaker buffer).
//! - **Switch device** for either side. Worker drops the old stream
//!   and opens a new one against the requested device name; on
//!   failure the previous device's name remains in place and the
//!   audio callback keeps running unchanged.

use crossbeam_queue::ArrayQueue;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError, mpsc};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use moose_core::buffer::RawBufferScratch;
use moose_core::bus_routing::{BusActivation, BusRouting, bus_layout_fits_routing};
use moose_core::cast::sample_count_usize;
use moose_core::chunked_process::{ChunkedProcess, process_chunked_with_bus_routing_and_catalog};
use moose_core::config::{AudioConfig, ProcessMode};
use moose_core::events::{
    EVENT_LIST_PREALLOC, Event, EventBody, EventList, OutputEventStatus, finish_output_delivery,
};
use moose_core::export::{PluginExport, read_custom_state_offthread};
use moose_core::snapshot::{SnapshotGeneration, SnapshotSlot};
use moose_core::tasks::InstanceContext;
use moose_core::wrapper::{
    AUDIO_HANDSHAKE_WAIT, PanicLatch, run_audio_block_latched, run_extern_callback_latched,
};
use moose_params::{ParamCatalog, Params};

use crate::cli::Options;

/// GAP-1 identity of the standalone runner (it is its own host).
fn standalone_host() -> moose_core::info::HostIdentity {
    moose_core::info::HostIdentity::new(moose_core::info::HostFormat::Standalone)
        .with_name("moose-standalone")
        .with_version(env!("CARGO_PKG_VERSION"))
}
use crate::transport::Transport;
use crate::vlog;

type BoxErr = Box<dyn std::error::Error>;

/// Per-stream audio-callback scratch for the channel-pointer arrays
/// fed into [`RawBufferScratch::build`]. cpal's stream closure must
/// be `Send + 'static`, but `Vec<*const f32>` / `Vec<*mut f32>` are
/// `!Send` because raw pointers don't carry thread-safety. The cpal
/// closure runs on a single dedicated audio thread per stream and the
/// pointer values are written + consumed within one callback (they
/// always alias `input_bufs` / `channel_bufs` on the same stack
/// frame), so the closure capture is sound.
struct CallbackPtrScratch {
    inputs: Vec<*const f32>,
    outputs: Vec<*mut f32>,
}
// SAFETY: see [`CallbackPtrScratch`] doc.
unsafe impl Send for CallbackPtrScratch {}

impl CallbackPtrScratch {
    /// Point the arrays at this block's lanes. Allocation-free within the
    /// capacities reserved at stream setup.
    fn fill(&mut self, inputs: &[Vec<f32>], outputs: &mut [Vec<f32>]) {
        self.inputs.clear();
        self.outputs.clear();
        self.inputs.extend(inputs.iter().map(Vec::as_ptr));
        self.outputs.extend(outputs.iter_mut().map(Vec::as_mut_ptr));
    }
}

/// Widest interleaved mic-input frame the ring carries. The input
/// callback normalizes the capture device's frames to the ring width
/// (the output stream's channel count); this bounds the fixed-size
/// frame so the ring is a lock-free, alloc-free `ArrayQueue`. A wider
/// output folds its extra channels onto these.
const MAX_INPUT_RING_CHANNELS: usize = 16;

/// One interleaved mic-input frame, fixed-width so the ring never
/// allocates. Only the first `width` lanes are meaningful (the ring
/// width; see [`normalize_input_frame`]).
#[derive(Clone, Copy)]
struct InputFrame {
    samples: [f32; MAX_INPUT_RING_CHANNELS],
}

/// Lock-free hand-off from the input (capture) audio thread to the
/// output (render) audio thread. Bounded and drop-oldest on overflow -
/// see [`build_and_play_input_stream`]. Frame-granular so an overflow
/// drop never splits an interleaved frame (which would shift channel
/// alignment).
type InputRing = ArrayQueue<InputFrame>;

/// Normalize one native capture frame (`src`, `src.len()` interleaved
/// channels) to a ring frame of `width` channels. A mono source
/// broadcasts to every lane (so a mono mic feeds both plugin inputs); a
/// wider source is truncated, a narrower one zero-fills past its
/// channels. Pure arithmetic - safe on the audio thread.
fn normalize_input_frame(src: &[f32], width: usize) -> InputFrame {
    let mut frame = InputFrame {
        samples: [0.0; MAX_INPUT_RING_CHANNELS],
    };
    let w = width.min(MAX_INPUT_RING_CHANNELS);
    if src.len() == 1 {
        for lane in &mut frame.samples[..w] {
            *lane = src[0];
        }
    } else {
        for (lane, &s) in frame.samples[..w].iter_mut().zip(src.iter()) {
            *lane = s;
        }
    }
    frame
}

/// A queued MIDI event the UI thread hands off to the audio callback.
#[derive(Clone, Copy, Debug)]
pub struct MidiEvent {
    pub body: EventBody,
    /// Plugin MIDI input port this event targets. Device input stamps
    /// the port its `--midi-input` slot maps to; the QWERTY keyboard
    /// uses `0`.
    pub port: u8,
}

/// Shared non-RT custom-state queue and snapshot cache between the UI thread
/// and the dedicated `moose-standalone-state` worker thread.
///
/// Editor-initiated `load_state` payloads are enqueued here (newest wins) and
/// executed on the dedicated non-RT worker thread while holding the plugin
/// mutex, so `load_state` never runs on the real-time audio callback thread or
/// trips the `audio.process` watchdog (the audio callback sees `try_lock` fail
/// and emits clean silence). [`Self::read_state`] serves UI-thread `get_state`
/// calls without ever blocking on the plugin mutex or returning empty state.
#[derive(Clone)]
pub struct StateLoader {
    inner: Arc<StateLoaderInner>,
}

impl std::fmt::Debug for StateLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let slot = lock(&self.inner.state);
        f.debug_struct("StateLoader")
            .field("seq", &slot.seq)
            .field("has_pending", &slot.pending.is_some())
            .field("in_flight", &slot.in_flight.is_some())
            .field("cached_len", &slot.cached.len())
            .field("shutdown", &slot.shutdown)
            .finish()
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<StateLoader>();
};

/// Poll interval while [`StateLoader::read_state`] waits up to
/// [`AUDIO_HANDSHAKE_WAIT`] for an idle, briefly-contended plugin lock (for
/// example a real-time audio block). Matches `moose_core::state::WAIT_POLL_INTERVAL`.
const LIVE_STATE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_micros(250);

struct StateLoaderInner {
    state: Mutex<StateSlot>,
    wake: Condvar,
    panic_latch: Arc<PanicLatch>,
}

struct StateSlot {
    /// Monotonic counter bumped on every enqueue, direct sync, or completed
    /// load so a racing idle `try_lock` read cannot overwrite the cache with
    /// stale bytes.
    seq: u64,
    /// Newest queued `load_state` payload not yet picked up by the worker
    /// (capacity 1, newest wins).
    pending: Option<(u64, Arc<Vec<u8>>)>,
    /// Payload currently executing inside `plugin.load_state` on the worker.
    in_flight: Option<(u64, Arc<Vec<u8>>)>,
    /// Last known valid custom-state snapshot (seeded at launch, refreshed
    /// after every completed `load_state`, native preset load, and uncontended
    /// `read_state`).
    cached: Vec<u8>,
    /// Present when the plugin accepted non-empty custom bytes in `load_state`
    /// while its synchronous `read_custom_state_offthread` returned empty (for
    /// example an async `SnapshotPublisher` plugin whose fresh snapshot hasn't
    /// landed yet). Bound to the post-load [`SnapshotGeneration`] so any newer
    /// `mark_state_loaded`, non-empty live read, or native preset sync clears it.
    fallback_gen: Option<SnapshotGeneration>,
    /// Set by `shutdown()` so the worker exits without starting queued loads.
    shutdown: bool,
}

impl StateLoader {
    /// Spawn the dedicated non-RT state worker (`moose-standalone-state`) and
    /// return its `Send + Sync` handle together with the join handle.
    pub(crate) fn spawn<P: PluginExport>(
        plugin: Arc<Mutex<P>>,
        panic_latch: Arc<PanicLatch>,
        initial_state: Vec<u8>,
    ) -> Result<(Self, std::thread::JoinHandle<()>), String> {
        let inner = Arc::new(StateLoaderInner {
            state: Mutex::new(StateSlot {
                seq: 0,
                pending: None,
                in_flight: None,
                cached: initial_state,
                fallback_gen: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
            panic_latch,
        });
        let worker_inner = Arc::clone(&inner);
        let handle = std::thread::Builder::new()
            .name("moose-standalone-state".into())
            .spawn(move || run_state_worker(&plugin, &worker_inner))
            .map_err(|e| format!("could not spawn the state worker: {e}"))?;
        Ok((Self { inner }, handle))
    }

    /// Queue a custom-state payload for off-audio `load_state` execution
    /// (newest wins). Never acquires the plugin mutex or blocks on an
    /// in-flight load. No-op after shutdown.
    pub fn enqueue(&self, data: Vec<u8>) {
        let mut slot = lock(&self.inner.state);
        if slot.shutdown {
            return;
        }
        slot.seq = slot.seq.wrapping_add(1);
        let seq = slot.seq;
        slot.pending = Some((seq, Arc::new(data)));
        self.inner.wake.notify_one();
    }

    /// Refresh the cached snapshot after a direct non-worker state mutation
    /// (such as a native preset load) and update any async-publisher fallback
    /// generation.
    pub(crate) fn sync_cached(&self, bytes: Vec<u8>, fallback_gen: Option<SnapshotGeneration>) {
        let mut slot = lock(&self.inner.state);
        slot.cached = bytes;
        slot.fallback_gen = fallback_gen;
        slot.seq = slot.seq.wrapping_add(1);
        self.inner.wake.notify_all();
    }

    /// Read the plugin's custom state without blocking behind a slow
    /// `load_state`.
    ///
    /// - While a queued or in-flight `set_state` load is running, returns that
    ///   newest pending/in-flight payload immediately until the load commits or
    ///   is rejected/reverted to the last committed state.
    /// - When idle, attempts a non-blocking `try_lock` to read live state and
    ///   refresh the cache. If `plugin` is briefly contended (e.g. an audio
    ///   block is running), retries up to [`AUDIO_HANDSHAKE_WAIT`] (50 ms) so
    ///   direct mutations (such as internal edits or preset loads) are observed
    ///   freshly, returning immediately if a new `set_state` arrives meanwhile.
    /// - Only if contention persists past [`AUDIO_HANDSHAKE_WAIT`] (or the
    ///   mutex is poisoned) falls back to any current-generation off-thread
    ///   [`SnapshotSlot`] payload or the last valid cached snapshot — never
    ///   stalling the UI behind multi-second locks and never silently returning
    ///   empty state.
    #[must_use]
    pub fn read_state<P: PluginExport>(
        &self,
        plugin: &Arc<Mutex<P>>,
        snapshot_slot: &SnapshotSlot,
    ) -> Vec<u8> {
        if self.inner.panic_latch.is_failed() {
            return lock(&self.inner.state).cached.clone();
        }
        let deadline = std::time::Instant::now() + AUDIO_HANDSHAKE_WAIT;
        let mut spins = 0u8;

        loop {
            if self.inner.panic_latch.is_failed() {
                return lock(&self.inner.state).cached.clone();
            }
            let seq = {
                let slot = lock(&self.inner.state);
                if let Some((_, bytes)) = &slot.pending {
                    return (**bytes).clone();
                }
                if let Some((_, bytes)) = &slot.in_flight {
                    return (**bytes).clone();
                }
                slot.seq
            };

            match plugin.try_lock() {
                Ok(guard) => {
                    if self.inner.panic_latch.is_failed() {
                        drop(guard);
                        return lock(&self.inner.state).cached.clone();
                    }
                    let live = run_extern_callback_latched::<P, _>(
                        &self.inner.panic_latch,
                        "standalone",
                        "save_state()",
                        || read_custom_state_offthread(&*guard),
                    );
                    let current_gen = snapshot_slot.generation();
                    drop(guard);
                    let Some(live) = live else {
                        return lock(&self.inner.state).cached.clone();
                    };
                    let mut slot = lock(&self.inner.state);
                    if let Some((_, bytes)) = &slot.pending {
                        return (**bytes).clone();
                    }
                    if let Some((_, bytes)) = &slot.in_flight {
                        return (**bytes).clone();
                    }
                    if slot.seq != seq {
                        return slot.cached.clone();
                    }
                    if !live.is_empty() {
                        slot.cached.clone_from(&live);
                        slot.fallback_gen = None;
                        return live;
                    }
                    if slot.fallback_gen == Some(current_gen) {
                        return slot.cached.clone();
                    }
                    slot.fallback_gen = None;
                    slot.cached.clear();
                    return live;
                }
                Err(TryLockError::Poisoned(_)) => break,
                Err(TryLockError::WouldBlock) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    if spins < 4 {
                        spins += 1;
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep((deadline - now).min(LIVE_STATE_POLL_INTERVAL));
                    }
                }
            }
        }

        let (cached, fallback_gen) = {
            let slot = lock(&self.inner.state);
            if let Some((_, bytes)) = &slot.pending {
                return (**bytes).clone();
            }
            if let Some((_, bytes)) = &slot.in_flight {
                return (**bytes).clone();
            }
            (slot.cached.clone(), slot.fallback_gen)
        };
        if self.inner.panic_latch.is_failed() {
            return cached;
        }
        let fallback_active = fallback_gen == Some(snapshot_slot.generation());
        match snapshot_slot.read_offthread() {
            Some(bytes) if !bytes.is_empty() || !fallback_active => bytes,
            _ => cached,
        }
    }

    /// Signal the state worker to exit without starting any newly queued loads.
    pub(crate) fn shutdown(&self) {
        let mut slot = lock(&self.inner.state);
        slot.shutdown = true;
        slot.pending = None;
        self.inner.wake.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn wait_idle(&self, timeout: std::time::Duration) -> bool {
        let mut slot = lock(&self.inner.state);
        let deadline = std::time::Instant::now() + timeout;
        while slot.pending.is_some() || slot.in_flight.is_some() {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if rem.is_zero() {
                return false;
            }
            let (next, res) = self
                .inner
                .wake
                .wait_timeout(slot, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot = next;
            if res.timed_out() {
                return slot.pending.is_none() && slot.in_flight.is_none();
            }
        }
        true
    }
}

fn run_state_worker<P: PluginExport>(plugin: &Arc<Mutex<P>>, inner: &StateLoaderInner) {
    struct ClearInFlight<'a> {
        inner: &'a StateLoaderInner,
        armed: bool,
    }
    impl Drop for ClearInFlight<'_> {
        fn drop(&mut self) {
            if self.armed {
                let mut slot = lock(&self.inner.state);
                slot.in_flight = None;
                slot.seq = slot.seq.wrapping_add(1);
                self.inner.wake.notify_all();
            }
        }
    }

    loop {
        let (seq, bytes) = {
            let mut slot = lock(&inner.state);
            loop {
                if slot.shutdown {
                    slot.pending = None;
                    return;
                }
                if let Some(next) = slot.pending.take() {
                    slot.in_flight = Some((next.0, Arc::clone(&next.1)));
                    break next;
                }
                slot = inner
                    .wake
                    .wait(slot)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };

        let mut unwind_guard = ClearInFlight { inner, armed: true };

        // Execute `load_state` and post-load snapshot read-back on this non-RT
        // thread while holding `plugin`, skipping loads while `panic_latch` is
        // failed (matching the audio callback). Wrapping the entire post-lock
        // plugin sequence (`load_state`, `republish_snapshot`, and
        // `read_custom_state_offthread`) inside a single
        // `run_extern_callback_latched` closure keeps `plugin` unpoisoned,
        // records any plugin panic on `panic_latch`, and keeps this worker
        // thread alive so recovery after `panic_latch.clear()` works.
        let update = if inner.panic_latch.is_failed() {
            None
        } else {
            let mut guard = lock(plugin);
            if inner.panic_latch.is_failed() {
                None
            } else {
                run_extern_callback_latched::<P, _>(
                    &inner.panic_latch,
                    "standalone",
                    "load_state()",
                    || match guard.load_state(bytes.as_slice()) {
                        Ok(()) => {
                            let snap = guard.snapshot_slot();
                            snap.mark_state_loaded();
                            guard.republish_snapshot();
                            let refreshed = read_custom_state_offthread(&*guard);
                            if !refreshed.is_empty() || bytes.is_empty() {
                                Some((refreshed, None))
                            } else {
                                Some(((*bytes).clone(), Some(snap.generation())))
                            }
                        }
                        Err(e) => {
                            eprintln!("moose-standalone: load_state failed: {e}");
                            let current = read_custom_state_offthread(&*guard);
                            (!current.is_empty()).then_some((current, None))
                        }
                    },
                )
                .flatten()
            }
        };

        {
            let mut slot = lock(&inner.state);
            if let Some((updated, fallback_gen)) = update {
                slot.cached = updated;
                slot.fallback_gen = fallback_gen;
            }
            debug_assert!(slot.in_flight.as_ref().is_some_and(|(s, _)| *s == seq));
            slot.in_flight = None;
            slot.seq = slot.seq.wrapping_add(1);
            inner.wake.notify_all();
        }
        unwind_guard.armed = false;
    }
}

/// Shared audio-thread resources handed back from `start_audio`.
///
/// The output stream is owned by a worker thread, not by this
/// struct, so `AudioHandles` is fully `Send`. Both worker threads exit
/// when `AudioHandles` drops (or when all `OutputController` clones
/// drop for the audio worker).
pub struct AudioHandles<P: PluginExport> {
    /// Event queue hardware MIDI pushes into; drained by the audio callback
    /// each block.
    pub pending: Arc<ArrayQueue<MidiEvent>>,
    /// Dedicated SPSC queue for QWERTY-to-MIDI events, isolated from hardware
    /// MIDI `force_push` bursts so typing-keyboard Note-Offs can never be
    /// evicted by external MIDI traffic.
    #[cfg_attr(
        not(feature = "gui"),
        allow(
            dead_code,
            reason = "written by windowed GUI shortcuts when the `gui` feature is enabled"
        )
    )]
    pub(crate) qwerty_pending: Arc<ArrayQueue<MidiEvent>>,
    /// Non-RT custom-state loader and snapshot cache (`set_state` /
    /// `get_state`), backed by the `moose-standalone-state` worker thread.
    pub state: StateLoader,
    /// Plugin instance shared between caller, state worker, and audio callback.
    pub plugin: Arc<Mutex<P>>,
    /// Audio config (sample rate, channels) resolved from the device.
    pub sample_rate: f64,
    pub channels: usize,
    pub is_effect: bool,
    /// `Send + Sync` handle for toggling mic input and switching
    /// the input device. Backed by a worker thread that owns the
    /// (`!Send`) cpal input stream.
    pub input: InputController,
    /// `Send + Sync` handle for switching the output device.
    /// Backed by a worker thread that owns the (`!Send`) cpal
    /// output stream.
    pub output: OutputController,
    /// Shared transport state; UI thread toggles play/stop, audio
    /// thread advances position each block.
    pub transport: Transport,
    /// Live-mode `--input-file` source (gated on the `playback`
    /// feature). Exposed so the runner can poll
    /// `playback.is_eof()` to drive clean shutdown when paired
    /// with `--output-file`.
    #[cfg(feature = "playback")]
    pub playback: Option<Arc<crate::playback::PlaybackSource>>,
    /// Live-mode `--sidechain-file` source (gated on the `playback`
    /// feature). Feeds the sidechain input bus independently of
    /// `playback`, so the main and sidechain buses run separate files.
    #[cfg(feature = "playback")]
    pub sidechain_playback: Option<Arc<crate::playback::PlaybackSource>>,
    /// Live-mode `--output-file` capture sink. The runner calls
    /// `take_capture().finalize()` on its way out so the WAV
    /// header gets the correct sample count.
    #[cfg(feature = "playback")]
    pub capture: Option<crate::playback::CaptureSink>,
    /// Handle to the audio worker thread; joined in `Drop` after sending
    /// `EngineCmd::Shutdown` so both cpal streams stop before `SESSION`
    /// releases.
    worker: Option<std::thread::JoinHandle<()>>,
    /// Handle to the non-RT state worker thread; signaled and joined in `Drop`
    /// so any in-flight `load_state` finishes before `SESSION` releases.
    state_worker: Option<std::thread::JoinHandle<()>>,
    /// Unregisters these controllers from [`reopen_audio`] on drop.
    _live: LiveAudio,
}

impl<P: PluginExport> Drop for AudioHandles<P> {
    fn drop(&mut self) {
        // Explicit shutdown stops both workers even if leaked UI handles (e.g.
        // macOS menu targets) still hold clones of `Engine::tx` or
        // `StateLoader`. Signal both first so cpal streams stop immediately
        // even while an in-flight `load_state` is finishing.
        self.state.shutdown();
        let _ = self.output.engine.send(EngineCmd::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(state_worker) = self.state_worker.take() {
            let _ = state_worker.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Audio API, open results, sessions and live reconfiguration
// ---------------------------------------------------------------------------

/// Highest 1-based device channel a [`ChannelRoute`] may name. Bounds the
/// packed encoding (so it can't overflow) far above any real interface.
pub const MAX_ROUTE_CHANNEL: usize = 4096;
/// Highest `--sample-rate` accepted.
const MAX_SAMPLE_RATE: u32 = 1_536_000;
/// Highest `--buffer` accepted (matches the largest advertised device
/// maximum the preparation contract trusts).
const MAX_BUFFER_FRAMES: u32 = 32_768;

const WORKER_GONE: &str = "the standalone audio worker has stopped";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Resolve an audio API (cpal host) by case-insensitive name, e.g. `alsa`,
/// `jack`, `coreaudio`, `wasapi`, `asio`. `None` = the platform default.
///
/// # Errors
///
/// Names the compiled-in APIs when `name` matches none (JACK needs the
/// `jack` feature, ASIO cpal's `asio` feature).
fn parse_audio_api(name: Option<&str>) -> Result<Option<cpal::HostId>, String> {
    let Some(name) = name else {
        return Ok(None);
    };
    let hosts = cpal::available_hosts();
    hosts
        .iter()
        .copied()
        .find(|id| id.name().eq_ignore_ascii_case(name.trim()))
        .map(Some)
        .ok_or_else(|| {
            let names: Vec<_> = hosts.iter().map(cpal::HostId::name).collect();
            format!(
                "unknown audio API '{name}'; available: {}",
                names.join(", ")
            )
        })
}

/// Open the cpal host for `api`. An unavailable API (e.g. a stopped JACK
/// server) is an error, so a switch onto it fails and is rolled back.
/// The documented name of an audio API. cpal names JACK `"Jack"`; embedders
/// match the conventional `"JACK"`.
fn api_name(id: cpal::HostId) -> &'static str {
    let name = id.name();
    if name.eq_ignore_ascii_case("jack") {
        "JACK"
    } else {
        name
    }
}

fn open_host(api: Option<cpal::HostId>) -> Result<cpal::Host, String> {
    match api {
        None => Ok(cpal::default_host()),
        Some(id) => cpal::host_from_id(id)
            .map_err(|e| format!("audio API {} is unavailable: {e}", id.name())),
    }
}

/// The configuration a standalone audio open committed, reported through
/// [`on_audio_opened`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioOpened {
    /// Audio API name (`"ALSA"`, `"JACK"`, `"CoreAudio"`, ...).
    pub api: &'static str,
    /// Output device name, when the backend reports one.
    pub output_device: Option<String>,
    /// Stream sample rate in Hz.
    pub sample_rate: u32,
    /// Fixed period in frames; `None` = the device default.
    pub buffer_size: Option<u32>,
    /// Device output stream width.
    pub output_channels: u16,
    /// Capture stream width; `None` = input closed.
    pub input_channels: Option<u16>,
    /// The plugin's active bus-layout index (into `bus_layouts()`).
    pub bus_layout: usize,
}

type AudioOpenedFn = dyn Fn(Result<AudioOpened, String>) + Send + Sync;

static AUDIO_OPENED: Mutex<Option<Arc<AudioOpenedFn>>> = Mutex::new(None);

/// Register `f` to receive exactly one terminal result per audio request:
/// the launch (`start_audio`, including startup failures), every controller
/// or menu change, and every [`reopen_audio`]. `Ok` carries the complete
/// configuration that was committed. `Err` means nothing from the request
/// was applied: the previous configuration was restored, and the message
/// says if restoring failed too. An explicitly requested input that can't
/// open fails its request. Called on the audio worker thread; a panic in
/// `f` is caught there. Replaces any earlier callback.
pub fn on_audio_opened(f: impl Fn(Result<AudioOpened, String>) + Send + Sync + 'static) {
    *lock(&AUDIO_OPENED) = Some(Arc::new(f));
}

fn notify_audio_opened(result: Result<AudioOpened, String>) {
    let f = lock(&AUDIO_OPENED).clone();
    if let Some(f) = f {
        // A panicking observer must not unwind (and kill) the audio worker.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(result))).is_err() {
            eprintln!("moose-standalone: the on_audio_opened callback panicked");
        }
    }
}

/// Audio arguments validated before anything is applied. Audio API and
/// device names always apply (`None` = the default); every other `None`
/// keeps the running value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AudioPatch {
    api: Option<cpal::HostId>,
    output_device: Option<String>,
    input_device: Option<String>,
    sample_rate: Option<u32>,
    buffer_size: Option<u32>,
    layout: Option<usize>,
    output_route: Option<ChannelRoute>,
    input_route: Option<ChannelRoute>,
    output_enabled: Option<bool>,
    input_enabled: Option<bool>,
}

impl AudioPatch {
    fn from_options(opts: &Options) -> Result<Self, String> {
        let route = |spec: Option<&str>, flag: &str| {
            spec.map(|s| {
                ChannelRoute::parse(s).ok_or_else(|| {
                    format!(
                        "{flag}: invalid '{s}' (expected 'direct', a channel 1..={MAX_ROUTE_CHANNEL} \
                         like '3', or a pair like '3-4')"
                    )
                })
            })
            .transpose()
        };
        let bounded = |value: Option<u32>, flag: &str, max: u32| match value {
            Some(n) if n == 0 || n > max => Err(format!("{flag}: {n} is outside 1..={max}")),
            value => Ok(value),
        };
        Ok(Self {
            api: parse_audio_api(opts.audio_api.as_deref())?,
            output_device: opts.output_device.clone(),
            input_device: opts.input_device.clone(),
            sample_rate: bounded(opts.sample_rate, "--sample-rate", MAX_SAMPLE_RATE)?,
            buffer_size: bounded(opts.buffer_size, "--buffer", MAX_BUFFER_FRAMES)?,
            layout: opts.bus_layout,
            output_route: route(opts.output_channels.as_deref(), "--output-channels")?,
            input_route: route(opts.input_channels.as_deref(), "--input-channels")?,
            output_enabled: opts.output_enabled,
            input_enabled: opts.input_enabled,
        })
    }
}

/// One complete stream configuration: what the audio worker opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AudioRequest {
    api: Option<cpal::HostId>,
    output_device: Option<String>,
    input_device: Option<String>,
    sample_rate: Option<u32>,
    buffer_size: Option<u32>,
    layout: usize,
    input_enabled: bool,
}

impl AudioRequest {
    fn patched(&self, p: &AudioPatch) -> Self {
        Self {
            api: p.api,
            output_device: p.output_device.clone(),
            input_device: p.input_device.clone(),
            sample_rate: p.sample_rate.or(self.sample_rate),
            buffer_size: p.buffer_size.or(self.buffer_size),
            layout: p.layout.unwrap_or(self.layout),
            input_enabled: p.input_enabled.unwrap_or(self.input_enabled),
        }
    }

    /// Whether `other` runs on the same output stream (so only the capture
    /// side needs reopening).
    fn same_output(&self, other: &Self) -> bool {
        (
            self.api,
            &self.output_device,
            self.sample_rate,
            self.buffer_size,
            self.layout,
        ) == (
            other.api,
            &other.output_device,
            other.sample_rate,
            other.buffer_size,
            other.layout,
        )
    }
}

/// Settings that need no stream reopen. Committed only together with a
/// successful open; `None` keeps the running value.
#[derive(Clone, Copy, Debug, Default)]
struct Extras {
    output_route: Option<ChannelRoute>,
    input_route: Option<ChannelRoute>,
    output_enabled: Option<bool>,
}

impl Extras {
    fn from_patch(p: &AudioPatch) -> Self {
        Self {
            output_route: p.output_route,
            input_route: p.input_route,
            output_enabled: p.output_enabled,
        }
    }

    /// Launch values: unspecified routes are `Direct`, output is on.
    fn launch(p: &AudioPatch) -> Self {
        Self {
            output_route: Some(p.output_route.unwrap_or(ChannelRoute::Direct)),
            input_route: Some(p.input_route.unwrap_or(ChannelRoute::Direct)),
            output_enabled: Some(p.output_enabled.unwrap_or(true)),
        }
    }

    fn snapshot<P: PluginExport>(res: &OutputResources<P>) -> Self {
        Self {
            output_route: Some(ChannelRoute::decode(
                res.output_channel_route.load(Ordering::Relaxed),
            )),
            input_route: Some(ChannelRoute::decode(
                res.input_channel_route.load(Ordering::Relaxed),
            )),
            output_enabled: Some(res.output_enabled.load(Ordering::Relaxed)),
        }
    }

    fn store<P: PluginExport>(self, res: &OutputResources<P>) {
        if let Some(route) = self.output_route {
            res.output_channel_route
                .store(route.encode(), Ordering::Relaxed);
        }
        if let Some(route) = self.input_route {
            res.input_channel_route
                .store(route.encode(), Ordering::Relaxed);
        }
        if let Some(on) = self.output_enabled {
            res.output_enabled.store(on, Ordering::Relaxed);
        }
    }
}

/// A request to the audio worker, the single owner of both streams.
enum EngineCmd {
    /// [`reopen_audio`]: apply these arguments and reopen even if unchanged.
    Reconfigure(AudioPatch),
    OutputDevice(Option<String>),
    InputDevice(Option<String>),
    InputEnabled(bool),
    Layout(usize),
    /// Tear down both streams and exit the worker thread cleanly.
    Shutdown,
}

/// `Send + Sync` handle to the audio worker; clones share it.
#[derive(Clone)]
struct Engine {
    tx: mpsc::Sender<EngineCmd>,
    /// The plugin's bus-layout check, so non-generic callers validate a
    /// layout index before submitting.
    check_layout: fn(usize) -> Result<(), String>,
    /// The committed audio API, for device listings.
    api: Arc<Mutex<Option<cpal::HostId>>>,
}

impl Engine {
    fn send(&self, cmd: EngineCmd) -> Result<(), String> {
        self.tx.send(cmd).map_err(|_| WORKER_GONE.to_string())
    }
}

/// The process's running standalone audio. One at a time: a second
/// [`start_audio`] fails instead of replacing the first.
struct Session {
    id: u64,
    engine: Option<Engine>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Reservation of [`SESSION`]; releases only its own session on drop.
struct LiveAudio {
    id: u64,
}

impl LiveAudio {
    fn reserve() -> Result<Self, String> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut slot = lock(&SESSION);
        if slot.is_some() {
            return Err("standalone audio is already running in this process".into());
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        *slot = Some(Session { id, engine: None });
        Ok(Self { id })
    }

    fn register(&self, engine: Engine) {
        if let Some(session) = lock(&SESSION).as_mut().filter(|s| s.id == self.id) {
            session.engine = Some(engine);
        }
    }
}

impl Drop for LiveAudio {
    fn drop(&mut self) {
        let mut slot = lock(&SESSION);
        if slot.as_ref().is_some_and(|s| s.id == self.id) {
            *slot = None;
        }
    }
}

fn session_engine() -> Option<Engine> {
    lock(&SESSION).as_ref().and_then(|s| s.engine.clone())
}

/// Re-apply audio arguments to the running standalone: `--audio-api`,
/// `--output`, `--input`, `--sample-rate`, `--buffer`, `--bus-layout`,
/// `--output-enabled`, `--input-enabled`, `--output-channels`,
/// `--input-channels` (env fallbacks apply as at launch). Audio API and
/// devices always apply (absent = the default); other absent flags keep
/// the running value. `args` starts with the program name, like
/// `std::env::args_os()`.
///
/// Everything is validated here, then submitted as one request to the
/// audio worker, which reopens the streams (keeping the plugin instance
/// and its state) and commits the whole configuration or none of it. The
/// outcome arrives through [`on_audio_opened`].
///
/// # Errors
///
/// Returns an error when `args` don't parse, name an unknown audio API,
/// channel route or bus layout, give an out-of-range sample rate or
/// buffer, or no standalone audio is running.
pub fn reopen_audio<I>(args: I) -> Result<(), String>
where
    I: IntoIterator,
    I::Item: Into<std::ffi::OsString>,
{
    let opts = crate::cli::parse_from(args)?;
    let patch = AudioPatch::from_options(&opts)?;
    let engine = session_engine().ok_or("no standalone audio is running")?;
    if let Some(layout) = patch.layout {
        (engine.check_layout)(layout)?;
    }
    engine.send(EngineCmd::Reconfigure(patch))
}

/// Mic-ring frame width: the wider of the device output stream and the
/// plugin's input bus (so a 16-in / 2-out plugin captures 16 channels,
/// e.g. 16 JACK ports), capped at [`MAX_INPUT_RING_CHANNELS`].
fn input_ring_width(channels: usize, num_in: usize) -> usize {
    channels.max(num_in).min(MAX_INPUT_RING_CHANNELS)
}

// ---------------------------------------------------------------------------
// Channel routing
// ---------------------------------------------------------------------------

/// How the plugin's channels map onto the audio device's channels.
///
/// Stored encoded in an `AtomicUsize` on each controller (so the menu
/// can update it lock-free) and decoded in the audio callback. The
/// default, `Direct`, is the historical 1:1 mapping and is what every
/// non-multichannel-aware caller gets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChannelRoute {
    /// Plugin channel N ↔ device channel N, across every channel.
    /// Preserves multichannel plugins; for a stereo plugin on a
    /// 4-out interface this is the same as `Stereo { base: 0 }`.
    Direct,
    /// Plugin channels 0 and 1 ↔ device channels `base` and `base+1`.
    /// Other device outputs are silenced; other device inputs ignored.
    Stereo { base: usize },
    /// A single device channel `base`. On output the plugin's first
    /// two channels fold down (sum) into it; on input it feeds both
    /// plugin input channels.
    Mono { base: usize },
}

impl ChannelRoute {
    /// Pack into the `usize` the controllers store. `Direct` is 0 so a
    /// freshly-zeroed atomic decodes to the default mapping. A `base` past
    /// [`MAX_ROUTE_CHANNEL`] (only constructible directly; [`Self::parse`]
    /// rejects it) clamps to the last channel instead of overflowing.
    #[must_use]
    pub fn encode(self) -> usize {
        let clamp = |base: usize| base.min(MAX_ROUTE_CHANNEL - 1);
        match self {
            ChannelRoute::Direct => 0,
            ChannelRoute::Stereo { base } => 1 + clamp(base) * 2,
            ChannelRoute::Mono { base } => 2 + clamp(base) * 2,
        }
    }

    /// Parse a CLI / env spec into a route. Channel numbers are
    /// 1-based (matching the menu labels): `direct` / `all` →
    /// [`Self::Direct`], `N` → [`Self::Mono`] on channel N, `N-M` →
    /// [`Self::Stereo`] pair starting at N (requires `M == N + 1`).
    /// Channels are limited to `1..=`[`MAX_ROUTE_CHANNEL`]. Returns `None`
    /// for anything malformed or out of range.
    #[must_use]
    pub fn parse(spec: &str) -> Option<Self> {
        let s = spec.trim().to_ascii_lowercase();
        if s == "direct" || s == "all" {
            return Some(ChannelRoute::Direct);
        }
        let channel = |c: &str| {
            c.trim()
                .parse::<usize>()
                .ok()
                .filter(|c| (1..=MAX_ROUTE_CHANNEL).contains(c))
        };
        if let Some((a, b)) = s.split_once('-') {
            let (a, b) = (channel(a)?, channel(b)?);
            return (b == a + 1).then(|| ChannelRoute::Stereo { base: a - 1 });
        }
        channel(&s).map(|c| ChannelRoute::Mono { base: c - 1 })
    }

    /// Inverse of [`Self::encode`].
    #[must_use]
    pub fn decode(v: usize) -> Self {
        if v == 0 {
            return ChannelRoute::Direct;
        }
        let k = v - 1;
        if k.is_multiple_of(2) {
            ChannelRoute::Stereo { base: k / 2 }
        } else {
            ChannelRoute::Mono { base: (k - 1) / 2 }
        }
    }
}

// ---------------------------------------------------------------------------
// InputController
// ---------------------------------------------------------------------------

/// `Send + Sync` handle for managing mic input from the UI thread.
///
/// Cloneable; multiple holders can request toggles or device switches.
/// The capture `cpal::Stream` (`!Send` on macOS) lives on the audio
/// worker spawned by `start_audio`, together with the output stream.
#[derive(Clone)]
pub struct InputController {
    /// Audio callback reads this every block to decide whether to drain
    /// the input ring. The worker sets it once a capture stream is live.
    pub enabled: Arc<AtomicBool>,
    /// True if an input device was found at launch. When false, toggling
    /// on fails its request.
    pub has_device: bool,
    engine: Engine,
    /// Resolved device name after each open, for the menu checkmark.
    current_name: Arc<Mutex<Option<String>>>,
    /// How device input channels map onto the plugin's input bus, encoded
    /// per [`ChannelRoute`]. Shared with the output callback.
    channel_route: Arc<AtomicUsize>,
}

impl InputController {
    /// Open or close the capture stream. The worker applies it
    /// asynchronously and reports through [`on_audio_opened`].
    ///
    /// # Errors
    ///
    /// Returns an error when the audio worker has stopped.
    pub fn set_enabled(&self, on: bool) -> Result<(), String> {
        self.engine.send(EngineCmd::InputEnabled(on))
    }

    /// Read the current state. Source of truth for the audio
    /// callback's zero-fill decision.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Switch the input device by name (`None` = the system default). An
    /// open capture stream reopens on the new device; a closed one picks
    /// it up on the next enable.
    ///
    /// # Errors
    ///
    /// Returns an error when the audio worker has stopped.
    pub fn set_device(&self, name: Option<String>) -> Result<(), String> {
        self.engine.send(EngineCmd::InputDevice(name))
    }

    /// Currently-resolved input device name, if any.
    #[must_use]
    pub fn current_name(&self) -> Option<String> {
        lock(&self.current_name).clone()
    }

    /// Choose how device input channels feed the plugin's input bus.
    /// Takes effect on the next audio block.
    pub fn set_channel_route(&self, route: ChannelRoute) {
        self.channel_route.store(route.encode(), Ordering::Relaxed);
    }

    /// The current input channel routing.
    #[must_use]
    pub fn channel_route(&self) -> ChannelRoute {
        ChannelRoute::decode(self.channel_route.load(Ordering::Relaxed))
    }
}

// ---------------------------------------------------------------------------
// OutputController
// ---------------------------------------------------------------------------

/// `Send + Sync` handle for managing the output device from the
/// UI thread. Cloneable; clones share the worker.
#[derive(Clone)]
pub struct OutputController {
    /// Audio callback reads this every block to decide whether to
    /// zero-fill the output buffer (mute).
    pub enabled: Arc<AtomicBool>,
    engine: Engine,
    current_name: Arc<Mutex<Option<String>>>,
    /// How the plugin's output bus maps onto device output channels,
    /// encoded per [`ChannelRoute`]. Shared with the output callback.
    channel_route: Arc<AtomicUsize>,
    /// The plugin's active bus-layout index (into `P::bus_layouts()`),
    /// committed by the worker after a successful switch.
    layout: Arc<AtomicUsize>,
}

impl OutputController {
    /// Mute / unmute the output. The cpal stream stays open either
    /// way - disabling just makes the audio callback zero-fill its
    /// buffer, so the plugin keeps processing (transport ticks,
    /// MIDI is consumed) while the speakers are silent.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Read the current mute state. Source of truth for the audio
    /// callback's zero-fill decision.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Switch the output device by name (`None` = the system default). A
    /// failed switch restores the previous device; the outcome arrives
    /// through [`on_audio_opened`].
    ///
    /// # Errors
    ///
    /// Returns an error when the audio worker has stopped.
    pub fn set_device(&self, name: Option<String>) -> Result<(), String> {
        self.engine.send(EngineCmd::OutputDevice(name))
    }

    /// Switch the plugin to the declared bus layout at `index`. The plugin
    /// is re-prepared at that layout's dimensions; the device stream stays
    /// at a hardware-supported width and the plugin output is mapped onto
    /// it. Capture reopens at the new layout's input width.
    ///
    /// # Errors
    ///
    /// Returns an error when `index` names no usable layout or the audio
    /// worker has stopped.
    pub fn set_layout(&self, index: usize) -> Result<(), String> {
        (self.engine.check_layout)(index)?;
        self.engine.send(EngineCmd::Layout(index))
    }

    /// The plugin's active bus-layout index (into `P::bus_layouts()`).
    #[must_use]
    pub fn current_index(&self) -> usize {
        self.layout.load(Ordering::Relaxed)
    }

    /// Currently-resolved output device name, or `None` if not
    /// resolvable.
    #[must_use]
    pub fn current_name(&self) -> Option<String> {
        lock(&self.current_name).clone()
    }

    /// Choose how the plugin's output bus maps onto device output
    /// channels. Takes effect on the next audio block.
    pub fn set_channel_route(&self, route: ChannelRoute) {
        self.channel_route.store(route.encode(), Ordering::Relaxed);
    }

    /// The current output channel routing.
    #[must_use]
    pub fn channel_route(&self) -> ChannelRoute {
        ChannelRoute::decode(self.channel_route.load(Ordering::Relaxed))
    }
}

// ---------------------------------------------------------------------------
// Device enumeration helpers (used by `--list-devices` + menus).
// ---------------------------------------------------------------------------

/// Print the devices of `api` (`None` = the platform default). Used by
/// `--list-devices`, which honors `--audio-api`.
///
/// # Errors
///
/// Returns an error when `api` names no compiled-in audio API or it can't
/// be opened.
pub fn list_devices(api: Option<&str>) -> Result<(), String> {
    let host = open_host(parse_audio_api(api)?)?;
    println!("Audio devices ({})", api_name(host.id()));
    for (label, output) in [("Output:", true), ("Input:", false)] {
        println!("{label}");
        let (default, names) = enumerate_devices(&host, output);
        for name in names {
            let marker = if default.as_deref() == Some(name.as_str()) {
                " (default)"
            } else {
                ""
            };
            println!("  {name}{marker}");
        }
    }
    Ok(())
}

/// Snapshot of the running session's output devices
/// (`(default_name, all_names)`).
#[must_use]
pub fn list_output_devices() -> (Option<String>, Vec<String>) {
    enumerate_devices(&session_host(), true)
}

/// Snapshot of the running session's input devices
/// (`(default_name, all_names)`).
#[must_use]
pub fn list_input_devices() -> (Option<String>, Vec<String>) {
    enumerate_devices(&session_host(), false)
}

/// The running session's committed audio API (the default without one).
fn session_host() -> cpal::Host {
    session_engine()
        .and_then(|engine| *lock(&engine.api))
        .and_then(|id| cpal::host_from_id(id).ok())
        .unwrap_or_else(cpal::default_host)
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().map(|d| d.name().to_string()).ok()
}

fn enumerate_devices(host: &cpal::Host, output: bool) -> (Option<String>, Vec<String>) {
    let (default, devices) = if output {
        (host.default_output_device(), host.output_devices().ok())
    } else {
        (host.default_input_device(), host.input_devices().ok())
    };
    let names = devices
        .map(|it| it.filter_map(|d| device_name(&d)).collect())
        .unwrap_or_default();
    (default.and_then(|d| device_name(&d)), names)
}

/// Background-refreshed cache of cpal device names.
///
/// `CoreAudio` enumeration is slow - hundreds of milliseconds with a
/// few devices connected - and the macOS menu used to run it
/// synchronously on the main thread every time a device submenu
/// opened, which made the submenu visibly lag. The menu now reads
/// cached names (instant) and fires an off-thread refresh so the
/// *next* open reflects hot-plugged or removed devices. Cloneable;
/// all clones share one cache.
#[derive(Clone)]
pub struct DeviceCache {
    inner: Arc<Mutex<DeviceNames>>,
    refreshing: Arc<AtomicBool>,
}

impl Default for DeviceCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
struct DeviceNames {
    outputs: Vec<String>,
    inputs: Vec<String>,
    /// False until the first enumeration lands. Distinguishes "not
    /// warmed yet" from "warmed and genuinely empty" so a machine with
    /// no inputs doesn't re-enumerate on every read.
    warmed: bool,
}

impl DeviceCache {
    /// Create the cache and warm it on a background thread.
    #[must_use]
    pub fn new() -> Self {
        let cache = Self {
            inner: Arc::new(Mutex::new(DeviceNames::default())),
            refreshing: Arc::new(AtomicBool::new(false)),
        };
        cache.refresh_async();
        cache
    }

    /// Cached output device names. Blocks once on a cold read (a menu
    /// opened before the warm-up finished) so the list is never
    /// spuriously empty.
    #[must_use]
    pub fn outputs(&self) -> Vec<String> {
        self.ensure_warm();
        self.inner
            .lock()
            .map(|g| g.outputs.clone())
            .unwrap_or_default()
    }

    /// Cached input device names. Same cold-read guarantee as
    /// [`Self::outputs`].
    #[must_use]
    pub fn inputs(&self) -> Vec<String> {
        self.ensure_warm();
        self.inner
            .lock()
            .map(|g| g.inputs.clone())
            .unwrap_or_default()
    }

    fn ensure_warm(&self) {
        // Check (and release the lock) before the slow enumeration so
        // we never hold the mutex across a CoreAudio round-trip.
        match self.inner.lock() {
            Ok(g) if g.warmed => return,
            Ok(_) => {}
            Err(_) => return,
        }
        let (_, outputs) = list_output_devices();
        let (_, inputs) = list_input_devices();
        if let Ok(mut names) = self.inner.lock() {
            names.outputs = outputs;
            names.inputs = inputs;
            names.warmed = true;
        }
    }

    /// Re-enumerate both device lists on a background thread, storing
    /// the result for the next read. No-op while a refresh is already
    /// in flight, so rapid menu reopens don't pile up threads.
    pub fn refresh_async(&self) {
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let refreshing = Arc::clone(&self.refreshing);
        std::thread::spawn(move || {
            let (_, outputs) = list_output_devices();
            let (_, inputs) = list_input_devices();
            if let Ok(mut names) = inner.lock() {
                names.outputs = outputs;
                names.inputs = inputs;
                names.warmed = true;
            }
            refreshing.store(false, Ordering::Release);
        });
    }
}

// ---------------------------------------------------------------------------
// start_audio
// ---------------------------------------------------------------------------

/// Validate the launch arguments, instantiate the plugin, and start the
/// audio worker that owns both cpal streams. Returns the handles the
/// caller needs to push MIDI and reach the worker. The outcome, including
/// a startup failure, is also reported through [`on_audio_opened`].
///
/// # Errors
///
/// Returns an error if standalone audio is already running in this
/// process, an argument is invalid (audio API, bus layout, channel route,
/// sample rate, buffer), a device can't be found or opened at the requested
/// configuration, a requested input can't open, or the plugin refuses
/// preparation.
pub fn start_audio<P: PluginExport>(opts: &Options) -> Result<AudioHandles<P>, BoxErr> {
    start_audio_inner::<P>(opts, None)
}

/// Like [`start_audio`], binding the standalone `PanicLatch` hang probe to `diag` and
/// arming [`moose_core::diagnostics::Milestone::AudioProcessEnter`] lazily when the first
/// real audio callback runs (disarming cleanly when audio stops).
///
/// # Errors
/// Returns an error for the same startup failures as [`start_audio`].
pub fn start_audio_with_diagnostics<P: PluginExport>(
    opts: &Options,
    diag: &moose_core::diagnostics::SessionHandle,
) -> Result<AudioHandles<P>, BoxErr> {
    start_audio_inner::<P>(opts, Some(diag))
}

fn start_audio_inner<P: PluginExport>(
    opts: &Options,
    diag: Option<&moose_core::diagnostics::SessionHandle>,
) -> Result<AudioHandles<P>, BoxErr> {
    match start_session::<P>(opts, diag) {
        Ok((handles, opened)) => {
            notify_audio_opened(Ok(opened));
            Ok(handles)
        }
        Err(e) => {
            notify_audio_opened(Err(e.clone()));
            Err(e.into())
        }
    }
}

#[allow(clippy::too_many_lines)]
fn start_session<P: PluginExport>(
    opts: &Options,
    diag: Option<&moose_core::diagnostics::SessionHandle>,
) -> Result<(AudioHandles<P>, AudioOpened), String> {
    // Reserve first, so a concurrent second runner fails before it
    // touches devices or the registration of the running one.
    let live = LiveAudio::reserve()?;
    let patch = AudioPatch::from_options(opts)?;
    let request = AudioRequest::default().patched(&patch);
    check_layout::<P>(request.layout)?;

    // Resolve the launch geometry here so the plugin is prepared (and its
    // `--state` / `--preset` restored) before audio runs. The worker
    // resolves again on its own thread (cpal streams are `!Send`).
    let host = open_host(request.api)?;
    let launch = resolve_output::<P>(&host, &request)?;
    let sample_rate = f64::from(launch.config.sample_rate);
    let channels = usize::from(launch.config.channels);
    let (num_in, _, num_main_in) = layout_at_index::<P>(request.layout);
    // Keep the public field name for compatibility; this means audio-input capable.
    let is_effect = num_in > 0;

    // Capacity 256: covers a generous MIDI burst within a single
    // audio callback period. ArrayQueue is lock-free MPMC - the MIDI
    // input thread pushes, the audio thread drains, neither blocks.
    // On overflow the producer drops the oldest event (see midi.rs).
    let pending: Arc<ArrayQueue<MidiEvent>> = Arc::new(ArrayQueue::new(256));
    // Dedicated QWERTY-to-MIDI queue isolated from hardware `force_push` so
    // hardware MIDI floods can never evict typing-keyboard Note-Offs.
    let qwerty_pending: Arc<ArrayQueue<MidiEvent>> = Arc::new(ArrayQueue::new(256));
    let (max_frames, frame_bound) = launch.config.buffer_size_geometry(&launch.supported);
    let (plugin, initial_state) = {
        let mut p = P::create_for(InstanceContext::new(standalone_host()));
        p.init();
        p.prepare(
            &moose_core::plugin::PreparationConfig::new(
                AudioConfig::new(sample_rate, max_frames),
                frame_bound,
            )
            .with_host(standalone_host()),
        )
        .map_err(|error| format!("plugin preparation refused: {error:?}"))?;
        // Apply `--state <path>` BEFORE snapping smoothers so the
        // first audio block sees the restored values, not defaults
        // ramping toward them.
        if let Some(path) = opts.state_path.as_deref() {
            crate::state::load_into(&mut p, path);
        }
        // `--preset` layers on top of `--state` (both pre-snap so
        // the first block sees restored values), resolved through
        // the same store `--list-presets` uses.
        if let Some(sel) = opts.preset.as_deref() {
            crate::presets::apply_on_launch::<P>(opts.presets_dir.as_deref(), &mut p, sel);
        }
        p.params().snap_smoothers();
        let initial_state = read_custom_state_offthread(&p);
        (Arc::new(Mutex::new(p)), initial_state)
    };
    let prepared = Prepared {
        sample_rate: launch.config.sample_rate,
        max_frames,
        layout: request.layout,
    };

    let input_device = is_effect
        .then(|| resolve_device(&host, request.input_device.as_deref(), false).ok())
        .flatten();
    let has_input_device = input_device.is_some();
    if is_effect && !has_input_device {
        eprintln!("Note: no input device found - input-enable will fail.");
    }

    let transport = Transport::new(opts.bpm.unwrap_or(120.0), sample_rate);

    // Decode `--input-file` (if set) once at startup against the
    // resolved device sample-rate / channel-count. Hard error on
    // unreadable / unparseable file - we fail noisily here rather
    // than letting the audio worker silently emit zeros.
    #[cfg(feature = "playback")]
    let playback = match &opts.input_file {
        // `num_main_in > 0`: a layout with no main input bus has nowhere
        // to route the file, and decoding to a zero width divides by zero
        // in `PlaybackSource::from_wav`.
        Some(file) if is_effect && num_main_in > 0 => {
            // Decode to the plugin's MAIN-bus width, not the device
            // stream width: the callback mixes this into
            // `input_bufs[..num_main_in]`.
            let src = crate::playback::PlaybackSource::from_wav(file, sample_rate, num_main_in)?;
            vlog!(
                "Playback: {} → input bus (one-shot, sums with mic when enabled)",
                file.display()
            );
            Some(Arc::new(src))
        }
        Some(_) => {
            eprintln!("--input-file ignored: plugin has no main input bus");
            None
        }
        None => None,
    };
    #[cfg(not(feature = "playback"))]
    let _ = num_main_in;

    // Decode `--sidechain-file` against the sidechain bus width. A
    // plugin with no sidechain bus (or a non-effect) has nowhere to
    // route it, so warn and ignore rather than fail.
    #[cfg(feature = "playback")]
    let sidechain_playback = {
        let sc_width = num_in.saturating_sub(num_main_in);
        match &opts.sidechain_file {
            Some(file) if is_effect && sc_width > 0 => {
                let src = crate::playback::PlaybackSource::from_wav(file, sample_rate, sc_width)?;
                vlog!("Sidechain: {} → sidechain bus (one-shot)", file.display());
                Some(Arc::new(src))
            }
            Some(_) => {
                eprintln!("--sidechain-file ignored: plugin has no sidechain input bus");
                None
            }
            None => None,
        }
    };

    // `--output-file` capture sink. Created here so any filesystem error
    // propagates back to the runner before audio starts.
    #[cfg(feature = "playback")]
    let capture = match &opts.output_file {
        Some(file) => {
            let sink = crate::playback::CaptureSink::create(file, sample_rate, channels)?;
            vlog!(
                "Capture: {} ({} Hz, {} ch, f32) - pre-mute output",
                file.display(),
                sample_rate,
                channels,
            );
            Some(sink)
        }
        None => None,
    };

    // Decoded files and the capture sink are fixed to the launch format.
    #[cfg(feature = "playback")]
    let fixed = FixedFormat {
        sample_rate: (playback.is_some() || sidechain_playback.is_some() || capture.is_some())
            .then_some(launch.config.sample_rate),
        channels: capture.is_some().then_some(launch.config.channels),
    };
    #[cfg(not(feature = "playback"))]
    let fixed = FixedFormat::default();

    // Bound the ring at ~100 ms of capture frames. The producer drops the
    // oldest frame on overflow, so a slow render (or a paused output)
    // sheds the stalest audio instead of growing.
    let ring_frames = (sample_count_usize(sample_rate) / 10).max(1);
    let panic_latch = Arc::new(PanicLatch::new());
    let res = OutputResources {
        plugin: Arc::clone(&plugin),
        panic_latch: Arc::clone(&panic_latch),
        pending: Arc::clone(&pending),
        qwerty_pending: Arc::clone(&qwerty_pending),
        input_ring: Arc::new(ArrayQueue::new(ring_frames)),
        input_enabled: Arc::new(AtomicBool::new(false)),
        output_enabled: Arc::new(AtomicBool::new(false)),
        transport: transport.clone(),
        input_name: Arc::new(Mutex::new(input_device.as_ref().and_then(device_name))),
        output_name: Arc::new(Mutex::new(None)),
        input_channel_route: Arc::new(AtomicUsize::new(0)),
        output_channel_route: Arc::new(AtomicUsize::new(0)),
        layout: Arc::new(AtomicUsize::new(request.layout)),
        api: Arc::new(Mutex::new(request.api)),
        diag: diag.cloned(),
        audio_started: Arc::new(AtomicBool::new(false)),
        #[cfg(feature = "playback")]
        playback: playback.clone(),
        #[cfg(feature = "playback")]
        sidechain_playback: sidechain_playback.clone(),
        #[cfg(feature = "playback")]
        capture: capture.as_ref().map(super::playback::CaptureSink::pusher),
    };
    if let Some(diag) = diag {
        res.panic_latch.bind_session(diag);
    }

    let (tx, rx) = mpsc::channel::<EngineCmd>();
    let engine = Engine {
        tx,
        check_layout: check_layout::<P>,
        api: Arc::clone(&res.api),
    };
    let input = InputController {
        enabled: Arc::clone(&res.input_enabled),
        has_device: has_input_device,
        engine: engine.clone(),
        current_name: Arc::clone(&res.input_name),
        channel_route: Arc::clone(&res.input_channel_route),
    };
    let output = OutputController {
        enabled: Arc::clone(&res.output_enabled),
        engine: engine.clone(),
        current_name: Arc::clone(&res.output_name),
        channel_route: Arc::clone(&res.output_channel_route),
        layout: Arc::clone(&res.layout),
    };

    let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<AudioOpened, String>>(1);
    let launch_extras = Extras::launch(&patch);
    let worker_handle = std::thread::Builder::new()
        .name("moose-standalone-audio".into())
        .spawn(move || {
            let mut worker = Worker::<P> {
                res,
                is_effect,
                fixed,
                request: request.clone(),
                prepared,
                live: None,
            };
            let first = worker.reconfigure(&request, launch_extras, true);
            let opened = first.is_ok();
            let _ = reply_tx.send(first);
            if opened {
                worker.run(&rx);
            }
        })
        .map_err(|e| format!("could not spawn the audio worker: {e}"))?;

    // The worker reports the launch open synchronously, so a failure
    // reaches `start_audio`'s caller.
    let opened = match reply_rx
        .recv()
        .map_err(|_| "the audio worker exited before reporting".to_string())
        .and_then(|r| r)
    {
        Ok(opened) => opened,
        Err(e) => {
            let _ = worker_handle.join();
            return Err(e);
        }
    };
    let (state, state_worker) =
        match StateLoader::spawn(Arc::clone(&plugin), Arc::clone(&panic_latch), initial_state) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = engine.send(EngineCmd::Shutdown);
                let _ = worker_handle.join();
                return Err(e);
            }
        };
    live.register(engine);

    if !output.is_enabled() {
        vlog!(
            "Output: muted at launch - toggle from the Plugin menu or \
             pass --output-enabled on"
        );
    }
    if is_effect {
        vlog!(
            "Input:  {} ({})",
            input.current_name().as_deref().unwrap_or("(default)"),
            if input.is_enabled() {
                "enabled"
            } else if cfg!(target_os = "macos") {
                "disabled - press Cmd+I in the window or pass --input-enabled on"
            } else {
                "disabled - press Ctrl+I in the window or pass --input-enabled on"
            }
        );
    }

    Ok((
        AudioHandles {
            worker: Some(worker_handle),
            state_worker: Some(state_worker),
            _live: live,
            pending,
            qwerty_pending,
            state,
            plugin,
            sample_rate,
            channels,
            is_effect,
            input,
            output,
            transport,
            #[cfg(feature = "playback")]
            playback,
            #[cfg(feature = "playback")]
            sidechain_playback,
            #[cfg(feature = "playback")]
            capture,
        },
        opened,
    ))
}

// ---------------------------------------------------------------------------
// Audio worker: the single owner of both streams
// ---------------------------------------------------------------------------

/// State shared between the worker, the controllers and the output
/// callback. New streams clone the inner Arcs so `process()` keeps seeing
/// the same plugin / pending / transport state across reopens.
struct OutputResources<P: PluginExport> {
    plugin: Arc<Mutex<P>>,
    /// Per-instance audio-callback panic latch. Catches panics on the cpal
    /// audio thread without printing/allocating or unwinding across C FFI,
    /// silencing outputs until the next successful `Worker::prepare`.
    panic_latch: Arc<PanicLatch>,
    pending: Arc<ArrayQueue<MidiEvent>>,
    qwerty_pending: Arc<ArrayQueue<MidiEvent>>,
    input_ring: Arc<InputRing>,
    /// True while a capture stream is live (set by the worker).
    input_enabled: Arc<AtomicBool>,
    /// Drives the audio callback's mute decision.
    output_enabled: Arc<AtomicBool>,
    transport: Transport,
    input_name: Arc<Mutex<Option<String>>>,
    output_name: Arc<Mutex<Option<String>>>,
    /// Input channel routing (encoded [`ChannelRoute`]).
    input_channel_route: Arc<AtomicUsize>,
    /// Output channel routing (encoded [`ChannelRoute`]).
    output_channel_route: Arc<AtomicUsize>,
    /// The committed bus-layout index.
    layout: Arc<AtomicUsize>,
    /// The committed audio API.
    api: Arc<Mutex<Option<cpal::HostId>>>,
    /// Optional diagnostics session handle used to arm/disarm `AudioProcessEnter` strictly
    /// when the real cpal audio callback runs/stops.
    diag: Option<moose_core::diagnostics::SessionHandle>,
    /// `true` once the live output callback has entered at least once since stream start.
    audio_started: Arc<AtomicBool>,
    /// Optional `.wav` playback source (gated on the `playback`
    /// feature). When present, summed into the input bus alongside
    /// the mic ring - see the matrix in `cli.rs::HELP`.
    #[cfg(feature = "playback")]
    playback: Option<Arc<crate::playback::PlaybackSource>>,
    /// Optional `.wav` sidechain source (gated on `playback`).
    #[cfg(feature = "playback")]
    sidechain_playback: Option<Arc<crate::playback::PlaybackSource>>,
    /// Optional `--output-file` capture pusher, cloned into each stream.
    #[cfg(feature = "playback")]
    capture: Option<crate::playback::CapturePusher>,
}

/// Formats fixed at launch by decoded files / the capture sink.
#[derive(Clone, Copy, Default)]
struct FixedFormat {
    sample_rate: Option<u32>,
    channels: Option<u16>,
}

/// What the plugin was last prepared for.
#[derive(Clone, Copy)]
struct Prepared {
    sample_rate: u32,
    max_frames: usize,
    layout: usize,
}

/// The open streams of the committed configuration.
struct Live {
    host: cpal::Host,
    output: cpal::Stream,
    input: Option<cpal::Stream>,
    /// Mic-ring width of this output geometry; capture opens at it.
    ring_width: usize,
    opened: AudioOpened,
}

struct Worker<P: PluginExport> {
    res: OutputResources<P>,
    is_effect: bool,
    fixed: FixedFormat,
    /// The committed request.
    request: AudioRequest,
    prepared: Prepared,
    live: Option<Live>,
}

/// Device and stream geometry a request resolves to.
struct ResolvedOutput {
    device: cpal::Device,
    supported: cpal::SupportedStreamConfig,
    config: cpal::StreamConfig,
}

/// The per-stream geometry the output callback runs at.
#[derive(Clone, Copy)]
struct StreamSpec {
    /// Device interleave stride (= `config.channels`).
    channels: usize,
    /// The plugin bus `(num_in, num_out)`; mapped onto the device channels
    /// by the routes.
    num_in: usize,
    num_out: usize,
    /// Main-input width; channels `[num_main_in, num_in)` are the sidechain.
    num_main_in: usize,
    layout: usize,
    sample_rate: f64,
    /// The negotiated frame bound the callback scratch is preallocated to.
    frame_bound: usize,
    is_effect: bool,
}

impl<P: PluginExport> Worker<P> {
    fn run(mut self, rx: &mpsc::Receiver<EngineCmd>) {
        while let Ok(cmd) = rx.recv() {
            let mut next = self.request.clone();
            let mut extras = Extras::default();
            let mut force = false;
            match cmd {
                EngineCmd::Reconfigure(patch) => {
                    next = next.patched(&patch);
                    extras = Extras::from_patch(&patch);
                    force = true;
                }
                EngineCmd::OutputDevice(name) => next.output_device = name,
                EngineCmd::InputDevice(name) => next.input_device = name,
                EngineCmd::InputEnabled(on) => next.input_enabled = on,
                EngineCmd::Layout(index) => next.layout = index,
                EngineCmd::Shutdown => break,
            }
            let result =
                check_layout::<P>(next.layout).and_then(|()| self.apply(&next, extras, force));
            notify_audio_opened(result);
        }
        // Drop live streams explicitly before the worker exits so cpal stops
        // callbacks before `AudioHandles::drop` releases `SESSION`.
        self.res.input_enabled.store(false, Ordering::Release);
        self.live = None;
        self.res.audio_started.store(false, Ordering::Release);
        if let Some(diag) = &self.res.diag {
            diag.disarm_audio_process();
        }
        self.res.panic_latch.report();
    }

    /// Commit `next` completely, or restore the previous configuration.
    fn apply(
        &mut self,
        next: &AudioRequest,
        extras: Extras,
        force: bool,
    ) -> Result<AudioOpened, String> {
        let prev = self.request.clone();
        let before = Extras::snapshot(&self.res);
        let reopen_output = force || !prev.same_output(next);
        let e = match self.reconfigure(next, extras, reopen_output) {
            Ok(opened) => return Ok(opened),
            Err(e) => e,
        };
        before.store(&self.res);
        let restore_msg = match self.reconfigure(&prev, Extras::default(), false) {
            Ok(_) => format!("{e} (the previous configuration was restored)"),
            Err(e2) if prev.input_enabled => {
                // Keep the output playing even if the old input is gone.
                let output_only = AudioRequest {
                    input_enabled: false,
                    ..prev
                };
                match self.reconfigure(&output_only, Extras::default(), false) {
                    Ok(_) => format!("{e} (the previous output was restored without input: {e2})"),
                    Err(_) => format!("{e}; restoring the previous configuration failed too: {e2}"),
                }
            }
            Err(e2) => format!("{e}; restoring the previous configuration failed too: {e2}"),
        };
        Err(restore_msg)
    }

    /// Close what `req` replaces, open it, and commit on success.
    fn reconfigure(
        &mut self,
        req: &AudioRequest,
        extras: Extras,
        reopen_output: bool,
    ) -> Result<AudioOpened, String> {
        // Release the streams first: some backends refuse a second
        // exclusive stream on one device.
        self.res.input_enabled.store(false, Ordering::Release);
        if let Some(live) = &mut self.live {
            live.input = None;
        }
        if reopen_output {
            self.live = None;
            self.res.audio_started.store(false, Ordering::Release);
            if let Some(diag) = &self.res.diag {
                diag.disarm_audio_process();
            }
        }
        // Frames captured at the old width must not reach the new layout.
        while self.res.input_ring.pop().is_some() {}
        let (mut live, reopened) = match self.live.take() {
            Some(live) => (live, false),
            None => (self.open_output(req)?, true),
        };
        let result = self.open_input_and_commit(&mut live, req, extras, reopened);
        // A kept output stays playing; a new, uncommitted one is dropped.
        if result.is_ok() || !reopened {
            self.live = Some(live);
        }
        if result.is_ok() {
            self.request = req.clone();
        }
        result
    }

    fn open_output(&mut self, req: &AudioRequest) -> Result<Live, String> {
        let host = open_host(req.api)?;
        let out = resolve_output::<P>(&host, req)?;
        let rate = out.config.sample_rate;
        if let Some(fixed) = self.fixed.sample_rate
            && fixed != rate
        {
            return Err(format!(
                "sample rate {rate} Hz differs from the {fixed} Hz the playback / \
                 capture files were opened at"
            ));
        }
        if let Some(fixed) = self.fixed.channels
            && fixed != out.config.channels
        {
            return Err(format!(
                "{} output channels differ from the {fixed} the --output-file capture \
                 was opened with",
                out.config.channels
            ));
        }
        let (frame_bound, provenance) = out.config.buffer_size_geometry(&out.supported);
        self.prepare(rate, frame_bound, provenance, req.layout)?;
        let (num_in, num_out, num_main_in) = layout_at_index::<P>(req.layout);
        let spec = StreamSpec {
            channels: usize::from(out.config.channels),
            num_in,
            num_out,
            num_main_in,
            layout: req.layout,
            sample_rate: f64::from(rate),
            frame_bound,
            is_effect: self.is_effect,
        };
        let output = build_output_stream::<P>(
            &out.device,
            &out.config,
            out.supported.sample_format(),
            spec,
            &self.res,
        )?;
        Ok(Live {
            opened: AudioOpened {
                api: api_name(host.id()),
                output_device: device_name(&out.device),
                sample_rate: rate,
                buffer_size: req.buffer_size,
                output_channels: out.config.channels,
                input_channels: None,
                bus_layout: req.layout,
            },
            host,
            output,
            input: None,
            ring_width: input_ring_width(spec.channels, num_in),
        })
    }

    /// Renew the plugin's preparation when the device geometry needs it.
    fn prepare(
        &mut self,
        sample_rate: u32,
        frame_bound: usize,
        provenance: moose_core::plugin::PreparationFrameBound,
        layout: usize,
    ) -> Result<(), String> {
        let prev = self.prepared;
        let bound_grew = frame_bound > prev.max_frames;
        // A layout or rate change re-prepares per-channel DSP state; every
        // format wrapper couples an arrangement change to a reset.
        let force = layout != prev.layout || sample_rate != prev.sample_rate;
        let mut p = lock(&self.res.plugin);
        // Workers renew on EACH actual device open when the plugin requires
        // fallible preparation, including equal-B changes in provenance.
        // Legacy plugins keep the old reset timing, so the launch
        // state/preset load is not erased by a gratuitous second reset.
        if renew_device_preparation(
            p.requires_fallible_preparation() || self.res.panic_latch.is_failed(),
            bound_grew,
            force,
        ) {
            p.prepare(
                &moose_core::plugin::PreparationConfig::new(
                    AudioConfig::new(f64::from(sample_rate), frame_bound),
                    provenance,
                )
                .with_host(standalone_host()),
            )
            .map_err(|error| format!("plugin device preparation refused: {error:?}"))?;
            self.prepared = Prepared {
                sample_rate,
                max_frames: frame_bound,
                layout,
            };
            self.res.panic_latch.clear();
        }
        Ok(())
    }

    fn open_input_and_commit(
        &self,
        live: &mut Live,
        req: &AudioRequest,
        extras: Extras,
        reopened: bool,
    ) -> Result<AudioOpened, String> {
        // Capture opens and starts BEFORE mutating shared output state: while
        // `input_enabled` is false the output callback ignores `input_ring`, so
        // a capture open/play failure leaves the running output untouched and
        // avoids dirtying `layout`/`api`/`transport`/`extras`.
        let input = if self.is_effect && req.input_enabled {
            let device = resolve_device(&live.host, req.input_device.as_deref(), false)
                .map_err(|e| format!("input: {e}"))?;
            let (stream, width) = build_input_stream(
                &device,
                live.ring_width,
                live.opened.sample_rate,
                Arc::clone(&self.res.input_ring),
            )
            .map_err(|e| format!("input: {e}"))?;
            stream
                .play()
                .map_err(|e| format!("input: could not start the capture stream: {e}"))?;
            Some((stream, width, device_name(&device)))
        } else {
            None
        };

        // Snapshot shared state so a failed `live.output.play()` rolls back
        // completely without leaving stale uncommitted values behind.
        let prev_extras = Extras::snapshot(&self.res);
        let prev_layout = self.res.layout.load(Ordering::Relaxed);
        let prev_api = *lock(&self.res.api);
        let prev_output_name = lock(&self.res.output_name).clone();

        // Commit output metadata before starting a newly opened output stream
        // so its first callback sees the new routes, mute state, and rate.
        extras.store(&self.res);
        self.res.layout.store(req.layout, Ordering::Relaxed);
        self.res
            .transport
            .set_sample_rate(f64::from(live.opened.sample_rate));
        *lock(&self.res.api) = req.api;
        // Only call `play()` on a freshly constructed output stream; a kept
        // stream (`!reopened`) is already playing.
        if reopened && let Err(e) = live.output.play() {
            prev_extras.store(&self.res);
            self.res.layout.store(prev_layout, Ordering::Relaxed);
            self.res
                .transport
                .set_sample_rate(f64::from(self.prepared.sample_rate));
            *lock(&self.res.api) = prev_api;
            *lock(&self.res.output_name) = prev_output_name;
            return Err(format!("could not start the output stream: {e}"));
        }
        lock(&self.res.output_name).clone_from(&live.opened.output_device);
        let mut opened = live.opened.clone();
        match input {
            Some((stream, width, name)) => {
                live.input = Some(stream);
                self.res.input_enabled.store(true, Ordering::Release);
                opened.input_channels = Some(width);
                *lock(&self.res.input_name) = name;
            }
            None => {
                if req.input_device.is_some() {
                    lock(&self.res.input_name).clone_from(&req.input_device);
                }
            }
        }
        live.opened.input_channels = opened.input_channels;
        vlog!(
            "Output: {} ({}) @ {} Hz, {} ch; input: {}",
            opened.output_device.as_deref().unwrap_or("(unnamed)"),
            opened.api,
            opened.sample_rate,
            opened.output_channels,
            opened
                .input_channels
                .map_or_else(|| "off".to_string(), |ch| format!("{ch} ch")),
        );
        Ok(opened)
    }
}

/// Size `bufs` to `n` zeroed lanes of `num_frames`. Allocation-free once
/// [`preallocated_lanes`] reserved the frame bound.
fn shape_lanes(bufs: &mut Vec<Vec<f32>>, n: usize, num_frames: usize) {
    bufs.resize_with(n, Vec::new);
    for buf in bufs.iter_mut() {
        buf.clear();
        buf.resize(num_frames, 0.0);
    }
}

fn preallocated_lanes(n: usize, frames: usize) -> Vec<Vec<f32>> {
    (0..n).map(|_| Vec::with_capacity(frames)).collect()
}

fn build_output_stream<P: PluginExport>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    spec: StreamSpec,
    res: &OutputResources<P>,
) -> Result<cpal::Stream, String> {
    if sample_format != cpal::SampleFormat::F32 {
        return Err(format!(
            "audio output format {sample_format:?} is not supported \
             (moose standalone handles f32 only)"
        ));
    }
    let plugin_a = Arc::clone(&res.plugin);
    let panic_latch_a = Arc::clone(&res.panic_latch);
    let pending_a = Arc::clone(&res.pending);
    let qwerty_pending_a = Arc::clone(&res.qwerty_pending);
    let ring_a = Arc::clone(&res.input_ring);
    let enabled_a = Arc::clone(&res.input_enabled);
    let out_enabled_a = Arc::clone(&res.output_enabled);
    let in_route_a = Arc::clone(&res.input_channel_route);
    let out_route_a = Arc::clone(&res.output_channel_route);
    let transport_a = res.transport.clone();
    let diag_a = res.diag.clone();
    let audio_started_a = Arc::clone(&res.audio_started);
    #[cfg(feature = "playback")]
    let playback_a = res.playback.clone();
    #[cfg(feature = "playback")]
    let sidechain_playback_a = res.sidechain_playback.clone();
    #[cfg(feature = "playback")]
    let capture_a = res.capture.clone();

    // Per-stream audio-callback scratch, preallocated here (not on the
    // audio thread) for the negotiated frame bound and both bus widths,
    // so the first callback doesn't allocate. Owned by the move-closure;
    // cpal calls it on a single dedicated audio thread per stream.
    let input_width = if spec.is_effect { spec.num_in } else { 0 };
    let mut channel_bufs = preallocated_lanes(spec.num_out, spec.frame_bound);
    let mut input_bufs = preallocated_lanes(input_width, spec.frame_bound);
    let mut ptr_scratch = CallbackPtrScratch {
        inputs: Vec::with_capacity(input_width),
        outputs: Vec::with_capacity(spec.num_out),
    };
    let mut event_list = EventList::with_capacity(EVENT_LIST_PREALLOC);
    let mut output_events = EventList::with_capacity(EVENT_LIST_PREALLOC);
    let mut sub_event_scratch = EventList::with_capacity(EVENT_LIST_PREALLOC);
    // Cached for `chunked_process`: the chunker can't call
    // `plugin.params()` itself because it already holds `&mut plugin`.
    let (param_catalog, params_arc) = {
        let p = lock(&plugin_a);
        (ParamCatalog::new(p.params().param_infos()), p.params_arc())
    };
    let automation = P::info().automation;
    // Pre-grow the widening / alias-copy scratch to the stream's frame
    // bound (the same number `prepare` hands the plugin) so an f64
    // plugin's first callback doesn't allocate.
    let mut scratch: RawBufferScratch<<P as moose_core::plugin::PluginRuntime>::Sample> =
        RawBufferScratch::default();
    scratch.ensure_capacity(spec.num_in, spec.num_out, spec.frame_bound);
    let bus_routing = bus_routing_at_index::<P>(spec.layout);

    device
        .build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                if let Some(diag) = diag_a.as_ref()
                    && !audio_started_a.load(Ordering::Relaxed)
                    && !audio_started_a.swap(true, Ordering::AcqRel)
                {
                    diag.request_arm_audio_process();
                }
                audio_callback::<P>(
                    data,
                    spec.channels,
                    spec.num_in,
                    spec.num_main_in,
                    spec.num_out,
                    spec.sample_rate,
                    spec.frame_bound,
                    spec.is_effect,
                    bus_routing,
                    &plugin_a,
                    &panic_latch_a,
                    &pending_a,
                    &qwerty_pending_a,
                    &ring_a,
                    &enabled_a,
                    &out_enabled_a,
                    &in_route_a,
                    &out_route_a,
                    &transport_a,
                    &mut channel_bufs,
                    &mut input_bufs,
                    &mut event_list,
                    &mut output_events,
                    &mut sub_event_scratch,
                    &param_catalog,
                    &params_arc,
                    automation,
                    &mut ptr_scratch,
                    &mut scratch,
                    #[cfg(feature = "playback")]
                    playback_a.as_ref(),
                    #[cfg(feature = "playback")]
                    sidechain_playback_a.as_ref(),
                    #[cfg(feature = "playback")]
                    capture_a.as_ref(),
                );
            },
            |err| eprintln!("Audio error: {err}"),
            None,
        )
        .map_err(|e| format!("could not build the output stream: {e}"))
}

/// Resolve an input `StreamConfig` for `device`. Prefers exactly `channels`
/// at the render rate; otherwise the narrowest advertised count above it at
/// that rate (JACK advertises 1, 2, 4, 6, 8, 16, ... ports, so a 15-input
/// layout opens 16 ports and the extra lane is dropped by
/// [`normalize_input_frame`]). Many capture devices can't open either shape (a mono USB mic on a stereo
/// render stream, a 44.1 kHz interface against a 48 kHz output). On any
/// mismatch, fall back to the device's own default config so the mic
/// still opens. A fallback whose rate differs from the render rate is
/// not sample-rate-converted, so the ring drifts within its drop-oldest
/// cap - opening at all beats a permanently-unusable mic.
fn resolve_input_config(
    device: &cpal::Device,
    channels: usize,
    sample_rate: u32,
) -> cpal::StreamConfig {
    let ideal = cpal::StreamConfig {
        channels: u16::try_from(channels).unwrap_or(u16::MAX),
        sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let counts: Vec<u16> = device
        .supported_input_configs()
        .map(|r| {
            r.filter(|c| c.min_sample_rate() <= sample_rate && c.max_sample_rate() >= sample_rate)
                .map(|c| c.channels())
                .collect()
        })
        .unwrap_or_default();
    if let Some(channels) = capture_channels(&counts, ideal.channels) {
        return cpal::StreamConfig { channels, ..ideal };
    }
    match device.default_input_config() {
        Ok(def) => {
            eprintln!(
                "mic: device can't open {} ch @ {} Hz; using its default {} ch @ {} Hz",
                ideal.channels,
                ideal.sample_rate,
                def.channels(),
                def.sample_rate(),
            );
            def.config()
        }
        Err(_) => ideal,
    }
}

/// The capture width to open for a `want`-lane ring: exactly `want` when
/// advertised, else the narrowest advertised count above it.
fn capture_channels(advertised: &[u16], want: u16) -> Option<u16> {
    advertised.iter().copied().filter(|&c| c >= want).min()
}

/// Build (not start) a capture stream on `device` that hands frames to
/// `ring`, normalized to `width` lanes (the mic-ring width of the output
/// geometry it was opened for; a geometry change reopens it). Returns the
/// stream and its device channel count.
fn build_input_stream(
    device: &cpal::Device,
    width: usize,
    sample_rate: u32,
    ring: Arc<InputRing>,
) -> Result<(cpal::Stream, u16), String> {
    let input_config = resolve_input_config(device, width, sample_rate);
    let in_ch = usize::from(input_config.channels);
    let stream = device
        .build_input_stream(
            &input_config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                if in_ch == 0 {
                    return;
                }
                // `force_push` drops the oldest frame when the ring is
                // full - a slow / paused render sheds the stalest audio.
                // No lock, no allocation.
                for frame in data.chunks_exact(in_ch) {
                    ring.force_push(normalize_input_frame(frame, width));
                }
            },
            |err| eprintln!("Input error: {err}"),
            None,
        )
        .map_err(|e| format!("could not build the input stream: {e}"))?;
    Ok((stream, input_config.channels))
}

/// The named device (case-insensitive substring), or the default.
fn resolve_device(
    host: &cpal::Host,
    name: Option<&str>,
    output: bool,
) -> Result<cpal::Device, String> {
    let kind = if output { "output" } else { "input" };
    match name {
        Some(name) => find_device(host, name, output).ok_or_else(|| {
            format!(
                "no {kind} device matching '{name}' on {}. \
                 Run with --list-devices to see available devices.",
                host.id().name()
            )
        }),
        None => if output {
            host.default_output_device()
        } else {
            host.default_input_device()
        }
        .ok_or_else(|| format!("no default {kind} device on {}", host.id().name())),
    }
}

fn find_device(host: &cpal::Host, name: &str, output: bool) -> Option<cpal::Device> {
    let devices = if output {
        host.output_devices().ok()?
    } else {
        host.input_devices().ok()?
    };
    let name = name.to_lowercase();
    devices
        .into_iter()
        .find(|d| device_name(d).is_some_and(|n| n.to_lowercase().contains(&name)))
}

fn resolve_output<P: PluginExport>(
    host: &cpal::Host,
    req: &AudioRequest,
) -> Result<ResolvedOutput, String> {
    let device = resolve_device(host, req.output_device.as_deref(), true)?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("could not query the output device's default config: {e}"))?;
    let (_, num_out, _) = layout_at_index::<P>(req.layout);
    let config = resolve_config(
        &device,
        &supported,
        req.sample_rate,
        req.buffer_size,
        u16::try_from(num_out).ok().filter(|&c| c > 0),
    )?;
    Ok(ResolvedOutput {
        device,
        supported,
        config,
    })
}

/// Validate a bus-layout index against the plugin's declared layouts.
fn check_layout<P: PluginExport>(index: usize) -> Result<(), String> {
    let layouts = P::bus_layouts();
    if layouts.is_empty() && index == 0 {
        return Ok(());
    }
    let layout = layouts.get(index).ok_or_else(|| {
        format!(
            "bus layout {index} is not declared (the plugin declares {})",
            layouts.len()
        )
    })?;
    if bus_layout_fits_routing(layout) {
        Ok(())
    } else {
        Err(format!(
            "bus layout {index} exceeds BusRouting's limit of 32 buses per \
             direction and 65,535 channels per bus"
        ))
    }
}

/// `(total_in, total_out, main_in)` for the declared layout at `idx`. The
/// layout index is the unambiguous identity (two layouts can share channel
/// totals but split main/sidechain differently), so both the initial
/// selection and a runtime `SetLayout` switch resolve widths from here.
fn layout_at_index<P: PluginExport>(idx: usize) -> (usize, usize, usize) {
    P::bus_layouts().get(idx).map_or((0, 0, 0), |l| {
        (
            l.total_input_channels() as usize,
            l.total_output_channels() as usize,
            l.inputs.first().map_or(0, |b| {
                if b.enabled {
                    b.channels.channel_count() as usize
                } else {
                    0
                }
            }),
        )
    })
}

fn bus_routing_at_index<P: PluginExport>(idx: usize) -> BusRouting {
    let mut routing = BusRouting::new();
    let Some(layout) = P::bus_layouts().into_iter().nth(idx) else {
        return routing;
    };
    for bus in layout.inputs {
        let state = if bus.enabled {
            BusActivation::Active
        } else {
            BusActivation::Inactive
        };
        let channels = if bus.enabled {
            bus.channels.channel_count()
        } else {
            0
        };
        assert!(routing.push_input(channels, state));
    }
    for bus in layout.outputs {
        let state = if bus.enabled {
            BusActivation::Active
        } else {
            BusActivation::Inactive
        };
        let channels = if bus.enabled {
            bus.channels.channel_count()
        } else {
            0
        };
        assert!(routing.push_output(channels, state));
    }
    routing
}

/// Whether the output device advertises a config with exactly `ch`
/// channels. Used to reject a `--bus-layout` wider than the hardware.
fn device_supports_output_channels(device: &cpal::Device, ch: u16) -> bool {
    device
        .supported_output_configs()
        .is_ok_and(|mut r| r.any(|c| c.channels() == ch))
}

/// Build the output `StreamConfig` for a request. A layout width the
/// device doesn't offer keeps the device default width (the plugin output
/// is mapped onto it). An explicitly requested sample rate the device
/// doesn't support is an error, so the request fails rather than silently
/// running at another rate.
fn resolve_config(
    device: &cpal::Device,
    default: &cpal::SupportedStreamConfig,
    sample_rate: Option<u32>,
    buffer_size: Option<u32>,
    requested_channels: Option<u16>,
) -> Result<cpal::StreamConfig, String> {
    let mut channels = default.channels();
    if let Some(req) = requested_channels
        && req != channels
    {
        if device_supports_output_channels(device, req) {
            channels = req;
        } else {
            eprintln!(
                "bus-layout: device doesn't offer {req} output channels; \
                 keeping the {channels}-channel device stream and mapping \
                 the plugin's output onto it"
            );
        }
    }
    let sample_rate = match sample_rate {
        None => default.sample_rate(),
        Some(sr) => {
            let supported = device.supported_output_configs().is_ok_and(|mut ranges| {
                ranges.any(|r| r.min_sample_rate() <= sr && r.max_sample_rate() >= sr)
            });
            if !supported {
                return Err(format!("the output device does not support {sr} Hz"));
            }
            sr
        }
    };
    Ok(cpal::StreamConfig {
        channels,
        sample_rate,
        buffer_size: buffer_size.map_or(cpal::BufferSize::Default, cpal::BufferSize::Fixed),
    })
}

fn renew_device_preparation(required: bool, bound_grew: bool, force_reset: bool) -> bool {
    required || bound_grew || force_reset
}

trait BufferSizeMax {
    fn buffer_size_geometry(
        &self,
        supported: &cpal::SupportedStreamConfig,
    ) -> (usize, moose_core::plugin::PreparationFrameBound);
}
fn preparation_buffer_geometry(
    requested: cpal::BufferSize,
    supported: &cpal::SupportedBufferSize,
) -> (usize, moose_core::plugin::PreparationFrameBound) {
    use moose_core::plugin::PreparationFrameBound as Bound;
    match requested {
        cpal::BufferSize::Fixed(n) => (n as usize, Bound::RequestedFixedDevice),
        cpal::BufferSize::Default => match supported {
            cpal::SupportedBufferSize::Range {
                max: max @ 1..=32_768,
                ..
            } => (*max as usize, Bound::AdvertisedDeviceMaximum),
            // Defensive scratch fallback is explicitly NOT a device promise,
            // including unusable Range maxima (WASAPI 0/u32::MAX cases).
            _ => (8192, Bound::UnprovenDeviceFallback),
        },
    }
}
impl BufferSizeMax for cpal::StreamConfig {
    fn buffer_size_geometry(
        &self,
        supported: &cpal::SupportedStreamConfig,
    ) -> (usize, moose_core::plugin::PreparationFrameBound) {
        preparation_buffer_geometry(self.buffer_size, supported.buffer_size())
    }
}

#[cfg(test)]
mod preparation_geometry172_tests {
    use super::*;
    #[test]
    fn legacy_initial_state_is_not_reset_again_but_workers_renew_equal_b_admission() {
        let mut restored_state = 71;
        let mut resets = 1;
        if renew_device_preparation(false, false, false) {
            restored_state = 0;
            resets += 1;
        }
        assert_eq!((restored_state, resets), (71, 1));
        for (old, new) in [
            (
                cpal::SupportedBufferSize::Range { min: 1, max: 8192 },
                cpal::SupportedBufferSize::Unknown,
            ),
            (
                cpal::SupportedBufferSize::Range { min: 1, max: 8192 },
                cpal::SupportedBufferSize::Range { min: 0, max: 0 },
            ),
        ] {
            let (old_b, _) = preparation_buffer_geometry(cpal::BufferSize::Default, &old);
            let (new_b, provenance) = preparation_buffer_geometry(cpal::BufferSize::Default, &new);
            assert_eq!(old_b, new_b);
            assert_eq!(
                provenance,
                moose_core::plugin::PreparationFrameBound::UnprovenDeviceFallback
            );
            assert!(
                renew_device_preparation(true, new_b > old_b, false),
                "worker cannot reuse an equal numeric prior proof"
            );
        }
        assert!(renew_device_preparation(false, true, false));
        assert!(renew_device_preparation(false, false, true));
    }
    #[test]
    fn fallback_is_never_labeled_as_a_proven_device_bound() {
        use moose_core::plugin::PreparationFrameBound as Bound;
        for supported in [
            cpal::SupportedBufferSize::Unknown,
            cpal::SupportedBufferSize::Range { min: 0, max: 0 },
            cpal::SupportedBufferSize::Range {
                min: 0,
                max: u32::MAX,
            },
            cpal::SupportedBufferSize::Range {
                min: 1,
                max: 32_769,
            },
        ] {
            assert_eq!(
                preparation_buffer_geometry(cpal::BufferSize::Default, &supported),
                (8192, Bound::UnprovenDeviceFallback)
            );
        }
        for max in [1, 8192, 32_768] {
            assert_eq!(
                preparation_buffer_geometry(
                    cpal::BufferSize::Default,
                    &cpal::SupportedBufferSize::Range { min: 1, max }
                ),
                (max as usize, Bound::AdvertisedDeviceMaximum)
            );
        }
        assert_eq!(
            preparation_buffer_geometry(
                cpal::BufferSize::Fixed(71),
                &cpal::SupportedBufferSize::Unknown
            ),
            (71, Bound::RequestedFixedDevice)
        );
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn audio_callback<P: PluginExport>(
    data: &mut [f32],
    // Device interleave stride (the cpal stream's channel count). Kept
    // separate from the plugin's bus dimensions so a plugin bus that
    // doesn't match the device (a mono plugin on a stereo-only output, a
    // mono-in/stereo-out effect) maps onto the device channels via the
    // route rather than forcing a device stream at the plugin's width,
    // which the hardware may not offer.
    channels: usize,
    // The active bus layout's exact (input, output) channel counts. Input
    // scratch is sized to `num_in`, output to `num_out`, so an asymmetric
    // layout (1 -> 2, 2 -> 1) runs at its real dimensions instead of a
    // single collapsed width.
    num_in: usize,
    // Channels [0, num_main_in) are the main input bus; [num_main_in,
    // num_in) are the sidechain. The mic and `--input-file` feed the main
    // bus; `--sidechain-file` feeds the sidechain when the plugin has one.
    num_main_in: usize,
    num_out: usize,
    sample_rate: f64,
    // Negotiated upper bound the callback scratch and plugin were prepared
    // for. Larger OS bursts are split into chunks of at most `frame_bound`
    // frames so the audio thread never reallocates or violates `max_block_size`.
    frame_bound: usize,
    is_effect: bool,
    bus_routing: BusRouting,
    plugin: &Arc<Mutex<P>>,
    panic_latch: &PanicLatch,
    pending: &Arc<ArrayQueue<MidiEvent>>,
    qwerty_pending: &Arc<ArrayQueue<MidiEvent>>,
    input_ring: &Arc<InputRing>,
    input_enabled: &Arc<AtomicBool>,
    output_enabled: &Arc<AtomicBool>,
    input_channel_route: &Arc<AtomicUsize>,
    output_channel_route: &Arc<AtomicUsize>,
    transport: &Transport,
    channel_bufs: &mut Vec<Vec<f32>>,
    input_bufs: &mut Vec<Vec<f32>>,
    event_list: &mut EventList,
    output_events: &mut EventList,
    sub_event_scratch: &mut EventList,
    param_catalog: &ParamCatalog,
    params_arc: &Arc<P::Params>,
    automation: moose_core::Automation,
    ptr_scratch: &mut CallbackPtrScratch,
    scratch: &mut RawBufferScratch<<P as moose_core::plugin::PluginRuntime>::Sample>,
    #[cfg(feature = "playback")] playback: Option<&Arc<crate::playback::PlaybackSource>>,
    #[cfg(feature = "playback")] sidechain_playback: Option<&Arc<crate::playback::PlaybackSource>>,
    #[cfg(feature = "playback")] capture: Option<&crate::playback::CapturePusher>,
) {
    // `num_main_in` only routes the sidechain when the `playback` feature
    // supplies a file source to feed it.
    #[cfg(not(feature = "playback"))]
    let _ = num_main_in;
    if channels == 0 || data.is_empty() || panic_latch.is_failed() {
        data.fill(0.0);
        return;
    }
    let total_frames = data.len() / channels;
    if total_frames == 0 {
        data.fill(0.0);
        return;
    }

    let Ok(mut plugin) = plugin.try_lock() else {
        data.fill(0.0);
        return;
    };

    let chunk_limit = frame_bound.max(1);
    let chunk_samples = chunk_limit.saturating_mul(channels).max(channels);
    // Split oversized OS bursts into chunks `<= frame_bound` so preallocated
    // scratch lanes never grow on the audio thread and the plugin never sees
    // more frames than `prepare()` promised.
    for chunk in data.chunks_mut(chunk_samples) {
        let num_frames = chunk.len() / channels;
        if num_frames == 0 || panic_latch.is_failed() {
            chunk.fill(0.0);
            continue;
        }

        let succeeded = run_audio_block_latched::<P, _>(panic_latch, "standalone", || {
            // Drain queued QWERTY MIDI first, then hardware MIDI. Isolating
            // the two queues guarantees hardware MIDI `force_push` bursts can
            // never evict a queued QWERTY Note-Off. Bound to
            // `event_list.capacity()` via `try_push` so a concurrent producer
            // burst can never reallocate or livelock the audio callback.
            event_list.clear();
            event_list.clear_overflow();
            output_events.clear();
            output_events.clear_overflow();
            while event_list.len() < event_list.capacity()
                && let Some(ev) = qwerty_pending.pop()
            {
                let _ = event_list.try_push(Event {
                    sample_offset: 0,
                    port: ev.port,
                    body: ev.body,
                });
            }
            while event_list.len() < event_list.capacity()
                && let Some(ev) = pending.pop()
            {
                let _ = event_list.try_push(Event {
                    sample_offset: 0,
                    port: ev.port,
                    body: ev.body,
                });
            }

            // Re-shape the plugin's output scratch to (num_out, num_frames) and
            // zero it. Preallocated per stream for `frame_bound`, so this never
            // allocates on the audio thread.
            shape_lanes(channel_bufs, num_out, num_frames);

            // Effect-only input plumbing: mic + file are independent input
            // sources that *sum* into the plugin's input bus (`input_bufs`, sized
            // `num_in`), separate from the output the plugin writes (`channel_bufs`,
            // sized `num_out`). Instruments skip the whole block and just clear
            // `input_bufs`.
            if is_effect {
                // Input scratch: (num_in, num_frames), zeroed, allocation-free
                // within the preallocated frame bound.
                shape_lanes(input_bufs, num_in, num_frames);
                // (1) Mic ring → input_bufs (per-block sum). Pop up to one
                // block of frames off the lock-free ring (each already
                // normalized to the ring width `w`).
                if input_enabled.load(Ordering::Acquire) {
                    let route = ChannelRoute::decode(input_channel_route.load(Ordering::Relaxed));
                    let n_in = input_bufs.len();
                    let w = input_ring_width(channels, num_in);
                    let frames = input_ring.len().min(num_frames);
                    #[allow(clippy::needless_range_loop)]
                    for i in 0..frames {
                        let Some(popped) = input_ring.pop() else {
                            break;
                        };
                        let frame = &popped.samples[..w];
                        match route {
                            ChannelRoute::Direct => {
                                for ch in 0..w.min(n_in) {
                                    input_bufs[ch][i] += frame[ch];
                                }
                            }
                            ChannelRoute::Stereo { base } => {
                                if base < w && n_in > 0 {
                                    input_bufs[0][i] += frame[base];
                                }
                                if n_in > 1 && base + 1 < w {
                                    input_bufs[1][i] += frame[base + 1];
                                }
                            }
                            ChannelRoute::Mono { base } => {
                                if base < w && n_in > 0 {
                                    let s = frame[base];
                                    input_bufs[0][i] += s;
                                    if n_in > 1 {
                                        input_bufs[1][i] += s;
                                    }
                                }
                            }
                        }
                    }
                }

                // (2) Playback files → their buses. Clamp slice bounds to
                // `input_bufs.len()` so a disabled or narrower layout can
                // never panic out of bounds on the audio thread.
                #[cfg(feature = "playback")]
                {
                    let main_end = num_main_in.min(input_bufs.len());
                    if let Some(src) = playback
                        && main_end > 0
                    {
                        src.mix_into(&mut input_bufs[..main_end], num_frames);
                    }
                    let total_end = num_in.min(input_bufs.len());
                    if let Some(src) = sidechain_playback
                        && total_end > main_end
                    {
                        src.mix_into(&mut input_bufs[main_end..total_end], num_frames);
                    }
                }
            } else {
                input_bufs.clear();
            }
            // Raw-pointer arrays mirroring `input_bufs` / `channel_bufs`, fed through
            // the shared `RawBufferScratch::build` helper (one unsafe path for every host).
            ptr_scratch.fill(input_bufs, channel_bufs);
            let num_frames_u32 = u32::try_from(num_frames).unwrap_or(u32::MAX);
            let num_in_u32 = u32::try_from(ptr_scratch.inputs.len()).unwrap_or(u32::MAX);
            let num_out_u32 = u32::try_from(ptr_scratch.outputs.len()).unwrap_or(u32::MAX);
            // SAFETY: the `*const f32` / `*mut f32` entries above all point
            // into `input_bufs` / `channel_bufs`, both alive for the rest of
            // this call (they're owned by the cpal closure and not mutated
            // until the next block); each `Vec<f32>` was sized to
            // `num_frames` above, satisfying `build`'s readability /
            // writability requirements.
            let mut audio_buffer = unsafe {
                scratch.build(
                    ptr_scratch.inputs.as_ptr(),
                    ptr_scratch.outputs.as_mut_ptr(),
                    num_in_u32,
                    num_out_u32,
                    num_frames_u32,
                    P::supports_in_place(),
                )
            };

            let transport_info = transport.tick_audio(num_frames);
            let mut transport_snap = transport_info;
            let chunk_args = ChunkedProcess {
                events: event_list,
                sub_event_scratch,
                transport: &mut transport_snap,
                sample_rate,
                // The standalone is a live host; offline render goes through
                // `offline.rs` + the driver, not this realtime path.
                process_mode: ProcessMode::Realtime,
                output_events,
                params_fn: None,
                meters_fn: None,
                latency_change_request: None,
                param_infos: param_catalog,
                automation,
            };
            let _block_timing = panic_latch.begin_audio_block_timing(num_frames, sample_rate);
            process_chunked_with_bus_routing_and_catalog(
                &mut *plugin,
                params_arc.as_ref() as &dyn Params,
                &mut audio_buffer,
                chunk_args,
                bus_routing,
                param_catalog,
            );
            let _ = audio_buffer;
            let host_status = if output_events.is_empty() {
                OutputEventStatus::Success
            } else {
                OutputEventStatus::Unsupported
            };
            finish_output_delivery(output_events, host_status);
            // Narrow rendered f64 output back to host f32 when the plugin's
            // `Sample = f64`. No-op for `f32` plugins.
            // SAFETY: `ptr_scratch.outputs` lives through this function;
            // `num_out_u32` / `num_frames_u32` match the build above.
            unsafe {
                scratch.finish_widening(
                    ptr_scratch.outputs.as_mut_ptr(),
                    num_out_u32,
                    num_frames_u32,
                );
            }

            let route = ChannelRoute::decode(output_channel_route.load(Ordering::Relaxed));
            write_output_to_device(
                chunk,
                channels,
                num_frames,
                channel_bufs,
                output_enabled.load(Ordering::Relaxed),
                route,
                #[cfg(feature = "playback")]
                capture,
            );
        });
        if succeeded.is_none() {
            finish_output_delivery(output_events, OutputEventStatus::Invalid);
            chunk.fill(0.0);
        }
    }
}

/// Resolve one output sample for `ChannelRoute::Direct` (and offline capture).
///
/// Preserves intentional mono-to-stereo folding when a mono plugin drives a
/// multi-channel device (`0` and `1` receive channel `0`, while outputs `2..`
/// are zero-filled so extra aux/modular/CV jacks stay silent). For all other
/// layouts (`plugin_outputs >= 2` or `device_channels == 1`), maps
/// `0..min(plugin_outputs, device_channels)` 1:1 and zero-fills extra outputs.
#[inline]
fn direct_channel_sample(
    channel_bufs: &[Vec<f32>],
    frame: usize,
    ch: usize,
    device_channels: usize,
) -> f32 {
    let n_buf = channel_bufs.len();
    if n_buf == 1 && device_channels >= 2 {
        if ch < 2 { channel_bufs[0][frame] } else { 0.0 }
    } else if ch < n_buf {
        channel_bufs[ch][frame]
    } else {
        0.0
    }
}

/// Map the plugin's rendered output onto the interleaved device buffer
/// `data`. `channel_bufs` holds one `Vec<f32>` per plugin output channel
/// (each `num_frames` long); `channels` is the device interleave stride.
///
/// A layout with no output channels - a MIDI-only instrument *or* an
/// input-only analyzer / sink - leaves `channel_bufs` empty. There is then
/// nothing to route, and every path below indexes `channel_bufs[..]`
/// (`Direct`, `Stereo`, `Mono`), so the empty case is silenced and returned
/// first. Keeping that guard here, next to the indexing it protects, is
/// deliberate: cpal drives this from an `extern "C"` callback on the OS audio
/// thread, where an empty-`Vec` index panic would abort the host process.
///
/// `output_enabled == false` is device mute: the plugin already ran, so the
/// `--output-file` capture copy is still taken (mute is speaker silence, not
/// a bounce cut), then the device buffer is zeroed.
fn write_output_to_device(
    data: &mut [f32],
    channels: usize,
    num_frames: usize,
    channel_bufs: &[Vec<f32>],
    output_enabled: bool,
    route: ChannelRoute,
    #[cfg(feature = "playback")] capture: Option<&crate::playback::CapturePusher>,
) {
    let n_buf = channel_bufs.len();
    if n_buf == 0 {
        data.fill(0.0);
        return;
    }

    // `--output-file` capture: hand a copy of the post-process, pre-mute
    // output to the writer thread. The capture path transfers Vec ownership
    // to the writer thread (channel-bounded `mpsc::sync_channel`), so the
    // per-block alloc here can't be amortized without a free-list pool. Left
    // as-is - `--output-file` is the offline render/capture path (often
    // paired with `--no-playback`), not the real-time playback hot path.
    #[cfg(feature = "playback")]
    if let Some(pusher) = capture {
        let mut interleaved = vec![0.0_f32; num_frames * channels];
        for frame in 0..num_frames {
            for ch in 0..channels {
                interleaved[frame * channels + ch] =
                    direct_channel_sample(channel_bufs, frame, ch, channels);
            }
        }
        pusher.submit(interleaved);
    }

    // Output mute: keep the plugin running (transport, MIDI, meters all still
    // tick) but zero-fill the device buffer so the speakers stay silent.
    // Cheaper and more responsive than tearing down the cpal stream.
    if !output_enabled {
        data.fill(0.0);
        return;
    }

    // Map the plugin's output bus onto device output channels per the
    // selected route. `Direct` maps 1:1 with mono-to-stereo folding on
    // channels 0..2 and zero-fills any extra device outputs; `Stereo` drives
    // a chosen device pair (other channels silent); `Mono` folds the plugin's
    // first two channels down into one device channel. The non-Direct modes
    // clear the buffer first since they only write the selected channels.
    match route {
        ChannelRoute::Direct => {
            for frame in 0..num_frames {
                for ch in 0..channels {
                    data[frame * channels + ch] =
                        direct_channel_sample(channel_bufs, frame, ch, channels);
                }
            }
        }
        ChannelRoute::Stereo { base } => {
            data.fill(0.0);
            for frame in 0..num_frames {
                if base < channels {
                    data[frame * channels + base] = channel_bufs[0][frame];
                }
                if n_buf > 1 && base + 1 < channels {
                    data[frame * channels + base + 1] = channel_bufs[1][frame];
                }
            }
        }
        ChannelRoute::Mono { base } => {
            data.fill(0.0);
            if base < channels {
                for frame in 0..num_frames {
                    let mut v = channel_bufs[0][frame];
                    if n_buf > 1 {
                        v += channel_bufs[1][frame];
                    }
                    data[frame * channels + base] = v;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ChannelRoute, write_output_to_device};

    /// Call `write_output_to_device` the same way `audio_callback` does,
    /// threading the `playback`-gated `capture` arg through so the test
    /// compiles in both feature configs.
    fn route(
        data: &mut [f32],
        channels: usize,
        num_frames: usize,
        channel_bufs: &[Vec<f32>],
        output_enabled: bool,
        route: ChannelRoute,
    ) {
        write_output_to_device(
            data,
            channels,
            num_frames,
            channel_bufs,
            output_enabled,
            route,
            #[cfg(feature = "playback")]
            None,
        );
    }

    #[test]
    fn zero_output_layout_silences_without_underflow() {
        // A MIDI-only instrument or an input-only analyzer / sink declares no
        // output buses, so `channel_bufs` is empty while the device stream
        // still asks for `channels` frames. Routing must not compute
        // `0usize - 1` or index an empty buffer (either aborts the cpal audio
        // thread); it silences the device and returns.
        let channels = 2;
        let num_frames = 4;
        let channel_bufs: Vec<Vec<f32>> = Vec::new();
        for &r in &[
            ChannelRoute::Direct,
            ChannelRoute::Stereo { base: 0 },
            ChannelRoute::Mono { base: 0 },
        ] {
            let mut data = vec![7.0_f32; num_frames * channels];
            route(&mut data, channels, num_frames, &channel_bufs, true, r);
            assert!(
                data.iter().all(|&s| s == 0.0),
                "zero-output layout must silence the device buffer ({r:?})"
            );
        }
    }

    #[test]
    fn direct_route_maps_and_clamps_channels() {
        let channels = 2;
        let num_frames = 2;
        // Mono plugin output on a stereo device: `ch.min(n_buf - 1)` folds
        // both device channels onto the single plugin channel.
        let mono = vec![vec![0.25_f32, 0.5]];
        let mut data = vec![0.0_f32; num_frames * channels];
        route(
            &mut data,
            channels,
            num_frames,
            &mono,
            true,
            ChannelRoute::Direct,
        );
        assert_eq!(data, vec![0.25, 0.25, 0.5, 0.5]);

        // Stereo plugin output maps 1:1.
        let stereo = vec![vec![0.1_f32, 0.2], vec![0.3, 0.4]];
        let mut data = vec![0.0_f32; num_frames * channels];
        route(
            &mut data,
            channels,
            num_frames,
            &stereo,
            true,
            ChannelRoute::Direct,
        );
        assert_eq!(data, vec![0.1, 0.3, 0.2, 0.4]);
    }

    #[test]
    fn direct_route_stereo_on_8_out_zeroes_extra_channels() {
        let channels = 8;
        let num_frames = 2;
        let stereo = vec![vec![0.25_f32, -0.5], vec![0.75, -0.125]];
        // Poison buffer so we prove extra outputs are explicitly zero-filled.
        let mut data = vec![9.0_f32; num_frames * channels];
        route(
            &mut data,
            channels,
            num_frames,
            &stereo,
            true,
            ChannelRoute::Direct,
        );
        assert_eq!(
            data,
            vec![
                0.25, 0.75, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, // frame 0
                -0.5, -0.125, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, // frame 1
            ]
        );
    }

    #[test]
    fn direct_route_mono_on_8_out_folds_stereo_and_zeroes_extra_channels() {
        let channels = 8;
        let num_frames = 2;
        let mono = vec![vec![0.4_f32, -0.6]];
        let mut data = vec![9.0_f32; num_frames * channels];
        route(
            &mut data,
            channels,
            num_frames,
            &mono,
            true,
            ChannelRoute::Direct,
        );
        assert_eq!(
            data,
            vec![
                0.4, 0.4, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, // frame 0
                -0.6, -0.6, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, // frame 1
            ]
        );
    }

    #[test]
    fn direct_route_stereo_on_mono_device_copies_first_channel_safely() {
        let channels = 1;
        let num_frames = 3;
        let stereo = vec![vec![0.1_f32, 0.2, 0.3], vec![0.9, 0.8, 0.7]];
        let mut data = vec![9.0_f32; num_frames * channels];
        route(
            &mut data,
            channels,
            num_frames,
            &stereo,
            true,
            ChannelRoute::Direct,
        );
        assert_eq!(data, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn muted_output_zeroes_device_buffer() {
        let channels = 2;
        let num_frames = 2;
        let stereo = vec![vec![0.1_f32, 0.2], vec![0.3, 0.4]];
        let mut data = vec![9.0_f32; num_frames * channels];
        route(
            &mut data,
            channels,
            num_frames,
            &stereo,
            false,
            ChannelRoute::Direct,
        );
        assert!(data.iter().all(|&s| s == 0.0), "mute silences the device");
    }

    #[test]
    fn encode_decode_roundtrips() {
        let cases = [
            ChannelRoute::Direct,
            ChannelRoute::Stereo { base: 0 },
            ChannelRoute::Stereo { base: 2 },
            ChannelRoute::Mono { base: 0 },
            ChannelRoute::Mono { base: 3 },
        ];
        for route in cases {
            assert_eq!(ChannelRoute::decode(route.encode()), route);
        }
    }

    #[test]
    fn direct_encodes_to_zero() {
        // A freshly-zeroed atomic must decode to the default mapping.
        assert_eq!(ChannelRoute::Direct.encode(), 0);
        assert_eq!(ChannelRoute::decode(0), ChannelRoute::Direct);
    }

    #[test]
    fn parse_specs() {
        assert_eq!(ChannelRoute::parse("direct"), Some(ChannelRoute::Direct));
        assert_eq!(ChannelRoute::parse(" ALL "), Some(ChannelRoute::Direct));
        // 1-based in the spec, 0-based base internally.
        assert_eq!(
            ChannelRoute::parse("1"),
            Some(ChannelRoute::Mono { base: 0 })
        );
        assert_eq!(
            ChannelRoute::parse("3"),
            Some(ChannelRoute::Mono { base: 2 })
        );
        assert_eq!(
            ChannelRoute::parse("3-4"),
            Some(ChannelRoute::Stereo { base: 2 })
        );
        // Non-adjacent / reversed / zero / garbage are rejected.
        assert_eq!(ChannelRoute::parse("3-5"), None);
        assert_eq!(ChannelRoute::parse("4-3"), None);
        assert_eq!(ChannelRoute::parse("0"), None);
        assert_eq!(ChannelRoute::parse("x"), None);
    }
}

#[cfg(test)]
mod host_control_tests {
    use super::*;

    #[test]
    fn audio_api_names_are_validated() {
        let err = parse_audio_api(Some("no-such-api")).unwrap_err();
        assert!(err.contains("available:"), "{err}");
        let default = cpal::default_host().id();
        assert_eq!(
            parse_audio_api(Some(&default.name().to_uppercase())),
            Ok(Some(default)),
            "case-insensitive match"
        );
        assert_eq!(parse_audio_api(None), Ok(None));
    }

    fn patch(args: &[&str]) -> Result<AudioPatch, String> {
        AudioPatch::from_options(&crate::cli::parse_from(
            std::iter::once("app").chain(args.iter().copied()),
        )?)
    }

    #[test]
    fn requests_are_validated_before_anything_applies() {
        for (args, flag) in [
            (&["--output-channels", "3-7"][..], "--output-channels"),
            (&["--input-channels", "4097"], "--input-channels"),
            (&["--sample-rate", "0"], "--sample-rate"),
            (&["--buffer", "0"], "--buffer"),
            (&["--buffer", "65536"], "--buffer"),
            (&["--audio-api", "no-such-api"], "no-such-api"),
        ] {
            let err = patch(args).unwrap_err();
            assert!(err.contains(flag), "{args:?}: {err}");
        }
        let ok = patch(&[
            "--sample-rate",
            "96000",
            "--buffer",
            "64",
            "--bus-layout",
            "1",
        ])
        .unwrap();
        let next = AudioRequest::default().patched(&ok);
        assert_eq!(
            (next.sample_rate, next.buffer_size, next.layout),
            (Some(96_000), Some(64), 1)
        );
        // Omitted rate / buffer / layout / input keep the running values;
        // the API and devices always apply (absent = default).
        let running = AudioRequest {
            output_device: Some("old".into()),
            input_enabled: true,
            ..next.clone()
        };
        let kept = running.patched(&AudioPatch::default());
        assert_eq!(kept.output_device, None);
        assert_eq!(
            (
                kept.sample_rate,
                kept.buffer_size,
                kept.layout,
                kept.input_enabled
            ),
            (Some(96_000), Some(64), 1, true)
        );
    }

    #[test]
    fn live_layout_switch_reopens_capture_at_the_target_width() {
        // A switch from a stereo to a 16-in layout changes the output
        // geometry, so the worker reopens output and capture, and capture
        // opens at the target ring width: all 16 ports, not the old 2.
        let stereo = AudioRequest::default();
        let wide = AudioRequest {
            layout: 1,
            ..stereo.clone()
        };
        assert!(!stereo.same_output(&wide));
        assert_eq!(input_ring_width(2, 2), 2);
        let width = input_ring_width(2, 16);
        assert_eq!(width, 16);
        let frame: Vec<f32> = (0..16u8).map(f32::from).collect();
        assert_eq!(normalize_input_frame(&frame, width).samples[15], 15.0);
        // An input-only change keeps the output stream.
        let mic = AudioRequest {
            input_enabled: true,
            input_device: Some("mic".into()),
            ..stereo.clone()
        };
        assert!(stereo.same_output(&mic));
    }

    #[test]
    fn sessions_are_exclusive_and_release_only_their_own() {
        // One test: the session slot is process-global.
        assert_eq!(
            reopen_audio(["app"]).unwrap_err(),
            "no standalone audio is running"
        );
        assert!(
            reopen_audio(["app", "--bogus"])
                .unwrap_err()
                .contains("unknown arguments")
        );
        let first = LiveAudio::reserve().expect("first session");
        assert!(LiveAudio::reserve().is_err(), "second session is refused");
        // A stale guard from another session never clears this one.
        drop(LiveAudio {
            id: first.id + 1000,
        });
        assert!(LiveAudio::reserve().is_err());
        let (tx, rx) = mpsc::channel();
        let engine = Engine {
            tx,
            check_layout: |i| {
                if i == 0 {
                    Ok(())
                } else {
                    Err("no layout".into())
                }
            },
            api: Arc::new(Mutex::new(None)),
        };
        first.register(engine.clone());
        assert_eq!(
            reopen_audio(["app", "--bus-layout", "3"]).unwrap_err(),
            "no layout"
        );
        reopen_audio(["app", "--output-channels", "3-4"]).expect("submitted");
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineCmd::Reconfigure(AudioPatch {
                output_route: Some(ChannelRoute::Stereo { base: 2 }),
                ..
            }))
        ));
        // A stopped worker reaches callers as an error.
        drop(rx);
        assert_eq!(reopen_audio(["app"]).unwrap_err(), WORKER_GONE.to_string());
        assert_eq!(
            engine.send(EngineCmd::InputEnabled(true)).unwrap_err(),
            WORKER_GONE
        );
        drop(first);
        drop(LiveAudio::reserve().expect("released"));
    }

    #[test]
    fn audio_opened_callback_receives_results_and_panics_are_contained() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        on_audio_opened({
            let seen = Arc::clone(&seen);
            move |r| seen.lock().unwrap().push(r)
        });
        let opened = AudioOpened {
            api: "JACK",
            output_device: None,
            sample_rate: 48_000,
            buffer_size: Some(128),
            output_channels: 2,
            input_channels: Some(16),
            bus_layout: 1,
        };
        notify_audio_opened(Ok(opened.clone()));
        notify_audio_opened(Err("busy".into()));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Ok(opened), Err("busy".to_string())]
        );
        on_audio_opened(|_| panic!("observer bug"));
        notify_audio_opened(Err("contained".into()));
        *lock(&AUDIO_OPENED) = None;
    }

    #[test]
    fn capture_opens_enough_ports_for_the_target_layout() {
        // cpal 0.17.1's JACK host advertises these port counts.
        let jack = [1, 2, 4, 6, 8, 16, 24, 32, 48, 64];
        assert_eq!(capture_channels(&jack, 2), Some(2));
        assert_eq!(capture_channels(&jack, 16), Some(16), "2 -> 16 switch");
        assert_eq!(capture_channels(&jack, 15), Some(16), "16 -> 15 switch");
        assert_eq!(capture_channels(&[1, 2], 16), None, "falls back to default");
        // The extra 16th port is dropped at the 15-lane ring width.
        let frame: Vec<f32> = (0..16u8).map(f32::from).collect();
        let lanes = normalize_input_frame(&frame, 15).samples;
        assert_eq!(lanes[14], 14.0);
        assert_eq!(lanes[15], 0.0);
    }

    #[test]
    fn api_names_match_the_documented_spelling() {
        for id in cpal::ALL_HOSTS {
            let name = api_name(*id);
            if id.name().eq_ignore_ascii_case("jack") {
                assert_eq!(name, "JACK");
            } else {
                assert_eq!(name, id.name());
            }
        }
        #[cfg(all(feature = "jack", target_os = "linux"))]
        assert!(cpal::ALL_HOSTS.iter().any(|id| api_name(*id) == "JACK"));
    }

    #[test]
    fn ring_width_covers_wide_plugin_inputs() {
        assert_eq!(input_ring_width(2, 16), 16);
        assert_eq!(input_ring_width(8, 2), 8);
        assert_eq!(input_ring_width(2, 64), MAX_INPUT_RING_CHANNELS);
    }

    #[test]
    fn routes_reject_unrepresentable_channels() {
        assert_eq!(ChannelRoute::parse("4097"), None);
        assert_eq!(ChannelRoute::parse("4096-4097"), None);
        assert_eq!(ChannelRoute::parse(&usize::MAX.to_string()), None);
        assert_eq!(
            ChannelRoute::parse(&format!("{}-{}", usize::MAX, usize::MAX)),
            None
        );
        let top = ChannelRoute::parse("4096").unwrap();
        assert_eq!(ChannelRoute::decode(top.encode()), top);
        // Out-of-range bases built directly clamp instead of overflowing.
        assert_eq!(
            ChannelRoute::decode(ChannelRoute::Mono { base: usize::MAX }.encode()),
            ChannelRoute::Mono {
                base: MAX_ROUTE_CHANNEL - 1
            }
        );
    }

    #[test]
    fn callback_scratch_is_preallocated_for_the_bound() {
        let bound = 512;
        let mut out = preallocated_lanes(16, bound);
        let mut inp = preallocated_lanes(16, bound);
        let mut ptrs = CallbackPtrScratch {
            inputs: Vec::with_capacity(16),
            outputs: Vec::with_capacity(16),
        };
        let ((), allocations) = moose_core::rt::audit(|| {
            let _section = moose_core::rt::RtSection::enter();
            for frames in [bound, 64, bound] {
                shape_lanes(&mut out, 16, frames);
                shape_lanes(&mut inp, 16, frames);
                ptrs.fill(&inp, &mut out);
            }
        });
        assert_eq!(allocations, 0, "first blocks must not allocate");
        assert!(out.iter().all(|b| b.len() == bound));
    }

    #[test]
    fn standalone_identity() {
        let host = standalone_host();
        assert_eq!(host.format, moose_core::info::HostFormat::Standalone);
        assert_eq!(host.name.as_deref(), Some("moose-standalone"));
    }

    struct LoadGate {
        state: Mutex<(bool, bool)>, // (entered, released)
        cv: std::sync::Condvar,
    }

    impl LoadGate {
        fn new() -> Self {
            Self {
                state: Mutex::new((false, false)),
                cv: std::sync::Condvar::new(),
            }
        }

        fn enter_and_wait(&self, timeout: std::time::Duration) {
            let mut g = self.state.lock().unwrap();
            g.0 = true;
            self.cv.notify_all();
            let deadline = std::time::Instant::now() + timeout;
            while !g.1 {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
                g = next;
                if res.timed_out() {
                    break;
                }
            }
        }

        fn wait_entered(&self, timeout: std::time::Duration) -> bool {
            let mut g = self.state.lock().unwrap();
            let deadline = std::time::Instant::now() + timeout;
            while !g.0 {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return false;
                };
                if rem.is_zero() {
                    return false;
                }
                let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
                g = next;
                if res.timed_out() {
                    return g.0;
                }
            }
            true
        }

        fn release(&self) {
            let mut g = self.state.lock().unwrap();
            g.1 = true;
            self.cv.notify_all();
        }
    }

    #[derive(Clone, Copy, Default)]
    enum SaveStateMode {
        #[default]
        Live,
        Empty,
        Panic,
    }

    struct CallbackTestPlugin {
        params: Arc<moose_params::DynamicParams<0>>,
        meters: Arc<moose_core::meters::MeterStore>,
        snapshots: Arc<moose_core::snapshot::SnapshotSlot>,
        calls: usize,
        max_seen_frames: usize,
        total_frames: usize,
        panic_on_process: bool,
        state: Vec<u8>,
        save_mode: SaveStateMode,
        reject_next_load: bool,
        load_gate: Option<Arc<LoadGate>>,
        load_thread: Arc<Mutex<Option<std::thread::ThreadId>>>,
        load_history: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl moose_core::plugin::PluginRuntime for CallbackTestPlugin {
        type Sample = f32;
        fn info() -> moose_core::info::PluginInfo {
            moose_core::info::PluginInfo {
                name: "standalone-cb-test",
                vendor: "test",
                url: "test",
                version: "0.0.0",
                category: moose_core::info::PluginCategory::Effect,
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: true,
                emits_midi: false,
                midi_input_dialect: moose_core::info::MidiDialect::default(),
                midi_output_dialect: moose_core::info::MidiDialect::default(),
                midi_input_ports: 1,
                midi_output_ports: 0,
                bundle_id: "test.cb",
                vst3_id: "test.cb",
                clap_id: "test.cb",
                fourcc: *b"Test",
                au_type: *b"aufx",
                au_manufacturer: *b"Test",
                vst3_subcategory: None,
                preset_user_dir: None,
                preset_extension: "test",
                vst3_name: None,
                clap_name: None,
                au_name: None,
                au3_name: None,
                mute_preview_output: false,
                automation: moose_core::info::Automation::DEFAULT,
                legacy_au_keys: &[],
                legacy_aax_chunks: &[],
            }
        }
        fn bus_layouts() -> Vec<moose_core::bus::BusLayout> {
            let mut disabled_main = moose_core::bus::BusLayout::stereo();
            disabled_main.inputs[0].enabled = false;
            vec![moose_core::bus::BusLayout::stereo(), disabled_main]
        }
        fn reset(&mut self, _: &AudioConfig) {}
        fn process(
            &mut self,
            buffer: &mut moose_core::buffer::AudioBuffer<f32>,
            _events: &EventList,
            _ctx: &mut moose_core::process::ProcessContext,
        ) -> moose_core::process::ProcessStatus {
            self.calls += 1;
            let n = buffer.num_samples();
            self.max_seen_frames = self.max_seen_frames.max(n);
            self.total_frames += n;
            if self.panic_on_process {
                buffer.output(0).fill(0.99);
                panic!("hostile standalone audio panic");
            }
            for ch in 0..buffer.num_output_channels() {
                buffer.output(ch).fill(0.5);
            }
            moose_core::process::ProcessStatus::Normal
        }
        fn save_state(&self) -> Vec<u8> {
            match self.save_mode {
                SaveStateMode::Live => self.state.clone(),
                SaveStateMode::Empty => Vec::new(),
                SaveStateMode::Panic => panic!("synthetic save_state panic"),
            }
        }
        fn load_state(&mut self, data: &[u8]) -> Result<(), moose_core::state::StateLoadError> {
            *self.load_thread.lock().unwrap() = Some(std::thread::current().id());
            self.load_history.lock().unwrap().push(data.to_vec());
            if let Some(gate) = self.load_gate.take() {
                gate.enter_and_wait(std::time::Duration::from_secs(5));
            }
            assert_ne!(data, b"PANIC", "synthetic load_state panic");
            if self.reject_next_load {
                self.reject_next_load = false;
                return Err(moose_core::state::StateLoadError::Other(
                    "synthetic reject".into(),
                ));
            }
            self.state = data.to_vec();
            Ok(())
        }
    }

    impl PluginExport for CallbackTestPlugin {
        type Params = moose_params::DynamicParams<0>;
        fn create() -> Self {
            Self {
                params: Arc::new(moose_params::DynamicParams::default()),
                meters: moose_core::meters::MeterStore::new(),
                snapshots: moose_core::snapshot::SnapshotSlot::new(),
                calls: 0,
                max_seen_frames: 0,
                total_frames: 0,
                panic_on_process: false,
                state: b"initial-state".to_vec(),
                save_mode: SaveStateMode::Live,
                reject_next_load: false,
                load_gate: None,
                load_thread: Arc::new(Mutex::new(None)),
                load_history: Arc::new(Mutex::new(Vec::new())),
            }
        }
        fn params(&self) -> &Self::Params {
            &self.params
        }
        fn params_arc(&self) -> Arc<Self::Params> {
            Arc::clone(&self.params)
        }
        fn meter_store(&self) -> Arc<moose_core::meters::MeterStore> {
            Arc::clone(&self.meters)
        }
        fn snapshot_slot(&self) -> Arc<moose_core::snapshot::SnapshotSlot> {
            Arc::clone(&self.snapshots)
        }
    }

    #[test]
    fn disabled_main_input_bus_reports_zero_main_in_width() {
        assert_eq!(layout_at_index::<CallbackTestPlugin>(0), (2, 2, 2));
        assert_eq!(
            layout_at_index::<CallbackTestPlugin>(1),
            (0, 2, 0),
            "disabled main input bus must report 0 main input channels"
        );
    }

    struct CallbackHarness {
        plugin: Arc<Mutex<CallbackTestPlugin>>,
        panic_latch: Arc<PanicLatch>,
        pending: Arc<ArrayQueue<MidiEvent>>,
        qwerty_pending: Arc<ArrayQueue<MidiEvent>>,
        input_ring: Arc<InputRing>,
        input_enabled: Arc<AtomicBool>,
        output_enabled: Arc<AtomicBool>,
        in_route: Arc<AtomicUsize>,
        out_route: Arc<AtomicUsize>,
        transport: Transport,
        frame_bound: usize,
        channel_bufs: Vec<Vec<f32>>,
        input_bufs: Vec<Vec<f32>>,
        event_list: EventList,
        output_events: EventList,
        sub_event_scratch: EventList,
        param_catalog: ParamCatalog,
        params_arc: Arc<moose_params::DynamicParams<0>>,
        ptr_scratch: CallbackPtrScratch,
        scratch: RawBufferScratch<f32>,
    }

    impl CallbackHarness {
        fn new(frame_bound: usize) -> Self {
            let plugin = Arc::new(Mutex::new(CallbackTestPlugin::create()));
            let params_arc = plugin.lock().unwrap().params_arc();
            let mut scratch = RawBufferScratch::<f32>::default();
            scratch.ensure_capacity(2, 2, frame_bound);
            Self {
                plugin,
                panic_latch: Arc::new(PanicLatch::new()),
                pending: Arc::new(ArrayQueue::new(16)),
                qwerty_pending: Arc::new(ArrayQueue::new(16)),
                input_ring: Arc::new(ArrayQueue::new(64)),
                input_enabled: Arc::new(AtomicBool::new(false)),
                output_enabled: Arc::new(AtomicBool::new(true)),
                in_route: Arc::new(AtomicUsize::new(0)),
                out_route: Arc::new(AtomicUsize::new(0)),
                transport: Transport::new(120.0, 48_000.0),
                frame_bound,
                channel_bufs: preallocated_lanes(2, frame_bound),
                input_bufs: preallocated_lanes(2, frame_bound),
                event_list: EventList::with_capacity(4),
                output_events: EventList::with_capacity(4),
                sub_event_scratch: EventList::with_capacity(4),
                param_catalog: ParamCatalog::new(Vec::new()),
                params_arc,
                ptr_scratch: CallbackPtrScratch {
                    inputs: Vec::with_capacity(2),
                    outputs: Vec::with_capacity(2),
                },
                scratch,
            }
        }

        fn invoke(&mut self, data: &mut [f32], channels: usize) {
            audio_callback::<CallbackTestPlugin>(
                data,
                channels,
                2,
                2,
                2,
                48_000.0,
                self.frame_bound,
                true,
                BusRouting::new(),
                &self.plugin,
                &self.panic_latch,
                &self.pending,
                &self.qwerty_pending,
                &self.input_ring,
                &self.input_enabled,
                &self.output_enabled,
                &self.in_route,
                &self.out_route,
                &self.transport,
                &mut self.channel_bufs,
                &mut self.input_bufs,
                &mut self.event_list,
                &mut self.output_events,
                &mut self.sub_event_scratch,
                &self.param_catalog,
                &self.params_arc,
                moose_core::Automation::DEFAULT,
                &mut self.ptr_scratch,
                &mut self.scratch,
                #[cfg(feature = "playback")]
                None,
                #[cfg(feature = "playback")]
                None,
                #[cfg(feature = "playback")]
                None,
            );
        }
    }

    #[test]
    fn audio_callback_handles_zero_channels_oversized_bursts_and_midi_bounds() {
        let mut h = CallbackHarness::new(32);

        // 1. Zero channels must silence without divide-by-zero panic.
        let mut zero_ch_data = [1.0f32; 8];
        h.invoke(&mut zero_ch_data, 0);
        assert!(zero_ch_data.iter().all(|&s| s == 0.0));

        // 2. Oversized burst (100 frames > frame_bound 32) + MIDI flood (> cap 4):
        //    chunks cleanly within frame_bound and allocates ZERO bytes.
        for note in 0..10u8 {
            let _ = h.pending.push(MidiEvent {
                body: EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note,
                    velocity: 100,
                },
                port: 0,
            });
        }
        let mut burst = vec![0.0f32; 100 * 2];
        let ((), allocs) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            h.invoke(&mut burst, 2);
        });
        assert_eq!(allocs, 0, "oversized burst + MIDI flood must not allocate");
        assert!(burst.iter().all(|&s| (s - 0.5).abs() < f32::EPSILON));
        let p = h.plugin.lock().unwrap();
        assert_eq!(p.total_frames, 100);
        assert!(
            p.max_seen_frames <= h.frame_bound,
            "plugin must never see blocks larger than frame_bound ({} > {})",
            p.max_seen_frames,
            h.frame_bound
        );
    }

    #[test]
    fn hardware_midi_force_push_burst_cannot_evict_qwerty_note_off() {
        let mut h = CallbackHarness::new(32);

        // Queue a QWERTY Note-Off on the dedicated typing-keyboard queue.
        let qwerty_off = MidiEvent {
            body: EventBody::NoteOff {
                group: 0,
                channel: 0,
                note: 60,
                velocity: 0,
            },
            port: 0,
        };
        assert!(h.qwerty_pending.push(qwerty_off).is_ok());

        // Simulate a full hardware MIDI burst overflowing `pending` via `force_push`
        // (far past `pending.capacity() == 16` and `event_list.capacity() == 4`).
        for i in 0..64u8 {
            let _ = h.pending.force_push(MidiEvent {
                body: EventBody::ControlChange {
                    group: 0,
                    channel: 0,
                    cc: 1,
                    value: i & 0x7F,
                },
                port: 0,
            });
        }

        let mut buf = vec![0.0f32; 32 * 2];
        h.invoke(&mut buf, 2);

        assert!(
            h.event_list
                .iter()
                .any(|ev| ev.body == qwerty_off.body && ev.port == 0),
            "QWERTY Note-Off must survive a full hardware MIDI force_push burst and reach event_list"
        );
    }

    #[test]
    fn audio_callback_latches_and_silences_on_plugin_panic() {
        let mut h = CallbackHarness::new(32);
        h.plugin.lock().unwrap().panic_on_process = true;

        let mut out_panic = vec![0.75f32; 16 * 2];
        h.invoke(&mut out_panic, 2);
        assert!(h.panic_latch.is_failed());
        assert!(out_panic.iter().all(|&s| s == 0.0));
        assert_eq!(h.plugin.lock().unwrap().calls, 1);

        // Subsequent callback while latched must NOT call the plugin and must silence.
        out_panic.fill(0.42);
        h.invoke(&mut out_panic, 2);
        assert!(out_panic.iter().all(|&s| s == 0.0));
        assert_eq!(h.plugin.lock().unwrap().calls, 1);
    }

    #[test]
    fn shutdown_command_exits_worker_even_when_extra_engine_clones_exist() {
        let (tx, rx) = mpsc::channel::<EngineCmd>();
        let engine = Engine {
            tx,
            check_layout: |_| Ok(()),
            api: Arc::new(Mutex::new(None)),
        };
        let leaked_clone = engine.clone();
        let exited = Arc::new(AtomicBool::new(false));
        let exited_w = Arc::clone(&exited);
        let worker = std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                if matches!(cmd, EngineCmd::Shutdown) {
                    break;
                }
            }
            exited_w.store(true, Ordering::Release);
        });

        engine.send(EngineCmd::Shutdown).unwrap();
        worker.join().unwrap();
        assert!(exited.load(Ordering::Acquire));
        // Even with the leaked clone still alive, subsequent commands observe
        // the stopped worker instead of hanging.
        assert_eq!(
            leaked_clone
                .send(EngineCmd::InputEnabled(true))
                .unwrap_err(),
            WORKER_GONE
        );
    }

    #[test]
    fn slow_load_state_must_not_stall_audio_callback() {
        let mut h = CallbackHarness::new(32);
        let gate = Arc::new(LoadGate::new());
        let (initial_state, snapshots, load_thread) = {
            let mut p = h.plugin.lock().unwrap();
            p.load_gate = Some(Arc::clone(&gate));
            (
                read_custom_state_offthread(&*p),
                p.snapshot_slot(),
                Arc::clone(&p.load_thread),
            )
        };
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&h.plugin),
            Arc::clone(&h.panic_latch),
            initial_state,
        )
        .expect("spawn state worker");

        let caller_tid = std::thread::current().id();
        state.enqueue(b"slow-state-v1".to_vec());
        assert!(
            gate.wait_entered(std::time::Duration::from_secs(2)),
            "state worker must enter load_state off the audio thread"
        );

        // While load_state is blocked on the gate (simulating a >3 s restore
        // holding the plugin mutex), audio callbacks must return immediately
        // with clean silence, zero heap allocations, and no panic-latch trip.
        for _ in 0..4 {
            let mut out = vec![0.25f32; 16 * 2];
            let start = std::time::Instant::now();
            let ((), allocs) = moose_core::rt::audit(|| {
                let _rt = moose_core::rt::RtSection::enter();
                h.invoke(&mut out, 2);
            });
            let elapsed = start.elapsed();
            assert!(
                elapsed < std::time::Duration::from_millis(100),
                "audio_callback stalled for {elapsed:?} while load_state held plugin lock"
            );
            assert_eq!(allocs, 0, "contended audio_callback must not allocate");
            assert!(
                out.iter().all(|&s| s == 0.0),
                "contended audio_callback must output clean silence"
            );
            assert!(!h.panic_latch.is_failed());
        }

        // UI-thread get_state must also stay non-blocking and return the
        // in-flight state rather than blocking or returning empty bytes.
        let read_start = std::time::Instant::now();
        let mid_state = state.read_state(&h.plugin, &snapshots);
        let read_elapsed = read_start.elapsed();
        assert!(
            read_elapsed < std::time::Duration::from_millis(100),
            "read_state blocked for {read_elapsed:?} during slow load_state"
        );
        assert_eq!(mid_state, b"slow-state-v1");

        // Release load_state and verify clean completion + audio resumption +
        // exact state round-trip.
        gate.release();
        assert!(
            state.wait_idle(std::time::Duration::from_secs(2)),
            "state worker must finish once gate is released"
        );
        assert_ne!(
            *load_thread.lock().unwrap(),
            Some(caller_tid),
            "load_state must run on the dedicated state worker thread"
        );
        assert_eq!(state.read_state(&h.plugin, &snapshots), b"slow-state-v1");

        let mut resumed = vec![0.0f32; 16 * 2];
        let ((), allocs) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            h.invoke(&mut resumed, 2);
        });
        assert_eq!(allocs, 0, "resumed audio_callback must not allocate");
        assert!(
            resumed.iter().all(|&s| (s - 0.5).abs() < f32::EPSILON),
            "audio must resume rendering once load_state completes"
        );
        assert_eq!(h.plugin.lock().unwrap().state, b"slow-state-v1");

        state.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn state_loader_coalesces_newest_wins_and_reverts_on_rejected_load() {
        let plugin = Arc::new(Mutex::new(CallbackTestPlugin::create()));
        let gate = Arc::new(LoadGate::new());
        let (initial_state, snapshots, history) = {
            let mut p = plugin.lock().unwrap();
            p.load_gate = Some(Arc::clone(&gate));
            (
                read_custom_state_offthread(&*p),
                p.snapshot_slot(),
                Arc::clone(&p.load_history),
            )
        };
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(PanicLatch::new()),
            initial_state,
        )
        .expect("spawn state worker");

        state.enqueue(b"first-slow".to_vec());
        assert!(gate.wait_entered(std::time::Duration::from_secs(2)));

        // Rapid consecutive loads while `first-slow` is in flight coalesce so
        // only the newest payload runs next, and `read_state` sees it at once.
        state.enqueue(b"superseded".to_vec());
        state.enqueue(b"newest-wins".to_vec());
        assert_eq!(state.read_state(&plugin, &snapshots), b"newest-wins");

        gate.release();
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));
        assert_eq!(state.read_state(&plugin, &snapshots), b"newest-wins");
        assert_eq!(
            *history.lock().unwrap(),
            vec![b"first-slow".to_vec(), b"newest-wins".to_vec()],
            "intermediate overwritten state must be coalesced"
        );

        // A rejected load must leave the plugin and cached state at the last
        // valid committed state (never empty, never the rejected bytes).
        plugin.lock().unwrap().reject_next_load = true;
        state.enqueue(b"corrupt-state".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));
        assert_eq!(state.read_state(&plugin, &snapshots), b"newest-wins");

        // Even under lock contention, `read_state` still returns the valid
        // committed state without blocking.
        let held = plugin.lock().unwrap();
        assert_eq!(state.read_state(&plugin, &snapshots), b"newest-wins");
        drop(held);

        state.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn state_loader_handles_offthread_snapshot_and_async_publisher_fallback() {
        let plugin = Arc::new(Mutex::new(CallbackTestPlugin::create()));
        let (initial_state, snapshots) = {
            let mut p = plugin.lock().unwrap();
            p.save_mode = SaveStateMode::Empty;
            (read_custom_state_offthread(&*p), p.snapshot_slot())
        };
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(PanicLatch::new()),
            initial_state,
        )
        .expect("spawn state worker");

        // Plugin accepts custom bytes in `load_state` while synchronous
        // `save_state()` returns empty (async SnapshotPublisher pattern).
        state.enqueue(b"async-loaded".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));

        // Uncontended read before the background publisher publishes must keep
        // returning the accepted bytes rather than clobbering the cache empty.
        assert_eq!(state.read_state(&plugin, &snapshots), b"async-loaded");

        // Once the background publisher publishes a fresher snapshot for the
        // current load generation, both contended and uncontended reads see it.
        snapshots.store_arc(b"async-canonical".to_vec());
        {
            let _held = plugin.lock().unwrap();
            assert_eq!(state.read_state(&plugin, &snapshots), b"async-canonical");
        }
        assert_eq!(state.read_state(&plugin, &snapshots), b"async-canonical");

        state.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn state_loader_shutdown_exits_worker_even_with_leaked_clones() {
        let plugin = Arc::new(Mutex::new(CallbackTestPlugin::create()));
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(PanicLatch::new()),
            b"init".to_vec(),
        )
        .expect("spawn state worker");
        let leaked_clone = state.clone();

        state.shutdown();
        state_worker.join().unwrap();
        // Enqueueing on a leaked clone after shutdown must be a non-blocking no-op.
        leaked_clone.enqueue(b"ignored-after-shutdown".to_vec());
        assert_eq!(plugin.lock().unwrap().state, b"initial-state");
    }

    #[test]
    fn load_state_panic_latches_without_poisoning_plugin_or_killing_worker() {
        let mut h = CallbackHarness::new(32);
        let snaps = h.plugin.lock().unwrap().snapshot_slot();
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&h.plugin),
            Arc::clone(&h.panic_latch),
            b"initial-state".to_vec(),
        )
        .expect("spawn state worker");

        state.enqueue(b"PANIC".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));

        assert!(
            !state_worker.is_finished(),
            "state worker must survive a panic inside load_state"
        );
        assert!(
            !h.plugin.is_poisoned(),
            "panic inside load_state must not poison the plugin mutex"
        );
        assert!(
            h.panic_latch.is_failed(),
            "panic inside load_state must trip the shared PanicLatch"
        );
        assert_eq!(state.read_state(&h.plugin, &snaps), b"initial-state");

        // While the latch is tripped, queued loads are skipped and audio stays silent.
        state.enqueue(b"skipped-while-latched".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));
        assert_eq!(lock(&h.plugin).state, b"initial-state");
        let mut silent = vec![0.25f32; 16 * 2];
        h.invoke(&mut silent, 2);
        assert!(silent.iter().all(|&s| s == 0.0));

        // Clearing the latch restores both state loading and audio rendering.
        h.panic_latch.clear();
        state.enqueue(b"good-v2".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));
        assert_eq!(lock(&h.plugin).state, b"good-v2");
        assert_eq!(state.read_state(&h.plugin, &snaps), b"good-v2");

        let mut out = vec![0.0f32; 16 * 2];
        h.invoke(&mut out, 2);
        assert!(
            out.iter().all(|&s| (s - 0.5).abs() < f32::EPSILON),
            "audio must render cleanly after latch recovery"
        );

        state.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn read_state_waits_briefly_for_live_state_on_idle_contention() {
        let plugin = Arc::new(Mutex::new(CallbackTestPlugin::create()));
        let snaps = plugin.lock().unwrap().snapshot_slot();
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(PanicLatch::new()),
            b"initial-state".to_vec(),
        )
        .expect("spawn state worker");

        let held = Arc::clone(&plugin);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let audio_sim = std::thread::spawn(move || {
            let mut guard = held.lock().unwrap();
            guard.state = b"live-edited".to_vec();
            let _ = locked_tx.send(());
            // Brief contention simulating a real-time audio block (< 50 ms).
            std::thread::sleep(std::time::Duration::from_millis(10));
        });
        locked_rx.recv().unwrap();

        let got = state.read_state(&plugin, &snaps);
        audio_sim.join().unwrap();
        assert_eq!(
            got, b"live-edited",
            "briefly contended idle get_state must wait for fresh live state, not return stale cache"
        );

        state.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn save_state_panic_after_load_state_latches_without_poisoning_or_killing_worker() {
        let mut h = CallbackHarness::new(32);
        let snaps = h.plugin.lock().unwrap().snapshot_slot();
        let (state, state_worker) = StateLoader::spawn(
            Arc::clone(&h.plugin),
            Arc::clone(&h.panic_latch),
            b"initial-state".to_vec(),
        )
        .expect("spawn state worker");

        // load_state returns Ok(()), then post-load read_custom_state_offthread
        // invokes save_state() which panics.
        h.plugin.lock().unwrap().save_mode = SaveStateMode::Panic;
        state.enqueue(b"triggers-save-panic".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));

        assert!(
            !state_worker.is_finished(),
            "state worker must survive a panic inside post-load save_state"
        );
        assert!(
            !h.plugin.is_poisoned(),
            "panic inside post-load save_state must not poison the plugin mutex"
        );
        assert!(
            h.panic_latch.is_failed(),
            "panic inside post-load save_state must trip the shared PanicLatch"
        );
        // While latched, read_state must return cached without touching the
        // panicked plugin (which would panic again in save_state).
        assert_eq!(state.read_state(&h.plugin, &snaps), b"initial-state");

        // Recover: clear the fault and latch, then load a good state and render.
        h.plugin.lock().unwrap().save_mode = SaveStateMode::Live;
        h.panic_latch.clear();
        state.enqueue(b"recovered-v3".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));
        assert_eq!(lock(&h.plugin).state, b"recovered-v3");
        assert_eq!(state.read_state(&h.plugin, &snaps), b"recovered-v3");

        let mut out = vec![0.0f32; 16 * 2];
        h.invoke(&mut out, 2);
        assert!(
            out.iter().all(|&s| (s - 0.5).abs() < f32::EPSILON),
            "audio must render cleanly after save_state panic recovery"
        );

        state.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn standalone_sentinel_arms_on_first_block_and_disarms_on_stop() {
        use moose_core::diagnostics::{Milestone, SessionGuard, SessionInfo, flush_diagnostics};

        let tmp =
            std::env::temp_dir().join(format!("moose-standalone-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let info = SessionInfo {
            plugin_id: "com.example.standalone.sentinel".to_owned(),
            plugin_name: "StandaloneTest".to_owned(),
            plugin_version: "1.0.0".to_owned(),
            git_sha: "deadbeef".to_owned(),
            format: moose_core::HostFormat::Standalone,
            host_name: "Standalone".to_owned(),
        };
        let guard = SessionGuard::begin_in(&tmp, info);
        let handle = guard.handle();
        let sentinel = guard.sentinel_path().to_path_buf();

        // Session setup alone must not arm AudioProcessEnter.
        assert!(flush_diagnostics());
        assert!(!sentinel.exists());

        // Arming lazily on first output callback and stopping before a block completes disarms cleanly.
        let audio_started = AtomicBool::new(false);
        if !audio_started.swap(true, Ordering::AcqRel) {
            handle.request_arm_audio_process();
        }
        assert!(flush_diagnostics());
        assert!(sentinel.exists());
        assert_eq!(
            handle.snapshot().last_milestone,
            Milestone::AudioProcessEnter.as_str()
        );

        audio_started.store(false, Ordering::Release);
        handle.disarm_audio_process();
        assert!(flush_diagnostics());
        assert!(!sentinel.exists());

        // Real audio callback completes and increments blocks_done while leaving sentinel disarmed.
        let mut h = CallbackHarness::new(64);
        h.panic_latch.bind_session(&handle);
        if !audio_started.swap(true, Ordering::AcqRel) {
            handle.request_arm_audio_process();
        }
        let mut out = vec![0.0f32; 16 * 2];
        h.invoke(&mut out, 2);
        assert!(flush_diagnostics());
        assert!(!sentinel.exists());
        assert!(handle.snapshot().blocks_done >= 1);

        drop(guard);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// `rt-paranoid` test builds count allocations made inside audio sections.
#[cfg(all(test, feature = "rt-paranoid"))]
#[global_allocator]
static RT_CHECK_ALLOC: moose_core::rt::RtCheckAlloc = moose_core::rt::RtCheckAlloc::new();
