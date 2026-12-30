#![forbid(unsafe_code)]

pub use moose_core as core;
/// RAII guard enabling hardware FTZ/DAZ on the audio thread and restoring on drop.
pub use moose_core::denormal::DenormalGuard;
/// Framework-level crash, panic, Windows VEH, and freeze-kill diagnostics.
pub use moose_core::diagnostics;
pub use moose_core::heap_init::{HeapInit, heap_box_array_init};
/// Real-time allocation checking helpers (`allow_alloc`, `audit`). The
/// checker itself is the opt-in `rt-paranoid` feature; install it with
/// [`enable_rt_paranoid!`]. See the audio-testing guide.
pub use moose_core::rt;
pub use moose_derive::{HeapInit, ParamEnum, ParamIndex, Params, State};
// `moose` is renderer-agnostic. Plugins that want a GUI enable `moose`'s
// `morf` feature (`moose::morf`) or implement `moose_core::Editor` directly.
pub use moose_params as params;
pub use moose_plugin::{Lifecycle, Plugin, ProcessorSlot};
/// Unified runtime-dispatched SIMD primitives and block-rate audio ops.
pub use moose_simd as simd;

#[cfg(feature = "clap")]
pub use moose_clap as clap_wrapper;

#[cfg(feature = "vst3")]
pub use moose_vst3 as vst3_wrapper;

#[cfg(feature = "aax")]
pub use moose_aax as aax_wrapper;

mod plugin_macro;

/// Re-exports used by the plugin! macro internals.
#[doc(hidden)]
pub mod __reexport {
    pub use moose_loader::{export_plugin, export_static};
    pub use moose_plugin;

    #[cfg(feature = "shell")]
    pub use moose_loader::shell::HotShell;

    #[cfg(feature = "rt-paranoid")]
    pub use moose_core::rt::RtCheckAlloc;

    /// Hot-reload sidecar path resolver. Routed through
    /// `moose_core::shell_sidecar` so plugin crates that expand
    /// `moose::plugin!` only need `moose` in their dependency set;
    /// the `#[cfg(feature = "shell")]` arm calls this at runtime.
    #[cfg(feature = "shell")]
    #[must_use]
    pub fn shell_sidecar_path(crate_name: &str) -> Option<std::path::PathBuf> {
        moose_core::shell_sidecar::sidecar_path(crate_name)
    }

    /// Save headless screenshot RGBA pixels as a PNG. Routed through `moose`
    /// so `moose::plugin!` does not require downstream plugin crates to
    /// declare a `screenshot` feature; `cargo moose screenshot` enables
    /// `moose/screenshot` on its build invocation.
    #[cfg(feature = "screenshot")]
    pub fn save_screenshot_png(path: &std::path::Path, pixels: &[u8], w: u32, h: u32) {
        moose_core::screenshot::save_png(path, pixels, w, h);
    }

    /// Fallback when `moose/screenshot` is not enabled on this build.
    ///
    /// # Panics
    ///
    /// Always panics with instructions to enable `moose/screenshot` (caught
    /// by `__moose_screenshot`'s panic firewall and returned as exit code 2).
    #[cfg(not(feature = "screenshot"))]
    pub fn save_screenshot_png(_path: &std::path::Path, _pixels: &[u8], _w: u32, _h: u32) {
        panic!(
            "moose screenshot PNG encoding requires the `moose/screenshot` feature \
             (enable `--features moose/screenshot` or invoke via `cargo moose screenshot`)"
        );
    }
}

/// Install the paranoid real-time allocation checker's global allocator.
///
/// Call once at your crate (or test binary) root:
///
/// ```ignore
/// moose::enable_rt_paranoid!();
/// ```
///
/// The call is unconditional; the `moose/rt-paranoid` feature does the
/// gating. With the feature off this expands to nothing (no allocator is
/// installed, so it never collides with a custom `#[global_allocator]`),
/// and the check in `process` compiles away. With it on, allocations the
/// audio thread makes inside `process` are flagged. `moose::rt::set_mode`
/// selects the reaction: `Count` (default, log after the block), `Panic`
/// (fail the block), `Trap` (abort at the allocation). The `moose-test`
/// `assert_no_audio_alloc` helper gates a test regardless of the mode.
///
/// A global allocator must be declared in the final artifact, which a
/// library cannot do for you - hence a macro you place, rather than
/// automatic emission from `moose::plugin!` (which would also clash with
/// any allocator you set yourself).
#[cfg(feature = "rt-paranoid")]
#[macro_export]
macro_rules! enable_rt_paranoid {
    () => {
        #[global_allocator]
        static __MOOSE_RT_ALLOC: $crate::__reexport::RtCheckAlloc =
            $crate::__reexport::RtCheckAlloc::new();
    };
}

/// No-op form: the `rt-paranoid` feature is off, so installing the
/// checking allocator would be wrong (it must not replace a plugin's own
/// `#[global_allocator]`). See the feature-on variant for docs.
#[cfg(not(feature = "rt-paranoid"))]
#[macro_export]
macro_rules! enable_rt_paranoid {
    () => {};
}

// Single implementation module; the four preludes are wafer-thin
// alias wrappers that swap the `FloatParamRead*` trait + `Sample`
// type alias.
mod prelude_impl {
    pub use moose_core::custom_state::{AtomicCell, State as StateTrait, StateBinding, StateField};
    pub use moose_core::heap_init::{HeapInit, heap_box_array_init};
    pub use moose_core::main_thread::{
        AutomationState, BusDirection, HostColor, HostMapping, Midi2Controller,
        Midi2ControllerAssignment, Midi2ControllerKind, ParamIndication, ParamIndicationState,
    };
    pub use moose_core::plugin::PreparationError;
    pub use moose_core::sample::{Float, Sample as SampleTrait};
    pub use moose_core::state::{
        DecodedState, ForeignState, MigratedState, PluginFormat, StateContext, StateLoadError,
        StateMigrationChain, StateMigrationStep,
    };
    pub use std::f64::consts::TAU;
    pub use std::sync::Arc;
    // Managed background tasks: the opt-in `BackgroundTask` trait, the
    // `InitContext` `init` receives, the `TaskSpawner` handle
    // `ctx.tasks::<T>()` returns, and the `AudioTap` audio->worker ring.
    pub use moose_core::audio_tap::{AudioTap, StreamWorker};
    pub use moose_core::snapshot::SnapshotPublisher;
    pub use moose_core::tasks::{InitContext, TaskSpawner};
    pub use moose_core::util::{db_to_linear, linear_to_db, meter_display, midi_note_to_freq};
    pub use moose_plugin::{BackgroundTask, Lifecycle, Plugin};
    // `AudioBuffer` is *not* re-exported from `moose_core` here -
    // each prelude module declares its own per-precision
    // `pub type AudioBuffer<'a> = moose_core::buffer::AudioBuffer<'a, $sample>;`
    // so the user impl sees the right buffer precision through scope
    // resolution.
    // `PluginRuntime` (the format-wrapper-facing trait, formerly
    // `moose_core::Plugin`) is intentionally NOT re-exported here.
    // It's implemented by the macro-generated wrapper, never by
    // plugin authors; keeping it out of the prelude prevents the
    // name collision with the new user-facing `Plugin` trait and
    // signals it as an internal contract.
    pub use moose_core::{
        AudioConfig, BusActivation, BusConfig, BusKind, BusLayout, BusRoute, BusRouting,
        ChannelConfig, Editor, Event, EventBody, EventList, IntoEditor, NoEditor, ParamModulation,
        PluginCategory, PluginContext, PluginExport, PluginInfo, ProcessContext, ProcessMode,
        ProcessStatus, TransportInfo, TransportValidity,
    };
    pub use moose_derive::{
        HeapInit, ParamEnum, ParamIndex, Params, State, plugin_info, plugin_vst3_class_id,
    };
    pub use moose_params::{
        BoolParam, DynamicParams, EnumParam, FloatParam, IntParam, MeterSlot, ParamEnum,
        ParamFlags, ParamFunction, ParamInfo, ParamRange, ParamSmoother, ParamUnit, Params,
        SlotDef, SlotRange, Smoother, SmoothingStyle, ValueListParam,
    };
}

// Stamps a prelude module from one template - all four preludes
// (default / 32 / 64 / 64m) only differ in:
//   - `$sample` - the buffer type (`f32` / `f64`)
//   - `$float_read` / `$ctx_read` - which precision-routed read
//     traits to bring in via `as _`
//
// Keeping the bodies in one place means a future addition (new
// extension trait, additional re-export) lands once instead of
// four times.
macro_rules! define_prelude {
    (
        $(#[$attr:meta])*
        $name:ident, sample = $sample:ty,
        float_read = $float_read:ident, ctx_read = $ctx_read:ident
    ) => {
        $(#[$attr])*
        pub mod $name {
            pub use super::prelude_impl::*;
            pub use moose_core::editor::$ctx_read as _;
            pub use moose_params::$float_read as _;
            /// Audio sample type for this prelude.
            pub type Sample = $sample;
            /// `AudioBuffer` with `S` defaulted to this prelude's
            /// `Sample`. The defaulted type parameter (stable since
            /// Rust 1.27) lets plugin code use the precision-pinned
            /// shorthand `&mut AudioBuffer` *and* still override it
            /// explicitly when some piece of code needs a different
            /// precision in the same file (e.g., a helper that
            /// processes both `AudioBuffer<f32>` and
            /// `AudioBuffer<f64>`). `S` only defaults when the
            /// type-arg list is empty.
            pub type AudioBuffer<'a, S = Sample> = moose_core::buffer::AudioBuffer<'a, S>;
        }
    };
}

define_prelude! {
    /// Default prelude. Same shape as [`prelude32`] - `f32` audio
    /// path. Use whichever name reads better at the import site.
    prelude, sample = f32,
    float_read = FloatParamReadF32, ctx_read = PluginContextReadF32
}

define_prelude! {
    /// `f32`-flavoured prelude. `param.read()` resolves to `f32`
    /// via [`FloatParamReadF32`](moose_params::FloatParamReadF32);
    /// the audio buffer is `f32` (the host wire format for nearly
    /// every plugin format).
    prelude32, sample = f32,
    float_read = FloatParamReadF32, ctx_read = PluginContextReadF32
}

define_prelude! {
    /// `f64`-flavoured prelude. The audio buffer is `f64` end-to-end
    /// (high-order biquads, oscillator phase accumulators,
    /// long-running cumulative state where 24-bit f32 precision
    /// shows up audibly). The format wrapper widens the host's
    /// audio buffer to `f64` at the block boundary and narrows on
    /// the way out.
    ///
    /// **Don't import both `prelude` and `prelude64` in the same
    /// file** - the two `read` / `value` / `current` traits will
    /// collide on method dispatch. That collision is the right
    /// error if the file hasn't committed to a precision.
    prelude64, sample = f64,
    float_read = FloatParamReadF64, ctx_read = PluginContextReadF64
}

define_prelude! {
    /// Mixed-precision prelude (`m` for "mixed"). The audio buffer
    /// stays at host wire precision (`f32` - no wrapper-boundary
    /// widening cost) but `param.read()` returns `f64` so
    /// intermediary math (filter coefficients, phase accumulators,
    /// long-tail feedback) runs at `f64` precision.
    ///
    /// Plugin DSP under this prelude writes the narrowing cast at
    /// the buffer-write site:
    ///
    /// ```ignore
    /// use moose::prelude64m::*;
    /// use moose_core::Float; // brings `.to_f32()` into scope
    ///
    /// let cutoff = self.params.cutoff.read(); // f64
    /// let gain   = self.params.gain.read();   // f64
    /// // ... f64 math ...
    /// out[i] = (sample * gain).to_f32();      // narrow once at the edge
    /// ```
    ///
    /// Trade vs [`prelude64`]: you skip the wrapper's per-block
    /// widen + narrow memcpy at the cost of writing `.to_f32()` on
    /// the way out. Pick this when the wrapper boundary cost
    /// actually shows up in the profiler (very high channel counts,
    /// very small blocks); otherwise [`prelude64`] is the cleaner
    /// choice.
    prelude64m, sample = f32,
    float_read = FloatParamReadF64, ctx_read = PluginContextReadF64
}
