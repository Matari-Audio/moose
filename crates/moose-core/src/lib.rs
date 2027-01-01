#[cfg(target_vendor = "apple")]
#[doc(hidden)]
pub mod apple_dispatch;
pub mod audio_tap;
pub mod buffer;
pub mod bus;
pub mod bus_routing;
pub mod c_abi_driver;
pub mod chunked_process;
pub mod config;
pub mod controls;
pub mod custom_state;
pub mod delay;
pub mod denormal;
pub mod diagnostics;
pub mod editor;
pub mod editor_gate;
pub mod editor_host;
pub mod events;
pub mod export;
pub mod file;
pub mod heap_init;
pub mod host_queue;
pub mod info;
pub mod local_params;
pub mod macos_pacer;
pub mod main_thread;
pub mod meters;
pub mod midi;
pub mod param_batch;
pub mod plugin;
pub mod prefs;
mod preset_library;
pub mod presets;
pub mod process;
pub mod rt;
pub mod rt_pool;
pub mod scope_tap;
pub mod screenshot;
pub mod snapshot;
pub mod state;
mod sync;
pub mod tasks;
pub mod thread;
pub mod transport;
pub mod ump;
pub mod undo;
pub mod updates;
pub mod util;
pub mod win32_pacer;
pub mod wrapper;

pub use audio_tap::{AudioTap, TelemetrySlot};
pub use buffer::{AudioBuffer, RawBufferScratch};
pub use bus::{BusConfig, BusKind, BusLayout, ChannelConfig};
pub use bus_routing::{
    BusActivation, BusRoute, BusRouting, MAX_AUDIO_BUSES, bus_layout_fits_routing,
    bus_layouts_fit_routing,
};
pub use config::{AudioConfig, ProcessMode};
pub use editor::{
    Editor, EditorBuilder, EditorFeedback, EditorLifecycle, HostContext, HostKeyEvent,
    HostKeyModifiers, HostViewEvent, HostVirtualKey, IntoEditor, NoEditor, ParamModulation,
    PluginContext,
};
pub use editor_gate::EditorGate;
pub use events::{
    AuEventMetadata, Event, EventBody, EventList, ExactAddress, ExactEvent, ExactEventBody,
    ExactEventMetadata, ExactEventQualifiers, ExactEventRef, ExactEventToken, ExactNoteAddress,
    ExactNoteKind, LosslessEventCursor, LosslessEventRef, OutputEventDrain, OutputEventStatus,
    PullCommitMode, PushError, RawMidi1, RawUmp, SYSEX_POOL_PREALLOC, TransportInfo,
    TransportValidity, Vst3EventMetadata, finish_output_delivery,
};
pub use export::PluginExport;
pub use heap_init::{HeapInit, heap_box_array_init};
pub use host_queue::InstanceRef;
pub use info::{Automation, HostFormat, HostIdentity, MidiDialect, PluginCategory, PluginInfo};
pub use main_thread::ProcessWaker;
pub use meters::MeterStore;
pub use param_batch::{ParamBatch, ParamBatchQueue};
pub use plugin::PluginRuntime;
pub use process::{ProcessContext, ProcessStatus};
pub use rt::{RtSection, RtWorkerSection, allow_alloc};
pub use rt_pool::{ParallelHint, RtWorkerPool};
pub use scope_tap::{ScopeSpan, ScopeTap};
pub use snapshot::SnapshotSlot;
pub use tasks::InstanceContext;
pub use undo::{Delta, History, StatePart, Step, Swap};

#[cfg(feature = "rt-paranoid")]
pub use rt::RtCheckAlloc;
pub use transport::TransportSlot;

// `Float` / `Sample` live in `moose-params` (moose-core depends on
// moose-params, not the other way around). Re-exported here so
// `moose_core::Float` / `moose_core::sample::Sample` are valid paths
// for callers that don't want to depend on moose-params directly.
pub use moose_params::sample;
pub use moose_params::sample::{Float, Sample};
pub use util::{db_to_linear, linear_to_db, meter_display, midi_note_to_freq};

// `cast`, `shell_sidecar`, `slugify`, and `version` are hosted in `moose-utils`
// (a dependency-free crate) so build-time consumers like `cargo-moose`
// can use them without inheriting `moose-core`'s `moose-params` and
// runtime concurrency chain. Re-exported here under `moose_core::cast::*`
// etc. for callers that already depend on moose-core.
pub use moose_utils::{cast, compare, shell_sidecar, slugify, version};

/// Writes one line to stderr and ignores failure.
///
/// `eprintln!` panics when stderr is closed or its pipe is gone, which is normal in a host without
/// a console. Code that only reports a problem must not become the crash.
#[macro_export]
macro_rules! log_line {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}
