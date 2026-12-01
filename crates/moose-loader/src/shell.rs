//! Shell-side integration: the hot-reloadable `HotShell<P, S>`.
//!
//! `HotShell<P, S = f32>` implements moose-core's `PluginRuntime` +
//! `PluginExport` traits, delegating all logic to the flat Rust-ABI
//! symbols the hot-reloadable dylib exports (`export_plugin!`), which
//! it drives over an opaque `state: *mut ()` it owns across reloads.
//! The user implements `Plugin<S>` for `f32` or `f64`; `Lifecycle` adapts
//! it to the `PluginLogicCore<S>` the dylib's exported functions call.
//!
//! `HotShell` is parameterised over `S` so a `prelude64` plugin
//! and its `S = f64` logic dylib can hot-reload too. The chosen
//! precision is stamped into `AbiCanary::sample_precision` at
//! build time, so loading a mismatched dylib fails the canary
//! check before the vtable is touched.

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use moose_core::buffer::AudioBuffer;
use moose_core::bus::BusLayout;
use moose_core::config::{AudioConfig, ProcessMode};
use moose_core::events::{EventBody, EventList};
use moose_core::info::{HostIdentity, PluginInfo};
use moose_core::plugin::{PluginRuntime, PreparationConfig, PreparationFrameBound};
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::state::StateLoadError;
use moose_core::tasks::{AnyTaskSpawner, InstanceContext};
use moose_core::wrapper::{PanicLatch, run_audio_block_latched};
use moose_params::Params;
use moose_params::sample::Sample;
use parking_lot::Mutex;

use crate::loader::{NativeLoader, StateOrigin};

fn silence_outputs<S: Sample>(buffer: &mut AudioBuffer<S>) {
    for ch in 0..buffer.num_output_channels() {
        buffer.output(ch).fill(S::default());
    }
}

/// How long a GUI / main-thread call into the loader (editor open,
/// state save / load) waits before giving up and returning the
/// "loader busy" fallback. Sized to span a typical audio block
/// (≪ 50 ms) without dragging through a full hot-reload window
/// (codesign + dlopen + canary verify can run 100s of ms on a 5–20
/// MB dylib). Matches the watcher's own `LOCK_WAIT` so the two
/// sides of the mutex have the same patience.
const GUI_LOCK_WAIT: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// ErasedDspState - RAII owner for a dylib-allocated opaque DSP state
// ---------------------------------------------------------------------------

/// RAII handle to a heap-allocated `Box<L::DspState>` produced by a loaded
/// logic dylib, paired with that dylib's `drop` / `save` entry points.
///
/// Encodes the *"non-null iff origin present"* invariant in the type system:
/// `Option<ErasedDspState>` is either `None` (no live allocation) or
/// `Some(ErasedDspState { ptr, origin })` with a guaranteed non-null pointer
/// that frees itself through `origin.drop` on [`Drop`].
struct ErasedDspState {
    ptr: NonNull<()>,
    origin: StateOrigin,
}

// SAFETY: `ptr` is an erased `Box<L::DspState>` exclusively owned by this
// handle, and `PluginLogicCore::DspState: Send`, so transferring ownership
// across threads is sound. `origin` holds bare `fn` pointers into an activated
// dylib generation that remains mapped for process lifetime.
unsafe impl Send for ErasedDspState {}

impl ErasedDspState {
    /// Wrap a raw state pointer and its originating dylib table. Returns `None`
    /// if `ptr` is null.
    ///
    /// # Safety
    /// If non-null, `ptr` must be an exclusively owned allocation produced by
    /// the same dylib generation as `origin` (via `moose_init_state`) and not
    /// aliased or previously freed.
    unsafe fn from_raw(ptr: *mut (), origin: StateOrigin) -> Option<Self> {
        NonNull::new(ptr).map(|ptr| Self { ptr, origin })
    }

    #[inline]
    fn as_ptr(&self) -> *const () {
        self.ptr.as_ptr().cast_const()
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut () {
        self.ptr.as_ptr()
    }

    /// Serialize this state through the dylib generation that allocated it.
    fn save_via_origin(&self) -> Vec<u8> {
        (self.origin.save)(self.as_ptr())
    }
}

impl Drop for ErasedDspState {
    fn drop(&mut self) {
        (self.origin.drop)(self.ptr.as_ptr());
    }
}

// ---------------------------------------------------------------------------
// HotShell - the Plugin implementation that delegates to the dylib
// ---------------------------------------------------------------------------

/// A hot-reloadable plugin shell.
///
/// `P` is the parameter type (owned by the shell, survives reload).
/// `S` is the plugin's sample type (defaults to `f32` - the host wire
/// format). A `prelude64` plugin needs `S = f64`; the precision is
/// embedded in `AbiCanary::sample_precision`, so loading an `f64`
/// logic dylib into an `f32` shell (or vice versa) fails the canary
/// check at load time rather than silently binding to a vtable whose
/// `process()` slot expects a different `AudioBuffer<S>`.
///
/// All plugin logic (DSP, GUI rendering, layout) is delegated to the
/// flat exported functions in the loaded dylib, called over the
/// shell-owned opaque `state` allocation.
pub struct HotShell<P: Params, S: Sample = f32> {
    /// Declared before `params` so field drop tears down the loader before the
    /// shell's `Arc<P>` handle (the loader also keeps its own `Arc` clone).
    loader: Arc<Mutex<NativeLoader<S>>>,
    /// Shared watcher stop flag so `Drop` stops the watcher without taking the
    /// loader mutex.
    watcher_stop: Arc<AtomicBool>,
    pub params: Arc<P>,
    /// Stable wrapper/editor route. The loader swaps its active fixed lane
    /// set off-thread; the DSP path reads the fixed set directly.
    tasks: Option<AnyTaskSpawner>,
    /// The plugin's DSP state, owned by the shell as an RAII erased
    /// `Box<State>` paired with the origin dylib's `drop` / `save` pointers
    /// so it can outlive a hot-reload and is always freed/serialized by the
    /// exact code that made it. `None` before the first successful load.
    /// Only ever touched while the loader lock is held (audio thread) or
    /// under the wrapper's serialize (state save / load), never concurrently.
    state: Option<ErasedDspState>,
    /// Meter values written by DSP, read by GUI.
    meters: Arc<moose_core::meters::MeterStore>,
    /// Lock-free publish slot for off-thread `SnapshotPublisher` and on-demand saves.
    snapshots: Arc<moose_core::snapshot::SnapshotSlot>,
    sample_rate: f64,
    max_block_size: usize,
    /// Frame-bound provenance and host identity of the last `prepare`,
    /// replayed when a reload re-prepares fresh state.
    frame_bound: PreparationFrameBound,
    host: Option<HostIdentity>,
    /// Processing mode from the last `reset`. Replayed when the audio
    /// thread re-resets a freshly hot-swapped dylib so the new instance
    /// prepares for the same render mode.
    process_mode: ProcessMode,
    /// The `swap_generation` the live `self.state` allocation was born
    /// under. Every entry point that runs the current dylib's symbols
    /// against `self.state` compares this to `loader.swap_generation()`;
    /// a mismatch means the watcher swapped the dylib since the state was
    /// made, so the state must be carried over (or, under `&self`, saved
    /// through its origin dylib) before the new code touches it. Advances
    /// on successful swaps only, so a failed reload never triggers a
    /// spurious carry-over.
    state_generation: u64,
    /// Set when `reset` couldn't take the loader lock (watcher mid-reload)
    /// and returned without re-preparing the dylib's state. `process`
    /// replays the reset once it holds the lock so a sample-rate / block
    /// -size change is never dropped.
    reset_pending: bool,
    /// Atomic snapshots of the plugin's most recent `latency()` /
    /// `tail()`. Updated by the audio thread on each `process()` so
    /// the host's main-thread queries don't block on the loader mutex.
    latency_cache: AtomicU32,
    tail_cache: AtomicU32,
    /// Latched on any panic caught across the hot-reload dylib boundary. Once
    /// failed, audio outputs silence and state mutations are refused until a
    /// subsequent `prepare()` drops the poisoned state and re-initializes.
    panic_latch: PanicLatch,
}

// Pin that `HotShell<P, S>` stays automatically `Send` via `ErasedDspState: Send`
// without any manual `unsafe impl Send` on `HotShell`.
const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_hot_shell_send<P: Params, S: Sample>() {
        assert_send::<HotShell<P, S>>();
    }
    assert_hot_shell_send::<moose_params::DynamicParams<0>, f32>();
    assert_hot_shell_send::<moose_params::DynamicParams<0>, f64>();
};

impl<P: Params, S: Sample> HotShell<P, S> {
    /// Whether a hot-reloaded dylib panicked since the last successful `prepare`.
    #[must_use]
    pub fn is_panicked(&self) -> bool {
        self.panic_latch.is_failed()
    }

    /// Trip `self.panic_latch` inside the shell's own Rust runtime when the
    /// logic dylib caught a panic locally (via `moose_take_panic_flag_v1`).
    fn sync_dylib_panic(&self, loader: &NativeLoader<S>, action: &'static str) -> bool {
        if loader.take_dylib_panic() {
            let _ = run_audio_block_latched::<P, ()>(&self.panic_latch, "hot-reload", || {
                panic!("panic caught inside hot-reload dylib during {action}");
            });
            return true;
        }
        false
    }

    /// Free the current state through the dylib that made it, if any.
    ///
    /// Moves `self.state` out BEFORE dropping it inside the panic firewall so a
    /// panic inside `Drop` can never leave a dangling handle behind.
    fn drop_state(&mut self) {
        if let Some(state) = self.state.take() {
            let _ = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                drop(state);
            });
        }
    }
}

impl<P: Params + 'static, S: Sample> HotShell<P, S> {
    pub fn new(params: Arc<P>, dylib_path: PathBuf) -> Self {
        Self::new_with_tasks(params, dylib_path, None, None)
    }

    /// `instance` is the format wrapper's context; every loaded generation's
    /// `init` and `prepare` see it.
    ///
    /// Takes `params: Arc<P>` (matching [`crate::static_shell::StaticShell`])
    /// so large `#[params(heap_init)]` stores never materialize by value on the
    /// caller's stack.
    ///
    /// # Panics
    ///
    /// Panics if the logic dylib itself panics during initial `init_state`
    /// while loading the plugin.
    pub fn new_with_tasks(
        params: Arc<P>,
        dylib_path: PathBuf,
        tasks: Option<AnyTaskSpawner>,
        instance: Option<InstanceContext>,
    ) -> Self {
        let params_ptr = Arc::as_ptr(&params).cast::<()>();
        let params_owner: Arc<dyn std::any::Any + Send + Sync> = Arc::<P>::clone(&params);
        let host = instance.as_ref().map(|i| i.host().clone());
        let loader = NativeLoader::new_with_params_owner(
            dylib_path,
            params_ptr,
            Some(params_owner),
            tasks.clone(),
            instance,
        );
        let watcher_stop = loader.watcher_stop_flag();
        let initial_swap = loader.swap_generation();
        let panic_latch = PanicLatch::new();
        // Allocate the initial DSP state from the freshly loaded dylib
        // (before wrapping the loader in the mutex - no contention yet).
        let mut state =
            run_audio_block_latched::<P, _>(&panic_latch, "hot-reload", || loader.init_state())
                .flatten()
                .and_then(|(st, origin)| {
                    // SAFETY: `loader.init_state()` returned an exclusively owned
                    // allocation paired with its originating dylib's `StateOrigin`.
                    unsafe { ErasedDspState::from_raw(st, origin) }
                });
        if loader.take_dylib_panic() {
            if let Some(st) = state.take() {
                let _ = run_audio_block_latched::<P, _>(&panic_latch, "hot-reload", || drop(st));
            }
            let _ = run_audio_block_latched::<P, ()>(&panic_latch, "hot-reload", || {
                panic!("panic caught inside hot-reload dylib during init_state");
            });
        }
        let loader = Arc::new(Mutex::new(loader));
        // Drive reloads off the audio thread. The watcher polls the
        // dylib path and runs `reload()` itself when mtime advances.
        NativeLoader::spawn_watcher(&loader);
        Self {
            loader,
            watcher_stop,
            params,
            tasks,
            state,
            meters: moose_core::meters::MeterStore::new(),
            snapshots: moose_core::snapshot::SnapshotSlot::new(),
            sample_rate: 44100.0,
            max_block_size: 1024,
            frame_bound: PreparationFrameBound::NegotiatedHost,
            host,
            process_mode: ProcessMode::Realtime,
            state_generation: initial_swap,
            reset_pending: false,
            latency_cache: AtomicU32::new(0),
            tail_cache: AtomicU32::new(0),
            panic_latch,
        }
    }

    /// The last activation's config, for re-preparing a reloaded state.
    /// ponytail: a swap seen by `process` prepares (may allocate) on the
    /// audio thread; hot reload is dev-only.
    fn preparation_config(&self) -> PreparationConfig {
        let mut config = PreparationConfig::new(
            AudioConfig::new(self.sample_rate, self.max_block_size)
                .with_process_mode(self.process_mode),
            self.frame_bound,
        );
        config.host.clone_from(&self.host);
        config
    }

    /// Ensure `self.state` is a live allocation from the current dylib,
    /// allocating it if the shell came up before any dylib was loaded.
    /// Returns `false` if nothing is loaded or `init_state` panicked.
    fn ensure_state(&mut self, loader: &NativeLoader<S>) -> bool {
        if self.panic_latch.is_failed() {
            return false;
        }
        if self.state.is_some() {
            return true;
        }
        let init_result = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
            loader.init_state()
        })
        .flatten()
        .and_then(|(st, origin)| {
            // SAFETY: `loader.init_state()` returned an exclusively owned
            // allocation paired with its originating dylib's `StateOrigin`.
            unsafe { ErasedDspState::from_raw(st, origin) }
        });
        if self.sync_dylib_panic(loader, "init_state") {
            if let Some(owned) = init_result {
                let _ = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                    drop(owned);
                });
            }
            return false;
        }
        if let Some(owned) = init_result {
            self.state = Some(owned);
            self.state_generation = loader.swap_generation();
            true
        } else {
            false
        }
    }

    /// Bring `self.state` into agreement with the currently loaded dylib,
    /// then ensure it is allocated. Must hold the loader lock.
    ///
    /// The watcher can swap the dylib between audio blocks, so any entry
    /// point that runs the current dylib's symbols against `self.state`
    /// must reconcile first - otherwise it runs new code over an
    /// allocation the previous dylib made, which is UB when the `State`
    /// layout changed. On a generation mismatch the live state is
    /// serialized through its origin dylib and restored into
    /// freshly-init'd state under the new code (a `None` / empty /
    /// rejected blob just starts fresh), then prepared for the current config.
    /// A no-op when no swap happened since `self.state` was born.
    ///
    /// Returns whether live state is available (false when nothing is loaded,
    /// the latch is failed, or reloaded `prepare` failed/panicked).
    fn reconcile_state(&mut self, loader: &NativeLoader<S>) -> bool {
        if self.panic_latch.is_failed() {
            return false;
        }
        let swap = loader.swap_generation();
        if swap != self.state_generation {
            let carried = if loader.preserve_dsp_state() {
                self.state.as_ref().and_then(|st| {
                    run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                        st.save_via_origin()
                    })
                })
            } else {
                None
            };
            let save_panicked =
                self.sync_dylib_panic(loader, "save_state") || self.panic_latch.is_failed();
            self.drop_state();
            // Mark the swap observed even if nothing is loaded or a step below
            // fails/panics, so a dead reload doesn't re-trigger every call.
            self.state_generation = swap;
            if save_panicked {
                return false;
            }
            if self.ensure_state(loader) {
                if let Some(bytes) = carried.filter(|b| !b.is_empty()) {
                    let Some(state) = self.state.as_mut().map(ErasedDspState::as_mut_ptr) else {
                        return false;
                    };
                    let restore_outcome =
                        run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                            loader.load_state(state, &bytes)
                        });
                    if self.sync_dylib_panic(loader, "load_state") || restore_outcome.is_none() {
                        self.drop_state();
                        return false;
                    }
                    if let Some(Err(e)) = restore_outcome {
                        log::warn!(
                            "moose-hot: reloaded dylib rejected carried state, \
                             starting fresh: {e}"
                        );
                    }
                }
                let prep_config = self.preparation_config();
                let Some(state) = self.state.as_mut().map(ErasedDspState::as_mut_ptr) else {
                    return false;
                };
                let prepared =
                    run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                        loader.prepare(state, &prep_config)
                    });
                if prepared != Some(true) || self.sync_dylib_panic(loader, "prepare") {
                    log::warn!(
                        "moose-hot: reloaded dylib refused or panicked in prepare; \
                         dropping unprepared state"
                    );
                    self.drop_state();
                    return false;
                }
                // The fresh state is prepared for the current config, so a
                // reset missed under lock contention is satisfied.
                self.reset_pending = false;
            }
        }
        self.ensure_state(loader)
    }

    /// Shared meter storage handle - the GUI-thread-safe channel
    /// for meter reads (see `PluginExport::meter_store`).
    #[must_use]
    pub fn meter_store(&self) -> Arc<moose_core::meters::MeterStore> {
        Arc::clone(&self.meters)
    }

    /// Shared snapshot slot for lock-free state save (see
    /// `PluginExport::snapshot_slot`).
    #[must_use]
    pub fn snapshot_slot(&self) -> Arc<moose_core::snapshot::SnapshotSlot> {
        Arc::clone(&self.snapshots)
    }

    #[must_use]
    pub fn task_spawner(&self) -> Option<AnyTaskSpawner> {
        self.tasks.clone()
    }

    /// A lock-free editor builder that constructs from the *currently
    /// loaded* dylib (via its `moose_build_editor` symbol), so GUI edits
    /// hot-reload - the host picks up the new editor on the next close+
    /// open. The closure takes the shared params `Arc`, `try_lock_for`s
    /// the loader (the audio thread only `try_lock`s it, so this never
    /// stalls audio), and returns `None` during an in-flight reload -
    /// the host retries editor creation on a later idle tick. Editor and
    /// fixed task bundle are captured under that same lock, so every format's
    /// later `Editor::open` uses the exact generation that built the editor.
    pub fn editor_builder(&self) -> moose_core::editor::EditorBuilder<P> {
        let loader = Arc::clone(&self.loader);
        Box::new(move |params: Arc<P>| {
            let params_ptr = Arc::as_ptr(&params).cast::<()>();
            let guard = loader.try_lock_for(GUI_LOCK_WAIT)?;
            let (editor, tasks) = guard.build_editor(params_ptr)?;
            Some(moose_core::editor::bind_editor_tasks(editor, tasks))
        })
    }
}

impl<P: Params + 'static, S: Sample> PluginRuntime for HotShell<P, S> {
    type Sample = S;

    fn info() -> PluginInfo
    where
        Self: Sized,
    {
        unreachable!("HotShell::info() should not be called statically")
    }

    fn bus_layouts() -> Vec<BusLayout>
    where
        Self: Sized,
    {
        unreachable!("HotShell::bus_layouts() should not be called statically")
    }

    fn init(&mut self) {}

    fn prepare(
        &mut self,
        config: &moose_core::plugin::PreparationConfig,
    ) -> Result<(), moose_core::plugin::PreparationError> {
        use moose_core::plugin::PreparationError;
        config.validate()?;
        // Concrete offaudio activation; no baked Logic is called on opaque hot
        // state. Every admitted loader generation passed the scalar class gate,
        // including reloading. A rejected/missing initial state cannot succeed
        // by calling reset over null then returning permanently silent output.
        let loader_arc = Arc::clone(&self.loader);
        let loader = loader_arc.lock();
        if !loader.is_loaded() {
            return Err(PreparationError::NotReady);
        }
        // If a prior call panicked, discard the potentially half-mutated DSP
        // state and reset the latch so this fresh activation rebuilds cleanly.
        if self.panic_latch.is_failed() {
            self.drop_state();
            self.panic_latch.clear();
        }
        if !self.reconcile_state(&loader) {
            return Err(PreparationError::NotReady);
        }
        let Some(state) = self.state.as_mut().map(ErasedDspState::as_mut_ptr) else {
            return Err(PreparationError::NotReady);
        };
        let prev_sr = self.sample_rate;
        self.params.set_sample_rate(config.audio.sample_rate);
        self.params.snap_smoothers();
        let next_host = config.host.clone().or_else(|| self.host.clone());
        let mut prep_config = PreparationConfig::new(config.audio, config.frame_bound);
        prep_config.host.clone_from(&next_host);
        let ok = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
            loader.prepare(state, &prep_config)
        });
        if ok != Some(true) || self.sync_dylib_panic(&loader, "prepare") {
            self.params.set_sample_rate(prev_sr);
            self.params.snap_smoothers();
            if ok.is_none() || self.panic_latch.is_failed() {
                self.drop_state();
            }
            return Err(PreparationError::NotReady);
        }
        self.frame_bound = config.frame_bound;
        self.host = next_host;
        self.sample_rate = config.audio.sample_rate;
        self.max_block_size = config.audio.max_block_size;
        self.process_mode = config.audio.process_mode;
        self.reset_pending = false;
        if let Some((lat, tail)) =
            run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                (
                    loader.latency(state.cast_const()),
                    loader.tail(state.cast_const()),
                )
            })
        {
            self.latency_cache.store(lat, Ordering::Relaxed);
            self.tail_cache.store(tail, Ordering::Relaxed);
        }
        self.panic_latch.clear();
        Ok(())
    }

    fn reset(&mut self, config: &AudioConfig) {
        self.sample_rate = config.sample_rate;
        self.max_block_size = config.max_block_size;
        self.process_mode = config.process_mode;
        // Params plumbing is the shell's job, not the plugin's: settle
        // smoother coefficients and state before the dylib's `reset` so
        // its body reads post-snap values. Runs even when the loader
        // lock below is contended - params live host-side.
        self.params.set_sample_rate(config.sample_rate);
        self.params.snap_smoothers();

        if self.panic_latch.is_failed() {
            return;
        }

        // CLAP / VST3 may call `reset` on the audio thread; same
        // priority-inversion concern as `process`. If anything holds the
        // loader (watcher reload, GUI editor build, state save / load),
        // flag the reset and bail rather than block: a blocked audio
        // thread is not recoverable, a deferred reset is. `process`
        // replays the flag so a sample-rate / block-size change is never
        // dropped, leaving coefficients tuned for the old rate.
        // Lock through a cloned handle (one relaxed atomic inc, RT-safe)
        // so the guard borrows the local `Arc`, not `self` - leaving the
        // shell's state fields free to mutate under the lock.
        let loader_arc = Arc::clone(&self.loader);
        let Some(loader) = loader_arc.try_lock() else {
            self.reset_pending = true;
            return;
        };
        // Reconcile first: a watcher swap since the last block can leave
        // `self.state` a previous dylib's allocation, which `loader.reset`
        // would run new code over.
        if self.reconcile_state(&loader)
            && let Some(state) = self.state.as_mut().map(ErasedDspState::as_mut_ptr)
        {
            let res = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
                loader.reset(state, config);
                (
                    loader.latency(state.cast_const()),
                    loader.tail(state.cast_const()),
                )
            });
            if !self.sync_dylib_panic(&loader, "reset")
                && let Some((lat, tail)) = res
            {
                self.latency_cache.store(lat, Ordering::Relaxed);
                self.tail_cache.store(tail, Ordering::Relaxed);
                self.reset_pending = false;
            }
        }
    }

    fn process(
        &mut self,
        buffer: &mut AudioBuffer<S>,
        events: &EventList,
        context: &mut ProcessContext,
    ) -> ProcessStatus {
        if self.panic_latch.is_failed() {
            silence_outputs(buffer);
            return ProcessStatus::Normal;
        }

        // Lock-free on the audio thread: if the watcher thread holds
        // the loader (reload in flight - codesign + dlopen + canary
        // probe takes 100s of ms on a 5–20 MB dylib), skip this block
        // rather than block. A skipped block is silent for one buffer
        // - better than parking the audio thread under priority inversion. The
        // watcher takes the lock briefly per reload (mtime poll loop's
        // `try_lock_for(50ms)`), so contention is bounded to the
        // reload window itself.
        // Lock through a cloned handle (RT-safe atomic inc) so the guard
        // borrows the local, not `self` - the state fields stay mutable.
        let loader_arc = Arc::clone(&self.loader);
        let Some(loader) = loader_arc.try_lock() else {
            silence_outputs(buffer);
            return ProcessStatus::Normal;
        };

        // The watcher thread drives reload directly; the audio thread
        // observes the swap here and carries the live DSP state into the
        // new code (serialize through the origin dylib, re-init under the
        // new one), so the old allocation's bytes are never reinterpreted
        // under a changed `State` layout.
        if !self.reconcile_state(&loader) {
            silence_outputs(buffer);
            return ProcessStatus::Normal;
        }

        // Apply parameter change events to our atomic params.
        // ParamChange values from format wrappers are PLAIN (already
        // denormalized). No smoother snap here: events set targets and
        // the smoothers ramp toward them; snapping belongs to `reset`
        // and state loads only.
        for e in events.iter() {
            if let EventBody::ParamChange { id, value } = &e.body {
                self.params.set_plain(*id, *value);
            }
        }

        // No sync needed - the dylib reads from the same Arc<Params>
        // via the shell's params pointer.

        // Reborrow the host context so every field (thread pool, tasks,
        // process mode, bus routing, latency request) carries over; only
        // the param/meter callbacks and the block size are shell-local.
        let params = &self.params;
        let meters = &self.meters;
        let param_fn = |id: u32| -> f64 { params.get_plain(id).unwrap_or(0.0) };
        let meter_fn = |id: u32, v: f32| meters.write(id, v);
        let mut ctx = context
            .reborrow()
            .with_params(&param_fn)
            .with_meters(&meter_fn);
        ctx.block_size = buffer.num_samples();
        if let Some(tasks) = loader.task_spawner() {
            ctx = ctx.with_tasks(tasks);
        }

        let Some(state_mut) = self.state.as_mut().map(ErasedDspState::as_mut_ptr) else {
            silence_outputs(buffer);
            return ProcessStatus::Normal;
        };
        let state = state_mut.cast_const();
        let reset_pending = self.reset_pending;
        let reset_config = AudioConfig::new(self.sample_rate, self.max_block_size)
            .with_process_mode(self.process_mode);
        let snapshots = &self.snapshots;
        let latency_cache = &self.latency_cache;
        let tail_cache = &self.tail_cache;

        let outcome = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
            // A `reset` that lost the loader lock left `reset_pending` set.
            // `reconcile_state` above clears it when a swap prepared the fresh
            // state; if no swap was observed, replay it here so the sample-rate
            // / block-size change still reaches the dylib's coefficients.
            if reset_pending {
                loader.reset(state_mut, &reset_config);
            }

            let status = loader.process(state_mut, buffer, events, &mut ctx);

            if let Some(ticket) = snapshots.pending_request() {
                // On-demand save request; see `StaticShell::process`.
                moose_core::rt::allow_alloc(|| {
                    snapshots.serve(ticket, |buf| {
                        buf.clear();
                        buf.extend_from_slice(&loader.save_state(state));
                    });
                });
            }

            // Refresh latency / tail caches so host-thread queries don't
            // have to take the loader lock.
            latency_cache.store(loader.latency(state), Ordering::Relaxed);
            tail_cache.store(loader.tail(state), Ordering::Relaxed);

            status
        });

        if self.sync_dylib_panic(&loader, "process") {
            silence_outputs(buffer);
            return ProcessStatus::Normal;
        }

        if let Some(status) = outcome {
            self.reset_pending = false;
            status
        } else {
            silence_outputs(buffer);
            ProcessStatus::Normal
        }
    }

    fn save_state(&self) -> Vec<u8> {
        if self.panic_latch.is_failed() {
            return Vec::new();
        }
        // Hosts call this on the main / UI thread (e.g. project save,
        // preset capture). Bounded `try_lock_for` keeps a concurrent
        // hot-reload from hanging the host for the full reload window;
        // on miss the host receives an empty blob - same observable
        // shape as a plugin that has no extra state. Matches the host
        // contract better than a UI hang.
        // The lock still serializes against the audio thread's `process`
        // (both take the loader mutex), but the save runs through the
        // dylib that MADE `self.state` - its `state_origin`, not the
        // currently loaded one. A watcher swap between blocks can leave
        // `self.state` an older dylib's allocation, and the new dylib's
        // `save_state` over it would read the old bytes under the new
        // layout (UB). The origin fn is always correct for `self.state`,
        // and in the common no-swap case it *is* the current dylib's.
        let Some(loader) = self.loader.try_lock_for(GUI_LOCK_WAIT) else {
            return Vec::new();
        };
        let Some(state) = self.state.as_ref() else {
            return Vec::new();
        };
        let res = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
            state.save_via_origin()
        });
        if self.sync_dylib_panic(&loader, "save_state") {
            Vec::new()
        } else {
            res.unwrap_or_default()
        }
    }

    fn republish_snapshot(&mut self) {
        if self.panic_latch.is_failed() {
            return;
        }
        let loader_arc = Arc::clone(&self.loader);
        let Some(loader) = loader_arc.try_lock_for(GUI_LOCK_WAIT) else {
            return;
        };
        // Reconcile before snapshotting: the current dylib's symbols must
        // not run over a previous dylib's allocation.
        if !self.reconcile_state(&loader) {
            return;
        }
        // Host thread, plugin owned: serialize live.
        let Some(state) = self.state.as_ref().map(ErasedDspState::as_ptr) else {
            return;
        };
        let bytes = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
            loader.save_state(state)
        });
        if !self.sync_dylib_panic(&loader, "republish_snapshot")
            && let Some(bytes) = bytes
        {
            self.snapshots.store_inline(|buf| {
                buf.clear();
                buf.extend_from_slice(&bytes);
            });
        }
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), StateLoadError> {
        if self.panic_latch.is_failed() {
            return Err(StateLoadError::Malformed(
                "plugin panicked; re-prepare required",
            ));
        }
        // Same trade-off as `save_state`: bounded wait keeps the UI
        // thread from blocking through a reload. On timeout we report
        // success-with-no-op so the host doesn't surface a load
        // failure for what is effectively a reload race. If the host
        // load was carrying real preset bytes, the watcher's reload
        // will pull them back from the next user-driven preset
        // refresh; the alternative (UI hang) is worse.
        let loader_arc = Arc::clone(&self.loader);
        let Some(loader) = loader_arc.try_lock_for(GUI_LOCK_WAIT) else {
            return Ok(());
        };
        // Reconcile before restoring: `self.state` must be an allocation
        // of the current dylib before its `load_state` writes into it.
        if !self.reconcile_state(&loader) {
            return Ok(());
        }
        // The loader restores into `state` and fires `state_changed` in
        // the same window (so the next `process` sees refreshed caches),
        // matching the static shell's policy.
        let Some(state) = self.state.as_mut().map(ErasedDspState::as_mut_ptr) else {
            return Ok(());
        };
        let result = run_audio_block_latched::<P, _>(&self.panic_latch, "hot-reload", || {
            loader.load_state(state, data)
        });
        let dylib_panicked = self.sync_dylib_panic(&loader, "load_state");
        drop(loader);
        if dylib_panicked {
            return Err(StateLoadError::Other("dylib panicked in load_state".into()));
        }
        result.unwrap_or_else(|| Err(StateLoadError::Other("dylib panicked in load_state".into())))
    }

    fn migrate_state(
        _foreign: &moose_core::state::ForeignState,
    ) -> Option<moose_core::state::MigratedState>
    where
        Self: Sized,
    {
        // Receiverless: the logic type lives behind the loader's
        // `Box<dyn PluginLogicCore>` per instance, which an
        // associated function can't reach. Shell mode is a dev
        // configuration; legacy-state migration only runs in static
        // builds (the shape every shipped plugin uses).
        log::warn!(
            "moose-hot: host offered foreign state but --shell builds don't \
             route migrate_state; load will be reported as failed"
        );
        None
    }

    fn latency(&self) -> u32 {
        // Read the audio-thread-updated atomic snapshot rather than
        // dispatching through `&PluginLogic` (which would race with
        // the audio thread's `&mut PluginLogic` and require the
        // loader lock).
        self.latency_cache.load(Ordering::Relaxed)
    }

    fn tail(&self) -> u32 {
        self.tail_cache.load(Ordering::Relaxed)
    }

    fn get_meter(&self, meter_id: u32) -> f32 {
        self.meters.read(meter_id)
    }
}

impl<P: Params, S: Sample> Drop for HotShell<P, S> {
    fn drop(&mut self) {
        // Signal the watcher to stop immediately (even if an `EditorBuilder`
        // closure still holds a clone of `self.loader`).
        self.watcher_stop.store(true, Ordering::Release);
        if let Some(tasks) = &self.tasks {
            tasks.close();
        }
        // Free the DSP state through the dylib that produced it (its
        // `Drop` glue lives there). Every activated generation remains mapped
        // for process lifetime, including after this loader is dropped.
        self.drop_state();
    }
}

// Hot-reload is single-crate via `--features shell`, generated by
// `moose::plugin!` in `moose/src/plugin_macro.rs`. `HotShell<P>` is
// public-but-unadvertised because `__plugin_hot_reload!` wraps it via
// `moose::__reexport::HotShell`. The shell now hands the format
// wrapper whatever `PluginLogic::editor()` returns - no wrapper /
// watcher / hot-swap is mediated by moose-loader. Editor-side
// reload (swap-on-dylib-change while the window is open) is no
// longer supported; reopening the editor picks up the new build.

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use moose_core::events::TransportInfo;
    use moose_params::DynamicParams;
    use std::sync::atomic::AtomicUsize;

    type TestParams = DynamicParams<0>;

    fn make_shell(loader: NativeLoader<f32>, params: Arc<TestParams>) -> HotShell<TestParams, f32> {
        let watcher_stop = loader.watcher_stop_flag();
        let initial_swap = loader.swap_generation();
        let panic_latch = PanicLatch::new();
        let state = run_audio_block_latched::<TestParams, _>(&panic_latch, "hot-reload", || {
            loader.init_state()
        })
        .flatten()
        .and_then(|(st, origin)| {
            // SAFETY: `loader.init_state()` returned an owned allocation paired with `origin`.
            unsafe { ErasedDspState::from_raw(st, origin) }
        });
        HotShell {
            loader: Arc::new(Mutex::new(loader)),
            watcher_stop,
            params,
            tasks: None,
            state,
            meters: moose_core::meters::MeterStore::new(),
            snapshots: moose_core::snapshot::SnapshotSlot::new(),
            sample_rate: 44100.0,
            max_block_size: 1024,
            frame_bound: PreparationFrameBound::NegotiatedHost,
            host: None,
            process_mode: ProcessMode::Realtime,
            state_generation: initial_swap,
            reset_pending: false,
            latency_cache: AtomicU32::new(0),
            tail_cache: AtomicU32::new(0),
            panic_latch,
        }
    }

    #[test]
    fn drop_state_clears_handle_before_invoking_panicking_drop() {
        fn init_box(
            _: *const (),
            _: Option<AnyTaskSpawner>,
            _: Option<InstanceContext>,
        ) -> *mut () {
            Box::into_raw(Box::new(123u64)).cast()
        }
        fn panicking_drop(ptr: *mut ()) {
            // SAFETY: `ptr` was allocated by `init_box` as `Box<u64>`.
            drop(unsafe { Box::from_raw(ptr.cast::<u64>()) });
            panic!("drop panicked after freeing");
        }
        let params = Arc::new(TestParams::default());
        let ptr = Arc::as_ptr(&params).cast::<()>();
        let loader = NativeLoader::<f32>::from_test_symbols(
            ptr,
            Some(Arc::clone(&params) as Arc<dyn std::any::Any + Send + Sync>),
            init_box,
            panicking_drop,
            |_, _, _| true,
            |_, _, _| {},
            |_, _, _, _, _| ProcessStatus::Normal,
            |_| Vec::new(),
            |_, _| Ok(()),
        );
        let mut shell = make_shell(loader, params);
        assert!(shell.state.is_some());

        shell.drop_state();
        assert!(
            shell.state.is_none(),
            "self.state must be cleared before origin.drop so a panic cannot leave a dangling handle"
        );
        assert!(
            shell.is_panicked(),
            "panic in drop_state must trip PanicLatch"
        );
    }

    #[test]
    fn process_panic_trips_latch_silences_outputs_and_recovers_only_after_prepare() {
        static PROCESS_CALLS: AtomicUsize = AtomicUsize::new(0);
        static SHOULD_PANIC: AtomicBool = AtomicBool::new(true);
        fn init_box(
            _: *const (),
            _: Option<AnyTaskSpawner>,
            _: Option<InstanceContext>,
        ) -> *mut () {
            Box::into_raw(Box::new(0u64)).cast()
        }
        fn drop_box(ptr: *mut ()) {
            // SAFETY: `ptr` was allocated by `init_box` as `Box<u64>`.
            drop(unsafe { Box::from_raw(ptr.cast::<u64>()) });
        }
        fn process_fn(
            _: *mut (),
            _: *const (),
            buffer: &mut AudioBuffer<f32>,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            PROCESS_CALLS.fetch_add(1, Ordering::SeqCst);
            if SHOULD_PANIC.load(Ordering::SeqCst) {
                buffer.output(0).fill(0.99);
                panic!("hostile dylib process panic");
            }
            buffer.output(0).fill(0.25);
            ProcessStatus::Normal
        }

        PROCESS_CALLS.store(0, Ordering::SeqCst);
        SHOULD_PANIC.store(true, Ordering::SeqCst);

        let params = Arc::new(TestParams::default());
        let ptr = Arc::as_ptr(&params).cast::<()>();
        let loader = NativeLoader::<f32>::from_test_symbols(
            ptr,
            Some(Arc::clone(&params) as Arc<dyn std::any::Any + Send + Sync>),
            init_box,
            drop_box,
            |_, _, _| true,
            |_, _, _| {},
            process_fn,
            |_| b"saved".to_vec(),
            |_, _| Ok(()),
        );
        let mut shell = make_shell(loader, params);

        let input = vec![0.5f32; 16];
        let mut output = vec![0.75f32; 16];
        let inputs: Vec<&[f32]> = vec![&input];
        let mut outputs: Vec<&mut [f32]> = vec![&mut output];
        // SAFETY: `inputs` and `outputs` are valid slices of length 16.
        let mut buf = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 16) };
        let events = EventList::default();
        let transport = TransportInfo::default();
        let mut out_events = EventList::default();
        let mut ctx = ProcessContext::new(&transport, 48_000.0, 16, &mut out_events);

        // First call panics -> caught, latched, outputs silenced.
        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert!(shell.is_panicked());
        assert_eq!(PROCESS_CALLS.load(Ordering::SeqCst), 1);
        assert!(buf.output(0).iter().all(|&s| s == 0.0));

        // Second call must NOT invoke dylib process while latched, and must silence output.
        buf.output(0).fill(0.8);
        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert_eq!(PROCESS_CALLS.load(Ordering::SeqCst), 1);
        assert!(buf.output(0).iter().all(|&s| s == 0.0));

        // save_state / load_state must refuse to run while latched.
        assert_eq!(shell.save_state(), [] as [u8; 0]);
        assert!(shell.load_state(&[1, 2, 3]).is_err());

        // Recovery after a fresh prepare clears the latch and rebuilds state.
        SHOULD_PANIC.store(false, Ordering::SeqCst);
        let prep = PreparationConfig::new(
            AudioConfig::new(48_000.0, 16),
            PreparationFrameBound::ExplicitDriver,
        );
        assert_eq!(shell.prepare(&prep), Ok(()));
        assert!(!shell.is_panicked());

        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert_eq!(PROCESS_CALLS.load(Ordering::SeqCst), 2);
        assert!(
            buf.output(0)
                .iter()
                .all(|&s| (s - 0.25).abs() < f32::EPSILON)
        );
    }

    #[test]
    fn reconcile_state_drops_unprepared_state_when_reloaded_prepare_fails() {
        static PROCESS_CALLS: AtomicUsize = AtomicUsize::new(0);
        fn init_box(
            _: *const (),
            _: Option<AnyTaskSpawner>,
            _: Option<InstanceContext>,
        ) -> *mut () {
            Box::into_raw(Box::new(0u64)).cast()
        }
        fn drop_box(ptr: *mut ()) {
            // SAFETY: `ptr` was allocated by `init_box` as `Box<u64>`.
            drop(unsafe { Box::from_raw(ptr.cast::<u64>()) });
        }
        fn process_fn(
            _: *mut (),
            _: *const (),
            _: &mut AudioBuffer<f32>,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            PROCESS_CALLS.fetch_add(1, Ordering::SeqCst);
            ProcessStatus::Normal
        }

        PROCESS_CALLS.store(0, Ordering::SeqCst);

        let params = Arc::new(TestParams::default());
        let ptr = Arc::as_ptr(&params).cast::<()>();
        let loader = NativeLoader::<f32>::from_test_symbols(
            ptr,
            Some(Arc::clone(&params) as Arc<dyn std::any::Any + Send + Sync>),
            init_box,
            drop_box,
            |_, _, _| false, // prepare always refuses
            |_, _, _| {},
            process_fn,
            |_| Vec::new(),
            |_, _| Ok(()),
        );
        let mut shell = make_shell(loader, params);
        shell.loader.lock().bump_test_swap_generation();

        let input = vec![0.5f32; 8];
        let mut output = vec![0.5f32; 8];
        let inputs: Vec<&[f32]> = vec![&input];
        let mut outputs: Vec<&mut [f32]> = vec![&mut output];
        // SAFETY: `inputs` and `outputs` are valid slices of length 8.
        let mut buf = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 8) };
        let events = EventList::default();
        let transport = TransportInfo::default();
        let mut out_events = EventList::default();
        let mut ctx = ProcessContext::new(&transport, 48_000.0, 8, &mut out_events);

        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert!(
            shell.state.is_none(),
            "reconcile_state must drop state when reloaded prepare refuses"
        );
        assert_eq!(
            PROCESS_CALLS.load(Ordering::SeqCst),
            0,
            "process must never run on unprepared reloaded state"
        );
        assert!(buf.output(0).iter().all(|&s| s == 0.0));
    }

    #[test]
    fn editor_builder_keeps_params_alive_after_hot_shell_drop() {
        let shell = HotShell::<TestParams, f32>::new(
            Arc::new(TestParams::default()),
            PathBuf::from("/nonexistent/moose_params_lifetime_test.so"),
        );
        let weak_params = Arc::downgrade(&shell.params);
        let builder = shell.editor_builder();
        let watcher_stop = Arc::clone(&shell.watcher_stop);
        drop(shell);

        assert!(
            watcher_stop.load(Ordering::Acquire),
            "dropping HotShell must stop the watcher even if editor_builder outlives it"
        );
        assert!(
            weak_params.upgrade().is_some(),
            "NativeLoader must keep params alive while editor_builder holds the loader"
        );
        drop(builder);
        assert!(
            weak_params.upgrade().is_none(),
            "params must release once both HotShell and editor_builder drop"
        );
    }

    #[test]
    fn erased_dsp_state_rejects_null_and_drops_once_on_unwind() {
        static UNWIND_DROPS: AtomicUsize = AtomicUsize::new(0);
        fn drop_tracked(ptr: *mut ()) {
            UNWIND_DROPS.fetch_add(1, Ordering::SeqCst);
            // SAFETY: `ptr` was allocated below as `Box<u64>`.
            drop(unsafe { Box::from_raw(ptr.cast::<u64>()) });
        }
        let origin = StateOrigin {
            drop: drop_tracked,
            save: |_| Vec::new(),
        };

        UNWIND_DROPS.store(0, Ordering::SeqCst);
        // SAFETY: null pointer is safely rejected by `NonNull::new`.
        let null_handle = unsafe { ErasedDspState::from_raw(std::ptr::null_mut(), origin) };
        assert!(null_handle.is_none());
        assert_eq!(UNWIND_DROPS.load(Ordering::SeqCst), 0);

        let raw = Box::into_raw(Box::new(77u64)).cast::<()>();
        // SAFETY: `raw` is a fresh exclusively owned `Box<u64>` paired with `origin`.
        let handle = unsafe { ErasedDspState::from_raw(raw, origin) }.expect("non-null state");
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _owned = handle;
            panic!("simulated unwind while holding ErasedDspState");
        }));
        assert!(unwound.is_err());
        assert_eq!(
            UNWIND_DROPS.load(Ordering::SeqCst),
            1,
            "ErasedDspState must drop its allocation exactly once during stack unwind"
        );
    }

    #[test]
    fn erased_dsp_state_drops_exactly_once_across_normal_drop_reload_and_reload_panics() {
        use std::sync::Mutex as StdMutex;

        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        static DROPPED_IDS: StdMutex<Vec<usize>> = StdMutex::new(Vec::new());
        static PANIC_IN_SAVE: AtomicBool = AtomicBool::new(false);
        static PANIC_IN_LOAD: AtomicBool = AtomicBool::new(false);
        static PANIC_IN_PREPARE: AtomicBool = AtomicBool::new(false);

        fn reset_trackers() {
            NEXT_ID.store(1, Ordering::SeqCst);
            DROPPED_IDS.lock().unwrap().clear();
            PANIC_IN_SAVE.store(false, Ordering::SeqCst);
            PANIC_IN_LOAD.store(false, Ordering::SeqCst);
            PANIC_IN_PREPARE.store(false, Ordering::SeqCst);
        }

        fn init_id(_: *const (), _: Option<AnyTaskSpawner>, _: Option<InstanceContext>) -> *mut () {
            let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
            Box::into_raw(Box::new(id)).cast()
        }
        fn drop_id(ptr: *mut ()) {
            // SAFETY: `ptr` was allocated by `init_id` as `Box<usize>`.
            let id = *unsafe { Box::from_raw(ptr.cast::<usize>()) };
            DROPPED_IDS.lock().unwrap().push(id);
        }
        fn save_id(ptr: *const ()) -> Vec<u8> {
            assert!(!PANIC_IN_SAVE.load(Ordering::SeqCst), "reload save panic");
            // SAFETY: `ptr` points to a live `usize` created by `init_id`.
            let id = unsafe { *ptr.cast::<usize>() };
            id.to_le_bytes().to_vec()
        }
        #[expect(
            clippy::unnecessary_wraps,
            reason = "must match the dylib load_state function-pointer signature"
        )]
        fn load_id(_: *mut (), _: &[u8]) -> Result<(), StateLoadError> {
            assert!(!PANIC_IN_LOAD.load(Ordering::SeqCst), "reload load panic");
            Ok(())
        }
        fn prepare_id(_: *mut (), _: *const (), _: &PreparationConfig) -> bool {
            assert!(
                !PANIC_IN_PREPARE.load(Ordering::SeqCst),
                "reload prepare panic"
            );
            true
        }

        let make_tracked_shell = || {
            let params = Arc::new(TestParams::default());
            let ptr = Arc::as_ptr(&params).cast::<()>();
            let loader = NativeLoader::<f32>::from_test_symbols(
                ptr,
                Some(Arc::clone(&params) as Arc<dyn std::any::Any + Send + Sync>),
                init_id,
                drop_id,
                prepare_id,
                |_, _, _| {},
                |_, _, _, _, _| ProcessStatus::Normal,
                save_id,
                load_id,
            );
            make_shell(loader, params)
        };

        let run_block = |shell: &mut HotShell<TestParams, f32>| {
            let input = vec![0.0f32; 8];
            let mut output = vec![0.0f32; 8];
            let inputs: Vec<&[f32]> = vec![&input];
            let mut outputs: Vec<&mut [f32]> = vec![&mut output];
            // SAFETY: `inputs` and `outputs` are valid slices of length 8.
            let mut buf = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 8) };
            let events = EventList::default();
            let transport = TransportInfo::default();
            let mut out_events = EventList::default();
            let mut ctx = ProcessContext::new(&transport, 48_000.0, 8, &mut out_events);
            let _ = shell.process(&mut buf, &events, &mut ctx);
        };

        // 1. Normal drop: state #1 allocated and dropped exactly once.
        reset_trackers();
        {
            let _shell = make_tracked_shell();
            assert_eq!(*DROPPED_IDS.lock().unwrap(), [] as [usize; 0]);
        }
        assert_eq!(*DROPPED_IDS.lock().unwrap(), vec![1]);

        // 2. Reload replacement: state #1 dropped on swap, state #2 dropped on shell drop.
        reset_trackers();
        {
            let mut shell = make_tracked_shell();
            shell.loader.lock().bump_test_swap_generation();
            run_block(&mut shell);
            assert_eq!(
                *DROPPED_IDS.lock().unwrap(),
                vec![1],
                "old state must drop once on reload replacement"
            );
            assert!(shell.state.is_some());
        }
        assert_eq!(
            *DROPPED_IDS.lock().unwrap(),
            vec![1, 2],
            "reloaded state must drop once when shell drops"
        );

        // 3a. Panic in origin `save` during reload: state #1 still drops once, shell latches.
        reset_trackers();
        {
            let mut shell = make_tracked_shell();
            PANIC_IN_SAVE.store(true, Ordering::SeqCst);
            shell.loader.lock().bump_test_swap_generation();
            run_block(&mut shell);
            assert!(shell.is_panicked());
            assert!(shell.state.is_none());
            assert_eq!(
                *DROPPED_IDS.lock().unwrap(),
                vec![1],
                "old state must drop once even when reload save panics"
            );
        }
        assert_eq!(
            *DROPPED_IDS.lock().unwrap(),
            vec![1],
            "dropping latched shell must not double-drop state #1"
        );

        // 3b. Panic in `load_state` during reload: old #1 and newly init'd #2 both drop once.
        reset_trackers();
        {
            let mut shell = make_tracked_shell();
            PANIC_IN_LOAD.store(true, Ordering::SeqCst);
            shell.loader.lock().bump_test_swap_generation();
            run_block(&mut shell);
            assert!(shell.is_panicked());
            assert!(shell.state.is_none());
            assert_eq!(
                *DROPPED_IDS.lock().unwrap(),
                vec![1, 2],
                "both old and newly allocated state must drop once when reload load_state panics"
            );
        }
        assert_eq!(*DROPPED_IDS.lock().unwrap(), vec![1, 2]);

        // 3c. Panic in `prepare` during reload: old #1 and newly init'd #2 both drop once.
        reset_trackers();
        {
            let mut shell = make_tracked_shell();
            PANIC_IN_PREPARE.store(true, Ordering::SeqCst);
            shell.loader.lock().bump_test_swap_generation();
            run_block(&mut shell);
            assert!(shell.is_panicked());
            assert!(shell.state.is_none());
            assert_eq!(
                *DROPPED_IDS.lock().unwrap(),
                vec![1, 2],
                "both old and newly allocated state must drop once when reload prepare panics"
            );
        }
        assert_eq!(*DROPPED_IDS.lock().unwrap(), vec![1, 2]);
    }

    #[test]
    fn dylib_caught_panic_flag_trips_hot_shell_latch_and_recovers_on_prepare() {
        static DYLIB_PANICKED: AtomicBool = AtomicBool::new(false);
        static TRIGGER_PANIC: AtomicBool = AtomicBool::new(true);
        static PROCESS_CALLS: AtomicUsize = AtomicUsize::new(0);

        fn take_panic_flag() -> bool {
            DYLIB_PANICKED.swap(false, Ordering::AcqRel)
        }
        fn init_box(
            _: *const (),
            _: Option<AnyTaskSpawner>,
            _: Option<InstanceContext>,
        ) -> *mut () {
            Box::into_raw(Box::new(0u64)).cast()
        }
        fn drop_box(ptr: *mut ()) {
            // SAFETY: `ptr` was allocated by `init_box` as `Box<u64>`.
            drop(unsafe { Box::from_raw(ptr.cast::<u64>()) });
        }
        // Mirrors `export_plugin!`'s dylib-local panic firewall: catches the
        // panic inside the dylib (no unwind across FFI) and sets the atomic flag.
        fn contained_process(
            _: *mut (),
            _: *const (),
            buffer: &mut AudioBuffer<f32>,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            PROCESS_CALLS.fetch_add(1, Ordering::SeqCst);
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if TRIGGER_PANIC.load(Ordering::SeqCst) {
                    buffer.output(0).fill(0.9);
                    panic!("dylib-internal panic");
                }
                buffer.output(0).fill(0.35);
                ProcessStatus::Normal
            }));
            res.unwrap_or_else(|_| {
                buffer.output(0).fill(0.0);
                DYLIB_PANICKED.store(true, Ordering::Release);
                ProcessStatus::Normal
            })
        }

        DYLIB_PANICKED.store(false, Ordering::SeqCst);
        TRIGGER_PANIC.store(true, Ordering::SeqCst);
        PROCESS_CALLS.store(0, Ordering::SeqCst);

        let params = Arc::new(TestParams::default());
        let ptr = Arc::as_ptr(&params).cast::<()>();
        let loader = NativeLoader::<f32>::from_test_symbols(
            ptr,
            Some(Arc::clone(&params) as Arc<dyn std::any::Any + Send + Sync>),
            init_box,
            drop_box,
            |_, _, _| true,
            |_, _, _| {},
            contained_process,
            |_| Vec::new(),
            |_, _| Ok(()),
        )
        .with_test_panic_flag(take_panic_flag);
        let mut shell = make_shell(loader, params);

        let input = vec![0.5f32; 8];
        let mut output = vec![0.75f32; 8];
        let inputs: Vec<&[f32]> = vec![&input];
        let mut outputs: Vec<&mut [f32]> = vec![&mut output];
        // SAFETY: `inputs` and `outputs` are valid slices of length 8.
        let mut buf = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 8) };
        let events = EventList::default();
        let transport = TransportInfo::default();
        let mut out_events = EventList::default();
        let mut ctx = ProcessContext::new(&transport, 48_000.0, 8, &mut out_events);

        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert!(
            shell.is_panicked(),
            "HotShell must latch when moose_take_panic_flag_v1 reports a dylib-caught panic"
        );
        assert!(
            !DYLIB_PANICKED.load(Ordering::Acquire),
            "HotShell must consume/clear the dylib panic flag"
        );
        assert!(buf.output(0).iter().all(|&s| s == 0.0));
        assert_eq!(PROCESS_CALLS.load(Ordering::SeqCst), 1);

        // Latched shell must not invoke process again.
        buf.output(0).fill(0.8);
        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert_eq!(PROCESS_CALLS.load(Ordering::SeqCst), 1);
        assert!(buf.output(0).iter().all(|&s| s == 0.0));

        // Fresh prepare clears the latch and resumes audio.
        TRIGGER_PANIC.store(false, Ordering::SeqCst);
        let prep = PreparationConfig::new(
            AudioConfig::new(48_000.0, 8),
            PreparationFrameBound::ExplicitDriver,
        );
        assert_eq!(shell.prepare(&prep), Ok(()));
        assert!(!shell.is_panicked());

        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert_eq!(PROCESS_CALLS.load(Ordering::SeqCst), 2);
        assert!(
            buf.output(0)
                .iter()
                .all(|&s| (s - 0.35).abs() < f32::EPSILON)
        );
    }
}
