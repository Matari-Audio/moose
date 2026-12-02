//! Hot-reload mechanics for moose: dylib loading, ABI canary, and the
//! shells (`HotShell<P, S>`, `StaticShell<P, L, S>`) that bridge the
//! user-facing `moose_plugin::Plugin<S>` through `Lifecycle` onto
//! [`moose_core::PluginRuntime`] for format wrappers.
//!
//! Plugin authors don't reach into this crate directly. They write
//! `impl Plugin for MyPlugin` (or `impl Plugin<f64> for MyPlugin`) and the
//! `moose::plugin!` macro picks the static or hot shell based on the
//! `shell` Cargo feature.
//!
//! # ABI boundary
//!
//! The `Plugin::Processor` owns the DSP state, which lives in the *shell*
//! rather than the reloadable dylib. The dylib exports a flat set of
//! Rust-ABI functions
//! (`export_plugin!`) over an opaque `*mut ()` state pointer (an erased
//! `Box<State>`) plus the shell's `Arc<Params>` pointer. `HotShell` owns
//! the state and, on a reload, carries it into the new code by a save /
//! load round-trip through the plugin's persistence blob (when
//! `PRESERVE_DSP_STATE` is set) - so a reverb tail survives the swap
//! whenever the plugin serializes it - and re-inits otherwise.
//! `StaticShell` holds a typed `L::DspState` directly.
//!
//! ```ignore
//! use moose_loader::AbiCanary;
//!
//! // Emitted by `moose::plugin!` (plugin authors don't write these).
//! // `Sample` resolves through the prelude alias (`f32` for `prelude` /
//! // `prelude32` / `prelude64m`, `f64` for `prelude64`).
//! #[unsafe(no_mangle)]
//! pub fn moose_init_state(
//!     params: *const (),
//!     tasks: Option<AnyTaskSpawner>,
//!     instance: Option<InstanceContext>,
//! ) -> *mut () { /* Box<State> */ }
//! #[unsafe(no_mangle)]
//! pub fn moose_process(state: *mut (), params: *const (), /* ... */) { }
//!
//! #[unsafe(no_mangle)]
//! pub fn moose_abi_canary_v3() -> AbiCanary { AbiCanary::current::<Sample>() }
//! ```

#[doc(hidden)]
pub mod __macro_deps {
    pub use moose_core;
    pub use moose_params;
    // `moose_plugin` carries the `PluginLogicCore` blanket the
    // `export_plugin!` / `export_static!` macros need to name
    // (`<L as PluginLogicCore<Sample>>::supports_in_place()` etc.).
    // Re-exported here so the macro can resolve it via
    // `$crate::__macro_deps::moose_plugin` regardless of whether the
    // caller has `moose-plugin` as a direct dep.
    pub use moose_plugin;
}

mod canary;
mod safe_types;

#[cfg(feature = "shell")]
mod loader;
#[cfg(feature = "shell")]
pub mod shell;
pub mod static_shell;

pub use canary::{ABI_EPOCH, AbiCanary};
pub use safe_types::*;
// Source the core trait directly from `moose-plugin` rather than via the
// optional `moose-gui` re-export, so it stays reachable regardless of
// whether the `builtin-gui` feature is on.
pub use moose_plugin::PluginLogicCore;

#[cfg(feature = "shell")]
pub use loader::NativeLoader;

/// Export the `#[unsafe(no_mangle)]` symbols the hot-reload shell binds.
///
/// The dylib no longer hands the shell a `Box<dyn PluginLogicCore>`
/// trait object. Instead it exports a flat set of Rust-ABI functions
/// that operate on an **opaque state pointer** (`*mut ()`, an erased
/// `Box<State>`): the shell owns the state, so on a hot-reload it can
/// serialize the state through the origin dylib and restore it into
/// freshly-init'd state under the new code (gated by the
/// `moose_preserve_dsp_state` export).
///
/// `params_ptr` is a raw `Arc<Params>` pointer from the shell; each call
/// borrows `&Params` from it (no refcount change - the shell keeps the
/// `Arc` alive for the call's duration). `Sample` is the prelude's
/// `type Sample` alias (`f32` for `prelude` / `prelude32` / `prelude64m`,
/// `f64` for `prelude64`); the canary's `sample_precision` byte guards a
/// precision-mismatched load.
#[macro_export]
macro_rules! export_plugin {
    ($logic:ty, $params:ty $(, tasks: [$($task:ty),+])?) => {
        static __MOOSE_DYLIB_PANICKED: ::core::sync::atomic::AtomicBool =
            ::core::sync::atomic::AtomicBool::new(false);

        /// Optional versioned export: returns and clears whether a panic was
        /// caught inside this logic dylib since the last check. Catching
        /// panics inside the dylib prevents `SIGABRT` from unwinding foreign
        /// exceptions across the `cdylib` boundary, while letting `HotShell`
        /// trip its `PanicLatch`.
        #[unsafe(no_mangle)]
        pub fn moose_take_panic_flag_v1() -> bool {
            __MOOSE_DYLIB_PANICKED.swap(false, ::core::sync::atomic::Ordering::AcqRel)
        }

        /// Start this logic generation's own task pool before any DSP call
        /// can schedule onto it. The shell calls this export on its loader
        /// thread before activation and rejects the generation if no worker
        /// can be created.
        #[unsafe(no_mangle)]
        pub fn moose_warm_tasks() -> bool {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                #[allow(unused_mut)]
                let mut ready = true;
                $(
                    let _ = ::core::marker::PhantomData::<($($task,)+)>;
                    ready = $crate::__macro_deps::moose_core::tasks::warm_hot_reload_pool();
                )?
                ready
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                false
            })
        }

        /// Pause this generation at a worker-entry boundary. A timeout is
        /// reversible: the pool resumes without losing its queued work.
        #[unsafe(no_mangle)]
        pub fn moose_quiesce_tasks(timeout: ::std::time::Duration) -> bool {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                #[allow(unused_mut)]
                let mut quiescent = true;
                $(
                    let _ = ::core::marker::PhantomData::<($($task,)+)>;
                    quiescent = $crate::__macro_deps::moose_core::tasks::quiesce_hot_reload_pool(timeout);
                )?
                quiescent
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                false
            })
        }

        /// Stop and join this generation's worker pool. The loader closes all
        /// task lanes before calling this off-thread.
        #[unsafe(no_mangle)]
        pub fn moose_shutdown_tasks() {
            if ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                $(
                    let _ = ::core::marker::PhantomData::<($($task,)+)>;
                    $crate::__macro_deps::moose_core::tasks::shutdown_hot_reload_pool();
                )?
            }))
            .is_err()
            {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
            }
        }

        /// Build this logic generation's typed managed-task lanes. The
        /// queues and handler vtables originate in the same dylib as the
        /// task values that `init` / `process` enqueue into them.
        #[unsafe(no_mangle)]
        pub fn moose_build_tasks(
            params_ptr: *const (),
        ) -> ::core::option::Option<
            $crate::__macro_deps::moose_core::tasks::AnyTaskSpawner,
        > {
            if params_ptr.is_null() {
                return ::core::option::Option::None;
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                #[allow(unused_mut)]
                let mut bundle =
                    $crate::__macro_deps::moose_core::tasks::TaskSpawnerBundle::new();
                $(
                    // SAFETY: `params_ptr` was checked non-null above; the shell
                    // passes `Arc::as_ptr(&params)` and owns that Arc for the
                    // complete loader/task-generation lifetime.
                    let params: ::std::sync::Arc<$params> = unsafe {
                        ::std::sync::Arc::increment_strong_count(params_ptr.cast::<$params>());
                        ::std::sync::Arc::from_raw(params_ptr.cast::<$params>())
                    };
                    $(
                        let run = {
                            let params = ::std::sync::Arc::clone(&params);
                            move |task| {
                                <$task as $crate::__macro_deps::moose_plugin::BackgroundTask>::run_once(
                                    task,
                                    &params,
                                )
                            }
                        };
                        let spawner = if <$task as $crate::__macro_deps::moose_plugin::BackgroundTask>::WAKE_ON_SCHEDULE {
                            $crate::__macro_deps::moose_core::tasks::TaskSpawner::<$task>::new_managed_waking(run, <$task as $crate::__macro_deps::moose_plugin::BackgroundTask>::SERIALIZED)
                        } else if <$task as $crate::__macro_deps::moose_plugin::BackgroundTask>::SERIALIZED {
                            $crate::__macro_deps::moose_core::tasks::TaskSpawner::<$task>::new_managed_serialized(run)
                        } else {
                            $crate::__macro_deps::moose_core::tasks::TaskSpawner::<$task>::new_managed(run)
                        };
                        bundle.push(spawner);
                    )+
                )?
                bundle.into_any()
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                ::core::option::Option::None
            })
        }

        /// Build the initial DSP state; returns an erased `Box<State>`.
        #[unsafe(no_mangle)]
        pub fn moose_init_state(
            params_ptr: *const (),
            tasks: ::core::option::Option<
                $crate::__macro_deps::moose_core::tasks::AnyTaskSpawner,
            >,
            instance: ::core::option::Option<
                $crate::__macro_deps::moose_core::tasks::InstanceContext,
            >,
        ) -> *mut () {
            if params_ptr.is_null() {
                return ::core::ptr::null_mut();
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `params_ptr` was checked non-null and points to the
                // shell's live `Arc<$params>` for the duration of this call.
                let params: &$params = unsafe { &*(params_ptr as *const $params) };
                let cx = $crate::__macro_deps::moose_core::tasks::InitContext::new(tasks)
                    .with_instance(instance);
                let state = <$logic as $crate::PluginLogicCore<Sample>>::init_boxed(params, &cx);
                Box::into_raw(state).cast::<()>()
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                ::core::ptr::null_mut()
            })
        }

        /// Drop a state allocated by *this* dylib's `moose_init_state`.
        /// Called by the shell through the origin dylib (kept mapped by
        /// the loader's retired-generation ownership) so `State`'s `Drop` runs
        /// with the code that produced it.
        #[unsafe(no_mangle)]
        pub fn moose_drop_state(state: *mut ()) {
            if state.is_null() {
                return;
            }
            if ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` was checked non-null and was allocated by this
                // exact dylib's `moose_init_state` via `Box::into_raw`.
                drop(unsafe {
                    Box::from_raw(
                        state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>(),
                    )
                });
            }))
            .is_err()
            {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
            }
        }

        /// Whether the shell should carry live DSP state across a reload
        /// (the plugin's `PRESERVE_DSP_STATE`). Carry-over is a save / load
        /// round-trip through this dylib's persistence blob, never a raw
        /// reinterpretation of the old bytes, so it stays sound even when
        /// the `State` layout changed between builds.
        #[unsafe(no_mangle)]
        pub fn moose_preserve_dsp_state() -> bool {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                <$logic as $crate::PluginLogicCore<Sample>>::PRESERVE_DSP_STATE
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                false
            })
        }

        /// Independently versioned scalar classification, no state pointer and
        /// no canary layout change. Prior exporters omit this symbol and retain
        /// the historical synchronous class. New required logic is rejected by
        /// hot loading before any task/state symbol can be invoked.
        #[unsafe(no_mangle)]
        pub fn moose_preparation_class_v1()->u32 {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                u32::from(<$logic as $crate::PluginLogicCore<Sample>>::requires_fallible_preparation())
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                u32::MAX
            })
        }

        #[unsafe(no_mangle)]
        pub fn moose_prepare_v2(
            state: *mut (),
            params_ptr: *const (),
            config: &$crate::__macro_deps::moose_core::plugin::PreparationConfig,
        ) -> bool {
            if state.is_null() || params_ptr.is_null() {
                return false;
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` and `params_ptr` were checked non-null; the
                // shell holds exclusive access to this generation's `DspState` and
                // keeps `Arc<$params>` alive for the call.
                let state = unsafe {
                    &mut *state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>()
                };
                let params: &$params = unsafe { &*(params_ptr as *const $params) };
                <$logic as $crate::PluginLogicCore<Sample>>::prepare(state, params, config).is_ok()
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                false
            })
        }

        #[unsafe(no_mangle)]
        pub fn moose_reset(
            state: *mut (),
            params_ptr: *const (),
            config: &$crate::__macro_deps::moose_core::config::AudioConfig,
        ) {
            if state.is_null() || params_ptr.is_null() {
                return;
            }
            if ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` and `params_ptr` were checked non-null; the
                // shell holds exclusive access to this generation's `DspState` and
                // keeps `Arc<$params>` alive for the call.
                let state = unsafe {
                    &mut *state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>()
                };
                let params: &$params = unsafe { &*(params_ptr as *const $params) };
                <$logic as $crate::PluginLogicCore<Sample>>::reset(state, params, config);
            }))
            .is_err()
            {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
            }
        }

        #[unsafe(no_mangle)]
        pub fn moose_process(
            state: *mut (),
            params_ptr: *const (),
            buffer: &mut $crate::__macro_deps::moose_core::buffer::AudioBuffer<Sample>,
            events: &$crate::__macro_deps::moose_core::events::EventList,
            ctx: &mut $crate::__macro_deps::moose_core::process::ProcessContext,
        ) -> $crate::__macro_deps::moose_core::process::ProcessStatus {
            if state.is_null() || params_ptr.is_null() {
                return $crate::__macro_deps::moose_core::process::ProcessStatus::Normal;
            }
            let result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` and `params_ptr` were checked non-null; the
                // shell holds exclusive access to this generation's `DspState` and
                // keeps `Arc<$params>` alive for the call.
                let state = unsafe {
                    &mut *state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>()
                };
                let params: &$params = unsafe { &*(params_ptr as *const $params) };
                <$logic as $crate::PluginLogicCore<Sample>>::process(state, params, buffer, events, ctx)
            }));
            match result {
                Ok(status) => status,
                Err(_) => {
                    for ch in 0..buffer.num_output_channels() {
                        buffer.output(ch).fill(<Sample as ::core::default::Default>::default());
                    }
                    __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                    $crate::__macro_deps::moose_core::process::ProcessStatus::Normal
                }
            }
        }

        #[unsafe(no_mangle)]
        pub fn moose_latency(state: *const ()) -> u32 {
            if state.is_null() {
                return 0;
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` was checked non-null and points to this
                // generation's live `DspState`.
                let state =
                    unsafe { &*state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>() };
                <$logic as $crate::PluginLogicCore<Sample>>::latency(state)
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                0
            })
        }

        #[unsafe(no_mangle)]
        pub fn moose_tail(state: *const ()) -> u32 {
            if state.is_null() {
                return 0;
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` was checked non-null and points to this
                // generation's live `DspState`.
                let state =
                    unsafe { &*state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>() };
                <$logic as $crate::PluginLogicCore<Sample>>::tail(state)
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                0
            })
        }

        #[unsafe(no_mangle)]
        pub fn moose_save_state(state: *const ()) -> Vec<u8> {
            if state.is_null() {
                return Vec::new();
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` was checked non-null and points to this
                // generation's live `DspState`.
                let state =
                    unsafe { &*state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>() };
                <$logic as $crate::PluginLogicCore<Sample>>::save_state(state)
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                Vec::new()
            })
        }

        #[unsafe(no_mangle)]
        pub fn moose_load_state(
            state: *mut (),
            data: &[u8],
        ) -> Result<(), $crate::__macro_deps::moose_core::state::StateLoadError> {
            if state.is_null() {
                return Err(
                    $crate::__macro_deps::moose_core::state::StateLoadError::Malformed(
                        "null plugin state pointer",
                    ),
                );
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` was checked non-null and points to this
                // generation's live `DspState` with exclusive access.
                let state = unsafe {
                    &mut *state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>()
                };
                <$logic as $crate::PluginLogicCore<Sample>>::load_state(state, data)
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                Err(
                    $crate::__macro_deps::moose_core::state::StateLoadError::Other(
                        "plugin panicked in load_state".into(),
                    ),
                )
            })
        }

        #[unsafe(no_mangle)]
        pub fn moose_state_changed(state: *mut (), params_ptr: *const ()) {
            if state.is_null() || params_ptr.is_null() {
                return;
            }
            if ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `state` and `params_ptr` were checked non-null; the
                // shell holds exclusive access to this generation's `DspState` and
                // keeps `Arc<$params>` alive for the call.
                let state = unsafe {
                    &mut *state.cast::<<$logic as $crate::PluginLogicCore<Sample>>::DspState>()
                };
                let params: &$params = unsafe { &*(params_ptr as *const $params) };
                <$logic as $crate::PluginLogicCore<Sample>>::state_changed(state, params);
            }))
            .is_err()
            {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
            }
        }

        // Editor construction lives in its own symbol: it is
        // receiverless (over the shared `Arc<Params>`), so the shell
        // rebuilds the editor from this dylib's `$logic` without
        // touching the DSP state. A reload swaps in the new editor
        // code - the host picks it up on the next editor close+open.
        #[unsafe(no_mangle)]
        pub fn moose_build_editor(
            params_ptr: *const (),
        ) -> Box<dyn $crate::__macro_deps::moose_core::editor::Editor> {
            if params_ptr.is_null() {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                return Box::new($crate::__macro_deps::moose_core::editor::NoEditor);
            }
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: `params_ptr` was checked non-null and points to the
                // shell's live `Arc<$params>`.
                let params: ::std::sync::Arc<$params> = unsafe {
                    ::std::sync::Arc::increment_strong_count(params_ptr as *const $params);
                    ::std::sync::Arc::from_raw(params_ptr as *const $params)
                };
                <$logic as $crate::__macro_deps::moose_plugin::PluginEditor<Sample>>::editor(params)
            }))
            .unwrap_or_else(|_| {
                __MOOSE_DYLIB_PANICKED.store(true, ::core::sync::atomic::Ordering::Release);
                Box::new($crate::__macro_deps::moose_core::editor::NoEditor)
            })
        }

        // `_v3` because `AbiCanary` crosses this boundary *by value*
        // (sret): if the two sides disagreed about its size, the call
        // itself would corrupt the caller's stack before any field
        // compare. A canary-layout change therefore renames the symbol,
        // so a mismatched pair fails at `dlsym` - cleanly.
        #[unsafe(no_mangle)]
        pub fn moose_abi_canary_v3() -> $crate::AbiCanary {
            $crate::AbiCanary::current::<Sample>()
        }
    };
}
