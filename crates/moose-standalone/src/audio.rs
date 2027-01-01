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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError, mpsc};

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

pub use crate::backend::{
    AudioApi, AudioBackendAvailability, AudioBackendEntry, AudioCatalog, AudioDeviceDirections,
    AudioDeviceEntry, AudioDeviceStatus, AudioRatePeriodSupport, AudioRequestedState,
    AudioRuntimeState, AudioSwitchRequest, BackendStreamRequest, BufferFrameRange,
    MeasuredCallbackPeriod, NegotiatedStreamConfig, OpenedInputStream, SampleRateRange,
    StandaloneAudioBackendProvider, StandaloneAudioCallback, StandaloneAudioStream,
    StandaloneCallbackFactory, StandaloneInputCallback, SwitchCompletionOutcome, SwitchCoordinator,
    inspect_audio_catalog, list_audio_backends, open_device_control_panel, period_ms,
    register_audio_backend, unregister_audio_backend,
};
use crate::backend::{
    BackendRegistry, GLOBAL_MEASURED_PERIOD, MeasuredPeriodPublisher, MeasuredPeriodTransition,
};
#[cfg(test)]
use crate::backend::{
    MEASURED_MAX_GENERATION, MEASURED_MAX_PACKED_FRAMES, cpal_api_name, pack_measured_period,
};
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
                            moose_core::log_line!("moose-standalone: load_state failed: {e}");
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

impl<P: PluginExport> AudioHandles<P> {
    /// Snapshot of the current requested vs effective standalone audio state,
    /// including the live measured callback period when audio callbacks have run.
    #[must_use]
    pub fn runtime_state(&self) -> AudioRuntimeState {
        self.output.runtime_state()
    }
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
pub(crate) const MAX_SAMPLE_RATE: u32 = 1_536_000;
/// Highest `--buffer` accepted (matches the largest advertised device
/// maximum the preparation contract trusts).
pub(crate) const MAX_BUFFER_FRAMES: u32 = 32_768;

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
#[cfg(test)]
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

/// The documented name of a built-in cpal audio API. cpal names JACK `"Jack"`;
/// embedders match the conventional `"JACK"`.
#[cfg(test)]
fn api_name(id: cpal::HostId) -> &'static str {
    cpal_api_name(id)
}

/// The configuration a standalone audio open committed, reported through
/// [`on_audio_opened`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioOpened {
    /// Audio API name (`"ALSA"`, `"JACK"`, `"CoreAudio"`, `"WASAPI"`,
    /// `"WASAPI (Exclusive)"`, or custom provider label).
    pub api: &'static str,
    /// Stable backend identifier string (e.g. `"alsa"`, `"jack"`,
    /// `"coreaudio"`, `"wasapi"`, `"wasapi-exclusive"`, or custom ID).
    pub backend_id: String,
    /// Output device name, when the backend reports one.
    pub output_device: Option<String>,
    /// Active input device name, when capture is enabled.
    pub input_device: Option<String>,
    /// Effective stream sample rate in Hz (alias for `effective_sample_rate`).
    pub sample_rate: u32,
    /// Fixed period in frames; `None` = the device default.
    pub buffer_size: Option<u32>,
    /// Requested sample rate in Hz (`None` = device default).
    pub requested_sample_rate: Option<u32>,
    /// Requested buffer size in frames (`None` = device default).
    pub requested_buffer_frames: Option<u32>,
    /// Effective negotiated sample rate in Hz actually running on the backend.
    pub effective_sample_rate: u32,
    /// Effective negotiated buffer size in frames actually running on the backend, when known.
    pub effective_buffer_frames: Option<u32>,
    /// Reported hardware / driver latency in frames, when known.
    pub hardware_latency_frames: Option<u32>,
    /// Device output stream width.
    pub output_channels: u16,
    /// Capture stream width; `None` = input closed.
    pub input_channels: Option<u16>,
    /// The plugin's active bus-layout index (into `bus_layouts()`).
    pub bus_layout: usize,
    /// Monotonic switch generation ID that committed this configuration.
    pub switch_generation: u64,
    /// Present when cold launch fell back to output-only default Shared output;
    /// carries the exact failure reason of the requested launch configuration.
    pub fallback_error: Option<String>,
}

impl AudioOpened {
    /// Nominal period in milliseconds from `effective_buffer_frames` and
    /// `effective_sample_rate`, when both are known.
    #[must_use]
    pub fn measured_period_ms(&self) -> Option<f64> {
        self.effective_buffer_frames
            .filter(|&frames| frames > 0 && self.effective_sample_rate > 0)
            .map(|frames| period_ms(frames, self.effective_sample_rate))
    }
}

type AudioOpenedFn = dyn Fn(Result<AudioOpened, String>) + Send + Sync;
type AudioStateChangedFn = dyn Fn(AudioRuntimeState) + Send + Sync;

static AUDIO_OPENED: Mutex<Option<Arc<AudioOpenedFn>>> = Mutex::new(None);
static AUDIO_STATE_CHANGED: Mutex<Option<Arc<AudioStateChangedFn>>> = Mutex::new(None);

/// Register `f` to receive exactly one terminal result per audio request:
/// the launch (`start_audio`, including startup failures), every controller
/// or menu change, and every [`reopen_audio`] / [`request_audio_switch`]. `Ok`
/// carries the complete configuration that was committed. `Err` means nothing
/// from the request was applied: the previous configuration was restored, and
/// the message says if restoring failed too. An explicitly requested input that
/// can't open fails its request. Called on the audio worker thread; a panic in
/// `f` is caught there. Replaces any earlier callback.
pub fn on_audio_opened(f: impl Fn(Result<AudioOpened, String>) + Send + Sync + 'static) {
    *lock(&AUDIO_OPENED) = Some(Arc::new(f));
}

/// Register `f` to receive updated [`AudioRuntimeState`] snapshots whenever the
/// standalone audio engine commits a switch, rolls back a failed switch, or
/// activates a cold-launch fallback. Replaces any earlier callback.
pub fn on_audio_state_changed(f: impl Fn(AudioRuntimeState) + Send + Sync + 'static) {
    *lock(&AUDIO_STATE_CHANGED) = Some(Arc::new(f));
}

fn notify_audio_opened(result: Result<AudioOpened, String>) {
    let f = lock(&AUDIO_OPENED).clone();
    if let Some(f) = f {
        // A panicking observer must not unwind (and kill) the audio worker.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(result))).is_err() {
            moose_core::log_line!("moose-standalone: the on_audio_opened callback panicked");
        }
    }
}

fn notify_audio_state_changed(state: AudioRuntimeState) {
    let f = lock(&AUDIO_STATE_CHANGED).clone();
    if let Some(f) = f
        && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(state))).is_err()
    {
        moose_core::log_line!("moose-standalone: the on_audio_state_changed callback panicked");
    }
}

/// Audio arguments validated before anything is applied. Audio API and
/// device names always apply (`None` = the default); every other `None`
/// keeps the running value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AudioPatch {
    api: Option<String>,
    output_device: Option<String>,
    input_device: Option<String>,
    sample_rate: Option<u32>,
    reset_sample_rate: bool,
    buffer_size: Option<u32>,
    reset_buffer_size: bool,
    layout: Option<usize>,
    output_route: Option<ChannelRoute>,
    input_route: Option<ChannelRoute>,
    output_enabled: Option<bool>,
    input_enabled: Option<bool>,
}

impl AudioPatch {
    fn from_options(opts: &Options) -> Result<Self, String> {
        Self::from_options_in(opts, &BackendRegistry::global())
    }

    fn from_options_in(opts: &Options, registry: &BackendRegistry) -> Result<Self, String> {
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
            api: registry.validate_backend_id(opts.audio_api.as_deref())?,
            output_device: opts.output_device.clone(),
            input_device: opts.input_device.clone(),
            sample_rate: bounded(opts.sample_rate, "--sample-rate", MAX_SAMPLE_RATE)?,
            reset_sample_rate: false,
            buffer_size: bounded(opts.buffer_size, "--buffer", MAX_BUFFER_FRAMES)?,
            reset_buffer_size: false,
            layout: opts.bus_layout,
            output_route: route(opts.output_channels.as_deref(), "--output-channels")?,
            input_route: route(opts.input_channels.as_deref(), "--input-channels")?,
            output_enabled: opts.output_enabled,
            input_enabled: opts.input_enabled,
        })
    }

    fn from_switch_request(
        req: AudioSwitchRequest,
        registry: &BackendRegistry,
    ) -> Result<Self, String> {
        let bounded = |value: Option<u32>, field: &str, max: u32| match value {
            Some(n) if n == 0 || n > max => Err(format!("{field}: {n} is outside 1..={max}")),
            value => Ok(value),
        };
        let sample_rate = bounded(req.sample_rate, "sample_rate", MAX_SAMPLE_RATE)?;
        let buffer_size = bounded(req.buffer_frames, "buffer_frames", MAX_BUFFER_FRAMES)?;
        Ok(Self {
            api: registry.validate_backend_id(req.backend_id.as_deref())?,
            output_device: req.output_device,
            input_device: req.input_device,
            sample_rate,
            reset_sample_rate: req.reset_sample_rate && sample_rate.is_none(),
            buffer_size,
            reset_buffer_size: req.reset_buffer_frames && buffer_size.is_none(),
            layout: req.bus_layout,
            output_route: req.output_route,
            input_route: req.input_route,
            output_enabled: req.output_enabled,
            input_enabled: req.input_enabled,
        })
    }
}

/// One complete stream configuration: what the audio worker opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AudioRequest {
    api: Option<String>,
    output_device: Option<String>,
    input_device: Option<String>,
    sample_rate: Option<u32>,
    buffer_size: Option<u32>,
    layout: usize,
    input_enabled: bool,
}

impl AudioRequest {
    fn patched(&self, p: &AudioPatch) -> Self {
        let sample_rate = if p.sample_rate.is_some() {
            p.sample_rate
        } else if p.reset_sample_rate {
            None
        } else {
            self.sample_rate
        };
        let buffer_size = if p.buffer_size.is_some() {
            p.buffer_size
        } else if p.reset_buffer_size {
            None
        } else {
            self.buffer_size
        };
        Self {
            api: p.api.clone(),
            output_device: p.output_device.clone(),
            input_device: p.input_device.clone(),
            sample_rate,
            buffer_size,
            layout: p.layout.unwrap_or(self.layout),
            input_enabled: p.input_enabled.unwrap_or(self.input_enabled),
        }
    }

    /// Cold-launch safe fallback: default Shared backend, default output,
    /// device default rate/buffer, and input strictly OFF (never arming the
    /// default microphone).
    fn cold_launch_fallback(layout: usize) -> Self {
        Self {
            api: None,
            output_device: None,
            input_device: None,
            sample_rate: None,
            buffer_size: None,
            layout,
            input_enabled: false,
        }
    }

    /// Whether `other` runs on the same output stream (so only the capture
    /// side needs reopening on non-duplex backends).
    fn same_output(&self, other: &Self) -> bool {
        (
            &self.api,
            &self.output_device,
            self.sample_rate,
            self.buffer_size,
            self.layout,
        ) == (
            &other.api,
            &other.output_device,
            other.sample_rate,
            other.buffer_size,
            other.layout,
        )
    }

    fn to_requested_state(&self, output_enabled: bool) -> AudioRequestedState {
        let mut req = AudioRequestedState::default();
        req.backend_id.clone_from(&self.api);
        req.output_device.clone_from(&self.output_device);
        req.input_device.clone_from(&self.input_device);
        req.requested_sample_rate = self.sample_rate;
        req.requested_buffer_frames = self.buffer_size;
        req.bus_layout = self.layout;
        req.input_enabled = self.input_enabled;
        req.output_enabled = output_enabled;
        req
    }

    fn to_backend_stream_request<P: PluginExport>(&self, is_effect: bool) -> BackendStreamRequest {
        let (num_in, num_out, _) = layout_at_index::<P>(self.layout);
        BackendStreamRequest {
            output_device: self.output_device.clone(),
            input_device: self.input_device.clone(),
            sample_rate: self.sample_rate,
            buffer_frames: self.buffer_size,
            desired_output_channels: u16::try_from(num_out).ok().filter(|&c| c > 0),
            desired_input_channels: (is_effect && self.input_enabled)
                .then(|| u16::try_from(num_in).ok().filter(|&c| c > 0))
                .flatten(),
            input_enabled: is_effect && self.input_enabled,
        }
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

    fn merged(self, newer: Self) -> Self {
        Self {
            output_route: newer.output_route.or(self.output_route),
            input_route: newer.input_route.or(self.input_route),
            output_enabled: newer.output_enabled.or(self.output_enabled),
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
    /// [`reopen_audio`] / [`request_audio_switch`]: apply these arguments and
    /// reopen even if unchanged.
    Reconfigure {
        generation: u64,
        patch: AudioPatch,
    },
    OutputDevice {
        generation: u64,
        name: Option<String>,
    },
    InputDevice {
        generation: u64,
        name: Option<String>,
    },
    InputEnabled {
        generation: u64,
        enabled: bool,
    },
    Layout {
        generation: u64,
        index: usize,
    },
    /// Tear down both streams and exit the worker thread cleanly.
    Shutdown,
}

/// `Send + Sync` handle to the audio worker; clones share it.
#[derive(Clone)]
struct Engine {
    tx: mpsc::Sender<EngineCmd>,
    /// Serializes `coordinator.begin_switch()` + `tx.send(...)` so channel
    /// arrival order strictly matches monotonic generation order across
    /// concurrent submitters.
    submit_lock: Arc<Mutex<()>>,
    /// The plugin's bus-layout check, so non-generic callers validate a
    /// layout index before submitting.
    check_layout: fn(usize) -> Result<(), String>,
    /// The committed audio backend ID, for device listings.
    api: Arc<Mutex<Option<String>>>,
    /// Shared monotonic switch-generation coordinator and runtime-state store.
    coordinator: Arc<SwitchCoordinator>,
}

impl Engine {
    fn send(&self, cmd: EngineCmd) -> Result<(), String> {
        self.tx.send(cmd).map_err(|_| WORKER_GONE.to_string())
    }

    /// Atomically reserve the next monotonic generation ID and enqueue the
    /// corresponding worker command so concurrent submitters can never enqueue
    /// generations out of order.
    fn submit(&self, build: impl FnOnce(u64) -> EngineCmd) -> Result<u64, String> {
        let _guard = lock(&self.submit_lock);
        let generation = self.coordinator.begin_switch();
        self.tx
            .send(build(generation))
            .map_err(|_| WORKER_GONE.to_string())?;
        Ok(generation)
    }

    fn submit_reconfigure(&self, patch: AudioPatch) -> Result<u64, String> {
        if let Some(layout) = patch.layout {
            (self.check_layout)(layout)?;
        }
        self.submit(|generation| EngineCmd::Reconfigure { generation, patch })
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
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let mut slot = lock(&SESSION);
        if slot.is_some() {
            return Err("standalone audio is already running in this process".into());
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        *slot = Some(Session { id, engine: None });
        GLOBAL_MEASURED_PERIOD.clear();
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
            GLOBAL_MEASURED_PERIOD.clear();
        }
    }
}

fn session_engine() -> Option<Engine> {
    lock(&SESSION).as_ref().and_then(|s| s.engine.clone())
}

/// Read the latest lock-free, generation-tagged audio callback period for the
/// active standalone audio session.
///
/// Returns `None` when no standalone audio session is active or no audio
/// callback has run yet for the current stream generation. Never acquires a
/// mutex or allocates, making it safe to call from UI paint threads and
/// real-time telemetry paths.
#[must_use]
pub fn audio_measured_period() -> Option<MeasuredCallbackPeriod> {
    GLOBAL_MEASURED_PERIOD.load()
}

/// Snapshot the running standalone audio engine's requested vs effective
/// runtime state, including live measured callback period, `switch_generation`,
/// and `last_switch_error`. Returns `None` when no standalone audio session is
/// active.
#[must_use]
pub fn audio_runtime_state() -> Option<AudioRuntimeState> {
    session_engine().map(|engine| engine.coordinator.snapshot())
}

/// Validate and submit a typed [`AudioSwitchRequest`] to the running
/// standalone audio worker.
///
/// Assigns a strictly monotonic `switch_generation` ID so stale completions
/// cannot overwrite newer switches. On failure the worker rolls back to the
/// last-good stream and surfaces the exact error in
/// [`AudioRuntimeState::last_switch_error`].
///
/// # Errors
///
/// Returns an error if the request names an unknown backend ID, gives an
/// out-of-range sample rate, buffer size, or bus layout, or no standalone
/// audio session is running.
pub fn request_audio_switch(request: AudioSwitchRequest) -> Result<u64, String> {
    let patch = AudioPatch::from_switch_request(request, &BackendRegistry::global())?;
    let engine = session_engine().ok_or("no standalone audio is running")?;
    engine.submit_reconfigure(patch)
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
/// outcome arrives through [`on_audio_opened`] and [`on_audio_state_changed`].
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
    engine.submit_reconfigure(patch).map(|_| ())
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
        self.engine
            .submit(|generation| EngineCmd::InputEnabled {
                generation,
                enabled: on,
            })
            .map(|_| ())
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
        self.engine
            .submit(|generation| EngineCmd::InputDevice { generation, name })
            .map(|_| ())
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
        self.engine.coordinator.set_output_enabled(on);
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
        self.engine
            .submit(|generation| EngineCmd::OutputDevice { generation, name })
            .map(|_| ())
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
        self.engine
            .submit(|generation| EngineCmd::Layout { generation, index })
            .map(|_| ())
    }

    /// Snapshot the current requested vs effective standalone audio state.
    #[must_use]
    pub fn runtime_state(&self) -> AudioRuntimeState {
        self.engine.coordinator.snapshot()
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
/// `--list-devices`, which honors `--audio-api` (including registered external
/// backends).
///
/// # Errors
///
/// Returns an error when `api` names no compiled-in or registered audio API or
/// it can't be enumerated.
pub fn list_devices(api: Option<&str>) -> Result<(), String> {
    let registry = BackendRegistry::global();
    let provider = registry.resolve(api)?;
    let desc = provider.descriptor();
    if let AudioBackendAvailability::Unavailable { reason } = &desc.availability {
        return Err(reason.clone());
    }
    let devices = provider.enumerate_devices()?;
    println!("Audio devices ({})", desc.display_name);
    for (label, output) in [("Output:", true), ("Input:", false)] {
        println!("{label}");
        for dev in &devices {
            let matches_dir = if output {
                dev.directions.has_output()
            } else {
                dev.directions.has_input()
            };
            if !matches_dir {
                continue;
            }
            let is_default = if output {
                dev.is_default_output
            } else {
                dev.is_default_input
            };
            let marker = if is_default { " (default)" } else { "" };
            println!("  {}{marker}", dev.name);
        }
    }
    Ok(())
}

/// Snapshot of the running session's output devices
/// (`(default_name, all_names)`).
#[must_use]
pub fn list_output_devices() -> (Option<String>, Vec<String>) {
    enumerate_session_device_names(true)
}

/// Snapshot of the running session's input devices
/// (`(default_name, all_names)`).
#[must_use]
pub fn list_input_devices() -> (Option<String>, Vec<String>) {
    enumerate_session_device_names(false)
}

fn enumerate_session_device_names(output: bool) -> (Option<String>, Vec<String>) {
    let backend_id = session_engine().and_then(|engine| lock(&engine.api).clone());
    let catalog = inspect_audio_catalog(backend_id.as_deref());
    let mut default = None;
    let mut names = Vec::new();
    for dev in &catalog.devices {
        let matches_dir = if output {
            dev.directions.has_output()
        } else {
            dev.directions.has_input()
        };
        if !matches_dir {
            continue;
        }
        let is_default = if output {
            dev.is_default_output
        } else {
            dev.is_default_input
        };
        if is_default && default.is_none() {
            default = Some(dev.name.clone());
        }
        names.push(dev.name.clone());
    }
    (default, names)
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
    match start_session_with_registry::<P>(opts, diag, BackendRegistry::global(), true) {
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
fn start_session_with_registry<P: PluginExport>(
    opts: &Options,
    diag: Option<&moose_core::diagnostics::SessionHandle>,
    registry: BackendRegistry,
    register_global_session: bool,
) -> Result<(AudioHandles<P>, AudioOpened), String> {
    // Reserve first, so a concurrent second runner fails before it
    // touches devices or the registration of the running one.
    let live = if register_global_session {
        LiveAudio::reserve()?
    } else {
        LiveAudio { id: 0 }
    };
    let patch = AudioPatch::from_options_in(opts, &registry)?;
    let original_request = AudioRequest::default().patched(&patch);
    check_layout::<P>(original_request.layout)?;

    let (num_in, _, num_main_in) = layout_at_index::<P>(original_request.layout);
    // Keep the public field name for compatibility; this means audio-input capable.
    let is_effect = num_in > 0;
    let fallback_request = AudioRequest::cold_launch_fallback(original_request.layout);

    // Passively resolve initial geometry so the plugin is prepared (and its
    // `--state` / `--preset` restored) before audio runs. If the requested
    // backend/device/rate fails on cold launch, fall back cleanly to default
    // Shared output-only with input strictly OFF (never arming the default mic)
    // and preserve the original error for `last_switch_error`.
    let probe_request = |req: &AudioRequest| -> Result<NegotiatedStreamConfig, String> {
        let provider = registry.resolve(req.api.as_deref())?;
        let desc = provider.descriptor();
        if let AudioBackendAvailability::Unavailable { reason } = &desc.availability {
            return Err(reason.clone());
        }
        provider.probe_output_config(&req.to_backend_stream_request::<P>(is_effect))
    };

    let (initial_request, launch_cfg, cold_launch_error) = match probe_request(&original_request) {
        Ok(cfg) => (original_request.clone(), cfg, None),
        Err(launch_err) if original_request != fallback_request => {
            match probe_request(&fallback_request) {
                Ok(fb_cfg) => (fallback_request.clone(), fb_cfg, Some(launch_err)),
                Err(fb_err) => {
                    return Err(format!(
                        "{launch_err}; fallback to default output-only stream also failed: {fb_err}"
                    ));
                }
            }
        }
        Err(launch_err) => return Err(launch_err),
    };

    let sample_rate = f64::from(launch_cfg.effective_sample_rate);
    #[cfg(feature = "playback")]
    let channels = usize::from(launch_cfg.output_channels);

    // Capacity 256: covers a generous MIDI burst within a single
    // audio callback period. ArrayQueue is lock-free MPMC - the MIDI
    // input thread pushes, the audio thread drains, neither blocks.
    // On overflow the producer drops the oldest event (see midi.rs).
    let pending: Arc<ArrayQueue<MidiEvent>> = Arc::new(ArrayQueue::new(256));
    // Dedicated QWERTY-to-MIDI queue isolated from hardware `force_push` so
    // hardware MIDI floods can never evict typing-keyboard Note-Offs.
    let qwerty_pending: Arc<ArrayQueue<MidiEvent>> = Arc::new(ArrayQueue::new(256));
    let max_frames = launch_cfg.frame_bound;
    let frame_bound = launch_cfg.frame_bound_provenance;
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
        sample_rate: launch_cfg.effective_sample_rate,
        max_frames,
        layout: initial_request.layout,
    };

    let catalog_for_input = registry.inspect_catalog(initial_request.api.as_deref());
    let initial_input_name = is_effect
        .then(|| {
            if let Some(sel) = initial_request.input_device.as_deref() {
                catalog_for_input
                    .find_device(sel)
                    .filter(|d| d.directions.has_input())
                    .map(|d| d.name.clone())
            } else {
                catalog_for_input
                    .input_devices()
                    .find(|d| d.is_default_input)
                    .or_else(|| catalog_for_input.input_devices().next())
                    .map(|d| d.name.clone())
            }
        })
        .flatten();
    let has_input_device = initial_input_name.is_some();
    if is_effect && !has_input_device {
        moose_core::log_line!("Note: no input device found - input-enable will fail.");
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
            moose_core::log_line!("--input-file ignored: plugin has no main input bus");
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
                moose_core::log_line!(
                    "--sidechain-file ignored: plugin has no sidechain input bus"
                );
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
            .then_some(launch_cfg.effective_sample_rate),
        channels: capture.is_some().then_some(launch_cfg.output_channels),
    };
    #[cfg(not(feature = "playback"))]
    let fixed = FixedFormat::default();

    // Bound the ring at ~100 ms of capture frames. The producer drops the
    // oldest frame on overflow, so a slow render (or a paused output)
    // sheds the stalest audio instead of growing.
    let ring_frames = (sample_count_usize(sample_rate) / 10).max(1);
    let panic_latch = Arc::new(PanicLatch::new());
    let coordinator = Arc::new(SwitchCoordinator::new_with_global_mirror(
        register_global_session,
    ));
    let launch_generation = coordinator.begin_switch();
    let res = OutputResources {
        plugin: Arc::clone(&plugin),
        panic_latch: Arc::clone(&panic_latch),
        pending: Arc::clone(&pending),
        qwerty_pending: Arc::clone(&qwerty_pending),
        input_ring: Arc::new(ArrayQueue::new(ring_frames)),
        input_enabled: Arc::new(AtomicBool::new(false)),
        output_enabled: Arc::new(AtomicBool::new(false)),
        transport: transport.clone(),
        input_name: Arc::new(Mutex::new(initial_input_name)),
        output_name: Arc::new(Mutex::new(None)),
        input_channel_route: Arc::new(AtomicUsize::new(0)),
        output_channel_route: Arc::new(AtomicUsize::new(0)),
        layout: Arc::new(AtomicUsize::new(initial_request.layout)),
        api: Arc::new(Mutex::new(initial_request.api.clone())),
        measured_period: coordinator.measured_period_publisher(),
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
        submit_lock: Arc::new(Mutex::new(())),
        check_layout: check_layout::<P>,
        api: Arc::clone(&res.api),
        coordinator: Arc::clone(&coordinator),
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

    let (reply_tx, reply_rx) = mpsc::sync_channel::<ColdLaunchOutcome>(1);
    let launch_extras = Extras::launch(&patch);
    let worker_coordinator = Arc::clone(&coordinator);
    let worker_handle = std::thread::Builder::new()
        .name("moose-standalone-audio".into())
        .spawn(move || {
            let mut worker = Worker::<P> {
                res,
                registry,
                coordinator: worker_coordinator,
                is_effect,
                fixed,
                request: initial_request.clone(),
                prepared,
                live: None,
                pending_target: None,
            };
            let first = worker.cold_launch(
                launch_generation,
                &original_request,
                &initial_request,
                launch_extras,
                cold_launch_error,
            );
            let opened = first.result.is_ok();
            let _ = reply_tx.send(first);
            if opened {
                worker.run(&rx);
            }
        })
        .map_err(|e| format!("could not spawn the audio worker: {e}"))?;

    // The worker reports the launch open synchronously, so a failure
    // reaches `start_audio`'s caller. Cold-launch state notifications are
    // delivered on this thread AFTER `live.register(engine)` so reentrant
    // observers can immediately read `audio_runtime_state()` and submit
    // `request_audio_switch()`.
    let (opened, initial_state_snap) = match reply_rx.recv() {
        Ok(ColdLaunchOutcome {
            result: Ok(opened),
            state_snapshot,
        }) => (opened, state_snapshot),
        Ok(ColdLaunchOutcome {
            result: Err(e),
            state_snapshot,
        }) => {
            let _ = worker_handle.join();
            if let Some(snap) = state_snapshot {
                notify_audio_state_changed(snap);
            }
            return Err(e);
        }
        Err(_) => {
            let _ = worker_handle.join();
            return Err("the audio worker exited before reporting".to_string());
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
    if register_global_session {
        live.register(engine);
    }
    if let Some(snap) = initial_state_snap {
        notify_audio_state_changed(snap);
    }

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
            sample_rate: f64::from(opened.effective_sample_rate),
            channels: usize::from(opened.output_channels),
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
    /// Per-instance audio-callback panic latch. Catches panics on the audio
    /// thread without printing/allocating or unwinding across C FFI,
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
    /// The committed audio backend ID.
    api: Arc<Mutex<Option<String>>>,
    /// Last callback's generation-tagged frame count, recorded lock-free on the
    /// audio thread.
    measured_period: MeasuredPeriodPublisher,
    /// Optional diagnostics session handle used to arm/disarm `AudioProcessEnter` strictly
    /// when the real audio callback runs/stops.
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
    provider: Arc<dyn StandaloneAudioBackendProvider>,
    backend: AudioBackendEntry,
    output: Box<dyn StandaloneAudioStream>,
    input: Option<Box<dyn StandaloneAudioStream>>,
    /// Monotonic switch generation tag read by this stream's RT callback when
    /// publishing measured callback frames.
    stream_generation: Arc<AtomicU64>,
    negotiated: NegotiatedStreamConfig,
    /// Mic-ring width of this output geometry; capture opens at it.
    ring_width: usize,
    opened: AudioOpened,
    status: AudioDeviceStatus,
}

struct Worker<P: PluginExport> {
    res: OutputResources<P>,
    registry: BackendRegistry,
    coordinator: Arc<SwitchCoordinator>,
    is_effect: bool,
    fixed: FixedFormat,
    /// The committed request.
    request: AudioRequest,
    prepared: Prepared,
    live: Option<Live>,
    /// Uncommitted partial target preserved across a stale mid-flight abort so
    /// sequential partial commands (e.g. `set_device("Interface")` followed
    /// immediately by `set_enabled(true)`) compose onto the intended target
    /// instead of dropping the earlier parameter change.
    pending_target: Option<(AudioRequest, Extras, bool)>,
}

/// The per-stream geometry the output callback runs at.
#[derive(Clone, Copy)]
struct StreamSpec {
    /// Device interleave stride (= `negotiated.output_channels`).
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

enum ReconfigureError {
    Stale,
    Failed(String),
}

enum ApplyOutcome {
    Finished(Result<AudioOpened, String>),
    Stale,
}

struct ColdLaunchOutcome {
    result: Result<AudioOpened, String>,
    state_snapshot: Option<AudioRuntimeState>,
}

enum InputNameUpdate {
    Keep,
    Set(Option<String>),
}

impl<P: PluginExport> Worker<P> {
    /// Initial cold-launch open. If opening the requested stream fails, falls
    /// back to output-only default Shared output with input strictly OFF
    /// (never arming the default microphone) and records the exact failure
    /// reason in `AudioRuntimeState::last_switch_error`.
    ///
    /// Returns the committed snapshot without firing `on_audio_state_changed`
    /// directly; the launcher fires the callback after global session
    /// registration completes.
    fn cold_launch(
        &mut self,
        generation: u64,
        original_requested: &AudioRequest,
        initial_req: &AudioRequest,
        launch_extras: Extras,
        prior_probe_error: Option<String>,
    ) -> ColdLaunchOutcome {
        let output_enabled_req = launch_extras.output_enabled.unwrap_or(true);
        let requested_state = original_requested.to_requested_state(output_enabled_req);
        let fallback_req = AudioRequest::cold_launch_fallback(original_requested.layout);

        match self.reconfigure_unchecked(
            initial_req,
            launch_extras,
            true,
            generation,
            original_requested,
        ) {
            Ok((mut opened, status)) => {
                let fallback_active = prior_probe_error.is_some();
                opened.fallback_error.clone_from(&prior_probe_error);
                let (_, state_snapshot) =
                    self.coordinator.commit_completion_with_measured_transition(
                        generation,
                        requested_state,
                        Some(status),
                        prior_probe_error,
                        fallback_active,
                        MeasuredPeriodTransition::ClearTo(generation),
                        self.live.as_ref().map(|l| l.stream_generation.as_ref()),
                    );
                ColdLaunchOutcome {
                    result: Ok(opened),
                    state_snapshot,
                }
            }
            Err(open_err) if *initial_req != fallback_req => {
                // Cold-launch failure: fall back to default Shared output-only
                // with input strictly OFF (NEVER silently substituting the
                // default microphone).
                let effective_err = prior_probe_error.unwrap_or(open_err);
                match self.reconfigure_unchecked(
                    &fallback_req,
                    launch_extras,
                    true,
                    generation,
                    original_requested,
                ) {
                    Ok((mut opened, status)) => {
                        opened.fallback_error = Some(effective_err.clone());
                        let (_, state_snapshot) =
                            self.coordinator.commit_completion_with_measured_transition(
                                generation,
                                requested_state,
                                Some(status),
                                Some(effective_err),
                                true,
                                MeasuredPeriodTransition::ClearTo(generation),
                                self.live.as_ref().map(|l| l.stream_generation.as_ref()),
                            );
                        ColdLaunchOutcome {
                            result: Ok(opened),
                            state_snapshot,
                        }
                    }
                    Err(fb_err) => {
                        let combined = format!(
                            "{effective_err}; fallback to default output-only stream also failed: {fb_err}"
                        );
                        let (_, state_snapshot) =
                            self.coordinator.commit_completion_with_measured_transition(
                                generation,
                                requested_state,
                                None,
                                Some(combined.clone()),
                                false,
                                MeasuredPeriodTransition::ClearTo(generation),
                                None,
                            );
                        ColdLaunchOutcome {
                            result: Err(combined),
                            state_snapshot,
                        }
                    }
                }
            }
            Err(open_err) => {
                let effective_err = prior_probe_error.unwrap_or(open_err);
                let (_, state_snapshot) =
                    self.coordinator.commit_completion_with_measured_transition(
                        generation,
                        requested_state,
                        None,
                        Some(effective_err.clone()),
                        false,
                        MeasuredPeriodTransition::ClearTo(generation),
                        None,
                    );
                ColdLaunchOutcome {
                    result: Err(effective_err),
                    state_snapshot,
                }
            }
        }
    }

    fn cmd_generation(cmd: &EngineCmd) -> Option<u64> {
        match cmd {
            EngineCmd::Reconfigure { generation, .. }
            | EngineCmd::OutputDevice { generation, .. }
            | EngineCmd::InputDevice { generation, .. }
            | EngineCmd::InputEnabled { generation, .. }
            | EngineCmd::Layout { generation, .. } => Some(*generation),
            EngineCmd::Shutdown => None,
        }
    }

    fn apply_cmd(
        cmd: EngineCmd,
        next: &mut AudioRequest,
        extras: &mut Extras,
        force: &mut bool,
    ) -> Option<u64> {
        match cmd {
            EngineCmd::Reconfigure { generation, patch } => {
                *next = next.patched(&patch);
                *extras = extras.merged(Extras::from_patch(&patch));
                *force = true;
                Some(generation)
            }
            EngineCmd::OutputDevice { generation, name } => {
                next.output_device = name;
                Some(generation)
            }
            EngineCmd::InputDevice { generation, name } => {
                next.input_device = name;
                Some(generation)
            }
            EngineCmd::InputEnabled {
                generation,
                enabled,
            } => {
                next.input_enabled = enabled;
                Some(generation)
            }
            EngineCmd::Layout { generation, index } => {
                next.layout = index;
                Some(generation)
            }
            EngineCmd::Shutdown => None,
        }
    }

    fn run(mut self, rx: &mpsc::Receiver<EngineCmd>) {
        while let Ok(first_cmd) = rx.recv() {
            let (mut next, mut extras, mut force) = self
                .pending_target
                .take()
                .unwrap_or_else(|| (self.request.clone(), Extras::default(), false));
            let Some(first_gen) = Self::cmd_generation(&first_cmd) else {
                break;
            };

            // Drain any additional commands already queued in `rx`, sort by
            // monotonic generation so even out-of-order enqueues compose in
            // true causal order, and track the highest generation so an older
            // generation can never clobber a newer one.
            let mut batch: Vec<(u64, EngineCmd)> = vec![(first_gen, first_cmd)];
            let mut shutdown_requested = false;
            while let Ok(queued) = rx.try_recv() {
                if let Some(cmd_gen) = Self::cmd_generation(&queued) {
                    batch.push((cmd_gen, queued));
                } else {
                    shutdown_requested = true;
                    break;
                }
            }
            batch.sort_by_key(|(g, _)| *g);

            let superseded_count = batch.len().saturating_sub(1);
            let mut generation = 0u64;
            for (cmd_gen, cmd) in batch {
                let _ = Self::apply_cmd(cmd, &mut next, &mut extras, &mut force);
                generation = generation.max(cmd_gen);
            }
            for _ in 0..superseded_count {
                notify_audio_opened(Err("superseded by newer audio switch".to_string()));
            }
            if shutdown_requested {
                notify_audio_opened(Err("superseded by audio shutdown".to_string()));
                break;
            }

            match self.apply(generation, &next, extras, force) {
                ApplyOutcome::Finished(result) => {
                    notify_audio_opened(result);
                }
                ApplyOutcome::Stale => {
                    self.pending_target = Some((next, extras, force));
                    notify_audio_opened(Err("superseded by newer audio switch".to_string()));
                }
            }
        }
        // Drop live streams explicitly before the worker exits so audio
        // callbacks stop before `AudioHandles::drop` releases `SESSION`.
        self.res.input_enabled.store(false, Ordering::Release);
        self.live = None;
        self.res.audio_started.store(false, Ordering::Release);
        if let Some(diag) = &self.res.diag {
            diag.disarm_audio_process();
        }
        self.res.panic_latch.report();
    }

    /// Returns `true` when `self.live` matches `self.request` (both output
    /// stream, plugin DSP preparation geometry, and expected capture stream are
    /// active and consistent).
    fn is_live_intact(&self) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        if live.opened.effective_sample_rate != self.prepared.sample_rate
            || live.opened.bus_layout != self.prepared.layout
        {
            return false;
        }
        if self.is_effect && self.request.input_enabled {
            if live.backend.coupled_duplex {
                live.negotiated.input_channels.is_some()
                    && self.res.input_enabled.load(Ordering::Acquire)
            } else {
                live.input.is_some() && self.res.input_enabled.load(Ordering::Acquire)
            }
        } else {
            true
        }
    }

    /// Restore `prev` (the last-good committed request) into `self.live` if a
    /// stale abort had to close the active output or capture stream before
    /// attempting the replacement, keeping `self.live` consistent with
    /// `SwitchCoordinator`'s committed effective stream.
    fn restore_last_good_streams(&mut self, prev: &AudioRequest, generation: u64) {
        if self.is_live_intact() {
            return;
        }
        if self
            .reconfigure_unchecked(
                prev,
                Extras::default(),
                self.live.is_none(),
                generation,
                prev,
            )
            .is_ok()
        {
            return;
        }
        if prev.input_enabled {
            let output_only = AudioRequest {
                input_enabled: false,
                input_device: None,
                ..prev.clone()
            };
            let _ = self.reconfigure_unchecked(
                &output_only,
                Extras::default(),
                self.live.is_none(),
                generation,
                &output_only,
            );
        }
    }

    /// Commit `next` completely under `generation`, or roll back cleanly to
    /// the last-good effective configuration while surfacing the exact failure
    /// reason in `last_switch_error`.
    fn apply(
        &mut self,
        generation: u64,
        next: &AudioRequest,
        extras: Extras,
        force: bool,
    ) -> ApplyOutcome {
        let prev = self.request.clone();
        let before = Extras::snapshot(&self.res);
        let requested_output_enabled = extras
            .output_enabled
            .unwrap_or_else(|| self.res.output_enabled.load(Ordering::Relaxed));
        let requested_state = next.to_requested_state(requested_output_enabled);
        if let Err(e) = check_layout::<P>(next.layout) {
            self.restore_last_good_streams(&prev, generation);
            let current_status = self.live.as_ref().map(|l| l.status.clone());
            let prev_gen = self
                .live
                .as_ref()
                .map_or(0, |l| l.stream_generation.load(Ordering::Acquire));
            let transition = if prev_gen > 0 {
                MeasuredPeriodTransition::Retag {
                    expected_old_gen: prev_gen,
                    new_gen: generation,
                }
            } else {
                MeasuredPeriodTransition::ClearTo(generation)
            };
            let (outcome, maybe_snap) =
                self.coordinator.commit_completion_with_measured_transition(
                    generation,
                    requested_state,
                    current_status,
                    Some(e.clone()),
                    false,
                    transition,
                    self.live.as_ref().map(|l| l.stream_generation.as_ref()),
                );
            if let SwitchCompletionOutcome::RejectedStale { .. } = outcome {
                return ApplyOutcome::Stale;
            }
            if let Some(snap) = maybe_snap {
                notify_audio_state_changed(snap);
            }
            return ApplyOutcome::Finished(Err(e));
        }
        let reopen_output = force
            || !prev.same_output(next)
            || self.live.is_none()
            || self.live.as_ref().is_some_and(|l| l.backend.coupled_duplex);

        let e = match self.reconfigure_and_commit(
            next,
            extras,
            reopen_output,
            generation,
            requested_state.clone(),
        ) {
            Ok((opened, maybe_snap)) => {
                if let Some(snap) = maybe_snap {
                    notify_audio_state_changed(snap);
                }
                return ApplyOutcome::Finished(Ok(opened));
            }
            Err(ReconfigureError::Stale) => {
                // Superseded before commit: `self.request` was never mutated;
                // restore metadata and last-good streams if hardware required
                // closing the previous stream before staging.
                before.store(&self.res);
                self.restore_last_good_streams(&prev, generation);
                return ApplyOutcome::Stale;
            }
            Err(ReconfigureError::Failed(e)) => e,
        };

        // If a newer generation superseded this request while the failing open
        // was in flight, preserve `pending_target` and emit an explicit
        // supersession error rather than masking it as a rollback failure.
        if self.coordinator.is_stale(generation) {
            before.store(&self.res);
            self.restore_last_good_streams(&prev, generation);
            return ApplyOutcome::Stale;
        }

        // Failure path: snapshot/restore previous extras and roll back to the
        // last-good stream, keeping `effective` honest and surfacing `e` in
        // `last_switch_error`.
        before.store(&self.res);
        let (restore_msg, restored_status) = if self.is_live_intact() {
            (
                format!("{e} (the previous configuration was restored)"),
                self.live.as_ref().map(|l| l.status.clone()),
            )
        } else {
            match self.reconfigure_unchecked(
                &prev,
                Extras::default(),
                self.live.is_none(),
                generation,
                &prev,
            ) {
                Ok((_, status)) => (
                    format!("{e} (the previous configuration was restored)"),
                    Some(status),
                ),
                Err(e2) if prev.input_enabled => {
                    // Keep the output playing even if the old input is gone —
                    // strictly with input OFF (never arming the default mic).
                    let output_only = AudioRequest {
                        input_enabled: false,
                        input_device: None,
                        ..prev
                    };
                    match self.reconfigure_unchecked(
                        &output_only,
                        Extras::default(),
                        self.live.is_none(),
                        generation,
                        &output_only,
                    ) {
                        Ok((_, status)) => (
                            format!("{e} (the previous output was restored without input: {e2})"),
                            Some(status),
                        ),
                        Err(_) => (
                            format!("{e}; restoring the previous configuration failed too: {e2}"),
                            None,
                        ),
                    }
                }
                Err(e2) => (
                    format!("{e}; restoring the previous configuration failed too: {e2}"),
                    None,
                ),
            }
        };
        let prev_gen = self
            .live
            .as_ref()
            .map_or(0, |l| l.stream_generation.load(Ordering::Acquire));
        let transition = if prev_gen > 0 {
            MeasuredPeriodTransition::Retag {
                expected_old_gen: prev_gen,
                new_gen: generation,
            }
        } else {
            MeasuredPeriodTransition::ClearTo(generation)
        };
        let (outcome, maybe_snap) = self.coordinator.commit_completion_with_measured_transition(
            generation,
            requested_state,
            restored_status,
            Some(e),
            false,
            transition,
            self.live.as_ref().map(|l| l.stream_generation.as_ref()),
        );
        if let SwitchCompletionOutcome::RejectedStale { .. } = outcome {
            return ApplyOutcome::Stale;
        }
        if let Some(snap) = maybe_snap {
            notify_audio_state_changed(snap);
        }
        ApplyOutcome::Finished(Err(restore_msg))
    }

    fn open_independent_input(
        &self,
        staged_live: &Live,
        req: &AudioRequest,
        generation: u64,
    ) -> Result<Option<OpenedInputStream>, ReconfigureError> {
        if !(self.is_effect && req.input_enabled && !staged_live.backend.coupled_duplex) {
            return Ok(None);
        }
        let ring_width = staged_live.ring_width;
        let ring = Arc::clone(&self.res.input_ring);
        let input_cb = build_input_callback(ring_width, ring);
        let opened_in = staged_live
            .provider
            .open_input_stream(
                req.input_device.as_deref(),
                ring_width,
                staged_live.opened.effective_sample_rate,
                input_cb,
            )
            .map_err(|e| ReconfigureError::Failed(format!("input: {e}")))?;
        if self.coordinator.is_stale(generation) {
            return Err(ReconfigureError::Stale);
        }
        Ok(Some(opened_in))
    }

    fn close_live_for_reopen(&mut self, generation: u64) {
        self.res.input_enabled.store(false, Ordering::Release);
        if let Some(live) = &mut self.live {
            live.input = None;
        }
        self.live = None;
        self.coordinator
            .advance_measured_generation_clear(generation);
        self.res.audio_started.store(false, Ordering::Release);
        if let Some(diag) = &self.res.diag {
            diag.disarm_audio_process();
        }
        while self.res.input_ring.pop().is_some() {}
    }

    /// Prepare/open the candidate output stream (or borrow the kept stream)
    /// while preserving `self.live` whenever the replacement targets a
    /// different non-duplex device at the same format.
    fn stage_output_stream(
        &mut self,
        req: &AudioRequest,
        reopen_output: bool,
        generation: u64,
    ) -> Result<(Live, bool), ReconfigureError> {
        let must_close_before_open = reopen_output
            && (self.live.is_none()
                || self.live.as_ref().is_some_and(|l| l.backend.coupled_duplex)
                || (req.api == self.request.api
                    && req.output_device == self.request.output_device)
                || req.sample_rate != self.request.sample_rate
                || req.layout != self.request.layout);

        if must_close_before_open {
            self.close_live_for_reopen(generation);
        } else if !reopen_output {
            // Output stays running. Close existing capture before open ONLY if
            // reopening the same capture device (exclusive conflict) or turning
            // capture off; switching to a different capture device keeps the
            // old capture running across `open_input_stream`.
            let close_old_input_early = !req.input_enabled
                || (req.input_device == self.request.input_device
                    && self.live.as_ref().is_some_and(|l| l.input.is_some()));
            if close_old_input_early {
                self.res.input_enabled.store(false, Ordering::Release);
                if let Some(live) = &mut self.live {
                    live.input = None;
                }
                while self.res.input_ring.pop().is_some() {}
            }
        }

        if reopen_output {
            let opened_out = match self.open_output(req, generation, req) {
                Ok(live) => live,
                Err(_) if self.coordinator.is_stale(generation) => {
                    return Err(ReconfigureError::Stale);
                }
                Err(first_err) if self.live.is_some() => {
                    // Backend may refuse a second concurrent output stream:
                    // close the previous stream and retry once.
                    self.close_live_for_reopen(generation);
                    if self.coordinator.is_stale(generation) {
                        return Err(ReconfigureError::Stale);
                    }
                    self.open_output(req, generation, req)
                        .map_err(|_| ReconfigureError::Failed(first_err))?
                }
                Err(err) => return Err(ReconfigureError::Failed(err)),
            };
            Ok((opened_out, true))
        } else {
            let Some(kept) = self.live.take() else {
                return Err(ReconfigureError::Failed(
                    "no active output stream to keep".to_string(),
                ));
            };
            Ok((kept, false))
        }
    }

    /// Stage replacement streams in local temporaries and atomically validate
    /// `generation == latest_generation` inside [`SwitchCoordinator::commit_completion`]
    /// BEFORE promoting `self.live` or `self.request`.
    ///
    /// Preserves the running `self.live` (and its capture stream) intact while
    /// staging whenever the replacement targets a different non-duplex device
    /// at the same format; closes first only when reopening the same device,
    /// changing plugin format, or running on a coupled duplex backend.
    fn reconfigure_and_commit(
        &mut self,
        req: &AudioRequest,
        extras: Extras,
        reopen_output: bool,
        generation: u64,
        requested_state: AudioRequestedState,
    ) -> Result<(AudioOpened, Option<AudioRuntimeState>), ReconfigureError> {
        if self.coordinator.is_stale(generation) {
            return Err(ReconfigureError::Stale);
        }
        let prev_transport_rate = f64::from(self.prepared.sample_rate);
        let (mut staged_live, reopened) =
            self.stage_output_stream(req, reopen_output, generation)?;

        if self.coordinator.is_stale(generation) {
            if !reopened {
                self.live = Some(staged_live);
            }
            return Err(ReconfigureError::Stale);
        }

        let mut staged_input = match self.open_independent_input(&staged_live, req, generation) {
            Ok(input) => input,
            Err(err) => {
                if !reopened {
                    self.live = Some(staged_live);
                }
                return Err(err);
            }
        };
        if let Some(opened_in) = &mut staged_input {
            // Stop any still-running previous capture stream right before
            // starting the replacement so two capture callbacks never
            // interleave in `input_ring`, while leaving the old capture
            // untouched if staleness arrived during `open_input_stream`.
            self.res.input_enabled.store(false, Ordering::Release);
            if reopened {
                if let Some(old_live) = &mut self.live {
                    old_live.input = None;
                }
            } else {
                staged_live.input = None;
            }
            while self.res.input_ring.pop().is_some() {}
            if let Err(e) = opened_in.stream.start() {
                drop(staged_input);
                if !reopened {
                    self.live = Some(staged_live);
                }
                return Err(ReconfigureError::Failed(format!(
                    "input: could not start the capture stream: {e}"
                )));
            }
        }

        if self.coordinator.is_stale(generation) {
            drop(staged_input);
            if !reopened {
                self.live = Some(staged_live);
            }
            return Err(ReconfigureError::Stale);
        }

        self.start_and_commit_staged_streams(
            staged_live,
            staged_input,
            reopened,
            req,
            extras,
            generation,
            requested_state,
            prev_transport_rate,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal commit boundary taking pre-staged stream state"
    )]
    fn start_and_commit_staged_streams(
        &mut self,
        mut staged_live: Live,
        staged_input: Option<OpenedInputStream>,
        reopened: bool,
        req: &AudioRequest,
        extras: Extras,
        generation: u64,
        requested_state: AudioRequestedState,
        prev_transport_rate: f64,
    ) -> Result<(AudioOpened, Option<AudioRuntimeState>), ReconfigureError> {
        let prev_extras = Extras::snapshot(&self.res);
        let prev_layout = self.res.layout.load(Ordering::Relaxed);
        let prev_api = lock(&self.res.api).clone();
        let prev_output_name = lock(&self.res.output_name).clone();
        let prev_input_name = lock(&self.res.input_name).clone();
        let prev_input_enabled = self.res.input_enabled.load(Ordering::Acquire);

        let duplex_input_active = self.is_effect
            && req.input_enabled
            && staged_live.backend.coupled_duplex
            && staged_live.negotiated.input_channels.is_some();

        if reopened {
            extras.store(&self.res);
            self.res.layout.store(req.layout, Ordering::Relaxed);
            self.res
                .transport
                .set_sample_rate(f64::from(staged_live.opened.effective_sample_rate));
            *lock(&self.res.api) = Some(staged_live.backend.id.clone());
            if duplex_input_active {
                self.res.input_enabled.store(true, Ordering::Release);
            }
            if let Err(e) = staged_live.output.start() {
                self.res
                    .input_enabled
                    .store(prev_input_enabled, Ordering::Release);
                prev_extras.store(&self.res);
                self.res.layout.store(prev_layout, Ordering::Relaxed);
                self.res.transport.set_sample_rate(prev_transport_rate);
                *lock(&self.res.api) = prev_api;
                *lock(&self.res.output_name) = prev_output_name;
                *lock(&self.res.input_name) = prev_input_name;
                drop(staged_input);
                return Err(ReconfigureError::Failed(format!(
                    "could not start the output stream: {e}"
                )));
            }
        }

        let (opened, status, next_input_name) = build_staged_report(
            &staged_live,
            staged_input.as_ref(),
            duplex_input_active,
            req,
            generation,
            extras
                .output_enabled
                .unwrap_or_else(|| self.res.output_enabled.load(Ordering::Relaxed)),
        );

        let transition = if reopened {
            MeasuredPeriodTransition::ClearTo(generation)
        } else {
            let prev_gen = staged_live.stream_generation.load(Ordering::Acquire);
            if prev_gen > 0 {
                MeasuredPeriodTransition::Retag {
                    expected_old_gen: prev_gen,
                    new_gen: generation,
                }
            } else {
                MeasuredPeriodTransition::ClearTo(generation)
            }
        };

        let (outcome, maybe_snap) = self.coordinator.commit_completion_with_measured_transition(
            generation,
            requested_state,
            Some(status.clone()),
            None,
            false,
            transition,
            Some(staged_live.stream_generation.as_ref()),
        );
        if let SwitchCompletionOutcome::RejectedStale { .. } = outcome {
            self.res
                .input_enabled
                .store(prev_input_enabled, Ordering::Release);
            if reopened {
                prev_extras.store(&self.res);
                self.res.layout.store(prev_layout, Ordering::Relaxed);
                self.res.transport.set_sample_rate(prev_transport_rate);
                *lock(&self.res.api) = prev_api;
                *lock(&self.res.output_name) = prev_output_name;
                *lock(&self.res.input_name) = prev_input_name;
            }
            drop(staged_input);
            if !reopened {
                self.live = Some(staged_live);
            }
            return Err(ReconfigureError::Stale);
        }

        // Committed: `measured_period` and `staged_live.stream_generation` were
        // updated atomically before `state` unlocked. Release any kept previous
        // output stream before promoting the newly committed stream.
        if reopened && self.live.is_some() {
            self.live = None;
            self.res.audio_started.store(false, Ordering::Release);
            if let Some(diag) = &self.res.diag {
                diag.disarm_audio_process();
            }
        }
        if !reopened {
            extras.store(&self.res);
            self.res.layout.store(req.layout, Ordering::Relaxed);
            self.res
                .transport
                .set_sample_rate(f64::from(staged_live.opened.effective_sample_rate));
            *lock(&self.res.api) = Some(staged_live.backend.id.clone());
        }
        lock(&self.res.output_name).clone_from(&opened.output_device);
        if let Some(OpenedInputStream { stream, .. }) = staged_input {
            staged_live.input = Some(stream);
            self.res.input_enabled.store(true, Ordering::Release);
        } else if duplex_input_active {
            self.res.input_enabled.store(true, Ordering::Release);
        } else {
            self.res.input_enabled.store(false, Ordering::Release);
        }
        if let InputNameUpdate::Set(name_update) = next_input_name {
            *lock(&self.res.input_name) = name_update;
        }
        staged_live.opened = opened.clone();
        staged_live.status = status;
        self.live = Some(staged_live);
        self.request = req.clone();
        vlog!(
            "Output: {} ({}) @ {} Hz, {} ch; input: {}",
            opened.output_device.as_deref().unwrap_or("(unnamed)"),
            opened.api,
            opened.effective_sample_rate,
            opened.output_channels,
            opened
                .input_channels
                .map_or_else(|| "off".to_string(), |ch| format!("{ch} ch")),
        );
        Ok((opened, maybe_snap))
    }

    /// Reconfigure without stale-generation short-circuiting (used for
    /// cold-launch and rollback paths).
    fn reconfigure_unchecked(
        &mut self,
        req: &AudioRequest,
        extras: Extras,
        reopen_output: bool,
        generation: u64,
        requested_origin: &AudioRequest,
    ) -> Result<(AudioOpened, AudioDeviceStatus), String> {
        self.res.input_enabled.store(false, Ordering::Release);
        if let Some(live) = &mut self.live {
            live.input = None;
        }
        if reopen_output {
            self.live = None;
            self.coordinator
                .advance_measured_generation_clear(generation);
            self.res.audio_started.store(false, Ordering::Release);
            if let Some(diag) = &self.res.diag {
                diag.disarm_audio_process();
            }
        }
        while self.res.input_ring.pop().is_some() {}
        let (mut live, reopened) = match self.live.take() {
            Some(live) => (live, false),
            None => (self.open_output(req, generation, requested_origin)?, true),
        };
        let result = self.open_input_and_commit(
            &mut live,
            req,
            extras,
            reopened,
            generation,
            requested_origin,
        );
        if result.is_ok() || !reopened {
            self.live = Some(live);
        }
        if result.is_ok() {
            self.request = req.clone();
        }
        result
    }

    fn open_output(
        &mut self,
        req: &AudioRequest,
        generation: u64,
        requested_origin: &AudioRequest,
    ) -> Result<Live, String> {
        let provider = self.registry.resolve(req.api.as_deref())?;
        let backend = provider.descriptor();
        if let AudioBackendAvailability::Unavailable { reason } = &backend.availability {
            return Err(reason.clone());
        }
        let stream_req = req.to_backend_stream_request::<P>(self.is_effect);
        let (num_in, num_out, num_main_in) = layout_at_index::<P>(req.layout);
        let fixed = self.fixed;
        let is_effect = self.is_effect;
        let layout = req.layout;

        // Start unarmed (`0`): a staged stream must never publish callback
        // measurements until `commit_completion` atomically commits it.
        let stream_generation = Arc::new(AtomicU64::new(0));
        let cb_generation = Arc::clone(&stream_generation);

        let output = provider.open_output_stream(
            &stream_req,
            Box::new(|negotiated: &NegotiatedStreamConfig| {
                let rate = negotiated.effective_sample_rate;
                if let Some(fixed_sr) = fixed.sample_rate
                    && fixed_sr != rate
                {
                    return Err(format!(
                        "sample rate {rate} Hz differs from the {fixed_sr} Hz the playback / \
                         capture files were opened at"
                    ));
                }
                if let Some(fixed_ch) = fixed.channels
                    && fixed_ch != negotiated.output_channels
                {
                    return Err(format!(
                        "{} output channels differ from the {fixed_ch} the --output-file capture \
                         was opened with",
                        negotiated.output_channels
                    ));
                }
                self.prepare(
                    rate,
                    negotiated.frame_bound,
                    negotiated.frame_bound_provenance,
                    layout,
                    generation,
                )?;
                let spec = StreamSpec {
                    channels: usize::from(negotiated.output_channels),
                    num_in,
                    num_out,
                    num_main_in,
                    layout,
                    sample_rate: f64::from(rate),
                    frame_bound: negotiated.frame_bound,
                    is_effect,
                };
                Ok(build_output_callback::<P>(
                    spec,
                    &self.res,
                    Arc::clone(&cb_generation),
                ))
            }),
        )?;

        let negotiated = output.negotiated();
        let ring_width = input_ring_width(usize::from(negotiated.output_channels), num_in);
        let effective_period = negotiated
            .effective_buffer_frames
            .filter(|&f| f > 0 && negotiated.effective_sample_rate > 0)
            .map(|f| period_ms(f, negotiated.effective_sample_rate));
        let opened = AudioOpened {
            api: provider.api_static_name(),
            backend_id: backend.id.clone(),
            output_device: negotiated.output_device.clone(),
            input_device: None,
            sample_rate: negotiated.effective_sample_rate,
            buffer_size: negotiated.effective_buffer_frames.or(req.buffer_size),
            requested_sample_rate: requested_origin.sample_rate,
            requested_buffer_frames: requested_origin.buffer_size,
            effective_sample_rate: negotiated.effective_sample_rate,
            effective_buffer_frames: negotiated.effective_buffer_frames,
            hardware_latency_frames: negotiated.hardware_latency_frames,
            output_channels: negotiated.output_channels,
            input_channels: None,
            bus_layout: req.layout,
            switch_generation: generation,
            fallback_error: None,
        };
        let status = AudioDeviceStatus {
            backend_id: backend.id.clone(),
            backend_display_name: backend.display_name.clone(),
            output_device: negotiated.output_device.clone(),
            input_device: None,
            coupled_duplex: backend.coupled_duplex,
            fixed_clock: backend.fixed_clock,
            effective_sample_rate: negotiated.effective_sample_rate,
            effective_buffer_frames: negotiated.effective_buffer_frames,
            measured_period_frames: None,
            measured_period_ms: effective_period,
            hardware_latency_frames: negotiated.hardware_latency_frames,
            output_channels: negotiated.output_channels,
            input_channels: None,
            bus_layout: req.layout,
            output_enabled: self.res.output_enabled.load(Ordering::Relaxed),
            input_enabled: false,
        };
        Ok(Live {
            provider,
            backend,
            output,
            input: None,
            stream_generation,
            negotiated,
            ring_width,
            opened,
            status,
        })
    }

    /// Renew the plugin's preparation when the device geometry needs it.
    ///
    /// Never invokes `Plugin::prepare` while an existing output stream callback
    /// is live (`self.live.is_some()`): stops and drops `self.live` first
    /// (outside the plugin mutex) so a running callback can never race with DSP
    /// re-preparation and any subsequent stale abort or failure always restores
    /// both the last-good stream and its matching plugin preparation.
    fn prepare(
        &mut self,
        sample_rate: u32,
        frame_bound: usize,
        provenance: moose_core::plugin::PreparationFrameBound,
        layout: usize,
        generation: u64,
    ) -> Result<(), String> {
        let prev = self.prepared;
        let bound_grew = frame_bound > prev.max_frames;
        // A layout or rate change re-prepares per-channel DSP state; every
        // format wrapper couples an arrangement change to a reset.
        let force = layout != prev.layout || sample_rate != prev.sample_rate;
        let requires_fallible = lock(&self.res.plugin).requires_fallible_preparation();
        // Workers renew on EACH actual device open when the plugin requires
        // fallible preparation, including equal-B changes in provenance.
        // Legacy plugins keep the old reset timing, so the launch
        // state/preset load is not erased by a gratuitous second reset.
        if renew_device_preparation(
            requires_fallible || self.res.panic_latch.is_failed(),
            bound_grew,
            force,
        ) {
            if self.live.is_some() {
                self.close_live_for_reopen(generation);
            }
            let mut p = lock(&self.res.plugin);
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
        generation: u64,
        requested_origin: &AudioRequest,
    ) -> Result<(AudioOpened, AudioDeviceStatus), String> {
        // Capture opens and starts BEFORE mutating shared output state: while
        // `input_enabled` is false the output callback ignores `input_ring`, so
        // a capture open/start failure leaves the running output untouched and
        // avoids dirtying `layout`/`api`/`transport`/`extras`.
        let independent_input =
            if self.is_effect && req.input_enabled && !live.backend.coupled_duplex {
                let ring_width = live.ring_width;
                let ring = Arc::clone(&self.res.input_ring);
                let input_cb = build_input_callback(ring_width, ring);
                let mut opened_in = live
                    .provider
                    .open_input_stream(
                        req.input_device.as_deref(),
                        ring_width,
                        live.opened.effective_sample_rate,
                        input_cb,
                    )
                    .map_err(|e| format!("input: {e}"))?;
                opened_in
                    .stream
                    .start()
                    .map_err(|e| format!("input: could not start the capture stream: {e}"))?;
                Some(opened_in)
            } else {
                None
            };

        // Snapshot shared state so a failed `live.output.start()` rolls back
        // completely without leaving stale uncommitted values behind.
        let prev_extras = Extras::snapshot(&self.res);
        let prev_layout = self.res.layout.load(Ordering::Relaxed);
        let prev_api = lock(&self.res.api).clone();
        let prev_output_name = lock(&self.res.output_name).clone();

        // Commit output metadata before starting a newly opened output stream
        // so its first callback sees the new routes, mute state, and rate.
        extras.store(&self.res);
        self.res.layout.store(req.layout, Ordering::Relaxed);
        self.res
            .transport
            .set_sample_rate(f64::from(live.opened.effective_sample_rate));
        *lock(&self.res.api) = Some(live.backend.id.clone());

        // For coupled duplex streams, arm `input_enabled` BEFORE `start()` only
        // when capture was explicitly requested and negotiated; keep strictly
        // false otherwise.
        let duplex_input_active = self.is_effect
            && req.input_enabled
            && live.backend.coupled_duplex
            && live.negotiated.input_channels.is_some();
        if duplex_input_active {
            self.res.input_enabled.store(true, Ordering::Release);
        }

        // Only call `start()` on a freshly constructed output stream; a kept
        // stream (`!reopened`) is already running.
        if reopened && let Err(e) = live.output.start() {
            self.res.input_enabled.store(false, Ordering::Release);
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
        opened.switch_generation = generation;
        opened.requested_sample_rate = requested_origin.sample_rate;
        opened.requested_buffer_frames = requested_origin.buffer_size;

        let mut status = live.status.clone();
        status.output_enabled = self.res.output_enabled.load(Ordering::Relaxed);

        if let Some(OpenedInputStream {
            stream,
            channels: width,
            device_name: name,
        }) = independent_input
        {
            live.input = Some(stream);
            self.res.input_enabled.store(true, Ordering::Release);
            opened.input_channels = Some(width);
            opened.input_device.clone_from(&name);
            status.input_channels = Some(width);
            status.input_device.clone_from(&name);
            status.input_enabled = true;
            *lock(&self.res.input_name) = name;
        } else if duplex_input_active {
            let duplex_name = live
                .negotiated
                .input_device
                .clone()
                .or_else(|| live.negotiated.output_device.clone());
            opened.input_channels = live.negotiated.input_channels;
            opened.input_device.clone_from(&duplex_name);
            status.input_channels = live.negotiated.input_channels;
            status.input_device.clone_from(&duplex_name);
            status.input_enabled = true;
            *lock(&self.res.input_name) = duplex_name;
        } else {
            self.res.input_enabled.store(false, Ordering::Release);
            opened.input_channels = None;
            opened.input_device = None;
            status.input_channels = None;
            status.input_device = None;
            status.input_enabled = false;
            if req.input_device.is_some() {
                lock(&self.res.input_name).clone_from(&req.input_device);
            }
        }

        live.opened = opened.clone();
        live.status = status.clone();
        vlog!(
            "Output: {} ({}) @ {} Hz, {} ch; input: {}",
            opened.output_device.as_deref().unwrap_or("(unnamed)"),
            opened.api,
            opened.effective_sample_rate,
            opened.output_channels,
            opened
                .input_channels
                .map_or_else(|| "off".to_string(), |ch| format!("{ch} ch")),
        );
        Ok((opened, status))
    }
}

/// Build the candidate `(AudioOpened, AudioDeviceStatus, input_name_update)`
/// from staged streams without mutating live worker state.
fn build_staged_report(
    staged_live: &Live,
    staged_input: Option<&OpenedInputStream>,
    duplex_input_active: bool,
    req: &AudioRequest,
    generation: u64,
    output_enabled: bool,
) -> (AudioOpened, AudioDeviceStatus, InputNameUpdate) {
    let mut opened = staged_live.opened.clone();
    opened.switch_generation = generation;
    opened.requested_sample_rate = req.sample_rate;
    opened.requested_buffer_frames = req.buffer_size;

    let mut status = staged_live.status.clone();
    status.output_enabled = output_enabled;

    let next_input_name = if let Some(opened_in) = staged_input {
        opened.input_channels = Some(opened_in.channels);
        opened.input_device.clone_from(&opened_in.device_name);
        status.input_channels = Some(opened_in.channels);
        status.input_device.clone_from(&opened_in.device_name);
        status.input_enabled = true;
        InputNameUpdate::Set(opened_in.device_name.clone())
    } else if duplex_input_active {
        let duplex_name = staged_live
            .negotiated
            .input_device
            .clone()
            .or_else(|| staged_live.negotiated.output_device.clone());
        opened.input_channels = staged_live.negotiated.input_channels;
        opened.input_device.clone_from(&duplex_name);
        status.input_channels = staged_live.negotiated.input_channels;
        status.input_device.clone_from(&duplex_name);
        status.input_enabled = true;
        InputNameUpdate::Set(duplex_name)
    } else {
        opened.input_channels = None;
        opened.input_device = None;
        status.input_channels = None;
        status.input_device = None;
        status.input_enabled = false;
        req.input_device
            .as_ref()
            .map_or(InputNameUpdate::Keep, |d| {
                InputNameUpdate::Set(Some(d.clone()))
            })
    };

    (opened, status, next_input_name)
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

fn build_output_callback<P: PluginExport>(
    spec: StreamSpec,
    res: &OutputResources<P>,
    stream_generation: Arc<AtomicU64>,
) -> StandaloneAudioCallback {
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
    let measured_period_a = res.measured_period.clone();
    let stream_generation_a = stream_generation;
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
    // the backend calls it on a single dedicated audio thread per stream.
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

    StandaloneAudioCallback::new(
        move |duplex_input: Option<&[f32]>, duplex_in_ch: usize, data: &mut [f32]| {
            if let Some(diag) = diag_a.as_ref()
                && !audio_started_a.load(Ordering::Relaxed)
                && !audio_started_a.swap(true, Ordering::AcqRel)
            {
                diag.request_arm_audio_process();
            }
            audio_callback::<P>(
                data,
                duplex_input.map(|buf| (buf, duplex_in_ch)),
                &measured_period_a,
                stream_generation_a.load(Ordering::Acquire),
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
    )
}

/// The capture width to open for a `want`-lane ring: exactly `want` when
/// advertised, else the narrowest advertised count above it.
pub(crate) fn capture_channels(advertised: &[u16], want: u16) -> Option<u16> {
    advertised.iter().copied().filter(|&c| c >= want).min()
}

/// Build an allocation-free capture callback that normalizes incoming
/// interleaved frames (`in_channels` stride) to `width` lanes and pushes them
/// into `ring`.
fn build_input_callback(width: usize, ring: Arc<InputRing>) -> StandaloneInputCallback {
    StandaloneInputCallback::new(move |data: &[f32], in_channels: usize| {
        if width == 0 || in_channels == 0 {
            return;
        }
        // `force_push` drops the oldest frame when the ring is full - a slow /
        // paused render sheds the stalest audio. No lock, no allocation.
        for frame in data.chunks_exact(in_channels) {
            ring.force_push(normalize_input_frame(frame, width));
        }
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

fn renew_device_preparation(required: bool, bound_grew: bool, force_reset: bool) -> bool {
    required || bound_grew || force_reset
}

pub(crate) fn preparation_buffer_geometry(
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
    // Optional synchronous interleaved capture slice `(samples, in_channels)`
    // supplied directly by coupled-duplex backends when input is enabled.
    duplex_input: Option<(&[f32], usize)>,
    // Lock-free generation-tagged publisher recording the latest callback's
    // frame count for `audio_measured_period()` and `AudioDeviceStatus::measured_period_ms`.
    measured_period: &MeasuredPeriodPublisher,
    stream_generation: u64,
    // Device interleave stride (the output stream's channel count). Kept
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
    if stream_generation != 0
        && let Ok(frames_u32) = u32::try_from(total_frames)
    {
        let _ = measured_period.publish(stream_generation, frames_u32);
    }

    let Ok(mut plugin) = plugin.try_lock() else {
        data.fill(0.0);
        return;
    };

    let chunk_limit = frame_bound.max(1);
    let chunk_samples = chunk_limit.saturating_mul(channels).max(channels);
    let mut frame_offset = 0usize;
    // Split oversized OS bursts into chunks `<= frame_bound` so preallocated
    // scratch lanes never grow on the audio thread and the plugin never sees
    // more frames than `prepare()` promised.
    for chunk in data.chunks_mut(chunk_samples) {
        let num_frames = chunk.len() / channels;
        if num_frames == 0 || panic_latch.is_failed() {
            chunk.fill(0.0);
            frame_offset += num_frames;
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
                // (1) Live capture → input_bufs (per-block sum). Coupled duplex
                // streams hand interleaved capture samples directly in the
                // callback; independent capture streams push into the lock-free
                // `input_ring`. Strictly bypassed when `input_enabled` is false.
                if input_enabled.load(Ordering::Acquire) {
                    let route = ChannelRoute::decode(input_channel_route.load(Ordering::Relaxed));
                    let n_in = input_bufs.len();
                    if let Some((in_data, in_ch)) = duplex_input {
                        if in_ch > 0 {
                            let start_sample = frame_offset.saturating_mul(in_ch);
                            let avail_frames = in_data.len().saturating_sub(start_sample) / in_ch;
                            let frames = avail_frames.min(num_frames);
                            for i in 0..frames {
                                let base_idx = start_sample + i * in_ch;
                                apply_duplex_input_frame(
                                    &in_data[base_idx..base_idx + in_ch],
                                    route,
                                    input_bufs,
                                    n_in,
                                    i,
                                );
                            }
                        }
                    } else {
                        let w = input_ring_width(channels, num_in);
                        let frames = input_ring.len().min(num_frames);
                        for i in 0..frames {
                            let Some(popped) = input_ring.pop() else {
                                break;
                            };
                            apply_input_frame_to_bus(
                                &popped.samples[..w],
                                route,
                                input_bufs,
                                n_in,
                                i,
                            );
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
        frame_offset += num_frames;
    }
}

/// Sum one full-width coupled duplex capture frame directly into
/// `input_bufs[..][frame_idx]` without truncating to the output or ring width.
/// Preserves all hardware capture channels (e.g. an 8-in / 2-out interface
/// feeding a stereo plugin via `Stereo { base: 4 }`), while still broadcasting
/// a mono capture stream across plugin inputs on `Direct` / `base: 0` routes.
#[inline]
fn apply_duplex_input_frame(
    raw_frame: &[f32],
    route: ChannelRoute,
    input_bufs: &mut [Vec<f32>],
    n_in: usize,
    frame_idx: usize,
) {
    if raw_frame.len() == 1 {
        let s = raw_frame[0];
        match route {
            ChannelRoute::Direct => {
                for bus in input_bufs.iter_mut().take(n_in) {
                    bus[frame_idx] += s;
                }
            }
            ChannelRoute::Stereo { base: 0 } | ChannelRoute::Mono { base: 0 } => {
                if n_in > 0 {
                    input_bufs[0][frame_idx] += s;
                }
                if n_in > 1 {
                    input_bufs[1][frame_idx] += s;
                }
            }
            ChannelRoute::Stereo { .. } | ChannelRoute::Mono { .. } => {}
        }
    } else {
        apply_input_frame_to_bus(raw_frame, route, input_bufs, n_in, frame_idx);
    }
}

/// Sum one normalized capture frame into `input_bufs[..][frame_idx]` according
/// to `route`. Allocation-free and lock-free.
#[inline]
fn apply_input_frame_to_bus(
    frame: &[f32],
    route: ChannelRoute,
    input_bufs: &mut [Vec<f32>],
    n_in: usize,
    frame_idx: usize,
) {
    let w = frame.len();
    match route {
        ChannelRoute::Direct => {
            for (bus, &sample) in input_bufs.iter_mut().take(n_in).zip(frame.iter()) {
                bus[frame_idx] += sample;
            }
        }
        ChannelRoute::Stereo { base } => {
            if base < w && n_in > 0 {
                input_bufs[0][frame_idx] += frame[base];
            }
            if n_in > 1 && base + 1 < w {
                input_bufs[1][frame_idx] += frame[base + 1];
            }
        }
        ChannelRoute::Mono { base } => {
            if base < w && n_in > 0 {
                let s = frame[base];
                input_bufs[0][frame_idx] += s;
                if n_in > 1 {
                    input_bufs[1][frame_idx] += s;
                }
            }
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
            let complete_samples = num_frames * channels;
            if complete_samples < data.len() {
                data[complete_samples..].fill(0.0);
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

/// Held by every test that starts an audio worker or uses the callbacks: the session, the
/// callbacks and the measured period belong to the process, and `cargo test` runs all tests in one.
#[cfg(test)]
static TEST_GLOBALS: Mutex<()> = Mutex::new(());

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
        let _globals = lock(&TEST_GLOBALS);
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
            submit_lock: Arc::new(Mutex::new(())),
            check_layout: |i| {
                if i == 0 {
                    Ok(())
                } else {
                    Err("no layout".into())
                }
            },
            api: Arc::new(Mutex::new(None)),
            coordinator: Arc::new(SwitchCoordinator::new()),
        };
        first.register(engine.clone());
        assert_eq!(
            reopen_audio(["app", "--bus-layout", "3"]).unwrap_err(),
            "no layout"
        );
        reopen_audio(["app", "--output-channels", "3-4"]).expect("submitted");
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineCmd::Reconfigure {
                generation: 1,
                patch: AudioPatch {
                    output_route: Some(ChannelRoute::Stereo { base: 2 }),
                    ..
                },
            })
        ));
        // A stopped worker reaches callers as an error.
        drop(rx);
        assert_eq!(reopen_audio(["app"]).unwrap_err(), WORKER_GONE.to_string());
        assert_eq!(
            engine
                .send(EngineCmd::InputEnabled {
                    generation: 2,
                    enabled: true,
                })
                .unwrap_err(),
            WORKER_GONE
        );
        drop(first);
        drop(LiveAudio::reserve().expect("released"));
    }

    #[test]
    fn audio_opened_callback_receives_results_and_panics_are_contained() {
        let _globals = lock(&TEST_GLOBALS);
        let seen = Arc::new(Mutex::new(Vec::new()));
        on_audio_opened({
            let seen = Arc::clone(&seen);
            move |r| seen.lock().unwrap().push(r)
        });
        let opened = AudioOpened {
            api: "JACK",
            backend_id: "jack".into(),
            output_device: None,
            input_device: None,
            sample_rate: 48_000,
            buffer_size: Some(128),
            requested_sample_rate: Some(48_000),
            requested_buffer_frames: Some(128),
            effective_sample_rate: 48_000,
            effective_buffer_frames: Some(128),
            hardware_latency_frames: None,
            output_channels: 2,
            input_channels: Some(16),
            bus_layout: 1,
            switch_generation: 1,
            fallback_error: None,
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
        measured_period: MeasuredPeriodPublisher,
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
                measured_period: MeasuredPeriodPublisher::isolated(),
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
                None,
                &self.measured_period,
                1,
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
            submit_lock: Arc::new(Mutex::new(())),
            check_layout: |_| Ok(()),
            api: Arc::new(Mutex::new(None)),
            coordinator: Arc::new(SwitchCoordinator::new()),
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
                .send(EngineCmd::InputEnabled {
                    generation: 1,
                    enabled: true,
                })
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

#[cfg(test)]
mod catalog_and_switch_tests {
    use super::*;
    use crate::backend::collect_rate_period_support;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    /// Passthrough effect plugin for verifying live duplex audio delivery and
    /// real-time allocation freedom across backend switches.
    struct MockEnginePlugin {
        params: Arc<moose_params::DynamicParams<0>>,
        meters: Arc<moose_core::meters::MeterStore>,
        snapshots: Arc<moose_core::snapshot::SnapshotSlot>,
        last_input_sum: f32,
        blocks: usize,
        prepared_sample_rate: u32,
        prepared_history: Vec<u32>,
        live_counter: Option<Arc<AtomicUsize>>,
        live_at_prepare: Vec<usize>,
    }

    impl moose_core::plugin::PluginRuntime for MockEnginePlugin {
        type Sample = f32;

        fn info() -> moose_core::info::PluginInfo {
            moose_core::info::PluginInfo {
                name: "standalone-catalog-test",
                vendor: "test",
                url: "test",
                version: "0.0.0",
                category: moose_core::info::PluginCategory::Effect,
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: false,
                emits_midi: false,
                midi_input_dialect: moose_core::info::MidiDialect::default(),
                midi_output_dialect: moose_core::info::MidiDialect::default(),
                midi_input_ports: 0,
                midi_output_ports: 0,
                bundle_id: "test.catalog",
                vst3_id: "test.catalog",
                clap_id: "test.catalog",
                fourcc: *b"CatT",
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
            vec![moose_core::bus::BusLayout::stereo()]
        }

        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "test sample rates are positive integers in 44100..=384000"
        )]
        fn reset(&mut self, cfg: &AudioConfig) {
            let sr = cfg.sample_rate.round() as u32;
            self.prepared_sample_rate = sr;
            self.prepared_history.push(sr);
            if let Some(counter) = &self.live_counter {
                self.live_at_prepare.push(counter.load(Ordering::Acquire));
            }
        }

        fn process(
            &mut self,
            buffer: &mut moose_core::buffer::AudioBuffer<f32>,
            _events: &EventList,
            _ctx: &mut moose_core::process::ProcessContext,
        ) -> moose_core::process::ProcessStatus {
            self.blocks += 1;
            let mut sum = 0.0f32;
            let chs = buffer
                .num_input_channels()
                .min(buffer.num_output_channels());
            for ch in 0..chs {
                let n = buffer.num_samples();
                for i in 0..n {
                    let s = buffer.input(ch)[i];
                    sum += s;
                    buffer.output(ch)[i] = s;
                }
            }
            self.last_input_sum = sum;
            moose_core::process::ProcessStatus::Normal
        }
    }

    impl PluginExport for MockEnginePlugin {
        type Params = moose_params::DynamicParams<0>;

        fn create() -> Self {
            Self {
                params: Arc::new(moose_params::DynamicParams::default()),
                meters: moose_core::meters::MeterStore::new(),
                snapshots: moose_core::snapshot::SnapshotSlot::new(),
                last_input_sum: 0.0,
                blocks: 0,
                prepared_sample_rate: 0,
                prepared_history: Vec::new(),
                live_counter: None,
                live_at_prepare: Vec::new(),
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

    struct BlockingGate {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl BlockingGate {
        fn new() -> Self {
            Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            }
        }

        fn enter_and_wait(&self) {
            let mut g = self.state.lock().unwrap();
            g.0 = true;
            self.cv.notify_all();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !g.1 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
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

        fn wait_entered(&self) -> bool {
            let mut g = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !g.0 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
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

    type SharedCallback = Arc<Mutex<StandaloneAudioCallback>>;
    type ActiveCallbackSlot = Arc<Mutex<Option<SharedCallback>>>;

    #[derive(Clone, Default)]
    struct FakeStreamBehavior {
        clamp_rate_to: Option<u32>,
        clamp_buffer_to: Option<u32>,
        report_unconfirmed_buffer: bool,
        hardware_latency_frames: Option<u32>,
        fail_enumerate: Option<String>,
        fail_outputs: Vec<(String, String)>,
        fail_inputs: Vec<(String, String)>,
        gate_output: Option<(String, Arc<BlockingGate>)>,
        gate_input: Option<(String, Arc<BlockingGate>)>,
        gate_start: Option<(String, Arc<BlockingGate>)>,
        fail_start_after_callback: Option<(String, usize, String)>,
    }

    struct FakeAudioStream {
        negotiated: NegotiatedStreamConfig,
        callback: Option<SharedCallback>,
        started_log: Arc<Mutex<Vec<String>>>,
        active_callback_slot: Option<ActiveCallbackSlot>,
        start_gate: Option<Arc<BlockingGate>>,
        fail_start_after_callback: Option<(usize, String)>,
        live_outputs: Option<Arc<AtomicUsize>>,
        is_started: bool,
    }

    impl Drop for FakeAudioStream {
        fn drop(&mut self) {
            if self.is_started
                && let Some(counter) = &self.live_outputs
            {
                counter.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    impl StandaloneAudioStream for FakeAudioStream {
        fn start(&mut self) -> Result<(), String> {
            if let Some(gate) = &self.start_gate {
                gate.enter_and_wait();
            }
            if let Some((frames, err)) = &self.fail_start_after_callback {
                if let Some(cb) = &self.callback {
                    let channels = usize::from(self.negotiated.output_channels.max(1));
                    let mut buf = vec![0.0f32; *frames * channels];
                    cb.lock().unwrap().render(None, 0, &mut buf);
                }
                return Err(err.clone());
            }
            if !self.is_started {
                if let Some(counter) = &self.live_outputs {
                    counter.fetch_add(1, Ordering::AcqRel);
                }
                self.is_started = true;
            }
            let label = self
                .negotiated
                .output_device
                .clone()
                .or_else(|| self.negotiated.input_device.clone())
                .unwrap_or_else(|| "(unnamed)".into());
            self.started_log.lock().unwrap().push(label);
            if let (Some(slot), Some(cb)) = (&self.active_callback_slot, &self.callback) {
                *slot.lock().unwrap() = Some(Arc::clone(cb));
            }
            Ok(())
        }

        fn negotiated(&self) -> NegotiatedStreamConfig {
            self.negotiated.clone()
        }
    }

    struct FakeBackendProvider {
        descriptor: AudioBackendEntry,
        static_name: &'static str,
        devices: Mutex<Vec<AudioDeviceEntry>>,
        behavior: Mutex<FakeStreamBehavior>,
        stream_opens: AtomicUsize,
        dll_loads: AtomicUsize,
        default_mic_opens: AtomicUsize,
        control_panel_opens: AtomicUsize,
        started_log: Arc<Mutex<Vec<String>>>,
        active_callback: ActiveCallbackSlot,
        live_outputs: Arc<AtomicUsize>,
    }

    impl FakeBackendProvider {
        fn new(
            id: &str,
            display_name: &'static str,
            availability: AudioBackendAvailability,
            coupled_duplex: bool,
            is_default: bool,
            devices: Vec<AudioDeviceEntry>,
        ) -> Self {
            Self {
                descriptor: AudioBackendEntry {
                    api: AudioApi::from_id(id),
                    id: id.to_owned(),
                    display_name: display_name.to_owned(),
                    availability,
                    coupled_duplex,
                    is_default,
                    fixed_clock: false,
                },
                static_name: display_name,
                devices: Mutex::new(devices),
                behavior: Mutex::new(FakeStreamBehavior::default()),
                stream_opens: AtomicUsize::new(0),
                dll_loads: AtomicUsize::new(0),
                default_mic_opens: AtomicUsize::new(0),
                control_panel_opens: AtomicUsize::new(0),
                started_log: Arc::new(Mutex::new(Vec::new())),
                active_callback: Arc::new(Mutex::new(None)),
                live_outputs: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn invoke_active_callback(
            &self,
            duplex_input: Option<&[f32]>,
            input_channels: usize,
            output: &mut [f32],
        ) {
            let cb = self
                .active_callback
                .lock()
                .unwrap()
                .clone()
                .expect("stream must be started");
            cb.lock()
                .unwrap()
                .render(duplex_input, input_channels, output);
        }

        fn resolve_device_entry(
            &self,
            selector: Option<&str>,
            output: bool,
        ) -> Result<AudioDeviceEntry, String> {
            let devices = self.devices.lock().unwrap();
            let matching = devices.iter().filter(|d| {
                if output {
                    d.directions.has_output()
                } else {
                    d.directions.has_input()
                }
            });
            match selector {
                Some(sel) => matching
                    .clone()
                    .find(|d| d.id == sel || d.name.eq_ignore_ascii_case(sel))
                    .cloned()
                    .ok_or_else(|| {
                        let kind = if output { "output" } else { "input" };
                        format!("no {kind} device matching '{sel}'")
                    }),
                None => matching
                    .clone()
                    .find(|d| {
                        if output {
                            d.is_default_output
                        } else {
                            d.is_default_input
                        }
                    })
                    .or_else(|| matching.clone().next())
                    .cloned()
                    .ok_or_else(|| "no default device".to_string()),
            }
        }

        fn negotiate_for(
            &self,
            req: &BackendStreamRequest,
        ) -> Result<NegotiatedStreamConfig, String> {
            if let AudioBackendAvailability::Unavailable { reason } = &self.descriptor.availability
            {
                return Err(reason.clone());
            }
            let behavior = self.behavior.lock().unwrap().clone();
            if let Some(sel) = req.output_device.as_deref()
                && let Some((_, err)) = behavior
                    .fail_outputs
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(sel))
            {
                return Err(err.clone());
            }
            let dev = self.resolve_device_entry(req.output_device.as_deref(), true)?;
            let eff_rate = behavior
                .clamp_rate_to
                .or(req.sample_rate)
                .or(dev.support.default_sample_rate)
                .unwrap_or(48_000);
            let eff_buf = if behavior.report_unconfirmed_buffer {
                None
            } else {
                behavior
                    .clamp_buffer_to
                    .or(req.buffer_frames)
                    .or(dev.support.default_buffer_frames)
            };
            let frame_bound = eff_buf.map_or(1024, |b| b as usize);
            let (in_ch, in_dev) = if self.descriptor.coupled_duplex && req.input_enabled {
                (Some(dev.input_channels), Some(dev.name.clone()))
            } else {
                (None, None)
            };
            Ok(NegotiatedStreamConfig {
                output_device: Some(dev.name),
                input_device: in_dev,
                effective_sample_rate: eff_rate,
                effective_buffer_frames: eff_buf,
                frame_bound,
                frame_bound_provenance:
                    moose_core::plugin::PreparationFrameBound::RequestedFixedDevice,
                output_channels: dev.output_channels.max(2),
                input_channels: in_ch,
                hardware_latency_frames: behavior.hardware_latency_frames,
            })
        }
    }

    impl StandaloneAudioBackendProvider for FakeBackendProvider {
        fn descriptor(&self) -> AudioBackendEntry {
            self.descriptor.clone()
        }

        fn api_static_name(&self) -> &'static str {
            self.static_name
        }

        fn enumerate_devices(&self) -> Result<Vec<AudioDeviceEntry>, String> {
            // Passive inspection: MUST NOT bump stream_opens or dll_loads.
            if let AudioBackendAvailability::Unavailable { reason } = &self.descriptor.availability
            {
                return Err(reason.clone());
            }
            if let Some(err) = self.behavior.lock().unwrap().fail_enumerate.clone() {
                return Err(err);
            }
            Ok(self.devices.lock().unwrap().clone())
        }

        fn probe_output_config(
            &self,
            req: &BackendStreamRequest,
        ) -> Result<NegotiatedStreamConfig, String> {
            self.negotiate_for(req)
        }

        fn open_output_stream(
            &self,
            req: &BackendStreamRequest,
            build_callback: StandaloneCallbackFactory<'_>,
        ) -> Result<Box<dyn StandaloneAudioStream>, String> {
            let (gate, start_gate, fail_start_after_callback) = {
                let b = self.behavior.lock().unwrap();
                let open_gate = b.gate_output.as_ref().and_then(|(name, gate)| {
                    req.output_device
                        .as_deref()
                        .is_some_and(|sel| sel.eq_ignore_ascii_case(name))
                        .then(|| Arc::clone(gate))
                });
                let s_gate = b.gate_start.as_ref().and_then(|(name, gate)| {
                    req.output_device
                        .as_deref()
                        .is_some_and(|sel| sel.eq_ignore_ascii_case(name))
                        .then(|| Arc::clone(gate))
                });
                let fail_start =
                    b.fail_start_after_callback
                        .as_ref()
                        .and_then(|(name, frames, err)| {
                            req.output_device
                                .as_deref()
                                .is_some_and(|sel| sel.eq_ignore_ascii_case(name))
                                .then(|| (*frames, err.clone()))
                        });
                (open_gate, s_gate, fail_start)
            };
            if let Some(gate) = gate {
                gate.enter_and_wait();
            }
            self.dll_loads.fetch_add(1, Ordering::Relaxed);
            self.stream_opens.fetch_add(1, Ordering::Relaxed);
            let negotiated = self.negotiate_for(req)?;
            let callback = build_callback(&negotiated)?;
            Ok(Box::new(FakeAudioStream {
                negotiated,
                callback: Some(Arc::new(Mutex::new(callback))),
                started_log: Arc::clone(&self.started_log),
                active_callback_slot: Some(Arc::clone(&self.active_callback)),
                start_gate,
                fail_start_after_callback,
                live_outputs: Some(Arc::clone(&self.live_outputs)),
                is_started: false,
            }))
        }

        fn open_input_stream(
            &self,
            device: Option<&str>,
            _channels: usize,
            sample_rate: u32,
            _callback: StandaloneInputCallback,
        ) -> Result<OpenedInputStream, String> {
            if self.descriptor.coupled_duplex {
                return Err("duplex backend does not open separate input streams".into());
            }
            let behavior = self.behavior.lock().unwrap().clone();
            if let Some((name, gate)) = &behavior.gate_input
                && device.is_some_and(|sel| sel.eq_ignore_ascii_case(name))
            {
                gate.enter_and_wait();
            }
            if let Some(sel) = device
                && let Some((_, err)) = behavior
                    .fail_inputs
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(sel))
            {
                return Err(err.clone());
            }
            let dev = self.resolve_device_entry(device, false)?;
            if dev.is_default_input {
                self.default_mic_opens.fetch_add(1, Ordering::Relaxed);
            }
            self.stream_opens.fetch_add(1, Ordering::Relaxed);
            let in_ch = dev.input_channels.max(1);
            let negotiated = NegotiatedStreamConfig {
                output_device: None,
                input_device: Some(dev.name.clone()),
                effective_sample_rate: sample_rate,
                effective_buffer_frames: None,
                frame_bound: 0,
                frame_bound_provenance:
                    moose_core::plugin::PreparationFrameBound::UnprovenDeviceFallback,
                output_channels: 0,
                input_channels: Some(in_ch),
                hardware_latency_frames: None,
            };
            Ok(OpenedInputStream {
                stream: Box::new(FakeAudioStream {
                    negotiated,
                    callback: None,
                    started_log: Arc::clone(&self.started_log),
                    active_callback_slot: None,
                    start_gate: None,
                    fail_start_after_callback: None,
                    live_outputs: None,
                    is_started: false,
                }),
                channels: in_ch,
                device_name: Some(dev.name),
            })
        }

        fn open_control_panel(&self, _device_id: &str) -> Result<(), String> {
            if !self.descriptor.coupled_duplex {
                return Err("no hardware control panel".into());
            }
            self.control_panel_opens.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    fn wait_for_state(
        handles: &AudioHandles<MockEnginePlugin>,
        pred: impl Fn(&AudioRuntimeState) -> bool,
    ) -> AudioRuntimeState {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = handles.runtime_state();
            if pred(&st) {
                return st;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for expected AudioRuntimeState; last={st:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn make_output_device(id: &str, name: &str, ch: u16, is_default: bool) -> AudioDeviceEntry {
        let range = BufferFrameRange {
            min_frames: 64,
            max_frames: 2048,
            granularity: Some(64),
        };
        let support = AudioRatePeriodSupport {
            supported_sample_rates: vec![44_100, 48_000, 96_000],
            sample_rate_ranges: vec![SampleRateRange {
                min_hz: 44_100,
                max_hz: 96_000,
            }],
            default_sample_rate: Some(48_000),
            buffer_frame_range: Some(range),
            buffer_frame_ranges: vec![range],
            supported_buffer_frames: vec![64, 128, 256, 512, 1024, 2048],
            default_buffer_frames: Some(256),
        };
        AudioDeviceEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            directions: AudioDeviceDirections::Output,
            input_channels: 0,
            output_channels: ch,
            input_support: None,
            output_support: Some(support.clone()),
            support,
            is_default_input: false,
            is_default_output: is_default,
            has_control_panel: false,
        }
    }

    fn make_input_device(id: &str, name: &str, ch: u16, is_default: bool) -> AudioDeviceEntry {
        let support = AudioRatePeriodSupport {
            supported_sample_rates: vec![48_000],
            sample_rate_ranges: vec![SampleRateRange {
                min_hz: 48_000,
                max_hz: 48_000,
            }],
            default_sample_rate: Some(48_000),
            buffer_frame_range: None,
            buffer_frame_ranges: Vec::new(),
            supported_buffer_frames: Vec::new(),
            default_buffer_frames: None,
        };
        AudioDeviceEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            directions: AudioDeviceDirections::Input,
            input_channels: ch,
            output_channels: 0,
            input_support: Some(support.clone()),
            output_support: None,
            support,
            is_default_input: is_default,
            is_default_output: false,
            has_control_panel: false,
        }
    }

    fn make_duplex_device(id: &str, name: &str, in_ch: u16, out_ch: u16) -> AudioDeviceEntry {
        let range = BufferFrameRange {
            min_frames: 32,
            max_frames: 1024,
            granularity: Some(32),
        };
        let support = AudioRatePeriodSupport {
            supported_sample_rates: vec![44_100, 48_000, 88_200, 96_000],
            sample_rate_ranges: vec![SampleRateRange {
                min_hz: 44_100,
                max_hz: 96_000,
            }],
            default_sample_rate: Some(48_000),
            buffer_frame_range: Some(range),
            buffer_frame_ranges: vec![range],
            supported_buffer_frames: vec![32, 64, 128, 256, 512, 1024],
            default_buffer_frames: Some(128),
        };
        AudioDeviceEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            directions: AudioDeviceDirections::Duplex,
            input_channels: in_ch,
            output_channels: out_ch,
            input_support: Some(support.clone()),
            output_support: Some(support.clone()),
            support,
            is_default_input: true,
            is_default_output: true,
            has_control_panel: true,
        }
    }

    #[test]
    fn catalog_enumerates_available_and_unavailable_backends_passively_without_placeholders() {
        // Prove raw capability extractor never invents hardcoded 48k / 512 placeholders.
        let (empty_ch, empty_support) = collect_rate_period_support(&[], None);
        assert_eq!(empty_ch, 0);
        assert_eq!(empty_support.supported_sample_rates, Vec::<u32>::new());
        assert_eq!(
            empty_support.sample_rate_ranges,
            Vec::<SampleRateRange>::new()
        );
        assert_eq!(empty_support.default_sample_rate, None);
        assert_eq!(empty_support.buffer_frame_range, None);
        assert_eq!(empty_support.supported_buffer_frames, Vec::<u32>::new());

        let unknown_device = AudioDeviceEntry {
            id: "unknown-cap".into(),
            name: "Unknown Capability Sink".into(),
            directions: AudioDeviceDirections::Output,
            input_channels: 0,
            output_channels: 6,
            input_support: None,
            output_support: Some(AudioRatePeriodSupport::default()),
            support: AudioRatePeriodSupport::default(),
            is_default_input: false,
            is_default_output: false,
            has_control_panel: false,
        };
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-1", "Main Monitors", 8, true),
                make_input_device("in-1", "Built-in Mic", 1, true),
                unknown_device,
            ],
        ));
        let unavailable = Arc::new(FakeBackendProvider::new(
            "offline-driver",
            "Offline Driver",
            AudioBackendAvailability::Unavailable {
                reason: "driver daemon is not running".into(),
            },
            true,
            false,
            Vec::new(),
        ));
        let duplex = Arc::new(FakeBackendProvider::new(
            "low-latency-duplex",
            "Low-Latency Duplex",
            AudioBackendAvailability::Available,
            true,
            false,
            vec![make_duplex_device("dup-1", "Studio Interface", 4, 4)],
        ));

        let registry = BackendRegistry::from_providers(
            vec![
                Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>,
                Arc::clone(&unavailable) as Arc<dyn StandaloneAudioBackendProvider>,
                Arc::clone(&duplex) as Arc<dyn StandaloneAudioBackendProvider>,
            ],
            Some("shared".into()),
        );

        let catalog = registry.inspect_catalog(None);
        assert_eq!(catalog.selected_backend.as_deref(), Some("shared"));
        assert_eq!(catalog.backends().len(), 3);
        assert!(
            catalog
                .backend("shared")
                .unwrap()
                .availability
                .is_available()
        );
        assert!(!catalog.backend("shared").unwrap().coupled_duplex);
        assert_eq!(
            catalog
                .backend("offline-driver")
                .unwrap()
                .availability
                .unavailable_reason(),
            Some("driver daemon is not running")
        );
        assert!(
            catalog
                .backend("low-latency-duplex")
                .unwrap()
                .coupled_duplex
        );

        // Verify actual channel counts, directions, defaults, and absence of placeholders.
        assert_eq!(catalog.output_devices().count(), 2);
        assert_eq!(catalog.input_devices().count(), 1);
        assert_eq!(catalog.duplex_devices().count(), 0);
        let monitors = catalog.find_device("out-1").unwrap();
        assert_eq!(monitors.output_channels, 8);
        assert_eq!(monitors.input_channels, 0);
        assert!(monitors.is_default_output);
        assert!(!monitors.has_control_panel);
        assert!(monitors.support.supports_sample_rate(96_000));
        assert!(monitors.support.supports_buffer_frames(128));
        let unknown = catalog.find_device("unknown-cap").unwrap();
        assert_eq!(unknown.support.supported_sample_rates, Vec::<u32>::new());
        assert_eq!(unknown.support.supported_buffer_frames, Vec::<u32>::new());

        // Inspect unavailable backend -> empty device list, zero opens/loads.
        let unavail_cat = registry.inspect_catalog(Some("offline-driver"));
        assert_eq!(
            unavail_cat.selected_backend.as_deref(),
            Some("offline-driver")
        );
        assert_eq!(unavail_cat.devices, Vec::<AudioDeviceEntry>::new());

        // Inspect duplex backend -> reports duplex device + control panel flag.
        let duplex_cat = registry.inspect_catalog(Some("low-latency-duplex"));
        assert_eq!(duplex_cat.duplex_devices().count(), 1);
        let dup = duplex_cat.find_device("dup-1").unwrap();
        assert_eq!((dup.input_channels, dup.output_channels), (4, 4));
        assert!(dup.has_control_panel);

        // Passive inspection MUST NOT open streams or load driver DLLs.
        assert_eq!(shared.stream_opens.load(Ordering::Relaxed), 0);
        assert_eq!(shared.dll_loads.load(Ordering::Relaxed), 0);
        assert_eq!(unavailable.stream_opens.load(Ordering::Relaxed), 0);
        assert_eq!(unavailable.dll_loads.load(Ordering::Relaxed), 0);
        assert_eq!(duplex.stream_opens.load(Ordering::Relaxed), 0);
        assert_eq!(duplex.dll_loads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn requested_vs_effective_state_reports_clamped_rate_buffer_and_measured_period() {
        let _globals = lock(&TEST_GLOBALS);
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![make_output_device("out-1", "Shared Mixer", 2, true)],
        ));
        {
            let mut b = shared.behavior.lock().unwrap();
            b.clamp_rate_to = Some(48_000);
            b.clamp_buffer_to = Some(256);
            b.hardware_latency_frames = Some(320);
        }
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let opts = Options {
            sample_rate: Some(96_000),
            buffer_size: Some(128),
            output_enabled: Some(true),
            input_enabled: Some(false),
            ..Options::default()
        };
        let (handles, opened) =
            start_session_with_registry::<MockEnginePlugin>(&opts, None, registry, false)
                .expect("start with clamped device");

        assert_eq!(opened.requested_sample_rate, Some(96_000));
        assert_eq!(opened.effective_sample_rate, 48_000);
        assert_eq!(opened.requested_buffer_frames, Some(128));
        assert_eq!(opened.effective_buffer_frames, Some(256));
        assert_eq!(opened.hardware_latency_frames, Some(320));

        let st = handles.runtime_state();
        assert_eq!(st.requested_sample_rate, Some(96_000));
        assert_eq!(st.requested_buffer_frames, Some(128));
        assert_eq!(st.effective_sample_rate, Some(48_000));
        assert_eq!(st.effective_buffer_frames, Some(256));
        assert_eq!(st.hardware_latency_frames, Some(320));
        assert_eq!(st.last_switch_error, None);
        let expected_nominal_ms = (256.0 * 1000.0) / 48_000.0;
        assert!(
            (st.measured_period_ms.unwrap() - expected_nominal_ms).abs() < 1e-6,
            "initial measured_period_ms should reflect negotiated 256 @ 48k"
        );

        // Drive an actual 512-frame callback under rt::audit -> 0 allocations,
        // and measured_period_ms dynamically updates to 512 @ 48k (~10.667 ms).
        let mut out = vec![0.0f32; 512 * 2];
        let ((), allocs) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            shared.invoke_active_callback(None, 0, &mut out);
        });
        assert_eq!(allocs, 0, "callback must remain allocation-free");
        let after_cb = handles.runtime_state();
        let expected_measured_ms = (512.0 * 1000.0) / 48_000.0;
        assert!(
            (after_cb.measured_period_ms.unwrap() - expected_measured_ms).abs() < 1e-6,
            "measured_period_ms must reflect live 512-frame callback period"
        );
    }

    #[test]
    fn monotonic_generation_id_rejects_stale_completions_unit_and_worker() {
        let _globals = lock(&TEST_GLOBALS);
        // Part A: direct SwitchCoordinator monotonic rejection contract.
        let coord = SwitchCoordinator::new();
        let g1 = coord.begin_switch();
        let g2 = coord.begin_switch();
        let g3 = coord.begin_switch();
        assert!(g1 < g2 && g2 < g3);
        assert!(coord.is_stale(g1));
        assert!(coord.is_stale(g2));
        assert!(!coord.is_stale(g3));

        let req_a = AudioRequestedState {
            output_device: Some("Stale A".into()),
            ..AudioRequestedState::default()
        };
        let (out1, snap1) =
            coord.commit_completion(g1, req_a, None, Some("stale err".into()), false);
        assert_eq!(
            out1,
            SwitchCompletionOutcome::RejectedStale {
                generation: g1,
                latest_generation: g3,
            }
        );
        assert!(snap1.is_none());
        assert_eq!(coord.snapshot().last_switch_error, None);

        let status_c = AudioDeviceStatus {
            backend_id: "shared".into(),
            backend_display_name: "Shared".into(),
            output_device: Some("Device C".into()),
            input_device: None,
            coupled_duplex: false,
            fixed_clock: false,
            effective_sample_rate: 48_000,
            effective_buffer_frames: Some(256),
            measured_period_frames: None,
            measured_period_ms: Some(period_ms(256, 48_000)),
            hardware_latency_frames: None,
            output_channels: 2,
            input_channels: None,
            bus_layout: 0,
            output_enabled: true,
            input_enabled: false,
        };
        let (out3, snap3) = coord.commit_completion(
            g3,
            AudioRequestedState {
                output_device: Some("Device C".into()),
                ..AudioRequestedState::default()
            },
            Some(status_c),
            None,
            false,
        );
        assert_eq!(out3, SwitchCompletionOutcome::Applied { generation: g3 });
        assert_eq!(snap3.unwrap().switch_generation, g3);

        // Part B: live Worker stale-completion rejection using a blocking gate.
        let gate = Arc::new(BlockingGate::new());
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("dev-a", "Device A", 2, true),
                make_output_device("dev-b", "Slow Device B", 2, false),
                make_output_device("dev-c", "Device C", 2, false),
            ],
        ));
        shared.behavior.lock().unwrap().gate_output =
            Some(("Slow Device B".into(), Arc::clone(&gate)));

        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry,
            false,
        )
        .expect("launch Device A");
        assert_eq!(handles.runtime_state().switch_generation, 1);

        // Submit switch gen 2 (Slow Device B) and wait until worker enters open_output_stream.
        handles
            .output
            .set_device(Some("Slow Device B".into()))
            .expect("submit gen 2");
        assert!(
            gate.wait_entered(),
            "worker must enter open_output_stream for Slow Device B"
        );

        // Submit switch gen 3 (Device C) while gen 2 is still blocked.
        handles
            .output
            .set_device(Some("Device C".into()))
            .expect("submit gen 3");

        // Release gen 2: its completion is stale (< 3) and MUST NOT start or commit.
        gate.release();

        let final_state = wait_for_state(&handles, |st| !st.switching && st.switch_generation == 3);
        assert_eq!(
            final_state
                .effective
                .as_ref()
                .and_then(|e| e.output_device.as_deref()),
            Some("Device C")
        );
        assert_eq!(final_state.last_switch_error, None);
        let started = shared.started_log.lock().unwrap().clone();
        assert!(
            !started.iter().any(|name| name == "Slow Device B"),
            "superseded Slow Device B must never start playing; started={started:?}"
        );
    }

    #[test]
    fn switch_failure_rolls_back_to_last_good_stream() {
        let _globals = lock(&TEST_GLOBALS);
        // Live switch failure rollback to last-good stream (and output-only
        // rollback with input OFF if previous input device vanished).
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-studio", "Studio Out", 2, true),
                make_output_device("out-broken", "Broken Out", 2, false),
                make_input_device("in-default", "Default Laptop Mic", 1, true),
                make_input_device("in-studio", "Studio Mic", 2, false),
            ],
        ));
        shared
            .behavior
            .lock()
            .unwrap()
            .fail_outputs
            .push(("Broken Out".into(), "hardware endpoint disconnected".into()));

        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let launch_opts = Options {
            output_device: Some("Studio Out".into()),
            input_device: Some("Studio Mic".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, _) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts, None, registry, false)
                .expect("launch on Studio Out + Studio Mic");

        let baseline = handles.runtime_state();
        assert_eq!(baseline.last_switch_error, None);
        assert!(baseline.effective.as_ref().unwrap().input_enabled);
        assert_eq!(
            baseline.effective.as_ref().unwrap().input_device.as_deref(),
            Some("Studio Mic")
        );

        // Request switch to Broken Out -> fails and rolls back to Studio Out + Studio Mic.
        handles
            .output
            .set_device(Some("Broken Out".into()))
            .expect("submit failing switch");
        let after_fail = wait_for_state(&handles, |st| !st.switching && st.switch_generation == 2);
        assert_eq!(
            after_fail.last_switch_error.as_deref(),
            Some("hardware endpoint disconnected")
        );
        assert_eq!(
            after_fail.requested.output_device.as_deref(),
            Some("Broken Out"),
            "requested state retains what failed separately from effective"
        );
        let eff = after_fail.effective.as_ref().expect("last-good restored");
        assert_eq!(eff.output_device.as_deref(), Some("Studio Out"));
        assert_eq!(eff.input_device.as_deref(), Some("Studio Mic"));
        assert!(eff.input_enabled);
        assert_eq!(eff.input_channels, Some(2));
        assert_eq!(
            shared.default_mic_opens.load(Ordering::Relaxed),
            0,
            "default mic must never be touched during rollback"
        );

        // Now unplug Studio Mic and trigger another failing switch -> rollback
        // restores Studio Out with input strictly OFF (never arming Default Laptop Mic!).
        shared
            .behavior
            .lock()
            .unwrap()
            .fail_inputs
            .push(("Studio Mic".into(), "Studio Mic unplugged".into()));
        handles
            .output
            .set_device(Some("Broken Out".into()))
            .expect("submit second failing switch");
        let after_partial =
            wait_for_state(&handles, |st| !st.switching && st.switch_generation == 3);
        let eff_partial = after_partial
            .effective
            .as_ref()
            .expect("output-only rollback restored");
        assert_eq!(eff_partial.output_device.as_deref(), Some("Studio Out"));
        assert!(!eff_partial.input_enabled);
        assert_eq!(eff_partial.input_device, None);
        assert_eq!(eff_partial.input_channels, None);
        assert_eq!(
            shared.default_mic_opens.load(Ordering::Relaxed),
            0,
            "rollback must never silently substitute the default microphone"
        );
        drop(handles);
    }

    #[test]
    fn cold_launch_failure_falls_back_to_output_only_with_input_strictly_off() {
        let _globals = lock(&TEST_GLOBALS);
        // Part B1: Cold-launch failure (probe-time unavailable backend + input_enabled=true)
        // -> falls back to default Shared output-only with input strictly OFF.
        let cold_shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-def", "Default Speakers", 2, true),
                make_input_device("in-def", "Default Laptop Mic", 1, true),
            ],
        ));
        let unavailable_backend = Arc::new(FakeBackendProvider::new(
            "offline-pro",
            "Offline Pro",
            AudioBackendAvailability::Unavailable {
                reason: "offline-pro driver runtime not installed".into(),
            },
            true,
            false,
            Vec::new(),
        ));
        let cold_registry = BackendRegistry::from_providers(
            vec![
                Arc::clone(&cold_shared) as Arc<dyn StandaloneAudioBackendProvider>,
                Arc::clone(&unavailable_backend) as Arc<dyn StandaloneAudioBackendProvider>,
            ],
            Some("shared".into()),
        );
        let cold_opts = Options {
            audio_api: Some("offline-pro".into()),
            input_device: Some("Missing Interface".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (cold_handles, cold_opened) =
            start_session_with_registry::<MockEnginePlugin>(&cold_opts, None, cold_registry, false)
                .expect("cold launch must fall back to default output-only");
        assert_eq!(
            cold_opened.fallback_error.as_deref(),
            Some("offline-pro driver runtime not installed")
        );
        let cold_state = cold_handles.runtime_state();
        assert!(cold_state.fallback_active);
        assert_eq!(
            cold_state.last_switch_error.as_deref(),
            Some("offline-pro driver runtime not installed")
        );
        let cold_eff = cold_state
            .effective
            .as_ref()
            .expect("fallback stream running");
        assert_eq!(cold_eff.backend_id, "shared");
        assert_eq!(cold_eff.output_device.as_deref(), Some("Default Speakers"));
        assert!(!cold_eff.input_enabled);
        assert_eq!(cold_eff.input_device, None);
        assert_eq!(cold_eff.input_channels, None);
        assert!(!cold_handles.input.is_enabled());
        assert_eq!(
            cold_shared.default_mic_opens.load(Ordering::Relaxed),
            0,
            "cold-launch fallback must NEVER silently arm the default microphone"
        );
        drop(cold_handles);

        // Part B2: Cold-launch failure during input stream open (after output probe succeeded)
        // -> falls back to default Shared output-only with input strictly OFF.
        let cold_shared_2 = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-def", "Default Speakers", 2, true),
                make_input_device("in-def", "Default Laptop Mic", 1, true),
            ],
        ));
        let cold_registry_2 = BackendRegistry::from_providers(
            vec![Arc::clone(&cold_shared_2) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let missing_mic_opts = Options {
            output_device: Some("Default Speakers".into()),
            input_device: Some("Unplugged USB Mic".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (cold_handles_2, _) = start_session_with_registry::<MockEnginePlugin>(
            &missing_mic_opts,
            None,
            cold_registry_2,
            false,
        )
        .expect("cold launch with missing input must fall back to output-only");
        let st2 = cold_handles_2.runtime_state();
        assert!(st2.fallback_active);
        assert!(
            st2.last_switch_error
                .as_deref()
                .is_some_and(|e| e.contains("Unplugged USB Mic")),
            "exact input failure reason must be surfaced: {:?}",
            st2.last_switch_error
        );
        let eff2 = st2.effective.as_ref().expect("fallback output running");
        assert_eq!(eff2.output_device.as_deref(), Some("Default Speakers"));
        assert!(!eff2.input_enabled);
        assert_eq!(eff2.input_channels, None);
        assert!(!cold_handles_2.input.is_enabled());
        assert_eq!(
            cold_shared_2.default_mic_opens.load(Ordering::Relaxed),
            0,
            "input-open cold-launch failure must NEVER silently arm the default microphone"
        );
    }

    #[test]
    fn custom_backend_provider_registers_in_catalog_runs_duplex_and_rolls_back() {
        struct UnregisterGuard(&'static str);
        impl Drop for UnregisterGuard {
            fn drop(&mut self) {
                let _ = unregister_audio_backend(self.0);
            }
        }

        const CUSTOM_ID: &str = "custom-duplex-test";
        let _globals = lock(&TEST_GLOBALS);
        let custom = Arc::new(FakeBackendProvider::new(
            CUSTOM_ID,
            "Custom Duplex",
            AudioBackendAvailability::Available,
            true,
            false,
            vec![make_duplex_device("duplex-1", "Pro Duplex 4x4", 4, 4)],
        ));
        custom
            .behavior
            .lock()
            .unwrap()
            .fail_outputs
            .push(("Missing Duplex".into(), "duplex device busy".into()));

        register_audio_backend(Arc::clone(&custom) as Arc<dyn StandaloneAudioBackendProvider>);
        let _guard = UnregisterGuard(CUSTOM_ID);

        // 1. Registered custom backend appears seamlessly in public AudioCatalog
        //    with zero stream opens / zero DLL loads during passive inspection.
        let catalog = inspect_audio_catalog(Some(CUSTOM_ID));
        assert_eq!(catalog.selected_backend.as_deref(), Some(CUSTOM_ID));
        let entry = catalog.backend(CUSTOM_ID).expect("custom backend present");
        assert!(entry.coupled_duplex);
        assert!(entry.availability.is_available());
        assert_eq!(catalog.duplex_devices().count(), 1);
        let dev = catalog
            .find_device("duplex-1")
            .expect("duplex device present");
        assert_eq!((dev.input_channels, dev.output_channels), (4, 4));
        assert!(dev.has_control_panel);
        assert_eq!(custom.stream_opens.load(Ordering::Relaxed), 0);
        assert_eq!(custom.dll_loads.load(Ordering::Relaxed), 0);

        // 2. Control panel hook dispatches cleanly to the registered provider.
        open_device_control_panel(CUSTOM_ID, "duplex-1").expect("open control panel");
        assert_eq!(custom.control_panel_opens.load(Ordering::Relaxed), 1);

        // 3. End-to-end duplex selection, live duplex audio callback (0 allocs),
        //    and rollback on switch failure.
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![make_output_device("shared-out", "Shared Out", 2, true)],
        ));
        let registry = BackendRegistry::from_providers(
            vec![
                Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>,
                Arc::clone(&custom) as Arc<dyn StandaloneAudioBackendProvider>,
            ],
            Some("shared".into()),
        );
        let launch_opts = Options {
            audio_api: Some(CUSTOM_ID.into()),
            output_device: Some("Pro Duplex 4x4".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            sample_rate: Some(48_000),
            buffer_size: Some(128),
            ..Options::default()
        };
        let (handles, opened) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts, None, registry, false)
                .expect("launch on custom duplex backend");
        assert_eq!(opened.api, "Custom Duplex");
        assert_eq!(opened.backend_id, CUSTOM_ID);
        assert_eq!(opened.output_channels, 4);
        assert_eq!(opened.input_channels, Some(4));

        let st = handles.runtime_state();
        let eff = st.effective.as_ref().unwrap();
        assert!(eff.coupled_duplex);
        assert!(eff.input_enabled);
        assert_eq!(eff.input_channels, Some(4));
        assert_eq!(eff.output_channels, 4);

        // Invoke coupled duplex callback with known input samples and verify
        // zero allocations + passthrough reaches output channels 0..2.
        let duplex_in = vec![0.25f32, -0.5, 0.0, 0.0, 0.75, -0.25, 0.0, 0.0];
        let mut duplex_out = vec![0.0f32; 2 * 4];
        let ((), allocs) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            custom.invoke_active_callback(Some(&duplex_in), 4, &mut duplex_out);
        });
        assert_eq!(allocs, 0, "duplex callback must allocate zero bytes");
        assert_eq!(
            duplex_out,
            vec![0.25, -0.5, 0.0, 0.0, 0.75, -0.25, 0.0, 0.0]
        );

        // Toggle input OFF on the duplex backend -> input strictly off.
        handles
            .input
            .set_enabled(false)
            .expect("disable duplex input");
        let off_state = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 2);
        let eff_off = off_state.effective.as_ref().unwrap();
        assert!(!eff_off.input_enabled);
        assert_eq!(eff_off.input_channels, None);

        // Switch to failing duplex device -> rolls back cleanly to Pro Duplex 4x4.
        handles
            .output
            .set_device(Some("Missing Duplex".into()))
            .expect("submit failing duplex switch");
        let rolled = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 3);
        assert_eq!(
            rolled.last_switch_error.as_deref(),
            Some("duplex device busy")
        );
        let eff_rolled = rolled.effective.as_ref().unwrap();
        assert_eq!(eff_rolled.backend_id, CUSTOM_ID);
        assert_eq!(eff_rolled.output_device.as_deref(), Some("Pro Duplex 4x4"));
        assert!(!eff_rolled.input_enabled);
    }

    struct ClearGlobalCallbacksGuard;
    impl Drop for ClearGlobalCallbacksGuard {
        fn drop(&mut self) {
            *lock(&AUDIO_OPENED) = None;
            *lock(&AUDIO_STATE_CHANGED) = None;
        }
    }

    #[test]
    fn stale_switch_mid_input_open_and_mid_start_never_mutates_live_or_request() {
        let _globals = lock(&TEST_GLOBALS);
        // Part 1 (A3.1): superseding during `open_input_stream` never starts
        // the stale input stream and commits the newer input cleanly.
        let input_gate = Arc::new(BlockingGate::new());
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Device A", 2, true),
                make_input_device("in-a", "Mic A", 2, true),
                make_input_device("in-slow", "Slow Mic B", 2, false),
                make_input_device("in-c", "Mic C", 2, false),
            ],
        ));
        shared.behavior.lock().unwrap().gate_input =
            Some(("Slow Mic B".into(), Arc::clone(&input_gate)));

        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let launch_opts = Options {
            output_device: Some("Device A".into()),
            input_device: Some("Mic A".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, _) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts, None, registry, false)
                .expect("launch Device A + Mic A");

        handles
            .input
            .set_device(Some("Slow Mic B".into()))
            .expect("submit gen 2");
        assert!(
            input_gate.wait_entered(),
            "worker must enter Slow Mic B open"
        );
        handles
            .input
            .set_device(Some("Mic C".into()))
            .expect("submit gen 3");
        input_gate.release();

        let st = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 3);
        let eff = st.effective.as_ref().unwrap();
        assert_eq!(eff.input_device.as_deref(), Some("Mic C"));
        assert!(eff.input_enabled);
        let started = shared.started_log.lock().unwrap().clone();
        assert!(
            !started.iter().any(|name| name == "Slow Mic B"),
            "stale Slow Mic B must never start playing; started={started:?}"
        );
        drop(handles);

        // Part 2 (A3.1): superseding DURING `output.start()` hits
        // `SwitchCoordinator::commit_completion` RejectedStale, drops the stale
        // stream without mutating `self.live` or `self.request`, so a following
        // failing switch rolls back to true last-good `Device A` (NOT `Slow Start B`).
        let start_gate = Arc::new(BlockingGate::new());
        let shared2 = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Device A", 2, true),
                make_output_device("out-b", "Slow Start B", 2, false),
                make_output_device("out-c", "Broken C", 2, false),
            ],
        ));
        {
            let mut b = shared2.behavior.lock().unwrap();
            b.gate_start = Some(("Slow Start B".into(), Arc::clone(&start_gate)));
            b.fail_outputs
                .push(("Broken C".into(), "Broken C unavailable".into()));
        }

        let registry2 = BackendRegistry::from_providers(
            vec![Arc::clone(&shared2) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles2, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry2,
            false,
        )
        .expect("launch Device A");

        handles2
            .output
            .set_device(Some("Slow Start B".into()))
            .expect("submit gen 2");
        assert!(
            start_gate.wait_entered(),
            "worker must enter Slow Start B start()"
        );
        handles2
            .output
            .set_device(Some("Broken C".into()))
            .expect("submit gen 3");
        start_gate.release();

        let rolled = wait_for_state(&handles2, |s| !s.switching && s.switch_generation == 3);
        assert_eq!(
            rolled.last_switch_error.as_deref(),
            Some("Broken C unavailable")
        );
        assert_eq!(
            rolled
                .effective
                .as_ref()
                .and_then(|e| e.output_device.as_deref()),
            Some("Device A"),
            "rollback must restore true last-good Device A, never stale Slow Start B"
        );
    }

    #[test]
    fn sequential_set_device_then_set_enabled_composes_and_notifies_superseded() {
        let _globals = lock(&TEST_GLOBALS);
        let _clear = ClearGlobalCallbacksGuard;

        let opened_events: Arc<Mutex<Vec<Result<AudioOpened, String>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&opened_events);
        on_audio_opened(move |res| {
            events_cb.lock().unwrap().push(res);
        });

        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-studio", "Studio Out", 2, true),
                make_input_device("in-def", "Default Laptop Mic", 1, true),
                make_input_device("in-iface", "Interface", 2, false),
            ],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry,
            false,
        )
        .expect("launch with input disabled");
        assert!(!handles.input.is_enabled());

        // Immediately issue `set_device("Interface")` followed by `set_enabled(true)`.
        handles
            .input
            .set_device(Some("Interface".into()))
            .expect("submit set_device");
        handles.input.set_enabled(true).expect("submit set_enabled");

        let final_state = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 3);
        let eff = final_state.effective.as_ref().expect("stream active");
        assert!(eff.input_enabled);
        assert_eq!(eff.input_device.as_deref(), Some("Interface"));
        assert_eq!(
            shared.default_mic_opens.load(Ordering::Relaxed),
            0,
            "sequential set_device + set_enabled must NEVER open default mic"
        );

        // Wait briefly for both terminal `on_audio_opened` callbacks to arrive.
        let deadline = Instant::now() + Duration::from_secs(2);
        while opened_events.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let events = opened_events.lock().unwrap().clone();
        assert_eq!(
            events.len(),
            2,
            "every submitted request must produce a terminal on_audio_opened callback: {events:?}"
        );
        // Either gen 2 completed on Interface before gen 3 arrived, or gen 2 was
        // superseded and coalesced with gen 3 — in both cases gen 3 MUST be Ok on Interface,
        // and any Err MUST be an explicit superseded notification.
        if let Err(err) = &events[0] {
            assert!(
                err.contains("superseded"),
                "superseded callback must report superseded error, got: {err}"
            );
        }
        let final_opened = events[1]
            .as_ref()
            .expect("final composed request must succeed");
        assert_eq!(final_opened.input_device.as_deref(), Some("Interface"));
        assert_eq!(final_opened.input_channels, Some(2));
    }

    #[test]
    fn switch_coordinator_concurrent_begin_switch_keeps_pending_generation_monotonic() {
        let coord = Arc::new(SwitchCoordinator::new());
        let threads = 8usize;
        let iters = 200usize;
        let mut join_handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let c = Arc::clone(&coord);
            join_handles.push(std::thread::spawn(move || {
                let mut seen = Vec::with_capacity(iters);
                let mut last_pending = 0u64;
                for _ in 0..iters {
                    let g = c.begin_switch();
                    seen.push(g);
                    let snap = c.snapshot();
                    assert!(
                        snap.pending_generation >= g,
                        "pending_generation {} must never regress below reserved generation {}",
                        snap.pending_generation,
                        g
                    );
                    assert!(
                        snap.pending_generation >= last_pending,
                        "pending_generation regressed from {last_pending} to {}",
                        snap.pending_generation
                    );
                    last_pending = snap.pending_generation;
                }
                seen
            }));
        }
        let mut all_gens = Vec::with_capacity(threads * iters);
        for h in join_handles {
            all_gens.extend(h.join().unwrap());
        }
        all_gens.sort_unstable();
        let expected: Vec<u64> = (1..=(threads * iters) as u64).collect();
        assert_eq!(all_gens, expected);
        let final_snap = coord.snapshot();
        assert_eq!(final_snap.pending_generation, (threads * iters) as u64);
        assert!(final_snap.switching);
    }

    #[test]
    fn cold_launch_state_callback_observes_registered_global_session() {
        let _globals = lock(&TEST_GLOBALS);
        let _clear = ClearGlobalCallbacksGuard;

        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Launch Out", 2, true),
                make_output_device("out-b", "Switched Out", 2, false),
            ],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );

        let observed_runtime_some = Arc::new(AtomicBool::new(false));
        let reentrant_switch_ok = Arc::new(AtomicBool::new(false));
        let observed_cb = Arc::clone(&observed_runtime_some);
        let switch_cb = Arc::clone(&reentrant_switch_ok);
        on_audio_state_changed(move |snap| {
            if snap.switch_generation == 1 {
                if audio_runtime_state().is_some() {
                    observed_cb.store(true, Ordering::Release);
                }
                if request_audio_switch(AudioSwitchRequest {
                    output_device: Some("Switched Out".into()),
                    ..AudioSwitchRequest::default()
                })
                .is_ok()
                {
                    switch_cb.store(true, Ordering::Release);
                }
            }
        });

        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry,
            true,
        )
        .expect("cold launch with global session registration");
        assert!(
            observed_runtime_some.load(Ordering::Acquire),
            "on_audio_state_changed during cold launch must see audio_runtime_state().is_some()"
        );
        assert!(
            reentrant_switch_ok.load(Ordering::Acquire),
            "request_audio_switch() inside initial cold-launch callback must succeed"
        );
        let switched = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 2);
        assert_eq!(
            switched
                .effective
                .as_ref()
                .and_then(|e| e.output_device.as_deref()),
            Some("Switched Out")
        );
        assert!(audio_runtime_state().is_some());
        drop(handles);
        assert!(audio_runtime_state().is_none());
    }

    #[test]
    fn registry_post_startup_registration_and_reentrant_descriptor_drop_safety() {
        const REENTRANT_ID: &str = "reentrant-lock-test";
        struct ReentrantProvider {
            id: &'static str,
            in_descriptor: AtomicBool,
            descriptor_reentries: Arc<AtomicUsize>,
            drop_reentries: Arc<AtomicUsize>,
        }
        impl Drop for ReentrantProvider {
            fn drop(&mut self) {
                let _ = list_audio_backends();
                self.drop_reentries.fetch_add(1, Ordering::Relaxed);
            }
        }
        impl StandaloneAudioBackendProvider for ReentrantProvider {
            fn descriptor(&self) -> AudioBackendEntry {
                if !self.in_descriptor.swap(true, Ordering::AcqRel) {
                    let _ = list_audio_backends();
                    self.descriptor_reentries.fetch_add(1, Ordering::Relaxed);
                    self.in_descriptor.store(false, Ordering::Release);
                }
                AudioBackendEntry {
                    api: AudioApi::from_id(self.id),
                    id: self.id.to_owned(),
                    display_name: "Reentrant Test".to_owned(),
                    availability: AudioBackendAvailability::Available,
                    coupled_duplex: false,
                    is_default: false,
                    fixed_clock: false,
                }
            }
            fn api_static_name(&self) -> &'static str {
                "Reentrant Test"
            }
            fn enumerate_devices(&self) -> Result<Vec<AudioDeviceEntry>, String> {
                Ok(Vec::new())
            }
            fn probe_output_config(
                &self,
                _req: &BackendStreamRequest,
            ) -> Result<NegotiatedStreamConfig, String> {
                Err("unused".into())
            }
            fn open_output_stream(
                &self,
                _req: &BackendStreamRequest,
                _build_callback: StandaloneCallbackFactory<'_>,
            ) -> Result<Box<dyn StandaloneAudioStream>, String> {
                Err("unused".into())
            }
        }

        // Part 1 (A4.1): register a provider AFTER worker startup and switch to it.
        let _globals = lock(&TEST_GLOBALS);
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![make_output_device("out-a", "Shared Out", 2, true)],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry.clone(),
            false,
        )
        .expect("launch on shared");

        let late_pro = Arc::new(FakeBackendProvider::new(
            "late-pro",
            "Late Pro",
            AudioBackendAvailability::Available,
            true,
            false,
            vec![make_duplex_device("late-1", "Late Duplex 2x2", 2, 2)],
        ));
        registry
            .register_isolated(Arc::clone(&late_pro) as Arc<dyn StandaloneAudioBackendProvider>);

        let patch = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                backend_id: Some("late-pro".into()),
                output_device: Some("Late Duplex 2x2".into()),
                input_enabled: Some(true),
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .expect("late-registered provider must validate cleanly");
        handles
            .output
            .engine
            .submit_reconfigure(patch)
            .expect("submit switch to late-registered provider");

        let switched = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 2);
        assert_eq!(switched.last_switch_error, None);
        let eff = switched.effective.as_ref().expect("late-pro running");
        assert_eq!(eff.backend_id, "late-pro");
        assert_eq!(eff.output_device.as_deref(), Some("Late Duplex 2x2"));
        assert!(eff.input_enabled);
        drop(handles);

        // Part 2 (A4.1): reentrant `descriptor()` and `Drop` calling
        // `list_audio_backends()` must never deadlock on `EXTERNAL_BACKENDS`.
        let desc_count = Arc::new(AtomicUsize::new(0));
        let drop_count = Arc::new(AtomicUsize::new(0));
        register_audio_backend(Arc::new(ReentrantProvider {
            id: REENTRANT_ID,
            in_descriptor: AtomicBool::new(false),
            descriptor_reentries: Arc::clone(&desc_count),
            drop_reentries: Arc::clone(&drop_count),
        }));
        // Replacing an existing entry drops the old Arc outside the lock.
        register_audio_backend(Arc::new(ReentrantProvider {
            id: REENTRANT_ID,
            in_descriptor: AtomicBool::new(false),
            descriptor_reentries: Arc::clone(&desc_count),
            drop_reentries: Arc::clone(&drop_count),
        }));
        assert_eq!(drop_count.load(Ordering::Relaxed), 1);
        assert!(unregister_audio_backend(REENTRANT_ID));
        assert_eq!(drop_count.load(Ordering::Relaxed), 2);
        assert!(desc_count.load(Ordering::Relaxed) >= 2);
    }

    #[test]
    fn duplex_eight_in_two_out_preserves_all_capture_channels_zero_alloc() {
        let _globals = lock(&TEST_GLOBALS);
        let custom = Arc::new(FakeBackendProvider::new(
            "duplex-8x2",
            "Duplex 8x2",
            AudioBackendAvailability::Available,
            true,
            true,
            vec![make_duplex_device("dup-8x2", "Interface 8x2", 8, 2)],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&custom) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("duplex-8x2".into()),
        );
        let opts = Options {
            audio_api: Some("duplex-8x2".into()),
            output_device: Some("Interface 8x2".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, opened) =
            start_session_with_registry::<MockEnginePlugin>(&opts, None, registry, false)
                .expect("launch 8-in / 2-out duplex");
        assert_eq!(opened.input_channels, Some(8));
        assert_eq!(opened.output_channels, 2);

        // Route hardware inputs 5-6 (`Stereo { base: 4 }`) to the stereo plugin.
        handles
            .input
            .set_channel_route(ChannelRoute::Stereo { base: 4 });
        // 2 frames x 8 capture channels.
        let duplex_in = vec![
            0.0, 0.0, 0.0, 0.0, 0.35, -0.45, 0.0, 0.9, // frame 0
            0.0, 0.0, 0.0, 0.0, 0.65, -0.75, 0.0, -0.8, // frame 1
        ];
        let mut duplex_out = vec![0.0f32; 2 * 2];
        let ((), allocs) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            custom.invoke_active_callback(Some(&duplex_in), 8, &mut duplex_out);
        });
        assert_eq!(
            allocs, 0,
            "8-in/2-out duplex callback must allocate zero bytes"
        );
        assert_eq!(duplex_out, vec![0.35, -0.45, 0.65, -0.75]);

        // Route hardware input 8 (`Mono { base: 7 }`) to both plugin inputs.
        handles
            .input
            .set_channel_route(ChannelRoute::Mono { base: 7 });
        let mut mono_out = vec![0.0f32; 2 * 2];
        let ((), allocs_mono) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            custom.invoke_active_callback(Some(&duplex_in), 8, &mut mono_out);
        });
        assert_eq!(allocs_mono, 0);
        assert_eq!(mono_out, vec![0.9, 0.9, -0.8, -0.8]);
    }

    #[test]
    fn direct_route_zero_fills_trailing_incomplete_frame_samples() {
        let bufs = vec![vec![0.25f32, 0.5], vec![-0.25, -0.5]];
        // 2 stereo frames = 4 samples, plus 1 trailing incomplete sample poisoned with 99.0.
        let mut data = vec![99.0f32; 5];
        write_output_to_device(
            &mut data,
            2,
            2,
            &bufs,
            true,
            ChannelRoute::Direct,
            #[cfg(feature = "playback")]
            None,
        );
        assert_eq!(data, vec![0.25, -0.25, 0.5, -0.5, 0.0]);
    }

    #[test]
    fn unconfirmed_buffer_size_stays_none_until_observed_in_callbacks() {
        let _globals = lock(&TEST_GLOBALS);
        let cpal_like = Arc::new(FakeBackendProvider::new(
            "cpal-like",
            "CPAL-like",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![make_output_device("out-1", "ALSA-like Out", 2, true)],
        ));
        cpal_like.behavior.lock().unwrap().report_unconfirmed_buffer = true;

        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&cpal_like) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("cpal-like".into()),
        );
        let opts = Options {
            sample_rate: Some(48_000),
            buffer_size: Some(256),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, opened) =
            start_session_with_registry::<MockEnginePlugin>(&opts, None, registry, false)
                .expect("launch with unconfirmed period");
        assert_eq!(opened.requested_buffer_frames, Some(256));
        assert_eq!(opened.effective_buffer_frames, None);

        let before_cb = handles.runtime_state();
        assert_eq!(before_cb.requested_buffer_frames, Some(256));
        assert_eq!(before_cb.effective_buffer_frames, None);
        assert_eq!(before_cb.measured_period_frames, None);
        assert_eq!(before_cb.measured_period_ms, None);

        // Drive an actual 192-frame callback (simulating ALSA set_period_size_near rounding).
        let mut out = vec![0.0f32; 192 * 2];
        cpal_like.invoke_active_callback(None, 0, &mut out);

        let after_cb = handles.runtime_state();
        assert_eq!(after_cb.measured_period_frames, Some(192));
        assert_eq!(after_cb.effective_buffer_frames, Some(192));
        let expected_ms = period_ms(192, 48_000);
        assert!((after_cb.measured_period_ms.unwrap() - expected_ms).abs() < 1e-6);
    }

    #[test]
    fn catalog_preserves_enumeration_errors_disjoint_buffer_ranges_and_cpal_control_panel_flag() {
        // 1 (A1.1): Enumeration error turns backend Unavailable { reason } instead
        // of silently reporting Available with an empty device list.
        let failing_enum = Arc::new(FakeBackendProvider::new(
            "broken-enum",
            "Broken Enum",
            AudioBackendAvailability::Available,
            false,
            true,
            Vec::new(),
        ));
        failing_enum.behavior.lock().unwrap().fail_enumerate =
            Some("audio daemon socket refused".into());
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&failing_enum) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("broken-enum".into()),
        );
        let catalog = registry.inspect_catalog(Some("broken-enum"));
        assert_eq!(catalog.devices, Vec::<AudioDeviceEntry>::new());
        assert_eq!(
            catalog
                .backend("broken-enum")
                .unwrap()
                .availability
                .unavailable_reason(),
            Some("audio daemon socket refused")
        );

        // 2 (A1.1): Disjoint CPAL buffer-frame ranges (64..=64 and 512..=512) are
        // preserved as two ranges without fabricating support for 256 in between.
        let r64 = cpal::SupportedStreamConfigRange::new(
            2,
            48_000,
            48_000,
            cpal::SupportedBufferSize::Range { min: 64, max: 64 },
            cpal::SampleFormat::F32,
        );
        let r512 = cpal::SupportedStreamConfigRange::new(
            2,
            48_000,
            48_000,
            cpal::SupportedBufferSize::Range { min: 512, max: 512 },
            cpal::SampleFormat::F32,
        );
        let (ch, support) = collect_rate_period_support(&[r512, r64], None);
        assert_eq!(ch, 2);
        assert_eq!(support.buffer_frame_range, None);
        assert_eq!(
            support.buffer_frame_ranges,
            vec![
                BufferFrameRange {
                    min_frames: 64,
                    max_frames: 64,
                    granularity: None,
                },
                BufferFrameRange {
                    min_frames: 512,
                    max_frames: 512,
                    granularity: None,
                },
            ]
        );
        assert!(support.supports_buffer_frames(64));
        assert!(support.supports_buffer_frames(512));
        assert!(!support.supports_buffer_frames(256));
        assert_eq!(support.supported_buffer_frames, vec![64, 512]);
    }

    #[test]
    fn stale_abort_preserves_and_restores_last_good_audio_and_capture() {
        let _globals = lock(&TEST_GLOBALS);
        // Part 1 (A3.1): different non-duplex device preserves old live + capture
        // across stale abort even if the superseding command fails validation.
        let gate1 = Arc::new(BlockingGate::new());
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Device A", 2, true),
                make_output_device("out-b", "Slow Device B", 2, false),
                make_input_device("in-a", "Mic A", 2, true),
            ],
        ));
        shared.behavior.lock().unwrap().gate_output =
            Some(("Slow Device B".into(), Arc::clone(&gate1)));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let launch_opts = Options {
            output_device: Some("Device A".into()),
            input_device: Some("Mic A".into()),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, _) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts, None, registry, false)
                .expect("launch Device A + Mic A");
        assert!(handles.input.is_enabled());

        handles
            .output
            .set_device(Some("Slow Device B".into()))
            .expect("submit gen 2");
        assert!(gate1.wait_entered(), "worker must enter Slow Device B open");

        // Supersede with an invalid bus-layout command so `check_layout` fails.
        handles
            .output
            .engine
            .submit(|generation| EngineCmd::Layout {
                generation,
                index: 99,
            })
            .expect("submit invalid layout gen 3");
        gate1.release();

        let st = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 3);
        assert!(st.last_switch_error.is_some());
        assert!(
            handles.input.is_enabled(),
            "capture must remain active after stale abort + invalid layout"
        );
        let eff = st.effective.as_ref().expect("last-good stream preserved");
        assert_eq!(eff.output_device.as_deref(), Some("Device A"));
        assert_eq!(eff.input_device.as_deref(), Some("Mic A"));
        assert!(eff.input_enabled);
        drop(handles);

        // Part 2 (A3.1): coupled duplex (where hardware must close before reopen)
        // restores last-good duplex stream + capture cleanly on stale abort.
        let gate2 = Arc::new(BlockingGate::new());
        let duplex = Arc::new(FakeBackendProvider::new(
            "duplex-pro",
            "Duplex Pro",
            AudioBackendAvailability::Available,
            true,
            true,
            vec![make_duplex_device("dup-1", "Pro Duplex 4x4", 4, 4)],
        ));
        let registry2 = BackendRegistry::from_providers(
            vec![Arc::clone(&duplex) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("duplex-pro".into()),
        );
        let launch_opts2 = Options {
            audio_api: Some("duplex-pro".into()),
            output_device: Some("Pro Duplex 4x4".into()),
            sample_rate: Some(48_000),
            input_enabled: Some(true),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles2, _) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts2, None, registry2, false)
                .expect("launch duplex with capture");
        assert!(handles2.input.is_enabled());

        // Arm gate for the reopen at 96 kHz, then supersede with invalid layout.
        duplex.behavior.lock().unwrap().gate_output =
            Some(("Pro Duplex 4x4".into(), Arc::clone(&gate2)));
        let patch96 = AudioPatch {
            api: Some("duplex-pro".into()),
            output_device: Some("Pro Duplex 4x4".into()),
            sample_rate: Some(96_000),
            input_enabled: Some(true),
            ..AudioPatch::default()
        };
        handles2
            .output
            .engine
            .submit_reconfigure(patch96)
            .expect("submit 96k reopen gen 2");
        assert!(gate2.wait_entered(), "worker must enter duplex 96k reopen");

        // Disarm gate before releasing so the restore of 48k does not re-block.
        duplex.behavior.lock().unwrap().gate_output = None;
        handles2
            .output
            .engine
            .submit(|generation| EngineCmd::Layout {
                generation,
                index: 99,
            })
            .expect("submit invalid layout gen 3");
        gate2.release();

        let st2 = wait_for_state(&handles2, |s| !s.switching && s.switch_generation == 3);
        assert!(st2.last_switch_error.is_some());
        assert!(
            handles2.input.is_enabled(),
            "duplex capture must be restored after stale abort when old stream had to close first"
        );
        let eff2 = st2.effective.as_ref().expect("duplex stream restored");
        assert_eq!(eff2.output_device.as_deref(), Some("Pro Duplex 4x4"));
        assert_eq!(eff2.effective_sample_rate, 48_000);
        assert!(eff2.input_enabled);
        assert_eq!(eff2.input_channels, Some(4));
    }

    #[test]
    fn reversed_and_concurrent_generation_enqueue_completes_latest_generation() {
        let _globals = lock(&TEST_GLOBALS);
        // Part 1 (A3.2): even if generations 4 and 3 arrive out of order on the
        // channel while the worker is busy, sorting + max-generation tracking
        // ensures generation 4 executes and completes without stranding.
        let gate = Arc::new(BlockingGate::new());
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Device A", 2, true),
                make_output_device("out-gate", "Gate Out", 2, false),
                make_output_device("out-b", "Device B", 2, false),
                make_output_device("out-c", "Device C", 2, false),
            ],
        ));
        shared.behavior.lock().unwrap().gate_output = Some(("Gate Out".into(), Arc::clone(&gate)));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry,
            false,
        )
        .expect("launch Device A");

        // Block worker in gen 2 (`Gate Out`).
        handles
            .output
            .set_device(Some("Gate Out".into()))
            .expect("submit gen 2");
        assert!(gate.wait_entered(), "worker must enter Gate Out");

        // Reserve gen 3 and gen 4, then deliberately enqueue gen 4 BEFORE gen 3!
        let g3 = handles.output.engine.coordinator.begin_switch();
        let g4 = handles.output.engine.coordinator.begin_switch();
        assert_eq!((g3, g4), (3, 4));
        handles
            .output
            .engine
            .send(EngineCmd::OutputDevice {
                generation: g4,
                name: Some("Device C".into()),
            })
            .expect("send gen 4 first");
        handles
            .output
            .engine
            .send(EngineCmd::OutputDevice {
                generation: g3,
                name: Some("Device B".into()),
            })
            .expect("send gen 3 second");
        gate.release();

        let st = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 4);
        assert_eq!(st.pending_generation, 4);
        assert_eq!(
            st.effective
                .as_ref()
                .and_then(|e| e.output_device.as_deref()),
            Some("Device C"),
            "highest generation (4 -> Device C) must win and complete cleanly"
        );

        // Part 2 (A3.2): concurrent multi-threaded `Engine::submit` calls never
        // stall `pending_generation` or leave the worker switching forever.
        let mut threads = Vec::new();
        for tid in 0..6usize {
            let out = handles.output.clone();
            threads.push(std::thread::spawn(move || {
                for step in 0..10usize {
                    let target = if (tid + step).is_multiple_of(2) {
                        "Device A"
                    } else {
                        "Device C"
                    };
                    out.set_device(Some(target.into()))
                        .expect("concurrent submit");
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        let latest = handles.output.engine.coordinator.latest_generation();
        let settled = wait_for_state(&handles, |s| !s.switching && s.switch_generation == latest);
        assert_eq!(settled.pending_generation, latest);
        assert_eq!(settled.last_switch_error, None);
    }

    #[test]
    fn failed_open_racing_with_supersession_emits_superseded_and_preserves_pending_target() {
        let _globals = lock(&TEST_GLOBALS);
        let _clear = ClearGlobalCallbacksGuard;

        let opened_events: Arc<Mutex<Vec<Result<AudioOpened, String>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&opened_events);
        on_audio_opened(move |res| {
            events_cb.lock().unwrap().push(res);
        });

        let gate = Arc::new(BlockingGate::new());
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-studio", "Studio Out", 2, true),
                make_output_device("out-good", "Good Out", 2, false),
                make_output_device("out-fail", "Slow Failing Out", 2, false),
                make_input_device("in-def", "Default Laptop Mic", 1, true),
                make_input_device("in-iface", "Interface", 2, false),
            ],
        ));
        {
            let mut b = shared.behavior.lock().unwrap();
            b.gate_output = Some(("Slow Failing Out".into(), Arc::clone(&gate)));
            b.fail_outputs.push((
                "Slow Failing Out".into(),
                "Slow Failing Out hardware fault".into(),
            ));
        }

        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry,
            false,
        )
        .expect("launch Studio Out");

        // Gen 2: requests Slow Failing Out + Interface mic (enabled).
        let patch = AudioPatch {
            output_device: Some("Slow Failing Out".into()),
            input_device: Some("Interface".into()),
            input_enabled: Some(true),
            ..AudioPatch::default()
        };
        handles
            .output
            .engine
            .submit_reconfigure(patch)
            .expect("submit failing gen 2");
        assert!(
            gate.wait_entered(),
            "worker must enter Slow Failing Out open"
        );

        // Gen 3 arrives BEFORE gen 2 fails open: partial update changing ONLY
        // output device to Good Out (must inherit Interface + input_enabled=true!).
        handles
            .output
            .set_device(Some("Good Out".into()))
            .expect("submit superseding gen 3");
        gate.release();

        let final_state = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 3);
        assert_eq!(final_state.last_switch_error, None);
        let eff = final_state.effective.as_ref().expect("Good Out running");
        assert_eq!(eff.output_device.as_deref(), Some("Good Out"));
        assert_eq!(eff.input_device.as_deref(), Some("Interface"));
        assert!(eff.input_enabled);
        assert_eq!(
            shared.default_mic_opens.load(Ordering::Relaxed),
            0,
            "default mic must never be armed"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while opened_events.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let events = opened_events.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "both gen 2 and gen 3 must emit callbacks");
        let gen2_err = events[0]
            .as_ref()
            .expect_err("superseded failing gen 2 must emit superseded Err");
        assert!(
            gen2_err.contains("superseded"),
            "gen 2 callback must report supersession, not rollback failure: {gen2_err}"
        );
        let gen3_ok = events[1]
            .as_ref()
            .expect("gen 3 must succeed on Good Out + Interface");
        assert_eq!(gen3_ok.output_device.as_deref(), Some("Good Out"));
        assert_eq!(gen3_ok.input_device.as_deref(), Some("Interface"));
    }

    #[test]
    fn stale_abort_stops_live_stream_before_prepare_and_restores_prepared_rate() {
        let _globals = lock(&TEST_GLOBALS);
        // Device A negotiates 48 kHz; Device B negotiates 44.1 kHz — both with
        // `requested_sample_rate = None` (Auto). Proves:
        // (a) `Plugin::prepare()` NEVER runs while Device A's output stream is live, and
        // (b) after stale rollback, Device A is running AND the plugin's prepared
        //     sample rate is restored to 48 kHz (never left stuck at 44.1 kHz).
        let dev_a = make_output_device("out-48k", "Device A 48k", 2, true);
        let mut dev_b = make_output_device("out-44k", "Device B 44k", 2, false);
        dev_b.support.default_sample_rate = Some(44_100);
        if let Some(s) = &mut dev_b.output_support {
            s.default_sample_rate = Some(44_100);
        }

        let start_gate = Arc::new(BlockingGate::new());
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![dev_a, dev_b],
        ));
        shared.behavior.lock().unwrap().gate_start =
            Some(("Device B 44k".into(), Arc::clone(&start_gate)));

        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let launch_opts = Options {
            output_device: Some("Device A 48k".into()),
            sample_rate: None,
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, opened) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts, None, registry, false)
                .expect("launch Device A @ 48k");
        assert_eq!(opened.effective_sample_rate, 48_000);
        assert_eq!(shared.live_outputs.load(Ordering::Acquire), 1);

        {
            let mut p = handles.plugin.lock().unwrap();
            assert_eq!(p.prepared_sample_rate, 48_000);
            p.live_counter = Some(Arc::clone(&shared.live_outputs));
        }

        // Gen 2: switch to Device B (still requested_sample_rate = None, but
        // Device B negotiates effective 44.1 kHz). Gate blocks in `start()`
        // AFTER `prepare(44_100)` has executed.
        handles
            .output
            .set_device(Some("Device B 44k".into()))
            .expect("submit gen 2");
        assert!(
            start_gate.wait_entered(),
            "worker must enter Device B start() after prepare(44_100)"
        );

        // Device A MUST already have been stopped before `prepare(44_100)` ran.
        {
            let p = handles.plugin.lock().unwrap();
            assert_eq!(p.prepared_sample_rate, 44_100);
            assert_eq!(
                p.live_at_prepare,
                vec![0],
                "Plugin::prepare() must NEVER run while a previous output stream is live"
            );
        }

        // Gen 3: supersede with an invalid layout so gen 2 aborts as Stale and
        // rollback must restore Device A AND re-prepare the plugin to 48 kHz.
        handles
            .output
            .engine
            .submit(|generation| EngineCmd::Layout {
                generation,
                index: 99,
            })
            .expect("submit invalid layout gen 3");
        start_gate.release();

        let st = wait_for_state(&handles, |s| !s.switching && s.switch_generation == 3);
        assert!(st.last_switch_error.is_some());
        let eff = st.effective.as_ref().expect("Device A restored");
        assert_eq!(eff.output_device.as_deref(), Some("Device A 48k"));
        assert_eq!(eff.effective_sample_rate, 48_000);
        assert_eq!(
            shared.live_outputs.load(Ordering::Acquire),
            1,
            "Device A must be running after stale rollback"
        );

        let p = handles.plugin.lock().unwrap();
        assert_eq!(
            p.prepared_sample_rate, 48_000,
            "plugin DSP preparation must be restored to 48 kHz after stale rollback"
        );
        assert_eq!(p.prepared_history, vec![48_000, 44_100, 48_000]);
        assert_eq!(
            p.live_at_prepare,
            vec![0, 0],
            "every prepare() call must observe zero live output callbacks"
        );
    }

    #[test]
    fn switch_request_auto_reset_clears_pinned_rate_and_buffer_and_coalesces() {
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Out A", 2, true),
                make_output_device("out-b", "Out B", 2, false),
            ],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );

        let pinned = AudioRequest {
            api: Some("shared".into()),
            output_device: Some("Out A".into()),
            sample_rate: Some(48_000),
            buffer_size: Some(256),
            ..AudioRequest::default()
        };

        // Reset buffer frames back to Auto while keeping sample rate pinned.
        let reset_buf = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                reset_buffer_frames: true,
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .expect("reset_buffer_frames patch");
        let after_reset_buf = pinned.patched(&reset_buf);
        assert_eq!(after_reset_buf.sample_rate, Some(48_000));
        assert_eq!(after_reset_buf.buffer_size, None);

        // Reset sample rate back to Auto while keeping buffer frames pinned.
        let reset_rate = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                reset_sample_rate: true,
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .expect("reset_sample_rate patch");
        let after_reset_rate = pinned.patched(&reset_rate);
        assert_eq!(after_reset_rate.sample_rate, None);
        assert_eq!(after_reset_rate.buffer_size, Some(256));

        // Explicit value wins over `reset_* = true` on the same request.
        let explicit_wins = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                sample_rate: Some(96_000),
                reset_sample_rate: true,
                buffer_frames: Some(128),
                reset_buffer_frames: true,
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .expect("explicit value wins over reset");
        assert!(!explicit_wins.reset_sample_rate);
        assert!(!explicit_wins.reset_buffer_size);
        let after_explicit = pinned.patched(&explicit_wins);
        assert_eq!(after_explicit.sample_rate, Some(96_000));
        assert_eq!(after_explicit.buffer_size, Some(128));

        // Coalescing permutations:
        // 1. Explicit -> Auto
        let p_explicit = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                sample_rate: Some(96_000),
                buffer_frames: Some(512),
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .unwrap();
        let p_auto = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                reset_sample_rate: true,
                reset_buffer_frames: true,
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .unwrap();
        let p_keep = AudioPatch::from_switch_request(
            AudioSwitchRequest {
                output_device: Some("Out B".into()),
                ..AudioSwitchRequest::default()
            },
            &registry,
        )
        .unwrap();

        let exp_to_auto = pinned.patched(&p_explicit).patched(&p_auto);
        assert_eq!(
            (exp_to_auto.sample_rate, exp_to_auto.buffer_size),
            (None, None)
        );

        // 2. Auto -> Explicit
        let auto_to_exp = pinned.patched(&p_auto).patched(&p_explicit);
        assert_eq!(
            (auto_to_exp.sample_rate, auto_to_exp.buffer_size),
            (Some(96_000), Some(512))
        );

        // 3. Auto -> Keep (must preserve Auto = None!)
        let auto_to_keep = pinned.patched(&p_auto).patched(&p_keep);
        assert_eq!(
            (auto_to_keep.sample_rate, auto_to_keep.buffer_size),
            (None, None)
        );
        assert_eq!(auto_to_keep.output_device.as_deref(), Some("Out B"));

        // 4. Keep -> Auto (keeps pinned values on first patch, then clears on Auto)
        let keep_to_auto = pinned.patched(&p_keep).patched(&p_auto);
        assert_eq!(
            (keep_to_auto.sample_rate, keep_to_auto.buffer_size),
            (None, None)
        );
        let keep_to_buf_auto = pinned.patched(&p_keep).patched(&reset_buf);
        assert_eq!(
            (keep_to_buf_auto.sample_rate, keep_to_buf_auto.buffer_size),
            (Some(48_000), None)
        );
        let keep_to_rate_auto = pinned.patched(&p_keep).patched(&reset_rate);
        assert_eq!(
            (keep_to_rate_auto.sample_rate, keep_to_rate_auto.buffer_size),
            (None, Some(256))
        );
    }

    #[test]
    fn switch_request_auto_reset_worker_end_to_end_and_queued_coalescing() {
        let _globals = lock(&TEST_GLOBALS);
        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Out A", 2, true),
                make_output_device("out-b", "Out B", 2, false),
            ],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );

        // End-to-end worker test: pinned 48k / 256 -> reset_buffer_frames ->
        // reset_sample_rate -> queued coalescing (Explicit -> Auto -> Keep).
        let launch_opts = Options {
            output_device: Some("Out A".into()),
            sample_rate: Some(48_000),
            buffer_size: Some(256),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, opened) = start_session_with_registry::<MockEnginePlugin>(
            &launch_opts,
            None,
            registry.clone(),
            false,
        )
        .expect("launch pinned 48k/256");
        assert_eq!(opened.requested_sample_rate, Some(48_000));
        assert_eq!(opened.requested_buffer_frames, Some(256));

        let g2 = handles
            .output
            .engine
            .submit_reconfigure(
                AudioPatch::from_switch_request(
                    AudioSwitchRequest {
                        output_device: Some("Out A".into()),
                        reset_buffer_frames: true,
                        ..AudioSwitchRequest::default()
                    },
                    &registry,
                )
                .unwrap(),
            )
            .expect("submit reset_buffer_frames");
        let st2 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g2);
        assert_eq!(st2.last_switch_error, None);
        assert_eq!(st2.requested_sample_rate, Some(48_000));
        assert_eq!(st2.requested_buffer_frames, None);

        let g3 = handles
            .output
            .engine
            .submit_reconfigure(
                AudioPatch::from_switch_request(
                    AudioSwitchRequest {
                        output_device: Some("Out A".into()),
                        reset_sample_rate: true,
                        ..AudioSwitchRequest::default()
                    },
                    &registry,
                )
                .unwrap(),
            )
            .expect("submit reset_sample_rate");
        let st3 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g3);
        assert_eq!(st3.last_switch_error, None);
        assert_eq!(st3.requested_sample_rate, None);
        assert_eq!(st3.requested_buffer_frames, None);

        // Coalesce queued switches behind a gate: Explicit(96k/512) -> Auto(buf) -> Keep(Out B).
        let gate = Arc::new(BlockingGate::new());
        shared.behavior.lock().unwrap().gate_output = Some(("Out A".into(), Arc::clone(&gate)));
        let _g4 = handles
            .output
            .engine
            .submit_reconfigure(
                AudioPatch::from_switch_request(
                    AudioSwitchRequest {
                        output_device: Some("Out A".into()),
                        sample_rate: Some(96_000),
                        buffer_frames: Some(512),
                        ..AudioSwitchRequest::default()
                    },
                    &registry,
                )
                .unwrap(),
            )
            .expect("submit gated explicit");
        assert!(gate.wait_entered());
        shared.behavior.lock().unwrap().gate_output = None;

        let _g5 = handles
            .output
            .engine
            .submit_reconfigure(
                AudioPatch::from_switch_request(
                    AudioSwitchRequest {
                        output_device: Some("Out A".into()),
                        reset_buffer_frames: true,
                        ..AudioSwitchRequest::default()
                    },
                    &registry,
                )
                .unwrap(),
            )
            .expect("submit coalesced reset buffer");
        let g6 = handles
            .output
            .engine
            .submit_reconfigure(
                AudioPatch::from_switch_request(
                    AudioSwitchRequest {
                        output_device: Some("Out B".into()),
                        ..AudioSwitchRequest::default()
                    },
                    &registry,
                )
                .unwrap(),
            )
            .expect("submit coalesced keep");
        gate.release();

        let st6 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g6);
        assert_eq!(st6.last_switch_error, None);
        assert_eq!(st6.requested_sample_rate, Some(96_000));
        assert_eq!(st6.requested_buffer_frames, None);
        assert_eq!(
            st6.effective
                .as_ref()
                .and_then(|e| e.output_device.as_deref()),
            Some("Out B")
        );
    }

    #[test]
    fn measured_callback_period_is_lock_free_monotonic_and_generation_tagged() {
        // Part 1: Direct SwitchCoordinator + AtomicMeasuredPeriod monotonicity &
        // generation-tag guarantees.
        let coord = SwitchCoordinator::new();
        assert_eq!(coord.measured_period(), None);

        let publisher = coord.measured_period_publisher();
        let g1 = coord.begin_switch();
        let g2 = coord.begin_switch();
        assert_eq!((g1, g2), (1, 2));

        // Publish gen 1, then update frames within the same generation.
        publisher.publish(g1, 256);
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 1,
                frames: 256,
            })
        );
        publisher.publish(g1, 128);
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 1,
                frames: 128,
            })
        );

        // Advance to gen 2: clears gen 1 frames and rejects late gen 1 writes.
        coord.advance_measured_generation_clear(g2);
        assert_eq!(coord.measured_period(), None);
        publisher.publish(g1, 512);
        assert_eq!(
            coord.measured_period(),
            None,
            "stale gen 1 callback must never overwrite gen 2 floor"
        );

        // Publish gen 2 frames; late gen 1 cannot overwrite it, and
        // `advance_measured_generation_clear(g2)` preserves already-published gen 2 frames.
        publisher.publish(g2, 192);
        publisher.publish(g1, 64);
        coord.advance_measured_generation_clear(g2);
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 2,
                frames: 192,
            })
        );

        // Retagging kept stream gen 2 -> gen 3 preserves 192; retagging from a
        // mismatched expected_old_gen clears frames while advancing the floor.
        let g3 = coord.begin_switch();
        coord.retag_measured_generation(g2, g3);
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 3,
                frames: 192,
            })
        );
        let g4 = coord.begin_switch();
        coord.retag_measured_generation(g1, g4);
        assert_eq!(coord.measured_period(), None);
        assert!(!publisher.publish(g3, 192));
        assert_eq!(coord.measured_period(), None);
    }

    #[test]
    fn measured_callback_period_rejects_unrepresentable_boundaries() {
        // Zero and out-of-range inputs must be rejected explicitly (no silent
        // clamping or generation aliasing).
        assert_eq!(pack_measured_period(0, 256), None);
        assert_eq!(pack_measured_period(1, 0), None);
        assert_eq!(pack_measured_period(MEASURED_MAX_GENERATION + 1, 256), None);
        assert_eq!(pack_measured_period(u64::MAX, 256), None);
        assert_eq!(
            pack_measured_period(1, MEASURED_MAX_PACKED_FRAMES + 1),
            None
        );
        assert_eq!(pack_measured_period(1, u32::MAX), None);
        assert!(pack_measured_period(1, MEASURED_MAX_PACKED_FRAMES).is_some());
        assert!(pack_measured_period(MEASURED_MAX_GENERATION, 1).is_some());

        let coord = SwitchCoordinator::new();
        let publisher = coord.measured_period_publisher();
        assert!(!publisher.publish(0, 256));
        assert!(!publisher.publish(1, 0));
        assert!(!publisher.publish(MEASURED_MAX_GENERATION + 1, 256));
        assert!(!publisher.publish(1, MEASURED_MAX_PACKED_FRAMES + 1));
        assert_eq!(coord.measured_period(), None);

        // Maximum representable values round-trip cleanly.
        assert!(publisher.publish(1, MEASURED_MAX_PACKED_FRAMES));
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 1,
                frames: MEASURED_MAX_PACKED_FRAMES,
            })
        );
        // Unrepresentable frames or generations never overwrite valid state.
        assert!(!publisher.publish(1, MEASURED_MAX_PACKED_FRAMES + 1));
        assert!(!publisher.publish(MEASURED_MAX_GENERATION + 1, 128));
        coord.advance_measured_generation_clear(0);
        coord.advance_measured_generation_clear(MEASURED_MAX_GENERATION + 1);
        coord.retag_measured_generation(1, 0);
        coord.retag_measured_generation(1, MEASURED_MAX_GENERATION + 1);
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 1,
                frames: MEASURED_MAX_PACKED_FRAMES,
            })
        );

        assert!(publisher.publish(MEASURED_MAX_GENERATION, 512));
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: MEASURED_MAX_GENERATION,
                frames: 512,
            })
        );
        assert!(!publisher.publish(MEASURED_MAX_GENERATION + 1, 64));
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: MEASURED_MAX_GENERATION,
                frames: 512,
            })
        );
    }

    #[test]
    fn worker_intact_retag_and_failed_staged_start_never_pollute_measured_period() {
        let _globals = lock(&TEST_GLOBALS);
        assert_eq!(audio_measured_period(), None);

        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Out A", 2, true),
                make_output_device("out-b", "Out B", 2, false),
                make_output_device("bad-out", "Bad Out", 2, false),
                make_input_device("mic-1", "Mic 1", 2, true),
            ],
        ));
        {
            let mut b = shared.behavior.lock().unwrap();
            b.fail_outputs
                .push(("Bad Out".into(), "device disconnected".into()));
            b.fail_start_after_callback = Some((
                "Out B".into(),
                64,
                "staged start failed after transient callback".into(),
            ));
        }
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let launch_opts = Options {
            output_device: Some("Out A".into()),
            input_enabled: Some(false),
            output_enabled: Some(true),
            ..Options::default()
        };
        let (handles, _) =
            start_session_with_registry::<MockEnginePlugin>(&launch_opts, None, registry, true)
                .expect("launch Out A");

        // Gen 1 callback measures 256 frames.
        let mut out_256 = vec![0.0f32; 256 * 2];
        shared.invoke_active_callback(None, 0, &mut out_256);
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: 1,
                frames: 256,
            })
        );

        // Gen 2: input-only toggle keeps Out A intact and atomically retags
        // measured period to gen 2 BEFORE `wait_for_state` observes gen 2.
        let g2 = handles
            .output
            .engine
            .submit(|generation| EngineCmd::InputEnabled {
                generation,
                enabled: true,
            })
            .expect("enable input");
        let st2 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g2);
        assert_eq!(st2.last_switch_error, None);
        assert_eq!(st2.measured_period_frames, Some(256));
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g2,
                frames: 256,
            }),
            "input-only switch must retag intact output stream to gen 2 before state visibility"
        );
        // Kept stream's subsequent callback updates frames under gen 2.
        let mut out_192 = vec![0.0f32; 192 * 2];
        shared.invoke_active_callback(None, 0, &mut out_192);
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g2,
                frames: 192,
            })
        );

        // Gen 3: `Bad Out` fails `open_output` (forcing a close+retry before
        // reopening `Out A` on rollback), so stale gen 2 measurements clear to
        // `None` until the newly reopened `Out A` stream fires under gen 3.
        let g3 = handles
            .output
            .engine
            .submit(|generation| EngineCmd::OutputDevice {
                generation,
                name: Some("Bad Out".into()),
            })
            .expect("switch to Bad Out");
        let st3 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g3);
        assert!(st3.last_switch_error.is_some());
        assert_eq!(st3.measured_period_frames, None);
        assert_eq!(audio_measured_period(), None);
        let mut out_320 = vec![0.0f32; 320 * 2];
        shared.invoke_active_callback(None, 0, &mut out_320);
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g3,
                frames: 320,
            })
        );

        // Gen 4: staged `Out B` opens alongside intact `Out A`, fires a
        // transient 64-frame callback inside `start()`, and then fails `start()`.
        // Because staged streams are unarmed (`0`) until commit, `64` must
        // NEVER leak into `audio_measured_period()` or the intact rollback
        // snapshot (`320` retagged atomically to gen 4).
        let g4 = handles
            .output
            .engine
            .submit(|generation| EngineCmd::OutputDevice {
                generation,
                name: Some("Out B".into()),
            })
            .expect("switch to Out B failing start");
        let st4 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g4);
        assert!(
            st4.last_switch_error
                .as_deref()
                .is_some_and(|e| e.contains("staged start failed after transient callback")),
            "unexpected error: {:?}",
            st4.last_switch_error
        );
        assert_eq!(
            st4.measured_period_frames,
            Some(320),
            "failed staged callback (64 frames) must never leak into restored snapshot"
        );
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g4,
                frames: 320,
            }),
            "failed staged callback (64 frames) must never leak into global audio_measured_period()"
        );
        let mut out_160 = vec![0.0f32; 160 * 2];
        shared.invoke_active_callback(None, 0, &mut out_160);
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g4,
                frames: 160,
            })
        );

        drop(handles);
        assert_eq!(audio_measured_period(), None);
    }

    #[test]
    fn audio_measured_period_global_lifecycle_and_rt_paranoid_zero_alloc() {
        // Global `audio_measured_period()` lifecycle + `rt-paranoid`
        // zero-allocation proof on both RT publish and lock-free UI read.
        let _globals = lock(&TEST_GLOBALS);
        assert_eq!(
            audio_measured_period(),
            None,
            "idle session must report None"
        );

        let shared = Arc::new(FakeBackendProvider::new(
            "shared",
            "Shared",
            AudioBackendAvailability::Available,
            false,
            true,
            vec![
                make_output_device("out-a", "Out A", 2, true),
                make_output_device("out-b", "Out B", 2, false),
            ],
        ));
        let registry = BackendRegistry::from_providers(
            vec![Arc::clone(&shared) as Arc<dyn StandaloneAudioBackendProvider>],
            Some("shared".into()),
        );
        let (handles, _) = start_session_with_registry::<MockEnginePlugin>(
            &Options::default(),
            None,
            registry,
            true,
        )
        .expect("start global session");

        assert_eq!(
            audio_measured_period(),
            None,
            "before any callback fires, audio_measured_period() must be None"
        );

        let mut out_256 = vec![0.0f32; 256 * 2];
        let (measured_g1, allocs_g1) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            shared.invoke_active_callback(None, 0, &mut out_256);
            audio_measured_period()
        });
        assert_eq!(
            allocs_g1, 0,
            "RT callback publish + audio_measured_period() must allocate 0 bytes"
        );
        assert_eq!(
            measured_g1,
            Some(MeasuredCallbackPeriod {
                switch_generation: 1,
                frames: 256,
            })
        );

        // Switch to Out B (gen 2): clears stale gen 1 period until gen 2 fires.
        let g2_live = handles
            .output
            .engine
            .submit(|generation| EngineCmd::OutputDevice {
                generation,
                name: Some("Out B".into()),
            })
            .expect("switch to Out B");
        let st2 = wait_for_state(&handles, |s| !s.switching && s.switch_generation == g2_live);
        assert_eq!(st2.last_switch_error, None);
        assert_eq!(
            audio_measured_period(),
            None,
            "after reopening to gen 2, stale gen 1 period must not leak"
        );

        let mut out_128 = vec![0.0f32; 128 * 2];
        let (measured_g2, allocs_g2) = moose_core::rt::audit(|| {
            let _rt = moose_core::rt::RtSection::enter();
            shared.invoke_active_callback(None, 0, &mut out_128);
            audio_measured_period()
        });
        assert_eq!(allocs_g2, 0);
        assert_eq!(
            measured_g2,
            Some(MeasuredCallbackPeriod {
                switch_generation: g2_live,
                frames: 128,
            })
        );

        // A late callback from gen 1 cannot clobber gen 2's global measurement.
        handles
            .output
            .engine
            .coordinator
            .measured_period_publisher()
            .publish(1, 512);
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g2_live,
                frames: 128,
            })
        );

        // Snapshot matches gen 2's measured period.
        let snap = audio_runtime_state().expect("global runtime state");
        assert_eq!(snap.measured_period_frames, Some(128));

        // Dropping the session clears the global slot back to None.
        drop(handles);
        assert_eq!(audio_measured_period(), None);
    }

    #[test]
    fn retag_synchronizes_authoritative_local_frames_to_global_without_divergence() {
        let _globals = lock(&TEST_GLOBALS);
        GLOBAL_MEASURED_PERIOD.clear();

        let coord = SwitchCoordinator::new_with_global_mirror(true);
        let publisher = coord.measured_period_publisher();
        let status = AudioDeviceStatus {
            backend_id: "shared".into(),
            backend_display_name: "Shared".into(),
            output_device: Some("Out A".into()),
            input_device: None,
            coupled_duplex: false,
            fixed_clock: true,
            effective_sample_rate: 48_000,
            effective_buffer_frames: Some(256),
            measured_period_frames: None,
            measured_period_ms: Some(period_ms(256, 48_000)),
            hardware_latency_frames: None,
            output_channels: 2,
            input_channels: None,
            bus_layout: 0,
            output_enabled: true,
            input_enabled: false,
        };

        let g1 = coord.begin_switch();
        let (out1, _) = coord.commit_completion_with_measured_transition(
            g1,
            AudioRequestedState::default(),
            Some(status.clone()),
            None,
            false,
            MeasuredPeriodTransition::ClearTo(g1),
            None,
        );
        assert_eq!(out1, SwitchCompletionOutcome::Applied { generation: g1 });

        // Both local and global observe (g1, 256), then simulate an RT callback
        // paused right between local publish (g1, 192) and global publish.
        assert!(publisher.publish(g1, 256));
        assert!(publisher.publish_local_only(g1, 192));
        assert_eq!(
            coord.measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g1,
                frames: 192,
            })
        );
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g1,
                frames: 256,
            })
        );

        // Retagging g1 -> g2 must propagate local's authoritative 192 frames
        // into GLOBAL_MEASURED_PERIOD so snapshot() and audio_measured_period()
        // agree identically.
        let g2 = coord.begin_switch();
        let (out2, snap2) = coord.commit_completion_with_measured_transition(
            g2,
            AudioRequestedState::default(),
            Some(status),
            None,
            false,
            MeasuredPeriodTransition::Retag {
                expected_old_gen: g1,
                new_gen: g2,
            },
            None,
        );
        assert_eq!(out2, SwitchCompletionOutcome::Applied { generation: g2 });
        let snap2 = snap2.expect("committed snapshot");
        assert_eq!(snap2.measured_period_frames, Some(192));
        assert_eq!(coord.snapshot().measured_period_frames, Some(192));
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g2,
                frames: 192,
            })
        );

        // When the paused g1 callback resumes its global write, monotonic
        // generation rejection keeps (g2, 192) intact.
        assert!(!GLOBAL_MEASURED_PERIOD.publish(g1, 192));
        assert_eq!(
            audio_measured_period(),
            Some(MeasuredCallbackPeriod {
                switch_generation: g2,
                frames: 192,
            })
        );

        GLOBAL_MEASURED_PERIOD.clear();
    }
}

/// `rt-paranoid` test builds count allocations made inside audio sections.
#[cfg(all(test, feature = "rt-paranoid"))]
#[global_allocator]
static RT_CHECK_ALLOC: moose_core::rt::RtCheckAlloc = moose_core::rt::RtCheckAlloc::new();
