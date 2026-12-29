//! The `plugin!` macro - one macro to export a [`crate::Plugin`] impl
//! to all formats with zero boilerplate.

/// Export a plugin to all active format targets.
///
/// This is the only macro a developer needs. It generates all format
/// exports (CLAP, VST3, AU, etc.) based on Cargo features.
///
/// # Usage
///
/// ```ignore
/// moose::plugin! {
///     plugin: Gain,
///     params: GainParams,
/// }
/// // tests: moose_test::assert_valid_info::<PluginShell>();
/// ```
///
/// Both `plugin:` and `params:` are required. For a derived store, `params:`
/// also identifies its compile-time parameter index. A manual `Params`
/// adapter can supply `param_index: DerivedStore` when it shares that
/// derived store's parameter IDs and field names.
///
/// The exported wrapper is named `PluginShell`, so the `Plugin` trait
/// from the prelude stays usable in the invoking module.
///
/// # Feature-combination matrix
///
/// The macro doesn't statically require *any* feature gate - every
/// arm is `#[cfg(feature = "...")]`-guarded so consumers can mix and
/// match. The four legitimate combinations:
///
/// | Features                    | Result                                      |
/// |-----------------------------|---------------------------------------------|
/// | none                        | `cargo check` / test-only plugin dylib      |
/// | one or more of `clap`, `vst3`, `au` | multi-format cdylib that exports every enabled format from one binary |
/// | `shell` only                | shell-mode loader (plugin dylib loaded at runtime) |
/// | `shell` + format(s)         | shell-mode cdylib that re-exports the loaded plugin to the enabled formats |
///
/// `cargo moose build` / `cargo moose install` set the appropriate
/// features per format on each invocation, so the multi-format case
/// is the typical end-user shape; `cargo check` without features is
/// the typical dev-iteration shape and intentionally produces no
/// format exports. There is no static "exactly one format" check
/// because zero is legitimate (cargo check) and many is intentional
/// (multi-format cdylib).
///
/// # Hot-reload
///
/// Add a `shell` feature to your Cargo.toml (`cargo moose new` already
/// does), install the shell once, then rebuild only the logic dylib
/// without any plugin format features. The shell watches for changes
/// and hot-reloads the plugin; main-thread hooks stay baked into the shell.
///
/// ```toml
/// [features]
/// shell = ["moose/shell"]
/// ```
///
/// ```bash
/// cargo moose install --shell   # one-time: install the shell
/// cargo watch -x 'build --release --no-default-features --lib'
/// ```
///
/// Add back any non-format default features your plugin uses (for
/// example, `--features ara`). If you installed with `--shell --debug`,
/// omit `--release` so the rebuilt dylib lands in the debug directory.
///
/// Zero code changes. Same `moose::plugin! { plugin: .. }` invocation.
#[macro_export]
macro_rules! plugin {
    (
        plugin: $plugin:ty,
        params: $params:ty $(,)?
    ) => {
        $crate::__plugin_impl!(@shell $crate::Lifecycle<$plugin>, $params, $params,);
    };
    (
        plugin: $plugin:ty,
        params: $params:ty,
        tasks: [$($task:ty),+ $(,)?] $(,)?
    ) => {
        $crate::__plugin_impl!(
            @shell $crate::Lifecycle<$plugin>, $params, $params, tasks: [$($task),+],
        );
    };
    (
        plugin: $plugin:ty,
        params: $params:ty,
        param_index: $index:ty $(,)?
    ) => {
        $crate::__plugin_impl!(@shell $crate::Lifecycle<$plugin>, $params, $index,);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __plugin_impl {
    (@shell $logic:ty, $params:ty, $index:ty, $(tasks: [$($task:ty),+],)?) => {
        // Param index export: `cargo moose` loads the built plugin,
        // calls this, and writes `param_index.toml` itself. Not dev-only:
        // `install` reads it from the release format build. It reads
        // static metadata only and starts no plugin instance.
        #[allow(unexpected_cfgs, unused_imports)]
        mod __moose_param_index_export {
            use super::*;

            /// Same callback ABI as the parameter index. This explicit query
            /// constructs a fresh parameter store, without starting a processor.
            #[doc(hidden)]
            #[unsafe(no_mangle)]
            pub extern "C" fn __moose_controls(
                write: extern "C" fn(*mut ::std::ffi::c_void, *const u8, usize),
                ctx: *mut ::std::ffi::c_void,
            ) -> u32 {
                match ::std::panic::catch_unwind(|| {
                    let info = <super::PluginShell as $crate::core::plugin::PluginRuntime>::info();
                    let store = <$params as $crate::params::Params>::new_arc();
                    $crate::core::controls::controls_json(&info, store.as_ref())
                }) {
                    Ok(Ok(text)) => {
                        write(ctx, text.as_ptr(), text.len());
                        0
                    }
                    Ok(Err(reason)) => {
                        write(ctx, reason.as_ptr(), reason.len());
                        1
                    },
                    Err(_) => 2,
                }
            }

            /// FFI export driven by `cargo moose`. Renders the plugin's
            /// flattened param index as `param_index.toml` text and passes
            /// it to `write`. Returns 0 on success, 2 when a panic was
            /// caught.
            ///
            /// # FFI contract
            ///
            /// Must match `cargo-moose`'s `ParamIndexFn`:
            /// `extern "C" fn(extern "C" fn(*mut c_void, *const u8, usize), *mut c_void) -> u32`.
            /// The text is valid only during the `write` call.
            #[doc(hidden)]
            #[unsafe(no_mangle)]
            pub extern "C" fn __moose_param_index(
                write: extern "C" fn(*mut ::std::ffi::c_void, *const u8, usize),
                ctx: *mut ::std::ffi::c_void,
            ) -> u32 {
                // Panic firewall: a panic must not unwind into the caller.
                match ::std::panic::catch_unwind(|| {
                    $crate::params::param_index_toml::<$index>()
                }) {
                    Ok(text) => {
                        write(ctx, text.as_ptr(), text.len());
                        0
                    }
                    Err(_) => 2,
                }
            }
        }

        // Hot-reload logic exports and `__moose_screenshot` are dev-only
        // (audit finding 11): compiled only when no plugin format feature
        // is on. Every release format build enables `clap` / `vst3` /
        // `au`; the shell-mode logic dylib and `cargo moose screenshot`
        // build with `--no-default-features` and none of them. Gating on
        // that needs no extra feature in each plugin's Cargo.toml.
        #[allow(unexpected_cfgs, unused_imports)]
        mod __moose_dev_exports {
            use super::*;

            #[cfg(not(any(feature = "clap", feature = "vst3", feature = "au", feature = "aax")))]
            $crate::__reexport::export_plugin!(
                $logic,
                $params
                $(, tasks: [$($task),+])?
            );
        }

        // The static / dynamic-shell `__HotShellWrapper` definition
        // lives inside this synthetic module so a single
        // `#[allow(unexpected_cfgs)]` covers the `feature = "shell"`
        // gate. Without the wrap, downstream crates that don't
        // declare a `shell` Cargo feature emit `unexpected_cfgs`
        // warnings at the `moose::plugin!` invocation site (the lint
        // is attributed to the macro, not the cfg attribute, so
        // per-item `#[allow]` doesn't suppress it).
        #[allow(unexpected_cfgs)]
        mod __moose_runtime {
            // `$logic` / `$params` are paths from the user crate root
            // (e.g. `Gain`, `GainParams`); pull the parent scope in so
            // they resolve from inside the synthetic module.
            use super::*;

            // --- Static mode (default, and always under `cfg(test)`) ---
            // Embed the logic directly. Zero overhead.
            //
            // `cfg(test)` forces static mode even when the `shell` feature
            // is on: shell mode loads from a release dylib that doesn't
            // exist during `cargo test`, so the runtime would have no
            // logic to delegate to and `editor()` / `process()` would
            // silently no-op. Tests need the in-process logic.
            #[cfg(any(not(feature = "shell"), test))]
            $crate::__reexport::export_static! {
                params: $params,
                info: $crate::prelude::plugin_info!(),
                vst3_class_id: $crate::prelude::plugin_vst3_class_id!(),
                logic: $logic,
                $(tasks: [$($task),+],)?
            }

            // --- Shell mode (hot-reload) ---
            // Load the logic from a dylib. Same crate, debug build.
            #[cfg(all(feature = "shell", not(test)))]
            $crate::__plugin_hot_reload!(
                $logic,
                $params
                $(, tasks: [$($task),+])?
            );
        }

        // Re-export the wrapper so `pub type PluginShell`, the screenshot
        // FFI shim, and the per-format `export_*!` macros below all
        // resolve `__HotShellWrapper` at the macro invocation scope.
        #[doc(hidden)]
        pub use __moose_runtime::__HotShellWrapper;

        /// The exported wrapper, for tests, standalone runners and other
        /// external references.
        pub type PluginShell = __HotShellWrapper;

        // `__moose_screenshot` is dev-only too: see `__moose_dev_exports`.
        #[allow(unexpected_cfgs, unused_imports)]
        mod __moose_screenshot_export {
            use super::*;

            #[cfg(not(any(feature = "clap", feature = "vst3", feature = "au", feature = "aax")))]
            /// FFI export driven by `cargo moose screenshot`. Renders
            /// the plugin's editor (optionally after loading a
            /// `.pluginstate` blob) and writes the PNG to the caller-
            /// specified path. Returns 0 on success, non-zero on
            /// failure (error message is printed to stderr).
            ///
            /// # FFI contract
            ///
            /// **Signature must stay byte-identical to
            /// `cargo-moose::commands::screenshot::ScreenshotFn`:**
            /// `unsafe extern "C" fn(*const u8, usize, *const u8, usize, f64) -> u32`.
            /// The CLI dlopens this plugin's cdylib and casts the
            /// `__moose_screenshot` symbol to that type - any drift (extra
            /// arg, reordered args, return-type change) becomes silent UB
            /// at the call site rather than a link-time error. Update both
            /// sides together.
            ///
            /// `scale` is the render scale factor. `0.0` (or any
            /// non-finite / `<= 0` value) is the sentinel for "use the
            /// default": rendering falls back to
            /// `moose_core::screenshot::DEFAULT_SCREENSHOT_SCALE` (2.0)
            /// so reference PNGs render at identical physical
            /// dimensions on every host.
            ///
            /// # Safety
            /// - `state_ptr` may be null when `state_len == 0`.
            /// - `state_ptr` (if non-null) must point to `state_len`
            ///   readable bytes (the contents of a `.pluginstate` file).
            /// - `out_path_ptr` must point to `out_path_len` valid
            ///   UTF-8 bytes - the absolute path the caller wants the
            ///   PNG written to.
            #[doc(hidden)]
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn __moose_screenshot(
                state_ptr: *const u8,
                state_len: usize,
                out_path_ptr: *const u8,
                out_path_len: usize,
                scale: f64,
            ) -> u32 {
                let state: Option<&[u8]> = if state_len == 0 {
                    None
                } else {
                    Some(::std::slice::from_raw_parts(state_ptr, state_len))
                };
                let path_bytes = ::std::slice::from_raw_parts(out_path_ptr, out_path_len);
                let path_str = match ::std::str::from_utf8(path_bytes) {
                    Ok(s) => s,
                    Err(e) => {
                        ::std::eprintln!("[moose] __moose_screenshot: invalid UTF-8 in out_path: {e}");
                        return 1;
                    }
                };
                let path = ::std::path::Path::new(path_str);
                if let Some(parent) = path.parent() {
                    let _ = ::std::fs::create_dir_all(parent);
                }
                let resolved_scale = if scale.is_finite() && scale > 0.0 {
                    scale
                } else {
                    $crate::core::screenshot::DEFAULT_SCREENSHOT_SCALE
                };
                // Panic firewall: `render_with_state_at_scale` panics by
                // design on invalid `.pluginstate` envelopes or editors
                // without screenshot support, and `save_png` panics on I/O
                // failure. This is an `extern "C"` boundary the
                // `cargo moose screenshot` process dlopens and calls, so a
                // bare panic would abort (SIGABRT) it instead of the
                // documented non-zero return. Catch it and report `2`.
                $crate::core::wrapper::run_extern_callback_with::<PluginShell, u32>(
                    "screenshot",
                    "render",
                    2,
                    || {
                        let (pixels, w, h) =
                            $crate::core::screenshot::render_with_state_at_scale::<PluginShell>(
                                state,
                                resolved_scale,
                            );
                        $crate::__reexport::save_screenshot_png(path, &pixels, w, h);
                        0
                    },
                )
            }
        }

        // Format exports - same wrapper name in both modes.
        //
        // Wrapped in a synthetic module so a single
        // `#[allow(unexpected_cfgs)]` covers every cfg-feature gate
        // below. Without this, downstream crates that don't declare
        // every moose format as a Cargo feature (e.g. analyzers that
        // ship without VST3) emit `unexpected_cfgs` warnings at the
        // `moose::plugin!` invocation site. Per-item `#[allow]`
        // doesn't suppress it because the lint is attributed to the
        // macro invocation, not the cfg attribute. Symbols emitted
        // inside this module are still `#[unsafe(no_mangle)] extern "C"` so
        // they're visible to host loaders regardless of module scope.
        #[allow(unexpected_cfgs)]
        mod __moose_format_exports {
            use super::__HotShellWrapper;

            #[cfg(feature = "clap")]
            ::moose_clap::export_clap!(__HotShellWrapper);

            #[cfg(feature = "vst3")]
            ::moose_vst3::export_vst3!(__HotShellWrapper);

            #[cfg(feature = "au")]
            ::moose_au::export_au!(__HotShellWrapper);

            #[cfg(feature = "aax")]
            $crate::aax_wrapper::export_aax!(__HotShellWrapper);
        }
    };
}

/// Shell mode: generate a dynamic shell that loads the logic from
/// this same crate's debug-build dylib.
///
/// The developer builds the shell once with
/// `--features shell --release` and iterates with `cargo build`
/// (debug, fast). The shell watches `target/debug/lib{crate_name}.dylib`
/// for changes.
#[doc(hidden)]
#[macro_export]
macro_rules! __plugin_hot_reload {
    ($logic:ty, $params:ty $(, tasks: [$($task:ty),+])?) => {
        pub struct __HotShellWrapper {
            // `Sample` is the prelude's type alias (`f32` for
            // `prelude` / `prelude32` / `prelude64m`, `f64` for
            // `prelude64`). `HotShell` is generic over the sample
            // type so a `prelude64` plugin can hot-reload too; the
            // matching dylib must have been built against the same
            // prelude (its `AbiCanary::sample_precision` is checked
            // at load time, so a mismatch is a clean canary failure
            // rather than a silent UB on the first audio block).
            inner: $crate::__reexport::HotShell<$params, Sample>,
        }

        impl __HotShellWrapper {
            fn __moose_create(
                instance: ::core::option::Option<$crate::core::tasks::InstanceContext>,
            ) -> Self {
                let params = <$params as $crate::params::Params>::new_arc();
                let path = Self::dylib_path();
                let tasks: ::core::option::Option<
                    $crate::core::tasks::AnyTaskSpawner,
                > = ::core::option::Option::None;
                $(let tasks = {
                    $(let _ = ::core::marker::PhantomData::<$task>;)+
                    ::core::option::Option::Some(
                        $crate::core::tasks::AnyTaskSpawner::routed(),
                    )
                };)?
                Self {
                    inner: $crate::__reexport::HotShell::new_with_tasks(params, path, tasks, instance),
                }
            }

            fn dylib_path() -> std::path::PathBuf {
                // Runtime escape hatch - point the shell at any
                // dylib (advanced; only works when the DAW inherits
                // the env, e.g. launched from the same terminal).
                if let Ok(p) = std::env::var("MOOSE_LOGIC_PATH")
                    .or_else(|_| std::env::var("TRUCE_LOGIC_PATH"))
                {
                    return std::path::PathBuf::from(p);
                }

                // Sidecar written by `cargo moose install --shell` at
                // install time: a single line containing the absolute
                // path to the logic dylib.
                let crate_name = env!("CARGO_PKG_NAME");
                if let Some(sidecar) = $crate::__reexport::shell_sidecar_path(crate_name) {
                    if let Ok(contents) = std::fs::read_to_string(&sidecar) {
                        let trimmed = contents.trim();
                        if !trimmed.is_empty() {
                            let p = std::path::PathBuf::from(trimmed);
                            // Skip the sidecar if the dylib it points
                            // at no longer exists (stale path from a
                            // prior `--target` build, or a manual
                            // `cargo clean`). Letting `Library::new`
                            // fail surfaces as a generic "plugin
                            // failed to load" in the DAW; falling
                            // through to the manifest-relative
                            // fallback below at least gives the
                            // in-tree dev workflow a chance.
                            if p.is_file() {
                                return p;
                            }
                            eprintln!(
                                "[moose] sidecar {} points at missing dylib {}; \
                                 falling back to manifest-relative search",
                                sidecar.display(),
                                p.display(),
                            );
                        }
                    }
                }

                panic!(
                    "moose hot-reload: no logic dylib path resolved. \
                     The shell sidecar at $HOME/.moose/shell/{}.path is \
                     missing or empty and MOOSE_LOGIC_PATH is unset. \
                     Run `cargo moose install --shell` to write the \
                     sidecar, or set MOOSE_LOGIC_PATH explicitly.",
                    crate_name,
                );
            }
        }

        impl $crate::core::plugin::PluginRuntime for __HotShellWrapper {
            type Sample = Sample;

            fn supports_in_place() -> bool
            where
                Self: Sized,
            {
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::supports_in_place()
            }

            fn max_host_state_bytes() -> usize {
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::max_host_state_bytes()
            }

            fn info() -> $crate::core::info::PluginInfo
            where
                Self: Sized,
            {
                $crate::prelude::plugin_info!()
            }

            fn vst3_class_id() -> Option<[u8; 16]>
            where
                Self: Sized,
            {
                $crate::prelude::plugin_vst3_class_id!()
            }

            fn bus_layouts() -> Vec<$crate::core::bus::BusLayout>
            where
                Self: Sized,
            {
                // Hot-reload mode reads bus layouts from the
                // shell's *baked-in* `$logic` rather than the
                // running dylib's: bus layouts are queried during
                // plugin discovery (host port enumeration) and
                // changes to them require a host-level
                // re-discovery anyway. Reloading the logic dylib
                // can iterate DSP and GUI freely; bus layouts
                // changes warrant a shell rebuild + DAW rescan.
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::bus_layouts()
            }

            fn init(&mut self) {
                self.inner.init();
            }

            fn requires_fallible_preparation(&self)->bool{
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::requires_fallible_preparation()
                    ||self.inner.requires_fallible_preparation()
            }

            fn prepare(&mut self,config:&$crate::core::plugin::PreparationConfig)
                ->Result<(),$crate::core::plugin::PreparationError>{
                config.validate()?;
                if <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::requires_fallible_preparation(){
                    return Err($crate::core::plugin::PreparationError::ExecutableLifetime);
                }
                // Actual HotShell checks its current admitted nonempty loader.
                // A reloaded required class never reaches that loader's state.
                self.inner.prepare(config)
            }

            fn reset(&mut self, config: &$crate::core::config::AudioConfig) {
                self.inner.reset(config);
            }

            fn process(
                &mut self,
                buffer: &mut $crate::core::buffer::AudioBuffer<Sample>,
                events: &$crate::core::events::EventList,
                context: &mut $crate::core::process::ProcessContext,
            ) -> $crate::core::process::ProcessStatus {
                self.inner.process(buffer, events, context)
            }

            fn save_state(&self) -> Vec<u8> {
                self.inner.save_state()
            }

            fn save_state_with_context(
                &self,
                context: $crate::core::state::StateContext,
            ) -> Option<Vec<u8>> {
                self.inner.save_state_with_context(context)
            }

            fn snapshot_into(&self, buf: &mut Vec<u8>) -> bool {
                self.inner.snapshot_into(buf)
            }

            fn load_state(
                &mut self,
                data: &[u8],
            ) -> Result<(), $crate::core::state::StateLoadError> {
                self.inner.load_state(data)
            }

            fn load_state_with_context(
                &mut self,
                data: &[u8],
                context: $crate::core::state::StateContext,
            ) -> Result<(), $crate::core::state::StateLoadError> {
                self.inner.load_state_with_context(data, context)
            }

            fn validate_state(
                data: &[u8],
            ) -> Result<(), $crate::core::state::StateLoadError>
            where
                Self: Sized,
            {
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::validate_state(data)
            }

            fn validate_state_with_context(
                data: &[u8],
                context: $crate::core::state::StateContext,
            ) -> Result<(), $crate::core::state::StateLoadError>
            where
                Self: Sized,
            {
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::validate_state_with_context(data, context)
            }

            fn decode_state_with_context(
                data: &[u8],
                context: $crate::core::state::StateContext,
            ) -> Result<
                Option<$crate::core::state::DecodedState>,
                $crate::core::state::StateLoadError,
            >
            where
                Self: Sized,
            {
                // Hot-reload shells bridge state across the dylib boundary as
                // raw bytes via `load_state_with_context`, so typed off-thread
                // decoding stays on `HotShell`'s default (`Ok(None)`).
                <$crate::__reexport::HotShell<$params> as $crate::core::plugin::PluginRuntime>::decode_state_with_context(data, context)
            }

            fn apply_decoded_state_with_context(
                &mut self,
                decoded: &mut $crate::core::state::DecodedState,
                context: $crate::core::state::StateContext,
            ) {
                self.inner.apply_decoded_state_with_context(decoded, context);
            }

            fn apply_decoded_persist(
                &mut self,
                decoded: &mut $crate::core::state::DecodedState,
                context: $crate::core::state::StateContext,
            ) {
                self.inner.apply_decoded_persist(decoded, context);
            }

            fn republish_snapshot(&mut self) {
                self.inner.republish_snapshot();
            }

            fn latency(&self) -> u32 {
                self.inner.latency()
            }
            fn tail(&self) -> u32 {
                self.inner.tail()
            }
            fn get_meter(&self, meter_id: u32) -> f32 {
                self.inner.get_meter(meter_id)
            }
        }

        impl $crate::core::export::PluginExport for __HotShellWrapper {
            type Params = $params;

            fn create() -> Self {
                Self::__moose_create(None)
            }

            fn create_for(instance: $crate::core::tasks::InstanceContext) -> Self {
                Self::__moose_create(Some(instance))
            }

            fn params(&self) -> &$params {
                &self.inner.params
            }

            fn params_arc(&self) -> std::sync::Arc<$params> {
                std::sync::Arc::clone(&self.inner.params)
            }

            fn meter_store(&self) -> std::sync::Arc<$crate::core::meters::MeterStore> {
                self.inner.meter_store()
            }

            fn snapshot_slot(&self) -> std::sync::Arc<$crate::core::snapshot::SnapshotSlot> {
                self.inner.snapshot_slot()
            }

            fn task_spawner(
                &self,
            ) -> ::core::option::Option<$crate::core::tasks::AnyTaskSpawner> {
                self.inner.task_spawner()
            }

            fn main_thread(&self) -> Box<dyn $crate::core::main_thread::MainThreadHooks> {
                // The shell's baked-in logic: main-thread hooks don't hot-reload.
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::main_thread(
                    &self.inner.params,
                )
            }

            fn midi2_controller_assignments(
                direction: $crate::core::main_thread::BusDirection,
            ) -> Vec<$crate::core::main_thread::Midi2ControllerAssignment> {
                <$logic as $crate::__reexport::moose_plugin::PluginLogicCore<Sample>>::midi2_controller_assignments(
                    direction,
                )
            }

            fn editor_builder(&self) -> $crate::core::editor::EditorBuilder<$params> {
                // Builds from the *reloaded* dylib (not the shell's
                // baked-in logic), so GUI edits hot-reload - picked up on
                // the next editor close+open. Takes the loader lock the
                // audio thread only `try_lock`s, so it never stalls audio.
                self.inner.editor_builder()
            }
        }
    };
}
