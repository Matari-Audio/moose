//! `NativeLoader` - loads and hot-reloads a plugin dylib.
//!
//! Uses native Rust ABI (no C translation layer). Verifies
//! compatibility via `AbiCanary` + symbol presence before use. The
//! dylib exports a flat set of functions over an opaque `*mut ()` state
//! pointer (see `export_plugin!`); the loader resolves them into
//! [`LogicSymbols`]. The DSP state itself is owned by the shell
//! ([`crate::shell::HotShell`]), not the loader, so it can survive a
//! reload - the loader only swaps the code.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;

/// Process-wide counter assigning a unique `instance_id` to each
/// `NativeLoader` constructed in this process. Used as a tiebreaker
/// in temp-file names so two plugins hot-reloading the same dylib
/// path (multi-instance / dual-bus session) can't collide on a
/// `<stem>-moose<id>.so` filename.
///
/// A truly per-instance counter wouldn't help: each `NativeLoader`
/// needs an ID *unique among other `NativeLoaders` in the same
/// process*, and only a process-scoped atomic can guarantee that.
/// `Relaxed` ordering is sufficient - the only consumer is the
/// owning `NativeLoader`, which reads the value back from its own
/// `instance_id` field, never via a re-load of `LOADER_ID`.
static LOADER_ID: AtomicU64 = AtomicU64::new(0);

use libloading::{Library, Symbol};

use crate::canary::AbiCanary;
use moose_core::buffer::AudioBuffer;
use moose_core::config::AudioConfig;
use moose_core::events::EventList;
use moose_core::plugin::PreparationConfig;
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::state::StateLoadError;
use moose_core::tasks::{AnyTaskSpawner, InstanceContext};
use moose_params::sample::Sample;

/// Handlers are contractually short/nonblocking. A reload closes admission
/// and gives admitted schedulers plus in-flight handlers this bounded window
/// to leave; a missed deadline reopens the old generation unchanged.
const TASK_RETIRE_WAIT: Duration = Duration::from_millis(250);

/// The `moose_process` export's signature (state, params, buffer,
/// events, ctx) -> status. Aliased to keep [`LogicSymbols`] readable.
type ProcessFn<S> =
    fn(*mut (), *const (), &mut AudioBuffer<S>, &EventList, &mut ProcessContext) -> ProcessStatus;

/// The `moose_drop_state` export's signature. The shell keeps one of
/// these alongside its state so the allocation is freed by the dylib
/// that made it, even after a reload.
pub type StateDropFn = fn(*mut ());

/// The subset of a dylib's exports the shell binds to the exact state
/// allocation that dylib produced, so it can operate on that state even
/// after a reload swaps the active symbol table. Both are bare `fn`
/// pointers into the origin dylib's code. Every activated generation stays
/// mapped for the rest of the process, so these pointers remain valid even
/// when an editor or wrapper object outlives the loader instance.
#[derive(Clone, Copy)]
pub struct StateOrigin {
    /// Frees the allocation with the layout that made it.
    pub drop: StateDropFn,
    /// Serializes the live state into the plugin's persistence blob, so a
    /// reload can restore it into freshly-init'd state under the new code
    /// rather than reinterpret the old bytes - which is UB when the layout
    /// changed in a way size / align can't see.
    pub save: fn(*const ()) -> Vec<u8>,
}

/// A scalar class is not an executable lease. Only legacy synchronous logic
/// may enter this loader until worker teardown/reload lifetime is qualified.
fn legacy_preparation_class(class: Option<u32>) -> bool {
    matches!(class, None | Some(0))
}

/// Run a dylib-exported function under a panic firewall while its library is
/// still mapped. Any panic payload (which may contain `&'static str` or vtables
/// pointing into the dylib's `.rodata` / `.text`) is copied to an owned message
/// and explicitly dropped BEFORE this function returns, so callers may safely
/// `dlclose` a rejected candidate afterwards without use-after-unmap.
fn call_dylib_guarded<R>(what: &str, f: impl FnOnce() -> R) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_owned());
            // Drop the payload while the dylib is still mapped: its vtable /
            // drop glue may live in the candidate dylib's code segment.
            drop(payload);
            log::error!("moose-hot: dylib panicked in {what}: {msg}");
            None
        }
    }
}

/// The flat function-pointer table resolved from a loaded dylib. Every
/// entry operates on an opaque `*mut ()` / `*const ()` state pointer
/// (an erased `Box<State>`) plus a `*const ()` params pointer (the
/// shell's `Arc<Params>`). The loader keeps every activated generation
/// mapped for the rest of the process.
#[derive(Clone, Copy)]
struct LogicSymbols<S: Sample> {
    warm_tasks: fn() -> bool,
    quiesce_tasks: fn(Duration) -> bool,
    shutdown_tasks: fn(),
    build_tasks: fn(*const ()) -> Option<AnyTaskSpawner>,
    init_state: fn(*const (), Option<AnyTaskSpawner>, Option<InstanceContext>) -> *mut (),
    drop_state: StateDropFn,
    reset: fn(*mut (), *const (), &AudioConfig),
    prepare: fn(*mut (), *const (), &PreparationConfig) -> bool,
    process: ProcessFn<S>,
    latency: fn(*const ()) -> u32,
    tail: fn(*const ()) -> u32,
    save_state: fn(*const ()) -> Vec<u8>,
    load_state: fn(*mut (), &[u8]) -> Result<(), StateLoadError>,
    state_changed: fn(*mut (), *const ()),
    /// Optional export: returns and clears whether a panic was caught inside
    /// the logic dylib since the last check (prevents foreign-exception abort
    /// across `cdylib` boundaries while still letting `HotShell` latch).
    take_panic_flag: Option<fn() -> bool>,
    /// Whether the plugin opts into DSP-state carry-over across a reload
    /// (`PRESERVE_DSP_STATE`). When false the shell re-inits on every
    /// reload instead of round-tripping the state through save / load.
    preserve: bool,
}

impl<S: Sample> LogicSymbols<S> {
    /// Resolve every exported symbol from `lib`. Returns `None` (and
    /// logs) if any is missing - a stale dylib built before the flat ABI
    /// won't have them, and is refused rather than half-bound.
    ///
    /// # Safety
    /// `lib` must be a moose logic dylib whose `AbiCanary` already
    /// matched the shell (checked before this call), so each symbol has
    /// the signature named here.
    unsafe fn resolve(lib: &Library) -> Option<Self> {
        // Each `*sym` copies the bare `fn` pointer out of the borrowed
        // `Symbol`; it stays valid as long as `lib`'s code is mapped,
        // which the loader guarantees for every bound/retired generation.
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                // SAFETY: caller verified `lib`'s `AbiCanary` matches this shell,
                // guaranteeing every exported flat-ABI symbol has the exact
                // Rust signature named here while `lib` remains mapped.
                let s: Symbol<$ty> = match unsafe { lib.get($name) } {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!(
                            "missing export {} (stale pre-flat-ABI dylib?): {e}",
                            std::str::from_utf8($name).unwrap_or("?")
                        );
                        return None;
                    }
                };
                *s
            }};
        }
        let preserve_fn: fn() -> bool = sym!(b"moose_preserve_dsp_state", fn() -> bool);
        let preserve = call_dylib_guarded("moose_preserve_dsp_state", preserve_fn)?;
        // SAFETY: `moose_take_panic_flag_v1` is a versioned optional export
        // emitted by `export_plugin!` with signature `fn() -> bool`; `lib`'s
        // canary already matched this shell.
        let take_panic_flag = unsafe { lib.get::<fn() -> bool>(b"moose_take_panic_flag_v1") }
            .ok()
            .map(|s| *s);
        Some(Self {
            warm_tasks: sym!(b"moose_warm_tasks", fn() -> bool),
            quiesce_tasks: sym!(b"moose_quiesce_tasks", fn(Duration) -> bool),
            shutdown_tasks: sym!(b"moose_shutdown_tasks", fn()),
            build_tasks: sym!(
                b"moose_build_tasks",
                fn(*const ()) -> Option<AnyTaskSpawner>
            ),
            init_state: sym!(
                b"moose_init_state",
                fn(*const (), Option<AnyTaskSpawner>, Option<InstanceContext>) -> *mut ()
            ),
            drop_state: sym!(b"moose_drop_state", fn(*mut ())),
            reset: sym!(b"moose_reset", fn(*mut (), *const (), &AudioConfig)),
            prepare: sym!(
                b"moose_prepare_v2",
                fn(*mut (), *const (), &PreparationConfig) -> bool
            ),
            process: sym!(b"moose_process", ProcessFn<S>),
            latency: sym!(b"moose_latency", fn(*const ()) -> u32),
            tail: sym!(b"moose_tail", fn(*const ()) -> u32),
            save_state: sym!(b"moose_save_state", fn(*const ()) -> Vec<u8>),
            load_state: sym!(
                b"moose_load_state",
                fn(*mut (), &[u8]) -> Result<(), StateLoadError>
            ),
            state_changed: sym!(b"moose_state_changed", fn(*mut (), *const ())),
            take_panic_flag,
            preserve,
        })
    }
}

/// Verified candidate dylib + resolved symbol table, ready to swap in.
///
/// Implements `Drop` as a RAII cleanup guard: any rejected or unwound
/// candidate shuts down its warmed task pool (under a panic firewall), drops
/// its task handles while code is still mapped, unloads the library, and
/// deletes its temp copy. Only [`Self::activate`] disarms cleanup.
struct Candidate<S: Sample> {
    tasks: Option<AnyTaskSpawner>,
    symbols: LogicSymbols<S>,
    /// Declared after `tasks` so automatic field drop keeps the code mapped
    /// until every task queue/handler from this rejected candidate is gone.
    library: Option<Library>,
    hash: u32,
    mtime: SystemTime,
    /// Path of the versioned copy in the system temp dir. Rejected candidates
    /// remove it; activated generations retain it with their permanent map.
    temp_path: PathBuf,
    warmed: bool,
    activated: bool,
}

impl<S: Sample> Candidate<S> {
    fn activate(
        mut self,
    ) -> (
        Option<AnyTaskSpawner>,
        LogicSymbols<S>,
        Library,
        u32,
        SystemTime,
    ) {
        self.activated = true;
        let tasks = self.tasks.take();
        let library = self
            .library
            .take()
            .expect("candidate activated without library");
        let symbols = LogicSymbols { ..self.symbols };
        (tasks, symbols, library, self.hash, self.mtime)
    }
}

impl<S: Sample> Drop for Candidate<S> {
    fn drop(&mut self) {
        if self.activated {
            return;
        }
        // The candidate was never activated, so no producer can reach its
        // lanes. Stop any pool warmed during validation BEFORE unloading code.
        if self.warmed {
            let shutdown = self.symbols.shutdown_tasks;
            let _ = call_dylib_guarded("moose_shutdown_tasks (candidate)", shutdown);
        }
        drop(self.tasks.take());
        drop(self.library.take());
        let _ = std::fs::remove_file(&self.temp_path);
    }
}

struct RetiredGeneration {
    tasks: Option<AnyTaskSpawner>,
    library: Library,
}

/// Manages a hot-reloadable plugin dylib.
///
/// Generic over `S` (the plugin's sample type - `f32` by default, the
/// host-wire format). A `prelude64` plugin built into a logic dylib
/// must be loaded by an `S = f64` shell; the precision is also baked
/// into [`AbiCanary::sample_precision`] so a mismatch fails the canary
/// check rather than silently binding to a wrong-shape vtable.
pub struct NativeLoader<S: Sample = f32> {
    /// Wrapper context for every generation's `init` (see `new_with_tasks`).
    instance: Option<InstanceContext>,
    dylib_path: PathBuf,
    library: Option<Library>,
    /// Resolved flat-ABI function table for the currently loaded dylib.
    /// `None` before the first successful load. State is not held here -
    /// the shell owns it so it can survive a reload.
    symbols: Option<LogicSymbols<S>>,
    /// Current logic generation's fixed typed lanes. The hot DSP path and
    /// `init` receive this exact bundle; the wrapper-facing route below is
    /// only an off-thread indirection for editor contexts.
    tasks: Option<AnyTaskSpawner>,
    task_route: Option<AnyTaskSpawner>,
    /// Raw pointer to the shell's `Arc<Params>` (type-erased), passed to
    /// every state-op symbol so the plugin shares the shell's params.
    params_ptr: *const (),
    last_modified: SystemTime,
    last_hash: u32,
    /// Set to true to stop the file watcher thread.
    watcher_stop: Arc<AtomicBool>,
    /// Old code + stopped task generations retained until instance teardown.
    /// Their library mappings are then intentionally kept for process
    /// lifetime because editors and state-origin pointers can outlive this
    /// loader.
    retired_generations: Vec<RetiredGeneration>,
    load_counter: u64,
    /// Count of successful library swaps (a `reload` that actually
    /// installed new code). Unlike `load_counter`, a failed reload
    /// attempt does not advance it, so the shell carries state over only
    /// when the code truly changed - a canary-rejected reload stays a
    /// no-op for the live DSP state.
    swap_generation: u64,
    /// Unique ID for this loader instance (used in temp file names).
    instance_id: u64,
    /// Optional strong owner for the allocation `params_ptr` points to
    /// (populated by `HotShell`). Keeps `params_ptr` valid for the entire
    /// lifetime of this loader — including while the watcher thread or an
    /// `EditorBuilder` clone outlives `HotShell`. Declared last so it drops
    /// after `library`, `tasks`, and `retired_generations`.
    _params_owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

// SAFETY: NativeLoader is only accessed from one thread at a time.
// The audio thread calls process/reload, the main thread calls render.
// The shell wraps access in a parking_lot::Mutex.
unsafe impl<S: Sample> Send for NativeLoader<S> {}

impl<S: Sample> NativeLoader<S> {
    /// Construct the loader and run the initial load.
    ///
    /// Does not spawn the file watcher - call
    /// [`NativeLoader::spawn_watcher`] after wrapping the loader in an
    /// `Arc<Mutex<...>>` so the watcher thread can drive reloads
    /// itself, off the audio thread.
    #[must_use]
    pub fn new(dylib_path: PathBuf, params_ptr: *const ()) -> Self {
        Self::new_with_tasks(dylib_path, params_ptr, None, None)
    }

    /// `instance` is the format wrapper's context, handed to every loaded
    /// generation's `init` (so a reload keeps the host identity and waker).
    #[must_use]
    pub fn new_with_tasks(
        dylib_path: PathBuf,
        params_ptr: *const (),
        task_route: Option<AnyTaskSpawner>,
        instance: Option<InstanceContext>,
    ) -> Self {
        Self::new_with_params_owner(dylib_path, params_ptr, None, task_route, instance)
    }

    /// Internal constructor used by `HotShell` to tie the `Arc<Params>` owner
    /// directly to this loader so `params_ptr` can never dangle during drop or
    /// if an `EditorBuilder` closure outlives the shell.
    #[must_use]
    pub(crate) fn new_with_params_owner(
        dylib_path: PathBuf,
        params_ptr: *const (),
        params_owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
        task_route: Option<AnyTaskSpawner>,
        instance: Option<InstanceContext>,
    ) -> Self {
        let mut loader = Self {
            instance,
            dylib_path,
            library: None,
            symbols: None,
            tasks: None,
            task_route,
            params_ptr,
            _params_owner: params_owner,
            last_modified: SystemTime::UNIX_EPOCH,
            last_hash: 0,
            watcher_stop: Arc::new(AtomicBool::new(false)),
            retired_generations: Vec::new(),
            load_counter: 0,
            swap_generation: 0,
            instance_id: LOADER_ID.fetch_add(1, Ordering::Relaxed),
        };
        loader.load();
        loader
    }

    /// Signal the file-watcher thread to stop promptly (test-only helper for
    /// deterministic `HotShell` unit tests with synthetic symbol tables).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_test_symbols(
        params_ptr: *const (),
        params_owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
        init_state: fn(*const (), Option<AnyTaskSpawner>, Option<InstanceContext>) -> *mut (),
        drop_state: StateDropFn,
        prepare: fn(*mut (), *const (), &PreparationConfig) -> bool,
        reset: fn(*mut (), *const (), &AudioConfig),
        process: ProcessFn<S>,
        save_state: fn(*const ()) -> Vec<u8>,
        load_state: fn(*mut (), &[u8]) -> Result<(), StateLoadError>,
    ) -> Self {
        Self {
            instance: None,
            dylib_path: PathBuf::new(),
            library: None,
            symbols: Some(LogicSymbols {
                warm_tasks: || true,
                quiesce_tasks: |_| true,
                shutdown_tasks: || {},
                build_tasks: |_| None,
                init_state,
                drop_state,
                reset,
                prepare,
                process,
                latency: |_| 0,
                tail: |_| 0,
                save_state,
                load_state,
                state_changed: |_, _| {},
                take_panic_flag: None,
                preserve: true,
            }),
            tasks: None,
            task_route: None,
            params_ptr,
            last_modified: SystemTime::UNIX_EPOCH,
            last_hash: 0,
            watcher_stop: Arc::new(AtomicBool::new(true)),
            retired_generations: Vec::new(),
            load_counter: 0,
            swap_generation: 0,
            instance_id: 0,
            _params_owner: params_owner,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_panic_flag(mut self, flag: fn() -> bool) -> Self {
        if let Some(symbols) = self.symbols.as_mut() {
            symbols.take_panic_flag = Some(flag);
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn bump_test_swap_generation(&mut self) {
        self.swap_generation += 1;
    }

    /// Shared stop flag for the file-watcher thread so `HotShell::drop` can
    /// signal shutdown without acquiring the loader mutex.
    pub(crate) fn watcher_stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.watcher_stop)
    }

    /// Spawn the file-mtime watcher thread.
    ///
    /// The watcher polls the dylib path; when mtime advances and
    /// settles, it acquires `loader` and runs [`NativeLoader::reload`]
    /// directly. This keeps the codesign / dlopen / canary-probe work
    /// off the audio thread - the audio thread only observes
    /// reloads via [`NativeLoader::swap_generation`] advances and carries
    /// its live state into the new code, resetting to match the config.
    ///
    /// Held as a `Weak` so dropping the last `Arc<Mutex<NativeLoader>>`
    /// breaks the watcher's reference and lets the thread exit on its
    /// next stop-flag check.
    pub fn spawn_watcher(loader: &Arc<Mutex<Self>>) {
        let weak = Arc::downgrade(loader);
        let (path, stop) = {
            let guard = loader.lock();
            (guard.dylib_path.clone(), guard.watcher_stop.clone())
        };
        std::thread::Builder::new()
            .name("moose-hot-watcher".into())
            .spawn(move || watch_loop::<S>(&path, &weak, &stop))
            .ok();
    }

    /// Build, verify, and instantiate a fresh dylib at `dylib_path`.
    /// Does not touch `self.library` / `self.plugin`. Caller decides
    /// whether to swap the old state out for the result.
    ///
    /// `new_hash` comes from the caller to avoid re-reading the dylib;
    /// `load` and `reload` already hashed it to detect "unchanged"
    /// before deciding to call us. Re-hashing inside here would double
    /// the per-reload I/O on a 5-20 MB dylib.
    fn build_candidate(&mut self, new_hash: u32) -> Option<Candidate<S>> {
        // Copy to versioned temp path to defeat macOS dyld cache.
        let temp = match self.copy_versioned() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("failed to copy dylib: {e}");
                return None;
            }
        };

        // macOS: ad-hoc codesign (required by SIP). If the temp path
        // is non-UTF-8 (rare - `std::env::temp_dir()` usually lives
        // under a UTF-8 prefix, but the user can override via env)
        // `to_str` fails and codesign would silently no-op against an
        // empty path. The `Library::new` call below then fails on
        // an unsigned dylib with an opaque SIP error, two error
        // sites from the root cause. Log up front so the cause is
        // visible.
        #[cfg(target_os = "macos")]
        if let Some(temp_str) = temp.to_str() {
            let _ = std::process::Command::new("codesign")
                .args(["--sign", "-", "--force", temp_str])
                .output();
        } else {
            log::warn!(
                "codesign skipped: temp dylib path is not valid UTF-8 ({}); \
                 dlopen will likely fail under SIP",
                temp.display()
            );
        }

        // SAFETY: `temp` is an isolated versioned copy of the watched plugin
        // dylib; `Library::new` loads it via `dlopen` and runs its initializers.
        let lib = match unsafe { Library::new(&temp) } {
            Ok(l) => l,
            Err(e) => {
                log::warn!("dlopen failed: {e}");
                let _ = std::fs::remove_file(&temp);
                return None;
            }
        };

        // After this point, every early-return drops `lib` (which may
        // close the dylib handle) and we then unlink the temp file so
        // it doesn't accumulate in /tmp across dozens of failed reloads
        // during iterative plugin development.
        let cleanup_temp = |lib: Library, temp: &std::path::Path| {
            drop(lib);
            let _ = std::fs::remove_file(temp);
        };

        // This scalar export has its own versioned name and no erased state.
        // Missing means an existing synchronous exporter. Required or unknown
        // classes are refused BEFORE canary/LogicSymbols/tasks/state/swap.
        // SAFETY: `moose_preparation_class_v1` is a versioned scalar export
        // with signature `fn() -> u32`.
        let preparation_class =
            match unsafe { lib.get::<fn() -> u32>(b"moose_preparation_class_v1") } {
                Ok(class_fn) => {
                    let Some(class) = call_dylib_guarded("moose_preparation_class_v1", *class_fn)
                    else {
                        cleanup_temp(lib, &temp);
                        return None;
                    };
                    Some(class)
                }
                Err(_) => None,
            };
        if !legacy_preparation_class(preparation_class) {
            log::warn!(
                "hot logic requires unsupported fallible preparation or has unknown preparation class"
            );
            cleanup_temp(lib, &temp);
            return None;
        }

        // The versioned symbol makes canary-layout evolution safe: the
        // struct returns by value, so a shell must never call a canary
        // of a different shape. A dylib exporting only an older
        // `moose_abi_canary*` fails the lookup and is refused here.
        // SAFETY: `moose_abi_canary_v3` is versioned to the exact `#[repr(C)]`
        // `AbiCanary` layout in this shell.
        let canary_fn: Symbol<fn() -> AbiCanary> = match unsafe { lib.get(b"moose_abi_canary_v3") }
        {
            Ok(f) => f,
            Err(e) => {
                log::warn!("missing moose_abi_canary_v3 export (stale logic dylib?): {e}");
                cleanup_temp(lib, &temp);
                return None;
            }
        };
        let Some(dylib_canary) = call_dylib_guarded("moose_abi_canary_v3", *canary_fn) else {
            cleanup_temp(lib, &temp);
            return None;
        };
        let shell_canary = AbiCanary::current::<S>();
        if !shell_canary.matches(&dylib_canary) {
            log::error!(
                "ABI mismatch - rebuild both shell and logic:\n{}",
                shell_canary.diff_report(&dylib_canary)
            );
            cleanup_temp(lib, &temp);
            return None;
        }

        // Resolve the flat-ABI symbol table. Symbol presence (plus the
        // canary above) replaces the old vtable probe: a mismatched or
        // stale dylib is missing these exports and is refused here.
        // SAFETY: the canary matched, so the exports have the signatures
        // `LogicSymbols::resolve` names.
        let Some(symbols) = (unsafe { LogicSymbols::<S>::resolve(&lib) }) else {
            cleanup_temp(lib, &temp);
            return None;
        };

        if self.params_ptr.is_null() {
            log::warn!("refusing hot-reload candidate: params pointer is null");
            cleanup_temp(lib, &temp);
            return None;
        }

        let Some(tasks) = call_dylib_guarded("moose_build_tasks", || {
            (symbols.build_tasks)(self.params_ptr)
        }) else {
            cleanup_temp(lib, &temp);
            return None;
        };
        Some(Candidate {
            tasks,
            symbols,
            library: Some(lib),
            hash: new_hash,
            mtime: file_mtime(&self.dylib_path),
            temp_path: temp,
            warmed: false,
            activated: false,
        })
    }

    /// Initial load. Called from `new()`.
    fn load(&mut self) -> bool {
        let Some(new_hash) = crc32_file(&self.dylib_path) else {
            log::warn!(
                "failed to hash dylib at {} (missing / unreadable / mid-write); skipping load",
                self.dylib_path.display()
            );
            return false;
        };
        if new_hash == self.last_hash && self.library.is_some() {
            log::debug!("dylib unchanged (CRC32 match), skipping reload");
            return true;
        }
        match self.build_candidate(new_hash) {
            Some(mut cand) => {
                // Host/main thread: warm the pool compiled into this exact
                // logic dylib before `init` or `process` can schedule work.
                // Warming the shell's separate moose-core copy would leave
                // this generation's first audio-thread schedule cold.
                let warm_fn = cand.symbols.warm_tasks;
                if call_dylib_guarded("moose_warm_tasks", warm_fn) != Some(true) {
                    log::warn!("hot-reload task-pool startup failed; refusing logic generation");
                    return false;
                }
                cand.warmed = true;
                let (tasks, symbols, library, hash, mtime) = cand.activate();
                self.install_tasks(tasks);
                self.library = Some(library);
                self.symbols = Some(symbols);
                self.last_hash = hash;
                self.last_modified = mtime;
                log::info!("loaded plugin dylib: {}", self.dylib_path.display());
                true
            }
            None => false,
        }
    }

    /// Reload the dylib. Verifies the *new* dylib first; only swaps the
    /// symbol table after the candidate is fully constructed, so a failed
    /// canary or missing symbol leaves the host on the previous code
    /// instead of silence.
    ///
    /// State is not touched here: the shell owns it and, on seeing the
    /// [`swap_generation`](Self::swap_generation) advance, carries it over
    /// into the new code via a save / load round-trip (when
    /// [`preserve_dsp_state`](Self::preserve_dsp_state) is set) or re-inits.
    pub fn reload(&mut self) -> bool {
        let Some(new_hash) = crc32_file(&self.dylib_path) else {
            log::warn!(
                "failed to hash dylib at {} (missing / unreadable / mid-write); keeping previous code loaded",
                self.dylib_path.display()
            );
            return false;
        };
        if new_hash == self.last_hash && self.library.is_some() {
            log::debug!("dylib unchanged (CRC32 match), skipping reload");
            return true;
        }

        // Build + verify the candidate while the old code is still live.
        let Some(mut candidate) = self.build_candidate(new_hash) else {
            log::warn!("hot-reload failed; keeping previous code loaded");
            return false;
        };

        // Warm the candidate's own module-local pool before touching the live
        // generation. A failed spawn can then reject the candidate without a
        // gap in old task service or any audio-thread startup work.
        let warm_fn = candidate.symbols.warm_tasks;
        if call_dylib_guarded("moose_warm_tasks", warm_fn) != Some(true) {
            log::warn!("hot-reload task-pool startup failed; keeping previous code loaded");
            return false;
        }
        candidate.warmed = true;

        // Close old admission before changing the route or symbols. The lane
        // gate and pool execution gate are separate linearization points: the
        // first drains scheduling critical sections, the second prevents a
        // worker from entering after the active-handler count reaches zero.
        if let Some(tasks) = &self.tasks
            && !tasks.retire(TASK_RETIRE_WAIT)
        {
            log::warn!(
                "hot-reload task retirement exceeded {TASK_RETIRE_WAIT:?}; \
                 keeping the previous logic generation active"
            );
            return false;
        }

        if let Some(symbols) = &self.symbols {
            let quiesce = symbols.quiesce_tasks;
            if call_dylib_guarded("moose_quiesce_tasks", || quiesce(TASK_RETIRE_WAIT)) != Some(true)
            {
                if let Some(tasks) = &self.tasks {
                    tasks.resume();
                }
                log::warn!(
                    "hot-reload task handler exceeded {TASK_RETIRE_WAIT:?} or panicked; \
                     keeping the previous logic generation active"
                );
                return false;
            }
        }

        // No old producer can inject and no old handler can enter. Join its
        // workers before switching generations, then discard queued work
        // while the old code is still mapped.
        if let Some(symbols) = &self.symbols {
            let shutdown = symbols.shutdown_tasks;
            let _ = call_dylib_guarded("moose_shutdown_tasks", shutdown);
        }
        if let Some(tasks) = &self.tasks {
            tasks.close();
        }

        // Every successfully activated generation remains mapped for process
        // lifetime because editor objects and state-origin function pointers
        // may outlive the loader fields. Its worker threads are already gone.
        let old_tasks = self.tasks.take();
        if let Some(old) = self.library.take() {
            self.retired_generations.push(RetiredGeneration {
                tasks: old_tasks,
                library: old,
            });
        }

        let (tasks, symbols, library, hash, mtime) = candidate.activate();
        self.install_tasks(tasks);
        self.library = Some(library);
        self.symbols = Some(symbols);
        self.last_hash = hash;
        self.last_modified = mtime;
        self.swap_generation += 1;

        log::info!(
            "hot-reload complete (load #{}, {} retired generations)",
            self.load_counter,
            self.retired_generations.len()
        );
        true
    }

    /// Whether the currently loaded dylib opts into DSP-state carry-over
    /// across a reload. `false` when nothing is loaded.
    #[must_use]
    pub fn preserve_dsp_state(&self) -> bool {
        self.symbols.as_ref().is_some_and(|s| s.preserve)
    }

    /// Allocate fresh DSP state from the current dylib. Returns the
    /// opaque state pointer and the origin dylib's `StateOrigin` - the
    /// `drop` / `save` fns the shell keeps to free or serialize that exact
    /// allocation, since they live in this dylib's code.
    #[must_use]
    pub fn init_state(&self) -> Option<(*mut (), StateOrigin)> {
        if self.params_ptr.is_null() {
            return None;
        }
        let s = self.symbols.as_ref()?;
        let state = (s.init_state)(self.params_ptr, self.tasks.clone(), self.instance.clone());
        if state.is_null() {
            return None;
        }
        Some((
            state,
            StateOrigin {
                drop: s.drop_state,
                save: s.save_state,
            },
        ))
    }

    #[must_use]
    pub fn task_spawner(&self) -> Option<&AnyTaskSpawner> {
        self.tasks.as_ref()
    }

    fn install_tasks(&mut self, tasks: Option<AnyTaskSpawner>) {
        if let (Some(route), Some(tasks)) = (&self.task_route, &tasks) {
            let _ = route.replace_with(tasks);
        } else if let Some(route) = &self.task_route {
            let _ = route.clear_route();
        }
        self.tasks = tasks;
    }

    /// Run the current dylib's `process` on `state` (opaque, layout must
    /// match the current fingerprint). Returns `Normal` if nothing is
    /// loaded (silent block).
    pub fn process(
        &self,
        state: *mut (),
        buffer: &mut AudioBuffer<S>,
        events: &EventList,
        ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        if state.is_null() || self.params_ptr.is_null() {
            return ProcessStatus::Normal;
        }
        match self.symbols.as_ref() {
            Some(s) => (s.process)(state, self.params_ptr, buffer, events, ctx),
            None => ProcessStatus::Normal,
        }
    }

    /// Run the current dylib's `prepare` on `state` (may allocate; off the
    /// audio thread). `false` when the logic refused the config.
    #[must_use]
    pub fn prepare(&self, state: *mut (), config: &PreparationConfig) -> bool {
        if state.is_null() || self.params_ptr.is_null() {
            return false;
        }
        self.symbols
            .as_ref()
            .is_none_or(|s| (s.prepare)(state, self.params_ptr, config))
    }

    /// The wrapper context every generation's `init` receives.
    #[must_use]
    pub fn instance(&self) -> Option<&InstanceContext> {
        self.instance.as_ref()
    }

    /// Run the current dylib's `reset` on `state`.
    pub fn reset(&self, state: *mut (), config: &AudioConfig) {
        if state.is_null() || self.params_ptr.is_null() {
            return;
        }
        if let Some(s) = self.symbols.as_ref() {
            (s.reset)(state, self.params_ptr, config);
        }
    }

    #[must_use]
    pub fn latency(&self, state: *const ()) -> u32 {
        if state.is_null() {
            return 0;
        }
        self.symbols.as_ref().map_or(0, |s| (s.latency)(state))
    }

    #[must_use]
    pub fn tail(&self, state: *const ()) -> u32 {
        if state.is_null() {
            return 0;
        }
        self.symbols.as_ref().map_or(0, |s| (s.tail)(state))
    }

    #[must_use]
    pub fn save_state(&self, state: *const ()) -> Vec<u8> {
        if state.is_null() {
            return Vec::new();
        }
        self.symbols
            .as_ref()
            .map_or_else(Vec::new, |s| (s.save_state)(state))
    }

    /// Restore `state` from `data`, then fire `state_changed` in the same
    /// window (matching the format-wrapper bridges' policy).
    ///
    /// # Errors
    /// Forwards the dylib's `load_state` failure (malformed / stale blob).
    pub fn load_state(&self, state: *mut (), data: &[u8]) -> Result<(), StateLoadError> {
        if state.is_null() || self.params_ptr.is_null() {
            return Err(StateLoadError::Malformed("null plugin state pointer"));
        }
        match self.symbols.as_ref() {
            Some(s) => {
                let r = (s.load_state)(state, data);
                (s.state_changed)(state, self.params_ptr);
                r
            }
            None => Ok(()),
        }
    }

    /// Build the loaded plugin's editor and return the current fixed task
    /// bundle with it. Both are read from one loader generation under the
    /// caller's lock, so the editor can never be paired with a route that a
    /// concurrent reload already advanced. Receiverless by design: this does
    /// not borrow the logic instance whose `&mut` the audio thread owns.
    /// `None` when no library is loaded, `params_ptr` is null, or the editor
    /// symbol is missing or panics.
    #[must_use]
    pub fn build_editor(
        &self,
        params_ptr: *const (),
    ) -> Option<(Box<dyn moose_core::editor::Editor>, Option<AnyTaskSpawner>)> {
        type BuildEditorFn = fn(*const ()) -> Box<dyn moose_core::editor::Editor>;
        if params_ptr.is_null() {
            return None;
        }
        let library = self.library.as_ref()?;
        // SAFETY: `export_plugin!` fixes this symbol's signature, and the
        // ABI canary already verified this dylib matches the shell
        // before the library was bound.
        let build: Symbol<BuildEditorFn> = unsafe { library.get(b"moose_build_editor").ok()? };
        let editor = call_dylib_guarded("moose_build_editor", || build(params_ptr))?;
        if self.take_dylib_panic() {
            return None;
        }
        Some((editor, self.tasks.clone()))
    }

    /// Returns and clears whether a panic was caught inside the loaded dylib
    /// since the last check (via its optional `moose_take_panic_flag_v1`
    /// export). Always `false` for older dylibs without that export.
    #[must_use]
    pub fn take_dylib_panic(&self) -> bool {
        self.symbols
            .as_ref()
            .and_then(|s| s.take_panic_flag)
            .is_some_and(|f| f())
    }

    /// Whether a dylib is currently loaded (symbols resolved).
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.symbols.is_some()
    }

    /// Monotonic counter of reload *attempts*: bumps once per
    /// `copy_versioned()` invocation, which precedes every candidate
    /// build (successful or not). Used for unique temp-file names.
    #[must_use]
    pub fn load_counter(&self) -> u64 {
        self.load_counter
    }

    /// Monotonic count of successful library swaps. A failed reload
    /// (canary mismatch, missing symbol) does not advance it, so a
    /// consumer sharing this `NativeLoader` detects a genuine code swap -
    /// and only then carries live state into the new code - without
    /// reacting to attempts that left the old code in place.
    #[must_use]
    pub fn swap_generation(&self) -> u64 {
        self.swap_generation
    }

    fn copy_versioned(&mut self) -> Result<PathBuf, std::io::Error> {
        self.load_counter += 1;
        let ext = self
            .dylib_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("dylib");
        let stem = self
            .dylib_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin");
        let temp = std::env::temp_dir().join(hot_temp_name(
            stem,
            ext,
            self.instance_id,
            self.load_counter,
        ));
        std::fs::copy(&self.dylib_path, &temp)?;
        Ok(temp)
    }
}

/// Temp-copy file name for one reload attempt. The PID keeps two host
/// processes (or a host plus its sandboxed scanner) from overwriting a
/// copy the other still has mapped, which faults with SIGBUS: the
/// instance id and counter are only unique inside one process.
fn hot_temp_name(stem: &str, ext: &str, instance_id: u64, counter: u64) -> String {
    format!(
        "moose-hot-{stem}-{}-{instance_id}-{counter}.{ext}",
        std::process::id()
    )
}

#[cfg(test)]
mod temp_name_tests {
    #[test]
    fn hot_temp_name_is_unique_per_process() {
        let name = super::hot_temp_name("gain", "so", 3, 7);
        assert_eq!(
            name,
            format!("moose-hot-gain-{}-3-7.so", std::process::id())
        );
    }
}

impl<S: Sample> Drop for NativeLoader<S> {
    fn drop(&mut self) {
        self.watcher_stop.store(true, Ordering::Release);
        if let Some(route) = &self.task_route {
            let _ = route.clear_route();
        }
        if let Some(tasks) = &self.tasks {
            tasks.close();
        }
        if let Some(symbols) = &self.symbols {
            // Contain any panic here so `retain_generation_mapping` below
            // ALWAYS runs: unwinding out of `Drop` would drop `self.library`
            // and `self.retired_generations`, calling `dlclose` while editors
            // or state-origin pointers may still reference those mappings.
            let shutdown = symbols.shutdown_tasks;
            let _ = call_dylib_guarded("moose_shutdown_tasks (drop)", shutdown);
        }
        // The loader owns only the resolved symbol table (bare fn
        // pointers, nothing to drop); the DSP state is owned and freed
        // by the shell. Drop the symbols before the library, matching
        // library-outlives-its-code ordering.
        self.symbols = None;
        if let Some(library) = self.library.take() {
            let generation = RetiredGeneration {
                tasks: self.tasks.take(),
                library,
            };
            retain_generation_mapping(generation);
        }
        for generation in self.retired_generations.drain(..) {
            retain_generation_mapping(generation);
        }
    }
}

fn retain_generation_mapping(generation: RetiredGeneration) {
    let RetiredGeneration { tasks, library } = generation;
    // Drop loader-owned task handles while their code is still mapped. Other
    // handles may remain in editors or host wrappers; leaking the Library
    // handle below keeps their closures/vtables valid for process lifetime.
    drop(tasks);
    std::mem::forget(library);
}

/// File watcher loop. Polls mtime ~every 500ms, but checks the stop
/// flag every 50ms so dropping the loader doesn't block waiting for
/// the next poll cycle.
///
/// On a stable mtime advance, takes the loader lock with
/// `try_lock_for` and runs `reload()` directly. Earlier shapes only
/// set a `reload_pending` flag and let the audio thread call
/// `reload()` itself, which spawned `codesign` and dlopen on the
/// audio thread. Driving reload here keeps that work off the audio
/// path entirely.
fn watch_loop<S: Sample>(
    path: &std::path::Path,
    loader: &Weak<Mutex<NativeLoader<S>>>,
    stop: &AtomicBool,
) {
    const POLL_INTERVAL: Duration = Duration::from_millis(500);
    const STOP_CHECK: Duration = Duration::from_millis(50);
    const SETTLE: Duration = Duration::from_millis(200);
    /// How long to wait for the audio thread to release the loader
    /// mutex before giving up and retrying on the next poll. Short
    /// enough that a stuck audio thread doesn't pin the watcher; long
    /// enough to cover a single `process()` call (typically ≪ 50 ms).
    const LOCK_WAIT: Duration = Duration::from_millis(50);
    // Both constants are sub-second; the u128 → u32 cast is bounded.
    #[allow(clippy::cast_possible_truncation)]
    let chunks = (POLL_INTERVAL.as_millis() / STOP_CHECK.as_millis()) as u32;
    #[allow(clippy::cast_possible_truncation)]
    let settle_chunks = (SETTLE.as_millis() / STOP_CHECK.as_millis()) as u32;

    let mut last_mtime = file_mtime(path);
    while !stop.load(Ordering::Acquire) {
        for _ in 0..chunks {
            std::thread::sleep(STOP_CHECK);
            if stop.load(Ordering::Acquire) {
                return;
            }
        }
        let mtime = file_mtime(path);
        if mtime <= last_mtime {
            continue;
        }
        // Wait for the compiler to finish writing - broken into
        // STOP_CHECK chunks so dropping the loader during the settle
        // window doesn't block for the full SETTLE duration.
        for _ in 0..settle_chunks {
            std::thread::sleep(STOP_CHECK);
            if stop.load(Ordering::Acquire) {
                return;
            }
        }
        let settled_mtime = file_mtime(path);

        let Some(loader) = loader.upgrade() else {
            return;
        };
        let Some(mut guard) = loader.try_lock_for(LOCK_WAIT) else {
            // Audio thread holds the lock; keep `last_mtime` unchanged so the
            // next poll actually retries instead of dropping this reload.
            continue;
        };
        last_mtime = settled_mtime;
        let _ = call_dylib_guarded("watch_loop reload", || guard.reload());
    }
}

fn file_mtime(path: &std::path::Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Streaming CRC32 fingerprint of `path`'s contents.
///
/// Reads through an 8 KiB buffer so a 5–20 MB dylib polled every
/// 500 ms doesn't allocate its full contents per poll cycle.
///
/// Returns `None` on `open` / `read` failure (file missing,
/// permissions, mid-write interruption - the compiler's mid-write
/// window is the common case). An empty file successfully hashes
/// to `Some(0)` - distinct from the I/O failure case so a caller
/// can't conflate "unreadable" with "unchanged" against an initial
/// `last_hash = 0`.
fn crc32_file(path: &std::path::Path) -> Option<u32> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            // Partial-read interruption / I/O failure - return None and
            // let the caller retry on the next poll. The compiler's
            // mid-write window is the common case here.
            Err(_) => return None,
        }
    }
    Some(hasher.finalize())
}

#[cfg(test)]
mod preparation_class172_tests {
    #[test]
    fn only_missing_prior_export_or_explicit_legacy_is_accepted() {
        assert!(super::legacy_preparation_class(None));
        assert!(super::legacy_preparation_class(Some(0)));
        for value in [1, 2, u32::MAX] {
            assert!(!super::legacy_preparation_class(Some(value)));
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;

    static TEST_CDYLIB_SEQ: AtomicU64 = AtomicU64::new(0);

    fn compile_hostile_cdylib(name: &str, source: &str) -> (PathBuf, PathBuf) {
        let seq = TEST_CDYLIB_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "moose-loader-hardening-{}-{seq}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir for hostile cdylib");
        let src_path = dir.join(format!("{name}.rs"));
        let lib_path = dir.join(format!(
            "{}{name}{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        std::fs::write(&src_path, source).expect("write hostile cdylib source");
        let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args([
                "--edition=2024",
                "--crate-type=cdylib",
                "--crate-name",
                name,
            ])
            .arg(&src_path)
            .arg("-o")
            .arg(&lib_path)
            .output()
            .expect("invoke rustc for hostile cdylib");
        assert!(
            output.status.success(),
            "compiling hostile cdylib {name} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        (dir, lib_path)
    }

    fn abi_canary_struct_src(canary: &AbiCanary, epoch_override: Option<u32>) -> String {
        let epoch = epoch_override.unwrap_or(canary.abi_epoch);
        format!(
            r"
#[repr(C)]
pub struct AbiCanary {{
    pub abi_epoch: u32,
    pub audio_buffer_size: usize,
    pub process_context_size: usize,
    pub process_status_size: usize,
    pub event_size: usize,
    pub event_body_size: usize,
    pub transport_size: usize,
    pub vec_u8_size: usize,
    pub option_usize_size: usize,
    pub audio_buffer_align: usize,
    pub process_status_align: usize,
    pub result_normal_disc: u8,
    pub result_tail_disc: u8,
    pub result_keepalive_disc: u8,
    pub rustc_version_hash: u64,
    pub sample_precision: u8,
}}

#[unsafe(no_mangle)]
pub fn moose_abi_canary_v3() -> AbiCanary {{
    AbiCanary {{
        abi_epoch: {epoch},
        audio_buffer_size: {},
        process_context_size: {},
        process_status_size: {},
        event_size: {},
        event_body_size: {},
        transport_size: {},
        vec_u8_size: {},
        option_usize_size: {},
        audio_buffer_align: {},
        process_status_align: {},
        result_normal_disc: {},
        result_tail_disc: {},
        result_keepalive_disc: {},
        rustc_version_hash: {},
        sample_precision: {},
    }}
}}
",
            canary.audio_buffer_size,
            canary.process_context_size,
            canary.process_status_size,
            canary.event_size,
            canary.event_body_size,
            canary.transport_size,
            canary.vec_u8_size,
            canary.option_usize_size,
            canary.audio_buffer_align,
            canary.process_status_align,
            canary.result_normal_disc,
            canary.result_tail_disc,
            canary.result_keepalive_disc,
            canary.rustc_version_hash,
            canary.sample_precision,
        )
    }

    fn count_temp_copies(stem: &str, instance_id: u64) -> usize {
        let prefix = format!("moose-hot-{stem}-{}-{instance_id}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
            })
            .count()
    }

    #[test]
    fn bad_preparation_class_is_rejected_and_cleans_temp() {
        let (dir, lib_path) = compile_hostile_cdylib(
            "bad_prep_class",
            r"
#[unsafe(no_mangle)]
pub fn moose_preparation_class_v1() -> u32 {
    u32::MAX
}
",
        );
        let dummy_params = 42u64;
        let loader: NativeLoader<f32> =
            NativeLoader::new(lib_path.clone(), (&raw const dummy_params).cast());
        assert!(!loader.is_loaded());
        assert_eq!(
            count_temp_copies(
                lib_path.file_stem().unwrap().to_str().unwrap(),
                loader.instance_id
            ),
            0,
            "rejected candidate must remove its temp copy"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_canary_and_missing_symbols_are_rejected_and_clean_temp() {
        // 1. Dylib with no `moose_abi_canary_v3` export.
        let (dir_no_canary, lib_no_canary) = compile_hostile_cdylib(
            "no_canary",
            r"
#[unsafe(no_mangle)]
pub fn unrelated_symbol() -> u32 { 7 }
",
        );
        let dummy_params = 42u64;
        let loader: NativeLoader<f32> =
            NativeLoader::new(lib_no_canary.clone(), (&raw const dummy_params).cast());
        assert!(!loader.is_loaded());
        assert_eq!(
            count_temp_copies(
                lib_no_canary.file_stem().unwrap().to_str().unwrap(),
                loader.instance_id
            ),
            0
        );
        let _ = std::fs::remove_dir_all(dir_no_canary);

        // 2. Valid canary, missing flat-ABI exports.
        let current = AbiCanary::current::<f32>();
        let (dir_partial, lib_partial) =
            compile_hostile_cdylib("partial_exports", &abi_canary_struct_src(&current, None));
        let loader_partial: NativeLoader<f32> =
            NativeLoader::new(lib_partial.clone(), (&raw const dummy_params).cast());
        assert!(!loader_partial.is_loaded());
        assert_eq!(
            count_temp_copies(
                lib_partial.file_stem().unwrap().to_str().unwrap(),
                loader_partial.instance_id
            ),
            0
        );
        let _ = std::fs::remove_dir_all(dir_partial);
    }

    #[test]
    fn bad_canary_epoch_and_precision_mismatch_are_rejected_cleanly() {
        let current = AbiCanary::current::<f32>();

        // 1. Mismatched ABI epoch
        let (dir_bad, lib_bad) = compile_hostile_cdylib(
            "bad_epoch_canary",
            &abi_canary_struct_src(&current, Some(current.abi_epoch.wrapping_sub(1))),
        );
        let dummy_params = 42u64;
        let loader_bad: NativeLoader<f32> =
            NativeLoader::new(lib_bad.clone(), (&raw const dummy_params).cast());
        assert!(!loader_bad.is_loaded());
        assert_eq!(
            count_temp_copies(
                lib_bad.file_stem().unwrap().to_str().unwrap(),
                loader_bad.instance_id
            ),
            0
        );
        let _ = std::fs::remove_dir_all(dir_bad);

        // 2. Mismatched sample precision (f64 dylib loaded into f32 shell)
        let f64_canary = AbiCanary::current::<f64>();
        let (dir_prec, lib_prec) = compile_hostile_cdylib(
            "bad_precision_canary",
            &abi_canary_struct_src(&f64_canary, None),
        );
        let loader_prec: NativeLoader<f32> =
            NativeLoader::new(lib_prec.clone(), (&raw const dummy_params).cast());
        assert!(!loader_prec.is_loaded());
        assert_eq!(
            count_temp_copies(
                lib_prec.file_stem().unwrap().to_str().unwrap(),
                loader_prec.instance_id
            ),
            0
        );
        let _ = std::fs::remove_dir_all(dir_prec);
    }

    #[test]
    fn call_dylib_guarded_forwards_ok_and_contains_panic_payload_kinds() {
        assert_eq!(call_dylib_guarded("ok_case", || 42u32), Some(42));
        let str_res: Option<u32> = call_dylib_guarded("str_panic", || {
            panic!("static str panic");
        });
        assert!(str_res.is_none());
        let owned_res: Option<u32> = call_dylib_guarded("string_panic", || {
            panic!("owned panic {}", 7);
        });
        assert!(owned_res.is_none());
        let non_str_res: Option<u32> = call_dylib_guarded("non_string_panic", || {
            std::panic::panic_any(12345u64);
        });
        assert!(non_str_res.is_none());
    }

    #[test]
    fn candidate_drop_shuts_down_warmed_tasks_and_removes_temp_file() {
        static SHUTDOWN_CALLS: AtomicUsize = AtomicUsize::new(0);
        fn warm() -> bool {
            true
        }
        fn quiesce(_: Duration) -> bool {
            true
        }
        fn shutdown() {
            SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
        }
        fn build_tasks(_: *const ()) -> Option<AnyTaskSpawner> {
            None
        }
        fn init_state(
            _: *const (),
            _: Option<AnyTaskSpawner>,
            _: Option<InstanceContext>,
        ) -> *mut () {
            std::ptr::null_mut()
        }
        fn drop_state(_: *mut ()) {}
        fn reset(_: *mut (), _: *const (), _: &AudioConfig) {}
        fn prepare(_: *mut (), _: *const (), _: &PreparationConfig) -> bool {
            true
        }
        fn process(
            _: *mut (),
            _: *const (),
            _: &mut AudioBuffer<f32>,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }
        fn latency(_: *const ()) -> u32 {
            0
        }
        fn tail(_: *const ()) -> u32 {
            0
        }
        fn save_state(_: *const ()) -> Vec<u8> {
            Vec::new()
        }
        #[allow(clippy::unnecessary_wraps)]
        fn load_state(_: *mut (), _: &[u8]) -> Result<(), StateLoadError> {
            Ok(())
        }
        fn state_changed(_: *mut (), _: *const ()) {}

        let temp_path = std::env::temp_dir().join(format!(
            "moose-candidate-drop-test-{}.tmp",
            std::process::id()
        ));
        std::fs::write(&temp_path, b"marker").expect("write temp marker");
        assert!(Path::new(&temp_path).exists());

        SHUTDOWN_CALLS.store(0, Ordering::SeqCst);
        let candidate = Candidate::<f32> {
            tasks: None,
            symbols: LogicSymbols {
                warm_tasks: warm,
                quiesce_tasks: quiesce,
                shutdown_tasks: shutdown,
                build_tasks,
                init_state,
                drop_state,
                reset,
                prepare,
                process,
                latency,
                tail,
                save_state,
                load_state,
                state_changed,
                take_panic_flag: None,
                preserve: false,
            },
            library: None,
            hash: 1,
            mtime: SystemTime::UNIX_EPOCH,
            temp_path: temp_path.clone(),
            warmed: true,
            activated: false,
        };
        drop(candidate);

        assert_eq!(
            SHUTDOWN_CALLS.load(Ordering::SeqCst),
            1,
            "dropping a warmed unactivated candidate must run shutdown_tasks before dlclose"
        );
        assert!(
            !temp_path.exists(),
            "dropping an unactivated candidate must remove its temp file"
        );
    }

    #[test]
    fn null_state_and_null_params_are_safely_rejected_by_loader_methods() {
        let loader: NativeLoader<f32> = NativeLoader {
            instance: None,
            dylib_path: PathBuf::new(),
            library: None,
            symbols: Some(LogicSymbols {
                warm_tasks: || true,
                quiesce_tasks: |_| true,
                shutdown_tasks: || {},
                build_tasks: |_| None,
                init_state: |_, _, _| panic!("init_state must not run with null params_ptr"),
                drop_state: |_| {},
                reset: |_, _, _| panic!("reset must not run with null state"),
                prepare: |_, _, _| panic!("prepare must not run with null state"),
                process: |_, _, _, _, _| panic!("process must not run with null state"),
                latency: |_| panic!("latency must not run with null state"),
                tail: |_| panic!("tail must not run with null state"),
                save_state: |_| panic!("save_state must not run with null state"),
                load_state: |_, _| panic!("load_state must not run with null state"),
                state_changed: |_, _| panic!("state_changed must not run with null state"),
                take_panic_flag: None,
                preserve: false,
            }),
            tasks: None,
            task_route: None,
            params_ptr: std::ptr::null(),
            last_modified: SystemTime::UNIX_EPOCH,
            last_hash: 0,
            watcher_stop: Arc::new(AtomicBool::new(true)),
            retired_generations: Vec::new(),
            load_counter: 0,
            swap_generation: 0,
            instance_id: 0,
            _params_owner: None,
        };

        assert!(loader.init_state().is_none());
        assert_eq!(loader.latency(std::ptr::null()), 0);
        assert_eq!(loader.tail(std::ptr::null()), 0);
        assert_eq!(loader.save_state(std::ptr::null()), [] as [u8; 0]);
        assert!(loader.load_state(std::ptr::null_mut(), &[1, 2]).is_err());
        assert!(!loader.prepare(
            std::ptr::null_mut(),
            &PreparationConfig::new(
                AudioConfig::new(48_000.0, 64),
                moose_core::plugin::PreparationFrameBound::ExplicitDriver
            )
        ));
        loader.reset(std::ptr::null_mut(), &AudioConfig::new(48_000.0, 64));
        assert!(loader.build_editor(std::ptr::null()).is_none());
    }
}
