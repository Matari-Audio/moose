//! C callback implementations backing [`crate::ffi::MooseAaxCallbacks`].
//!
//! Process execution, state streaming, parameter text formatting/parsing, and
//! single-sidechain bus routing delegate to [`moose_core::c_abi_driver`] so
//! AAX shares the exact same core driver behavior as AU.

use std::ffi::c_void;
use std::num::NonZero;
use std::os::raw::c_char;
use std::slice;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use moose_core::TransportSlot;
use moose_core::bus::{BusKind, BusLayout};
use moose_core::c_abi_driver::{
    CAbiAudioBlock, EditorGestures, build_single_sidechain_bus_routing, format_param_to_c_buf,
    load_foreign_state_from_host_slice, load_render_mode, load_state_from_host_slice_with_context,
    parse_param_from_c_str, run_c_abi_audio_block, save_state_to_host_buf, zero_raw_outputs,
};
use moose_core::cast::sample_pos_i64;
use moose_core::config::{AudioConfig, ProcessMode};
use moose_core::delay::ReportedDelay;
use moose_core::editor::{Editor, RawWindowHandle, ResizeConstraint::FitAspect, fit_logical_size};
use moose_core::events::{
    Event, EventBody, ExactEvent, ExactEventBody, LosslessEventRef, OutputEventStatus,
    PullCommitMode, RawMidi1, TransportInfo, TransportValidity,
};
use moose_core::export::PluginExport;
use moose_core::host_queue::{HostQueue, HostSignal};
use moose_core::info::{HostFormat, HostIdentity};
use moose_core::main_thread::HostNotifier;
use moose_core::midi::{decode_short_message, event_to_midi1};
use moose_core::plugin::{PreparationConfig, PreparationFrameBound};
use moose_core::rt::RtSection;
use moose_core::state::{self, PluginFormat, StateLoadQueue};
use moose_core::tasks::InstanceContext;
use moose_core::thread::MainThreadCell;
use moose_core::wrapper::{
    PanicLatch, PluginCell, apply_or_queue_state_with_context, apply_queued_state, copy_c_str,
    enter_plugin, run_audio_block_latched_for_mode, run_extern_callback_latched,
    run_extern_callback_with,
};
use moose_params::{
    CatalogChange, CatalogSignal, ParamFlags, ParamRange, ParameterPresentation, Params,
    PersistChangeSignal,
};

use crate::ffi::{
    MOOSE_AAX_EVENT_EMITTED, MOOSE_AAX_EVENT_END, MOOSE_AAX_EVENT_INVALID,
    MOOSE_AAX_EVENT_QUEUE_FULL, MOOSE_AAX_EVENT_UNSUPPORTED, MOOSE_AAX_NATIVE_EVENT_CAP,
    MOOSE_AAX_NATIVE_EVENT_MIDI1, MOOSE_AAX_NATIVE_EVENT_SYSEX, MOOSE_AAX_PARAM_FLAG_AUTOMATABLE,
    MOOSE_AAX_PARAM_FLAG_BYPASS, MOOSE_AAX_PARAM_FLAG_HIDDEN, MOOSE_AAX_PARAM_FLAG_READ_ONLY,
    MOOSE_AAX_RANGE_CUSTOM, MOOSE_AAX_RANGE_DISCRETE, MOOSE_AAX_RANGE_LINEAR, MOOSE_AAX_RANGE_LOG,
    MOOSE_AAX_TRANSPORT_GRANULAR_MASK, MOOSE_AAX_TRANSPORT_VALID_BAR_START,
    MOOSE_AAX_TRANSPORT_VALID_BEATS, MOOSE_AAX_TRANSPORT_VALID_LOOP,
    MOOSE_AAX_TRANSPORT_VALID_METER, MOOSE_AAX_TRANSPORT_VALID_PLAYING,
    MOOSE_AAX_TRANSPORT_VALID_SAMPLES, MOOSE_AAX_TRANSPORT_VALID_TEMPO, MOOSE_AAX_VIEW_HWND,
    MOOSE_AAX_VIEW_NSVIEW, MooseAaxHostSink, MooseAaxNativeEvent, MooseAaxParamInfo,
    MooseAaxTransportSnapshot,
};
use crate::host_sink::{AaxHostSink, editor_context, run_host_drain};
use crate::instance::{AaxAudio, AaxGui, AaxInstance};

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn primary_bus_layout<P: PluginExport>() -> BusLayout {
    P::bus_layouts()
        .into_iter()
        .next()
        .unwrap_or_else(BusLayout::stereo)
}

#[must_use]
pub(crate) fn aax_range_type(range: &ParamRange) -> u8 {
    match range {
        ParamRange::Linear { .. } | ParamRange::Stepped { .. } => MOOSE_AAX_RANGE_LINEAR,
        ParamRange::Logarithmic { .. } => MOOSE_AAX_RANGE_LOG,
        ParamRange::Discrete { .. } | ParamRange::Enum { .. } => MOOSE_AAX_RANGE_DISCRETE,
        _ => MOOSE_AAX_RANGE_CUSTOM,
    }
}

fn fill_param_info(
    info: &moose_params::ParamInfo,
    presentation: Option<&ParameterPresentation>,
    out: &mut MooseAaxParamInfo,
) {
    *out = MooseAaxParamInfo::default();
    out.id = info.id;
    let name = presentation.map_or(info.name, |p| p.name.as_str());
    // SAFETY: Each destination is a fixed, non-empty array in `out`, and its own length is passed
    // as the capacity.
    unsafe {
        let _ = copy_c_str(out.name.as_mut_ptr(), out.name.len(), name);
        let _ = copy_c_str(out.unit.as_mut_ptr(), out.unit.len(), info.unit.as_str());
    }
    out.min_value = info.range.min();
    out.max_value = info.range.max();
    out.default_value = info.default_plain;
    out.step_count = info.range.step_count().map_or(0, NonZero::get);
    out.range_type = aax_range_type(&info.range);
    let mut flags = 0u32;
    if info.flags.contains(ParamFlags::AUTOMATABLE) {
        flags |= MOOSE_AAX_PARAM_FLAG_AUTOMATABLE;
    }
    if info.flags.contains(ParamFlags::READONLY) {
        flags |= MOOSE_AAX_PARAM_FLAG_READ_ONLY;
    }
    let hidden = presentation.map_or_else(
        || info.flags.contains(ParamFlags::HIDDEN),
        |p| p.hidden || !p.available,
    );
    if hidden {
        flags |= MOOSE_AAX_PARAM_FLAG_HIDDEN;
    }
    if info.flags.contains(ParamFlags::IS_BYPASS) {
        flags |= MOOSE_AAX_PARAM_FLAG_BYPASS;
    }
    out.flags = flags;
}

fn build_transport(snap: &MooseAaxTransportSnapshot, sample_rate: f64) -> Option<TransportInfo> {
    if snap.valid == 0 {
        return None;
    }
    let flags = snap.valid;
    let granular = flags & MOOSE_AAX_TRANSPORT_GRANULAR_MASK != 0;
    let has_sr = sample_rate.is_finite() && sample_rate > 0.0;
    let mut info = TransportInfo::default();

    if granular {
        if flags & MOOSE_AAX_TRANSPORT_VALID_PLAYING != 0 {
            info.playing = snap.playing != 0;
            info.validity |= TransportValidity::PLAYING_STATE;
        }
        if flags & MOOSE_AAX_TRANSPORT_VALID_TEMPO != 0
            && snap.tempo.is_finite()
            && snap.tempo > 0.0
        {
            info.tempo = snap.tempo;
            info.validity |= TransportValidity::TEMPO;
        }
        if flags & MOOSE_AAX_TRANSPORT_VALID_METER != 0
            && snap.time_sig_num > 0
            && snap.time_sig_den > 0
        {
            info.time_sig_num = u8::try_from(snap.time_sig_num).unwrap_or(u8::MAX);
            info.time_sig_den = u8::try_from(snap.time_sig_den).unwrap_or(u8::MAX);
            info.validity |= TransportValidity::TIME_SIGNATURE;
        }
        if flags & MOOSE_AAX_TRANSPORT_VALID_SAMPLES != 0 && snap.position_samples.is_finite() {
            info.position_samples = sample_pos_i64(snap.position_samples);
            info.validity |= TransportValidity::POSITION_SAMPLES;
            if has_sr {
                info.position_seconds = snap.position_samples / sample_rate;
                info.validity |= TransportValidity::POSITION_SECONDS;
            }
        }
        if flags & MOOSE_AAX_TRANSPORT_VALID_BEATS != 0 && snap.position_beats.is_finite() {
            info.position_beats = snap.position_beats;
            info.validity |= TransportValidity::BEAT_POSITION;
        }
        if flags & MOOSE_AAX_TRANSPORT_VALID_BAR_START != 0 && snap.bar_start_beats.is_finite() {
            info.bar_start_beats = snap.bar_start_beats;
            info.validity |= TransportValidity::BAR_START;
        }
        if flags & MOOSE_AAX_TRANSPORT_VALID_LOOP != 0 {
            info.loop_active = snap.loop_active != 0;
            info.validity |= TransportValidity::LOOP_ACTIVE;
            if snap.loop_start_beats.is_finite()
                && snap.loop_end_beats.is_finite()
                && (snap.loop_active != 0 || snap.loop_end_beats > snap.loop_start_beats)
            {
                info.loop_start_beats = snap.loop_start_beats;
                info.loop_end_beats = snap.loop_end_beats;
                info.validity |= TransportValidity::LOOP_RANGE;
            }
        }
    } else {
        // Legacy shim/caller passing `valid == 1` without per-callback flags:
        // mark only populated/non-zero fields valid so zeroed missing fields
        // are not falsely reported as host-supplied.
        info.playing = snap.playing != 0;
        if snap.playing != 0 {
            info.validity |= TransportValidity::PLAYING_STATE;
        }
        if snap.tempo.is_finite() && snap.tempo > 0.0 {
            info.tempo = snap.tempo;
            info.validity |= TransportValidity::TEMPO;
        }
        if snap.time_sig_num > 0 && snap.time_sig_den > 0 {
            info.time_sig_num = u8::try_from(snap.time_sig_num).unwrap_or(u8::MAX);
            info.time_sig_den = u8::try_from(snap.time_sig_den).unwrap_or(u8::MAX);
            info.validity |= TransportValidity::TIME_SIGNATURE;
        }
        if snap.position_samples.is_finite() && snap.position_samples != 0.0 {
            info.position_samples = sample_pos_i64(snap.position_samples);
            info.validity |= TransportValidity::POSITION_SAMPLES;
            if has_sr {
                info.position_seconds = snap.position_samples / sample_rate;
                info.validity |= TransportValidity::POSITION_SECONDS;
            }
        }
        if snap.position_beats.is_finite() && snap.position_beats != 0.0 {
            info.position_beats = snap.position_beats;
            info.validity |= TransportValidity::BEAT_POSITION;
        }
        if snap.bar_start_beats.is_finite() && snap.bar_start_beats != 0.0 {
            info.bar_start_beats = snap.bar_start_beats;
            info.validity |= TransportValidity::BAR_START;
        }
        if snap.loop_active != 0 {
            info.loop_active = true;
            info.validity |= TransportValidity::LOOP_ACTIVE;
            if snap.loop_start_beats.is_finite() && snap.loop_end_beats.is_finite() {
                info.loop_start_beats = snap.loop_start_beats;
                info.loop_end_beats = snap.loop_end_beats;
                info.validity |= TransportValidity::LOOP_RANGE;
            }
        }
    }
    Some(info)
}

/// Run an unlatched AAX instance callback, returning `fallback` on null `ctx` or panic.
///
/// # Safety
/// `ctx` is null or a live `AaxInstance<P>` returned by `cb_create_with_sink`.
unsafe fn unlatched<P: PluginExport, R>(
    ctx: *mut c_void,
    action: &str,
    fallback: R,
    body: impl FnOnce(&AaxInstance<P>) -> R,
) -> R {
    if ctx.is_null() {
        return fallback;
    }
    // SAFETY: Non-null, so by the caller's contract it is the shim's live instance; only a shared
    // reference is formed.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    run_extern_callback_with::<P, R>("aax", action, fallback, || body(inst))
}

/// Run a non-audio AAX instance callback behind the instance's [`PanicLatch`].
///
/// Short-circuits with `fallback` once the latch is tripped, and if `body`
/// panics it latches the failure naming `action`, reports it once on the
/// calling host/UI thread, and returns `fallback`.
fn run_latched_callback<P: PluginExport, R>(
    inst: &AaxInstance<P>,
    action: &str,
    fallback: R,
    body: impl FnOnce() -> R,
) -> R {
    if inst.panic_latch.is_failed() {
        return fallback;
    }
    if let Some(value) = run_extern_callback_latched::<P, R>(&inst.panic_latch, "aax", action, body)
    {
        value
    } else {
        inst.panic_latch.report();
        fallback
    }
}

/// Run an RT-safe AAX instance callback behind the instance's [`PanicLatch`].
///
/// Performs no allocations or stderr reporting; any newly latched panic is
/// flushed on the next host UI-thread `drain_host_queue`.
///
/// # Safety
/// `ctx` is null or a live `AaxInstance<P>` returned by `cb_create_with_sink`.
unsafe fn latched_audio<P: PluginExport, R>(
    ctx: *mut c_void,
    action: &str,
    fallback: R,
    body: impl FnOnce(&AaxInstance<P>) -> R,
) -> R {
    if ctx.is_null() {
        return fallback;
    }
    // SAFETY: Non-null, so by the caller's contract it is the shim's live instance; only a shared
    // reference is formed.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    if inst.panic_latch.is_failed() {
        return fallback;
    }
    run_extern_callback_latched::<P, R>(&inst.panic_latch, "aax", action, || body(inst))
        .unwrap_or(fallback)
}

// ---------------------------------------------------------------------------
// Lifecycle callbacks
// ---------------------------------------------------------------------------

pub(crate) unsafe extern "C" fn cb_create_with_sink<P: PluginExport>(
    raw_sink: *const MooseAaxHostSink,
) -> *mut c_void {
    run_extern_callback_with::<P, *mut c_void>(
        "aax",
        "create_with_sink",
        std::ptr::null_mut(),
        || {
            // SAFETY: The shim passes null or a `MooseAaxHostSink` whose `size` prefix is readable,
            // which is `AaxHostSink::from_raw`'s contract.
            let host_sink = unsafe { AaxHostSink::from_raw(raw_sink) };
            // GAP-1: Aax has no host-name query; name the host process.
            let host_identity = HostIdentity::from_process(HostFormat::Aax);
            let mut plugin = P::create_for(InstanceContext::new(host_identity.clone()));
            plugin.init();
            let info = P::info();

            let host_queue = Arc::new(HostQueue::new(|| {}));

            let params_arc = plugin.params_arc();
            let meter_store = plugin.meter_store();
            let snapshot = plugin.snapshot_slot();
            // One audio heartbeat serves the state queue and the snapshot slot.
            let pending_state = StateLoadQueue::for_host(&snapshot, &host_queue);
            let task_spawner = plugin.task_spawner();
            let editor_builder = plugin.editor_builder();

            let persist_signal = params_arc.wants_persist_notifications().then(|| {
                let queue = Arc::clone(&host_queue);
                let signal = Arc::new(PersistChangeSignal::new(move || {
                    // The parameter timer can publish dirty state headlessly.
                    // The GUI retains ownership of any automation mirror gesture.
                    queue.signal(HostSignal::PERSIST | HostSignal::MARK_DIRTY);
                }));
                params_arc.set_persist_change_signal(Arc::downgrade(&signal));
                signal
            });

            let catalog_signal = {
                let queue = Arc::clone(&host_queue);
                let signal = Arc::new(CatalogSignal::new(move || {
                    queue.signal(HostSignal::PRESENTATION);
                }));
                params_arc.set_catalog_signal(Arc::downgrade(&signal));
                let _ = params_arc.take_catalog_changes();
                Some(signal)
            };

            let mut hooks = plugin.main_thread();
            hooks.connect(HostNotifier::from_queue(Arc::clone(&host_queue)));
            let main_thread = MainThreadCell::new(hooks);

            let initial_catalog = params_arc.param_catalog();
            let layout = primary_bus_layout::<P>();
            let input_bus_count = layout.inputs.len();
            let output_bus_count = layout.outputs.len();
            let sidechain_channels = layout
                .inputs
                .iter()
                .skip(1)
                .find(|bus| bus.kind == BusKind::Sidechain)
                .map_or(0, |bus| bus.channels.channel_count());

            let initial_latency = plugin.latency();
            let initial_tail = plugin.tail();
            let delay = ReportedDelay::new(initial_latency, initial_tail);
            host_queue.signal(HostSignal::LATENCY);

            let audio = AaxAudio::new(Arc::clone(&initial_catalog), info.emits_midi, layout);
            let diagnostics = moose_core::diagnostics::SessionGuard::begin(
                moose_core::diagnostics::SessionInfo::from_plugin_info(&info, &host_identity),
            );
            moose_core::diagnostics::auto_dispatch_pending_reports(&diagnostics.plugin_id());

            let inst = Box::new(AaxInstance::<P> {
                host_identity,
                persist_signal,
                catalog_signal,
                timer: PluginCell::new(()),
                close_pending: std::sync::atomic::AtomicBool::new(false),
                host_queue,
                _main_thread: main_thread,
                plugin: PluginCell::new(plugin),
                params_arc,
                exposed: Mutex::new(initial_catalog),
                render_catalog: moose_params::RenderCatalog::new(),
                meter_store,
                snapshot,
                task_spawner,
                editor_builder,
                delay,
                render_mode: AtomicU8::new(ProcessMode::Realtime.as_u8()),
                processing: std::sync::atomic::AtomicBool::new(false),
                ui_thread: AtomicU64::new(crate::instance::current_thread_token()),
                editor_gestures: EditorGestures::default(),
                automation: info.automation,
                input_bus_count,
                output_bus_count,
                sidechain_channels,
                plugin_id_hash: state::shared_plugin_state_hash(&info),
                audio: PluginCell::new(audio),
                gui: PluginCell::new(AaxGui::default()),
                scale: {
                    let s = moose_core::editor::EditorViewportCoordinator::default();
                    s.record_ui_thread();
                    s
                },
                view_platform: AtomicU8::new(0),
                pending_resize: moose_core::editor::PendingSize::default(),
                transport_slot: TransportSlot::new(),
                pending_state,
                panic_latch: {
                    let latch = PanicLatch::new();
                    latch.bind_session(&diagnostics.handle());
                    latch
                },
                diagnostics,
                host_sink,
            });
            Box::into_raw(inst).cast()
        },
    )
}

pub(crate) unsafe extern "C" fn cb_destroy<P: PluginExport>(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    run_extern_callback_with::<P, ()>("aax", "destroy", (), || {
        // SAFETY: `ctx` is non-null and the shim calls `destroy` once with the pointer
        // `create_with_sink` returned. `close()` waits for every `with_open` scope, so no other
        // thread can still reach the instance when the box is freed, and `inst` is not used after
        // that.
        let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
        inst.processing.store(false, Ordering::Release);
        inst.diagnostics.disarm_audio_process();
        if let Some(signal) = &inst.persist_signal {
            signal.close();
        }
        if let Some(signal) = &inst.catalog_signal {
            signal.close();
        }
        inst.host_queue.close();
        // Close the editor in its own unwind firewall so a panicking editor cannot skip
        // freeing `AaxInstance` and running `AaxHostSink::drop` (`release_user_data`).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(mut gui) = inst.gui.try_enter() {
                gui.open = false;
                if let Some(mut editor) = gui.editor.take() {
                    editor.close();
                }
            }
        }));
        // SAFETY: `ctx` came from `Box::into_raw` in `create_with_sink` and is freed exactly once,
        // after the queue closed.
        drop(unsafe { Box::from_raw(ctx.cast::<AaxInstance<P>>()) });
    });
}

pub(crate) unsafe extern "C" fn cb_reset<P: PluginExport>(
    ctx: *mut c_void,
    sample_rate: f64,
    max_frames: u32,
) {
    // SAFETY: Same context and ownership contract as the checked entry point.
    unsafe { reset_checked::<P>(ctx, sample_rate, max_frames) };
}

/// # Safety
/// The context must be null or a live instance of P, with processing suspended.
pub unsafe fn reset_checked<P: PluginExport>(
    ctx: *mut c_void,
    sample_rate: f64,
    max_frames: u32,
) -> i32 {
    if ctx.is_null() {
        return 0;
    }
    // SAFETY: `ctx` is non-null and is the shim's live instance; mutable state goes through
    // `plugin`/`audio` cells.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    let prepared_ok =
        run_extern_callback_latched::<P, bool>(&inst.panic_latch, "aax", "reset", || {
            let mode = load_render_mode(&inst.render_mode);
            let sr = if sample_rate.is_finite() && sample_rate > 0.0 {
                sample_rate
            } else {
                44_100.0
            };
            let mf = max_frames.max(1);
            let mut plugin = enter_plugin(&inst.plugin);
            let mut audio = enter_plugin(&inst.audio);
            // Mark unprepared before any fallible/author call so a panic or error cannot
            // leave the previous prepared state active.
            inst.processing.store(false, Ordering::Release);
            inst.diagnostics.disarm_audio_process();
            let scr = &mut *audio;
            scr.output_drain.clear_block(&mut scr.output_events);
            audio.prepared = false;
            audio.sample_rate = sr;
            audio.max_frames = mf;
            audio.catalog = inst.catalog_snapshot();
            let layout = audio.bus_layout.clone();
            let max_in = layout.total_input_channels().max(16) as usize;
            let max_out = layout.total_output_channels().max(8) as usize;
            audio.scratch.ensure_capacity(max_in, max_out, mf as usize);

            let prep = PreparationConfig::new(
                AudioConfig::new(sr, mf as usize).with_process_mode(mode),
                PreparationFrameBound::NegotiatedHost,
            )
            .with_host(inst.host_identity.clone());
            if plugin.prepare(&prep).is_err() {
                return false;
            }
            inst.pending_state.set_block_interval(sr, mf as usize);
            inst.snapshot.set_block_interval(sr, mf as usize);
            plugin.reset(&prep.audio);

            let lat = plugin.latency();
            let tail = plugin.tail();
            inst.delay.publish(lat, tail);
            inst.host_queue.signal(HostSignal::LATENCY);
            audio.prepared = true;
            true
        });
    match prepared_ok {
        Some(true) => {
            inst.panic_latch.clear();
        }
        Some(false) => {}
        None => inst.panic_latch.report(),
    }
    i32::from(prepared_ok == Some(true))
}

pub(crate) unsafe extern "C" fn cb_set_render_mode<P: PluginExport>(ctx: *mut c_void, mode: u32) {
    // SAFETY: `latched_audio` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        latched_audio::<P, ()>(ctx, "set_render_mode", (), |inst| {
            let clamped = match mode {
                1 => ProcessMode::Buffered.as_u8(),
                2 => ProcessMode::Offline.as_u8(),
                _ => ProcessMode::Realtime.as_u8(),
            };
            inst.render_mode.store(clamped, Ordering::Release);
        });
    }
}

// ---------------------------------------------------------------------------
// Strict audio + MIDI process callback
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) unsafe extern "C" fn cb_process_native<P: PluginExport>(
    ctx: *mut c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    input_bus_active: u32,
    output_bus_active: u32,
    num_frames: u32,
    events: *const MooseAaxNativeEvent,
    num_events: u32,
    input_status: u32,
    transport: *const MooseAaxTransportSnapshot,
) -> u32 {
    if ctx.is_null() {
        return MOOSE_AAX_EVENT_INVALID;
    }
    let nf = num_frames as usize;
    let max_channels = u32::from(u16::MAX);
    if (num_input_channels > 0 && inputs.is_null())
        || (num_output_channels > 0 && outputs.is_null())
        || num_input_channels > max_channels
        || num_output_channels > max_channels
    {
        if nf > 0
            && num_output_channels > 0
            && num_output_channels <= max_channels
            && !outputs.is_null()
        {
            // SAFETY: `outputs` is non-null and `num_output_channels` is bounded above; each
            // channel pointer is null or points to `nf` writable samples.
            unsafe { zero_raw_outputs(outputs, num_output_channels, nf) };
        }
        return MOOSE_AAX_EVENT_INVALID;
    }
    // SAFETY: `ctx` is non-null and is the shim's live instance; per-block state goes through
    // `try_enter` cells.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    if inst.panic_latch.is_failed() {
        if nf > 0 {
            // SAFETY: `outputs` is non-null when `num_output_channels > 0` (checked above); each
            // channel pointer is null or `nf` samples long, and `zero_raw_outputs` skips nulls.
            unsafe { zero_raw_outputs(outputs, num_output_channels, nf) };
        }
        return MOOSE_AAX_EVENT_INVALID;
    }
    if nf == 0 {
        return MOOSE_AAX_EVENT_END;
    }

    let process_mode = load_render_mode(&inst.render_mode);
    let result =
        run_audio_block_latched_for_mode::<P, u32>(&inst.panic_latch, "aax", process_mode, || {
            let Some((mut plugin, mut audio)) = inst
                .plugin
                .try_enter()
                .and_then(|plugin| Some((plugin, inst.audio.try_enter()?)))
            else {
                // SAFETY: The shim passes `num_output_channels` channel pointers, each null or `nf`
                // samples long.
                unsafe { zero_raw_outputs(outputs, num_output_channels, nf) };
                return MOOSE_AAX_EVENT_INVALID;
            };

            // Run queued state loads before entering `RtSection`: `load_state`
            // may allocate, matching CLAP, VST3, and AU.
            inst.pending_state.record_audio_block();
            apply_queued_state(&mut *plugin, &inst.pending_state);

            let _rt = (!process_mode.is_offline()).then(RtSection::enter);
            // Wait-free, alloc-free: adopt the newest published catalog.
            inst.render_catalog.adopt_if_updated(&mut audio.catalog);

            let scr = &mut *audio;
            scr.output_drain.clear_block(&mut scr.output_events);
            if !scr.prepared || num_frames > scr.max_frames {
                // SAFETY: The shim passes `num_output_channels` channel pointers, each null or `nf`
                // samples long.
                unsafe { zero_raw_outputs(outputs, num_output_channels, nf) };
                scr.staging_status = MOOSE_AAX_EVENT_INVALID;
                return MOOSE_AAX_EVENT_INVALID;
            }
            // Arm `AudioProcessEnter` strictly when real audio processing starts (wait-free,
            // zero allocations/locks) so AAX scans / idle `ResetFieldData` never leave stale
            // `audio_process_enter` sentinels.
            if !inst.processing.load(Ordering::Relaxed)
                && !inst.processing.swap(true, Ordering::AcqRel)
            {
                inst.diagnostics.request_arm_audio_process();
            }
            let _block_timing = inst.panic_latch.begin_audio_block_timing_for_mode(
                nf,
                scr.sample_rate,
                process_mode,
            );

            scr.event_list.clear();
            scr.event_list.clear_overflow();

            let mut stage_status = input_status;
            if stage_status == MOOSE_AAX_EVENT_END && num_events > 0 {
                if events.is_null() || num_events > MOOSE_AAX_NATIVE_EVENT_CAP {
                    stage_status = if events.is_null() {
                        MOOSE_AAX_EVENT_INVALID
                    } else {
                        MOOSE_AAX_EVENT_QUEUE_FULL
                    };
                } else {
                    // SAFETY: `events` is non-null and `num_events` is within
                    // `MOOSE_AAX_NATIVE_EVENT_CAP` (both checked above); the shim owns the array for
                    // this call.
                    let ev_slice = unsafe { slice::from_raw_parts(events, num_events as usize) };
                    for ev in ev_slice {
                        if ev.sample_offset >= num_frames {
                            stage_status = MOOSE_AAX_EVENT_INVALID;
                            break;
                        }
                        match ev.kind {
                            MOOSE_AAX_NATIVE_EVENT_MIDI1 => {
                                let len = ev.data_len as usize;
                                if len == 0 || len > 3 {
                                    stage_status = MOOSE_AAX_EVENT_INVALID;
                                    break;
                                }
                                let bytes = &ev.midi[..len];
                                let d1 = if len > 1 { bytes[1] } else { 0 };
                                let d2 = if len > 2 { bytes[2] } else { 0 };
                                let Some(body) = decode_short_message(bytes[0], d1, d2) else {
                                    stage_status = MOOSE_AAX_EVENT_INVALID;
                                    break;
                                };
                                #[allow(clippy::cast_possible_truncation)]
                                let Some(raw) = RawMidi1::new([bytes[0], d1, d2], len as u8) else {
                                    stage_status = MOOSE_AAX_EVENT_INVALID;
                                    break;
                                };
                                let exact = ExactEvent::new(
                                    ev.sample_offset,
                                    ExactEventBody::Midi1 {
                                        port: 0,
                                        message: raw,
                                    },
                                );
                                if audio
                                    .event_list
                                    .try_push_with_exact(
                                        Event {
                                            sample_offset: ev.sample_offset,
                                            port: 0,
                                            body,
                                        },
                                        exact,
                                    )
                                    .is_err()
                                {
                                    stage_status = MOOSE_AAX_EVENT_QUEUE_FULL;
                                    break;
                                }
                            }
                            MOOSE_AAX_NATIVE_EVENT_SYSEX => {
                                let len = ev.data_len as usize;
                                let payload = if len == 0 {
                                    &[][..]
                                } else if len > crate::ffi::MOOSE_AAX_SYSEX_POOL_CAP as usize {
                                    stage_status = MOOSE_AAX_EVENT_QUEUE_FULL;
                                    break;
                                } else if ev.sysex.is_null() {
                                    stage_status = MOOSE_AAX_EVENT_INVALID;
                                    break;
                                } else {
                                    // SAFETY: `ev.sysex` is non-null and `len` is bounded by
                                    // `MOOSE_AAX_SYSEX_POOL_CAP` (both checked above); the shim owns
                                    // the `data_len` bytes for this call.
                                    unsafe { slice::from_raw_parts(ev.sysex, len) }
                                };
                                let exact = ExactEvent::new(
                                    ev.sample_offset,
                                    ExactEventBody::SysEx { port: 0 },
                                );
                                if audio
                                    .event_list
                                    .try_push_sysex_with_exact_on_port(
                                        ev.sample_offset,
                                        0,
                                        payload,
                                        exact,
                                    )
                                    .is_err()
                                {
                                    stage_status = MOOSE_AAX_EVENT_QUEUE_FULL;
                                    break;
                                }
                            }
                            _ => {
                                stage_status = MOOSE_AAX_EVENT_INVALID;
                                break;
                            }
                        }
                    }
                }
            }
            if stage_status == MOOSE_AAX_EVENT_END {
                audio.event_list.ensure_sorted_by_offset();
            } else {
                audio.event_list.clear();
            }

            let transport_info = if transport.is_null() {
                TransportInfo::default()
            } else {
                // SAFETY: `transport` is non-null and points to the shim's snapshot for this call.
                build_transport(unsafe { &*transport }, audio.sample_rate).unwrap_or_default()
            };
            inst.transport_slot.write(&transport_info);

            let bus_routing = build_single_sidechain_bus_routing(
                inst.input_bus_count,
                inst.output_bus_count,
                num_input_channels,
                num_output_channels,
                inst.sidechain_channels,
                Some((input_bus_active, output_bus_active)),
            );

            let AaxAudio {
                scratch,
                event_list,
                sub_event_scratch,
                output_events,
                sample_rate,
                catalog,
                ..
            } = &mut *audio;

            let mut block = CAbiAudioBlock {
                plugin: &mut *plugin,
                params: inst.params_arc.as_ref(),
                scratch,
                inputs,
                outputs,
                num_input_channels,
                num_output_channels,
                num_frames,
                event_list,
                sub_event_scratch,
                output_events,
                transport: transport_info,
                sample_rate: *sample_rate,
                process_mode,
                catalog: catalog.as_ref(),
                automation: inst.automation,
                bus_routing,
            };
            // SAFETY: `block` carries the shim's channel pointer arrays and counts unchanged, and
            // `num_frames` was checked against the prepared `max_frames`, which is
            // `run_c_abi_audio_block`'s contract.
            unsafe { run_c_abi_audio_block(&mut block) };
            inst.delay.observe_and_signal_no_wake(
                plugin.latency(),
                plugin.tail(),
                &inst.host_queue,
            );

            if audio.output_events.overflow().is_some() {
                audio.staging_status = MOOSE_AAX_EVENT_QUEUE_FULL;
            } else {
                audio.staging_status = stage_status;
            }
            stage_status
        });

    if inst.panic_latch.is_failed() {
        if let Some(mut audio) = inst.audio.try_enter() {
            let AaxAudio {
                output_events,
                output_drain,
                ..
            } = &mut *audio;
            output_drain.abort(output_events);
        }
        // SAFETY: The shim passes `num_output_channels` channel pointers, each null or `nf` samples
        // long.
        unsafe { zero_raw_outputs(outputs, num_output_channels, nf) };
        return MOOSE_AAX_EVENT_INVALID;
    }
    result.unwrap_or(MOOSE_AAX_EVENT_INVALID)
}

// ---------------------------------------------------------------------------
// Transactional output MIDI / SysEx drain
// ---------------------------------------------------------------------------

fn aax_code_from_output_status(status: OutputEventStatus) -> u32 {
    match status {
        OutputEventStatus::Success => MOOSE_AAX_EVENT_END,
        OutputEventStatus::BufferFull(_) | OutputEventStatus::HostQueueFull => {
            MOOSE_AAX_EVENT_QUEUE_FULL
        }
        OutputEventStatus::Unsupported => MOOSE_AAX_EVENT_UNSUPPORTED,
        OutputEventStatus::Invalid => MOOSE_AAX_EVENT_INVALID,
    }
}

fn output_status_from_aax_code(status: u32) -> OutputEventStatus {
    match status {
        MOOSE_AAX_EVENT_END | MOOSE_AAX_EVENT_EMITTED => OutputEventStatus::Success,
        MOOSE_AAX_EVENT_QUEUE_FULL => OutputEventStatus::HostQueueFull,
        MOOSE_AAX_EVENT_UNSUPPORTED => OutputEventStatus::Unsupported,
        _ => OutputEventStatus::Invalid,
    }
}

pub(crate) unsafe extern "C" fn cb_begin_output_events<P: PluginExport>(
    ctx: *mut c_void,
    num_frames: u32,
) {
    // SAFETY: `latched_audio` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        latched_audio::<P, ()>(ctx, "begin_output_events", (), |inst| {
            let Some(mut audio) = inst.audio.try_enter() else {
                return;
            };
            let AaxAudio {
                output_events,
                output_drain,
                staging_status,
                emits_midi,
                ..
            } = &mut *audio;
            if *staging_status != MOOSE_AAX_EVENT_END {
                output_drain
                    .begin_failed(output_events, output_status_from_aax_code(*staging_status));
                return;
            }
            if !output_events.is_empty() && !*emits_midi {
                output_drain.begin_failed(output_events, OutputEventStatus::Unsupported);
                return;
            }
            let mut event_count = 0u32;
            let mut sysex_bytes = 0usize;
            let _ = output_drain.begin(output_events, |item| {
                let sample_offset = match item {
                    LosslessEventRef::Typed(ev) => ev.sample_offset,
                    LosslessEventRef::Exact(exact) => exact.sample_offset(),
                };
                if sample_offset >= num_frames {
                    return OutputEventStatus::Invalid;
                }
                event_count = event_count.saturating_add(1);
                if event_count > MOOSE_AAX_NATIVE_EVENT_CAP {
                    return OutputEventStatus::HostQueueFull;
                }
                match item {
                    LosslessEventRef::Typed(ev) => match &ev.body {
                        EventBody::SysEx { .. } => {
                            let payload = output_events.sysex_bytes(&ev.body);
                            sysex_bytes = sysex_bytes.saturating_add(payload.len());
                            if sysex_bytes > crate::ffi::MOOSE_AAX_SYSEX_POOL_CAP as usize {
                                return OutputEventStatus::HostQueueFull;
                            }
                            OutputEventStatus::Success
                        }
                        _ => {
                            if event_to_midi1(&ev.body).is_some() {
                                OutputEventStatus::Success
                            } else {
                                OutputEventStatus::Unsupported
                            }
                        }
                    },
                    LosslessEventRef::Exact(exact) => {
                        if !exact.metadata().is_none() {
                            return OutputEventStatus::Unsupported;
                        }
                        match exact.body() {
                            ExactEventBody::Midi1 { port: 0, message } => {
                                if message.is_empty() || message.len() > 3 {
                                    OutputEventStatus::Invalid
                                } else {
                                    OutputEventStatus::Success
                                }
                            }
                            ExactEventBody::SysEx { port: 0 } => {
                                let Some(payload) = exact.sysex_bytes_checked() else {
                                    return OutputEventStatus::Invalid;
                                };
                                sysex_bytes = sysex_bytes.saturating_add(payload.len());
                                if sysex_bytes > crate::ffi::MOOSE_AAX_SYSEX_POOL_CAP as usize {
                                    return OutputEventStatus::HostQueueFull;
                                }
                                OutputEventStatus::Success
                            }
                            _ => OutputEventStatus::Unsupported,
                        }
                    }
                }
            });
        });
    }
}

fn native_midi1_event(sample_offset: u32, bytes: &[u8]) -> MooseAaxNativeEvent {
    let mut ev = MooseAaxNativeEvent {
        sample_offset,
        kind: MOOSE_AAX_NATIVE_EVENT_MIDI1,
        data_len: u32::try_from(bytes.len()).unwrap_or(0),
        ..MooseAaxNativeEvent::default()
    };
    ev.midi[..bytes.len()].copy_from_slice(bytes);
    ev
}

fn native_sysex_event(sample_offset: u32, payload: &[u8]) -> MooseAaxNativeEvent {
    #[allow(clippy::cast_possible_truncation)]
    let data_len = payload.len() as u32;
    MooseAaxNativeEvent {
        sample_offset,
        kind: MOOSE_AAX_NATIVE_EVENT_SYSEX,
        data_len,
        sysex: if payload.is_empty() {
            std::ptr::null()
        } else {
            payload.as_ptr()
        },
        ..MooseAaxNativeEvent::default()
    }
}

pub(crate) unsafe extern "C" fn cb_next_output_event<P: PluginExport>(
    ctx: *mut c_void,
    out_event: *mut MooseAaxNativeEvent,
) -> u32 {
    if out_event.is_null() {
        return MOOSE_AAX_EVENT_INVALID;
    }
    let body = |inst: &AaxInstance<P>| {
        let Some(mut audio) = inst.audio.try_enter() else {
            return MOOSE_AAX_EVENT_INVALID;
        };
        let AaxAudio {
            output_events,
            output_drain,
            ..
        } = &mut *audio;
        let item =
            match output_drain.next_event(output_events, PullCommitMode::OnNextPull, |_| true) {
                Ok(Some(item)) => item,
                Ok(None) => return MOOSE_AAX_EVENT_END,
                Err(status) => return aax_code_from_output_status(status),
            };
        let ev = match item {
            LosslessEventRef::Typed(typed) => {
                if let EventBody::SysEx { .. } = &typed.body {
                    native_sysex_event(typed.sample_offset, output_events.sysex_bytes(&typed.body))
                } else {
                    let Some((len, bytes)) = event_to_midi1(&typed.body) else {
                        output_drain.refuse_current(output_events);
                        return MOOSE_AAX_EVENT_UNSUPPORTED;
                    };
                    native_midi1_event(typed.sample_offset, &bytes[..len])
                }
            }
            LosslessEventRef::Exact(exact) => match exact.body() {
                ExactEventBody::Midi1 { message, .. } => {
                    native_midi1_event(exact.sample_offset(), &message.storage()[..message.len()])
                }
                ExactEventBody::SysEx { .. } => native_sysex_event(
                    exact.sample_offset(),
                    exact.sysex_bytes_checked().unwrap_or(&[]),
                ),
                _ => {
                    output_drain.refuse_current(output_events);
                    return MOOSE_AAX_EVENT_UNSUPPORTED;
                }
            },
        };
        // SAFETY: `out_event` is non-null (checked on entry) and is the shim's event slot. Using
        // `write` avoids reading an uninitialized slot. Any `sysex` pointer borrows
        // `output_events`, which stays untouched until `finish_output_events`.
        unsafe { out_event.write(ev) };
        MOOSE_AAX_EVENT_EMITTED
    };
    // SAFETY: `latched_audio` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { latched_audio::<P, u32>(ctx, "next_output_event", MOOSE_AAX_EVENT_INVALID, body) }
}

pub(crate) unsafe extern "C" fn cb_finish_output_events<P: PluginExport>(
    ctx: *mut c_void,
    status: u32,
) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is non-null and is the shim's live instance; state goes through `try_enter`.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    // Always run cleanup even when latched so transaction buffers are released.
    let _ = run_extern_callback_latched::<P, ()>(
        &inst.panic_latch,
        "aax",
        "finish_output_events",
        || {
            let Some(mut audio) = inst.audio.try_enter() else {
                return;
            };
            let AaxAudio {
                output_events,
                output_drain,
                staging_status,
                ..
            } = &mut *audio;
            output_drain.finish(output_events, output_status_from_aax_code(status));
            *staging_status = MOOSE_AAX_EVENT_END;
        },
    );
}

// ---------------------------------------------------------------------------
// Live parameter catalog & value/text/taper callbacks
// ---------------------------------------------------------------------------

pub(crate) unsafe extern "C" fn cb_param_count<P: PluginExport>(ctx: *mut c_void) -> u32 {
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        unlatched::<P, u32>(ctx, "param_count", 0, |inst| {
            u32::try_from(inst.catalog_snapshot().len()).unwrap_or(u32::MAX)
        })
    }
}

pub(crate) unsafe extern "C" fn cb_param_ids<P: PluginExport>(
    ctx: *mut c_void,
    out_ids: *mut u32,
    cap: u32,
) -> u32 {
    let body = |inst: &AaxInstance<P>| {
        let catalog = inst.catalog_snapshot();
        let total = u32::try_from(catalog.len()).unwrap_or(u32::MAX);
        if out_ids.is_null() || cap == 0 {
            return total;
        }
        let n = (cap as usize).min(catalog.len());
        // SAFETY: `out_ids` is non-null with `cap > 0`, the shim guarantees `cap` writable slots,
        // and `n <= cap`.
        let out = unsafe { slice::from_raw_parts_mut(out_ids, n) };
        for (dst, info) in out.iter_mut().zip(catalog.iter()) {
            *dst = info.id;
        }
        total
    };
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { unlatched::<P, u32>(ctx, "param_ids", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_info_by_id<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
    out_info: *mut MooseAaxParamInfo,
) -> i32 {
    if out_info.is_null() {
        return 0;
    }
    let body = |inst: &AaxInstance<P>| {
        let catalog = inst.catalog_snapshot();
        let Some(info) = catalog.by_id(param_id) else {
            return 0;
        };
        let presentation = inst.params_arc.parameter_presentation(param_id);
        let mut local = MooseAaxParamInfo::default();
        fill_param_info(info, presentation.as_ref(), &mut local);
        // SAFETY: `out_info` is non-null (checked on entry) and is the shim's `MooseAaxParamInfo`
        // slot. `write` never reads or drops whatever the host left there.
        unsafe { out_info.write(local) };
        1
    };
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { unlatched::<P, i32>(ctx, "param_info_by_id", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_get<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
) -> f64 {
    // SAFETY: `unlatched` null-checks `ctx`; parameter reads are atomic.
    unsafe {
        unlatched::<P, f64>(ctx, "param_get", 0.0, |inst| {
            inst.params_arc.get_plain(param_id).unwrap_or(0.0)
        })
    }
}

pub(crate) unsafe extern "C" fn cb_param_set<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
    value: f64,
) {
    if !value.is_finite() {
        return;
    }
    // SAFETY: `latched_audio` null-checks `ctx`; parameter writes are atomic.
    unsafe {
        latched_audio::<P, ()>(ctx, "param_set", (), |inst| {
            inst.params_arc.set_plain(param_id, value);
            if inst.params_arc.parameter_affects_presentation(param_id) {
                inst.host_queue.signal_no_wake(HostSignal::PRESENTATION);
            }
        });
    }
}

pub(crate) unsafe extern "C" fn cb_param_format<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
    value: f64,
    out: *mut c_char,
    out_len: u32,
) -> u32 {
    if out.is_null() || out_len == 0 {
        return 0;
    }
    let body = |inst: &AaxInstance<P>| {
        // SAFETY: `out` is non-null with `out_len > 0` (checked on entry) and holds `out_len`
        // writable bytes for this call.
        unsafe { format_param_to_c_buf(inst.params_arc.as_ref(), param_id, value, out, out_len) }
    };
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { unlatched::<P, u32>(ctx, "param_format", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_parse<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
    text: *const c_char,
    out_plain: *mut f64,
) -> i32 {
    if text.is_null() || out_plain.is_null() {
        return 0;
    }
    let body = |inst: &AaxInstance<P>| {
        // SAFETY: `text` and `out_plain` are non-null (checked on entry); `text` is NUL-terminated
        // and `out_plain` is the shim's writable out slot.
        unsafe { parse_param_from_c_str(inst.params_arc.as_ref(), param_id, text, out_plain) }
    };
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { unlatched::<P, i32>(ctx, "param_parse", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_normalize<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
    plain: f64,
) -> f64 {
    if !plain.is_finite() {
        return 0.0;
    }
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        unlatched::<P, f64>(ctx, "param_normalize", 0.0, |inst| {
            inst.catalog_snapshot()
                .by_id(param_id)
                .map_or(0.0, |info| info.range.normalize(plain))
                .clamp(0.0, 1.0)
        })
    }
}

pub(crate) unsafe extern "C" fn cb_param_denormalize<P: PluginExport>(
    ctx: *mut c_void,
    param_id: u32,
    normalized: f64,
) -> f64 {
    if !normalized.is_finite() {
        return 0.0;
    }
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        unlatched::<P, f64>(ctx, "param_denormalize", 0.0, |inst| {
            inst.catalog_snapshot().by_id(param_id).map_or(0.0, |info| {
                info.range.denormalize(normalized.clamp(0.0, 1.0))
            })
        })
    }
}

// ---------------------------------------------------------------------------
// State chunk callbacks (shared c_abi_driver + atomic rollback)
// ---------------------------------------------------------------------------

pub(crate) unsafe extern "C" fn cb_state_save<P: PluginExport>(
    ctx: *mut c_void,
    out_data: *mut *mut u8,
) -> u32 {
    if out_data.is_null() {
        return 0;
    }
    // Always initialize the caller's out pointer up front so a null `ctx`
    // or panic never leaves a dangling pointer behind.
    // SAFETY: `out_data` is non-null (checked above) and writable.
    unsafe { out_data.write(std::ptr::null_mut()) };
    // Never short-circuit state save on `panic_latch`: a `process()` panic must
    // never lose the user's project state.
    let body = |inst: &AaxInstance<P>| {
        // SAFETY: `malloc`/`free` are the C allocator pair the shim releases via `state_free`.
        let Some((ptr, len)) = (unsafe {
            save_state_to_host_buf(
                &inst.plugin,
                &inst.params_arc,
                &inst.snapshot,
                &inst.pending_state,
                inst.plugin_id_hash,
                true,
                malloc,
                free,
            )
        }) else {
            return 0;
        };
        // SAFETY: `out_data` is non-null (checked on entry) and writable; buffer ownership moves
        // to the shim, which frees it with `state_free`.
        unsafe { out_data.write(ptr) };
        len
    };
    // SAFETY: `unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { unlatched::<P, u32>(ctx, "state_save", 0, body) }
}

/// # Safety
/// `ctx` is null or a live `AaxInstance<P>`; when `data` is non-null it points
/// to `len` readable bytes for the duration of this call.
unsafe fn load_state_chunk<P: PluginExport>(
    ctx: *mut c_void,
    action: &str,
    foreign_chunk_id: Option<u32>,
    data: *const u8,
    len: u32,
) -> i32 {
    if ctx.is_null()
        || data.is_null()
        || len == 0
        || isize::try_from(len).is_err()
        || (len as usize) > P::max_host_state_bytes()
    {
        return 0;
    }
    // SAFETY: `ctx` is non-null and is the shim's live instance; only a shared reference is
    // formed.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    run_latched_callback::<P, i32>(inst, action, 0, || {
        // SAFETY: `data` is non-null, `len > 0`, and `len` is bounded by `isize::MAX` and
        // `P::max_host_state_bytes()` (checked on entry); `data` points to `len` bytes for this
        // call.
        let blob = unsafe { slice::from_raw_parts(data, len as usize) };
        let Some((deserialized, backup, context)) = (match foreign_chunk_id {
            None => load_state_from_host_slice_with_context::<P>(
                blob,
                inst.plugin_id_hash,
                PluginFormat::Aax,
                None,
                inst.params_arc.as_ref(),
            ),
            Some(chunk_id) => {
                let fourcc = chunk_id.to_be_bytes();
                let key = std::str::from_utf8(&fourcc).ok();
                load_foreign_state_from_host_slice::<P>(
                    PluginFormat::Aax,
                    key,
                    blob,
                    inst.params_arc.as_ref(),
                )
                .map(|(deserialized, backup)| (deserialized, backup, state::StateContext::Unknown))
            }
        }) else {
            return 0;
        };
        if apply_or_queue_state_with_context(
            &inst.plugin,
            inst.params_arc.as_ref(),
            &inst.snapshot,
            &inst.pending_state,
            deserialized,
            &backup,
            true,
            context,
        )
        .is_err()
        {
            return 0;
        }
        let changes = inst.sync_catalog();
        if changes
            .flags
            .intersects(CatalogChange::INFO | CatalogChange::STRUCTURE)
        {
            inst.host_queue.signal(HostSignal::PRESENTATION);
        }
        inst.host_queue.signal(HostSignal::PARAM_RESCAN);
        1
    })
}

pub(crate) unsafe extern "C" fn cb_state_load<P: PluginExport>(
    ctx: *mut c_void,
    data: *const u8,
    len: u32,
) -> i32 {
    // SAFETY: `ctx`, `data`, and `len` satisfy `load_state_chunk`'s contract.
    unsafe { load_state_chunk::<P>(ctx, "state_load", None, data, len) }
}

pub(crate) unsafe extern "C" fn cb_state_load_foreign<P: PluginExport>(
    ctx: *mut c_void,
    chunk_id: u32,
    data: *const u8,
    len: u32,
) -> i32 {
    // SAFETY: `ctx`, `data`, and `len` satisfy `load_state_chunk`'s contract.
    unsafe { load_state_chunk::<P>(ctx, "state_load_foreign", Some(chunk_id), data, len) }
}

pub(crate) unsafe extern "C" fn cb_state_free(data: *mut u8, _len: u32) {
    if !data.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `data` is non-null and is a buffer `state_save` allocated with `malloc`,
            // returned here once.
            unsafe { free(data.cast()) };
        }));
    }
}

// ---------------------------------------------------------------------------
// Delay & HostQueue drain
// ---------------------------------------------------------------------------

pub(crate) unsafe extern "C" fn cb_latency_samples<P: PluginExport>(ctx: *mut c_void) -> u32 {
    // SAFETY: `unlatched` null-checks `ctx`; only an atomic is read.
    unsafe { unlatched::<P, u32>(ctx, "latency_samples", 0, |inst| inst.delay.latency()) }
}

pub(crate) unsafe extern "C" fn cb_tail_samples<P: PluginExport>(ctx: *mut c_void) -> u32 {
    // SAFETY: `unlatched` null-checks `ctx`; only an atomic is read.
    unsafe { unlatched::<P, u32>(ctx, "tail_samples", 0, |inst| inst.delay.tail()) }
}

/// # Safety
/// The host must supply a live instance at timer entry. Once registered,
/// destruction waits for all Rust work and synchronous callbacks to complete.
unsafe fn with_timer<P: PluginExport>(ctx: *mut c_void, body: impl FnOnce(&AaxInstance<P>)) {
    // SAFETY: The bridge owns the context at timer entry.
    let Some(inst) = (unsafe { ctx.cast::<AaxInstance<P>>().as_ref() }) else {
        return;
    };
    let queue = Arc::clone(&inst.host_queue);
    let _ = queue.with_open(|| {
        // SAFETY: Registration prevents destruction until this scope exits.
        body(unsafe { &*ctx.cast::<AaxInstance<P>>() });
    });
}

/// Drain non-editor signals even when there is no GUI. The worker callback
/// runs inside the queue lifetime barrier, including any parameter reads.
///
/// # Safety
/// The context, callback and user data must remain valid for the timer call.
pub unsafe fn drain_parameters<P: PluginExport>(
    ctx: *mut c_void,
    user_data: *mut c_void,
    update: Option<crate::ffi::MooseAaxParameterUpdate>,
) {
    use crate::ffi::{
        MOOSE_AAX_UPDATE_DIRTY, MOOSE_AAX_UPDATE_LATENCY, MOOSE_AAX_UPDATE_PRESENTATION,
        MOOSE_AAX_UPDATE_VALUES,
    };
    let Some(update) = update else { return };
    let drain = |inst: &AaxInstance<P>| {
        run_latched_callback(inst, "parameter_timer", (), || {
            let Some(_timer) = inst.timer.try_enter() else {
                return;
            };
            inst.render_catalog.reclaim_retired();
            let rollback = inst.pending_state.rollback_failed(&*inst.params_arc);
            let signals = inst.host_queue.take(
                HostSignal::LATENCY
                    | HostSignal::TAIL
                    | HostSignal::MARK_DIRTY
                    | HostSignal::PARAM_RESCAN
                    | HostSignal::PRESENTATION,
            );
            let mut flags = 0;
            if signals.contains(HostSignal::MARK_DIRTY) {
                flags |= MOOSE_AAX_UPDATE_DIRTY;
            }
            if signals.contains(HostSignal::LATENCY) {
                let _ = inst.delay.commit_latency();
                flags |= MOOSE_AAX_UPDATE_LATENCY;
            }
            if signals.contains(HostSignal::TAIL) {
                let _ = inst.delay.commit_tail();
            }
            let changes = if signals.intersects(HostSignal::PARAM_RESCAN | HostSignal::PRESENTATION)
            {
                inst.sync_catalog().flags
            } else {
                CatalogChange::empty()
            };
            if rollback
                || signals.contains(HostSignal::PARAM_RESCAN)
                || changes.contains(CatalogChange::VALUES)
            {
                flags |= MOOSE_AAX_UPDATE_VALUES;
            }
            if signals.contains(HostSignal::PRESENTATION)
                || changes.intersects(CatalogChange::INFO | CatalogChange::STRUCTURE)
            {
                flags |= MOOSE_AAX_UPDATE_PRESENTATION;
            }
            // SAFETY: Synchronous worker-only callback supplied by the static bridge.
            unsafe { update(user_data, flags, inst.delay.latency()) };
        });
    };
    // SAFETY: The bridge owns this context at timer entry.
    unsafe { with_timer(ctx, drain) };
}

fn run_gui_callback<P: PluginExport, R: Copy>(
    inst: &AaxInstance<P>,
    action: &str,
    fallback: R,
    body: impl FnOnce() -> R,
) -> R {
    let result = run_latched_callback(inst, action, fallback, body);
    if inst.close_pending.swap(false, Ordering::AcqRel) {
        close_editor(inst);
        return fallback;
    }
    result
}

/// # Safety
/// `ctx` is null or a live `AaxInstance<P>` returned by `cb_create_with_sink`.
unsafe fn gui_callback<P: PluginExport, R: Copy>(
    ctx: *mut c_void,
    action: &str,
    fallback: R,
    body: impl FnOnce(&AaxInstance<P>) -> R,
) -> R {
    if ctx.is_null() {
        return fallback;
    }
    // SAFETY: Non-null, so by the caller's contract it is the shim's live instance; only a shared
    // reference is formed.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    run_gui_callback(inst, action, fallback, || body(inst))
}

pub(crate) unsafe extern "C" fn cb_drain_host_queue<P: PluginExport>(ctx: *mut c_void) {
    let drain = |inst: &AaxInstance<P>| {
        if inst.panic_latch.is_failed() {
            inst.panic_latch.report();
            return;
        }
        run_gui_callback(inst, "drain_host_queue", (), || {
            // SAFETY: Called by the GUI timer inside the lifetime barrier.
            unsafe { run_host_drain(inst, ctx) };
        });
    };
    // SAFETY: The bridge owns this context at timer entry.
    unsafe { with_timer(ctx, drain) };
}

// ---------------------------------------------------------------------------
// Editor callbacks
// ---------------------------------------------------------------------------

pub(crate) fn apply_stashed_phys_resize<P: PluginExport>(
    inst: &AaxInstance<P>,
    editor: &mut dyn Editor,
) {
    if let Some(size) = inst.scale.take_pending_resize() {
        inst.scale
            .commit_resize(editor, size, inst.view_rect_scale(), FitAspect);
    }
}

fn ensure_editor<P: PluginExport>(inst: &AaxInstance<P>, gui: &mut AaxGui) -> bool {
    if gui.editor.is_some() {
        return true;
    }
    gui.editor = (inst.editor_builder)(Arc::clone(&inst.params_arc));
    if let Some(editor) = gui.editor.as_mut() {
        inst.scale.set_can_resize(editor.can_resize());
        inst.scale.replay_host_scale(editor.as_mut());
        let _ = inst
            .scale
            .cache_editor_size(editor.as_ref(), inst.view_rect_scale());
        true
    } else {
        false
    }
}

pub(crate) unsafe extern "C" fn cb_editor_has<P: PluginExport>(ctx: *mut c_void) -> i32 {
    // SAFETY: `gui_callback` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_callback::<P, i32>(ctx, "editor_has", 0, |inst| {
            let Some(mut gui) = inst.gui.try_enter() else {
                return 0;
            };
            i32::from(ensure_editor(inst, &mut gui))
        })
    }
}

fn editor_view_size<P: PluginExport>(inst: &AaxInstance<P>) -> Option<(u32, u32)> {
    let Some(mut gui) = inst.gui.try_enter() else {
        // Re-entered while `gui` is held: prefer any host-stashed physical
        // resize or in-flight `SetViewSize` physical target, then a
        // plugin-queued logical `pending_resize`, then the last cached
        // physical size.
        return inst
            .scale
            .peek_pending_resize()
            .or_else(|| inst.scale.in_flight_request_phys())
            .or_else(|| {
                let (lw, lh) = inst.pending_resize.peek()?;
                Some(inst.logical_to_view(lw, lh))
            })
            .or_else(|| inst.scale.last_phys_size());
    };
    if !ensure_editor(inst, &mut gui) {
        return None;
    }
    let editor = gui.editor.as_mut()?;
    inst.scale.sync_host_scale(editor.as_mut());
    if !inst.is_macos_view() {
        inst.scale.note_window(editor.as_ref());
    }
    inst.scale.set_can_resize(editor.can_resize());
    // Drain any host-initiated physical resize stashed during a
    // re-entrant `cb_editor_set_size`.
    apply_stashed_phys_resize(inst, editor.as_mut());
    // Peek (never swap/consume!) plugin-initiated `pending_resize` so a
    // `GetViewSize` query before `TimerWakeup` never drops the pending
    // `AAX_IViewContainer::SetViewSize` call in `apply_pending_resize`.
    if let Some((rw, rh)) = inst.pending_resize.peek() {
        let (lw, lh) = FitAspect.target(editor.as_ref(), (rw, rh));
        return Some(inst.logical_to_view(lw, lh));
    }
    // If a synchronous `GetViewSize` runs inside `SetViewSize` while `gui`
    // was released for the host call, report the in-flight physical target.
    if let Some(in_flight) = inst.scale.in_flight_request_phys() {
        return Some(in_flight);
    }
    Some(
        inst.scale
            .cache_editor_size(editor.as_ref(), inst.view_rect_scale()),
    )
}

pub(crate) unsafe extern "C" fn cb_editor_get_size<P: PluginExport>(
    ctx: *mut c_void,
    width: *mut u32,
    height: *mut u32,
) -> i32 {
    if width.is_null() || height.is_null() {
        return 0;
    }
    // SAFETY: gui_callback checks ctx. The shim provides two writable out slots.
    // Write before the callback handles any reentrant close, as on the legacy path.
    unsafe {
        gui_callback::<P, i32>(ctx, "editor_get_size", 0, |inst| {
            let Some((pw, ph)) = editor_view_size(inst) else {
                return 0;
            };
            width.write(pw);
            height.write(ph);
            1
        })
    }
}

pub(crate) unsafe extern "C" fn cb_editor_can_resize<P: PluginExport>(ctx: *mut c_void) -> i32 {
    // SAFETY: `gui_callback` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_callback::<P, i32>(ctx, "editor_can_resize", 0, |inst| {
            let Some(mut gui) = inst.gui.try_enter() else {
                return i32::from(inst.scale.can_resize());
            };
            if !ensure_editor(inst, &mut gui) {
                return 0;
            }
            let can = gui.editor.as_ref().is_some_and(|e| e.can_resize());
            inst.scale.set_can_resize(can);
            i32::from(can)
        })
    }
}

/// Host-initiated AAX editor resize (in host view-rect units: Win32 physical
/// pixels, macOS logical points). Clamps and fits against the editor's
/// min/max/aspect constraints when resizable, or accepts only the fixed size
/// when non-resizable. Re-entrant calls stash in `inst.scale` instead of
/// re-entering the `gui` cell.
pub(crate) unsafe extern "C" fn cb_editor_set_size<P: PluginExport>(
    ctx: *mut c_void,
    width: u32,
    height: u32,
) -> i32 {
    if width == 0 || height == 0 {
        return 0;
    }
    // SAFETY: `gui_callback` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_callback::<P, i32>(ctx, "editor_set_size", 0, |inst| {
            let proposal = inst.scale.acknowledge_resize();
            let Some(mut gui) = inst.gui.try_enter() else {
                return i32::from(inst.scale.defer_host_resize((width, height), proposal));
            };
            if !ensure_editor(inst, &mut gui) {
                return 0;
            }
            let Some(editor) = gui.editor.as_mut() else {
                return 0;
            };
            inst.scale.sync_host_scale(editor.as_mut());
            if !inst.is_macos_view() {
                inst.scale.note_window(editor.as_ref());
            }
            if !editor.can_resize() && proposal != Some((width, height)) {
                return i32::from(
                    inst.scale
                        .cache_editor_size(editor.as_ref(), inst.view_rect_scale())
                        == (width, height),
                );
            }
            inst.pending_resize.clear();
            let accepted = inst.scale.commit_resize(
                editor.as_mut(),
                (width, height),
                inst.view_rect_scale(),
                FitAspect,
            );
            i32::from(accepted)
        })
    }
}

/// Largest logical dimension whose physical extent at `scale` fits within `phys`.
fn floor_phys_to_logical(phys: u32, scale: f64) -> u32 {
    if phys == 0 {
        return 0;
    }
    if !scale.is_finite() || scale <= 0.0 || (scale - 1.0).abs() < f64::EPSILON {
        return phys;
    }
    let scale = scale.clamp(
        moose_core::editor::MIN_EDITOR_SCALE,
        moose_core::editor::MAX_EDITOR_SCALE,
    );
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let floored = (f64::from(phys) / scale).floor() as u32;
    floored.max(1)
}

/// Apply a host DPI scale change on non-macOS views without committing
/// unaccepted physical dimensions before `SetViewSize` succeeds.
///
/// Returns `true` when the scale change is settled and accepted by the host
/// container (or no container resize was needed), and `false` when `SetViewSize`
/// was rejected or the GUI cell was re-entrantly busy.
pub(crate) fn apply_host_scale_change<P: PluginExport>(inst: &AaxInstance<P>, scale: f64) -> bool {
    if inst.is_macos_view() {
        return false;
    }
    let scale = scale.clamp(
        moose_core::editor::MIN_EDITOR_SCALE,
        moose_core::editor::MAX_EDITOR_SCALE,
    );
    let prev_host_scale = inst.scale.host();
    let prev_applied_scale = inst.scale.applied_host_scale();
    let Some(mut gui) = inst.gui.try_enter() else {
        inst.scale.set_host(scale);
        return false;
    };
    let gui_open = gui.open;
    let Some(editor) = gui.editor.as_mut() else {
        inst.scale.set_host(scale);
        return true;
    };
    let open = gui_open && editor.is_open();
    let (lw, lh) = editor.size();
    let prev_phys = inst
        .scale
        .last_phys_size()
        .unwrap_or_else(|| inst.logical_to_view(lw, lh));
    let (target_width, target_height) = moose_core::editor::logical_to_phys(lw, lh, scale);

    if !open {
        inst.scale.set_host(scale);
        inst.scale.apply_scale(editor.as_mut(), scale);
        inst.scale.store_last_phys_size(target_width, target_height);
        return true;
    }

    if prev_host_scale == Some(scale) && prev_applied_scale == Some(scale) {
        return true;
    }

    if target_width == 0 || target_height == 0 || (target_width, target_height) == prev_phys {
        inst.scale.set_host(scale);
        inst.scale.apply_scale(editor.as_mut(), scale);
        inst.scale.store_last_phys_size(prev_phys.0, prev_phys.1);
        return true;
    }

    // Publish the candidate host scale so any synchronous `cb_editor_set_size`
    // invoked inside `SetViewSize` converts the host's accepted physical extent
    // at the new DPI, while preserving `last_phys_size` (`prev_phys`) until the
    // host acknowledges the resize.
    inst.scale.set_host(scale);
    let seq_before = inst.scale.set_size_seq();
    drop(gui);

    let host_ok = {
        let _in_flight = inst
            .scale
            .begin_in_flight_request(target_width, target_height);
        // SAFETY: UI thread on live instance; `gui` is released above.
        unsafe { inst.host_sink.request_resize(target_width, target_height) }
    };

    // If the host synchronously replied via `cb_editor_set_size` (including
    // clamping to a smaller container extent), that callback already applied
    // `scale`, reconciled logical geometry, and stored the accepted extent.
    if inst.scale.set_size_seq() != seq_before {
        return true;
    }

    if host_ok {
        if let Some(mut gui) = inst.gui.try_enter()
            && let Some(editor) = gui.editor.as_mut()
        {
            inst.scale.apply_scale(editor.as_mut(), scale);
        }
        inst.scale.store_last_phys_size(target_width, target_height);
        return true;
    }

    // AAX negotiates before publishing DPI. Keep the old scale when
    // the fitted logical minimum would exceed the granted container.
    if let Some(mut gui) = inst.gui.try_enter()
        && let Some(editor) = gui.editor.as_deref_mut()
        && editor.can_resize()
    {
        let available = (
            floor_phys_to_logical(prev_phys.0, scale),
            floor_phys_to_logical(prev_phys.1, scale),
        );
        let fitted = fit_logical_size(available.0, available.1, editor);
        if fitted.0 <= available.0 && fitted.1 <= available.1 {
            inst.scale.apply_scale(editor, scale);
            if fitted == available {
                editor.set_view_size(fitted, prev_phys);
            } else {
                editor.set_size(fitted.0, fitted.1);
            }
            return false;
        }
    }
    if let Some(prev) = prev_applied_scale {
        inst.scale.set_host(prev);
    } else {
        inst.scale.clear_host();
    }
    inst.scale.store_last_phys_size(prev_phys.0, prev_phys.1);
    false
}

/// Drain any deferred host DPI scale change stashed while `inst.gui` was busy.
pub(crate) fn apply_pending_host_scale<P: PluginExport>(inst: &AaxInstance<P>) {
    if !inst.is_macos_view()
        && let Some(scale) = inst.scale.host()
        && inst.scale.applied_host_scale() != Some(scale)
    {
        let _ = apply_host_scale_change(inst, scale);
    }
}

/// Host content scale notification (e.g. `AAX_eNotificationEvent_ViewScalingUpdated`).
/// Refused on macOS `NSView` where `AppKit` manages Retina backing in logical points.
pub(crate) unsafe extern "C" fn cb_editor_set_scale<P: PluginExport>(
    ctx: *mut c_void,
    scale: f64,
) -> i32 {
    if !scale.is_finite() || scale <= 0.0 {
        return 0;
    }
    // SAFETY: `gui_callback` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_callback::<P, i32>(ctx, "editor_set_scale", 0, |inst| {
            i32::from(apply_host_scale_change(inst, scale))
        })
    }
}

pub(crate) unsafe extern "C" fn cb_editor_open<P: PluginExport>(
    ctx: *mut c_void,
    parent_view: *mut c_void,
    platform: i32,
) -> i32 {
    if parent_view.is_null() {
        return 0;
    }
    let body = |inst: &AaxInstance<P>| {
        inst.record_ui_thread();
        let handle = match platform {
            MOOSE_AAX_VIEW_NSVIEW => RawWindowHandle::AppKit(parent_view),
            MOOSE_AAX_VIEW_HWND => RawWindowHandle::Win32(parent_view),
            _ => return 0,
        };
        inst.set_view_platform(platform);
        if platform == MOOSE_AAX_VIEW_NSVIEW {
            inst.scale.clear_host();
            inst.scale.clear_applied_host_scale();
            inst.scale.set_window(0.0);
        }
        let Some(mut gui) = inst.gui.try_enter() else {
            return 0;
        };
        if !ensure_editor(inst, &mut gui) {
            return 0;
        }
        let AaxGui {
            editor: editor_slot,
            open: gui_open,
        } = &mut *gui;
        let Some(editor) = editor_slot.as_mut() else {
            return 0;
        };
        if !inst.is_macos_view()
            && let Some(scale) = inst.scale.host()
        {
            inst.scale.apply_scale(editor.as_mut(), scale);
        }
        // SAFETY: `ctx` is the live instance; the editor context only dereferences it later inside
        // `with_open`.
        let context = unsafe { editor_context::<P>(ctx) };
        let diag = inst.diagnostics.handle();
        inst.diagnostics
            .milestone(moose_core::diagnostics::Milestone::EditorOpenEnter, "aax");
        moose_core::diagnostics::with_active_session(&diag, || {
            editor.open(handle, context);
        });
        let opened = editor.is_open();
        *gui_open = opened;
        if !opened {
            return 0;
        }
        inst.scale.set_can_resize(editor.can_resize());
        if !inst.is_macos_view() {
            inst.scale.sync_host_scale(editor.as_mut());
            inst.scale.note_window(editor.as_ref());
        }
        apply_stashed_phys_resize(inst, editor.as_mut());
        let (pw, ph) = inst
            .scale
            .replay_grant(editor.as_mut(), inst.view_rect_scale(), FitAspect);
        let win_dpi_needs_resize =
            platform == MOOSE_AAX_VIEW_HWND && (inst.view_rect_scale() - 1.0).abs() > f64::EPSILON;
        drop(gui);
        if inst.close_pending.load(Ordering::Acquire) {
            return 0;
        }
        if inst.pending_resize.peek().is_some() {
            crate::host_sink::apply_pending_resize(inst);
        } else if win_dpi_needs_resize && pw > 0 && ph > 0 {
            // SAFETY: UI thread on live instance; `gui` is dropped above.
            let _ = unsafe { inst.host_sink.request_resize(pw, ph) };
        }
        // SetViewSize may have synchronously removed the view.
        i32::from(
            inst.gui
                .enter_unless_reentrant()
                .is_some_and(|gui| gui.open),
        )
    };
    // SAFETY: `gui_callback` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe { gui_callback::<P, i32>(ctx, "editor_open", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_editor_close<P: PluginExport>(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is non-null and is the shim's live instance; the editor slot goes through
    // `enter_unless_reentrant`.
    let inst = unsafe { &*ctx.cast::<AaxInstance<P>>() };
    close_editor(inst);
}

fn close_editor<P: PluginExport>(inst: &AaxInstance<P>) {
    // Teardown always runs even when latched so native windows are never leaked; a panic during
    // close still latches and reports once.
    if run_extern_callback_latched::<P, ()>(&inst.panic_latch, "aax", "editor_close", || {
        let Some(mut gui) = inst.gui.enter_unless_reentrant() else {
            inst.close_pending.store(true, Ordering::Release);
            return;
        };
        inst.close_pending.store(false, Ordering::Release);
        gui.open = false;
        inst.scale.detach();
        if let Some(mut editor) = gui.editor.take() {
            let diag = inst.diagnostics.handle();
            moose_core::diagnostics::with_active_session(&diag, || {
                editor.close();
            });
            inst.diagnostics.record_editor_close_ok();
        }
    })
    .is_none()
    {
        inst.panic_latch.report();
    }
}

pub(crate) unsafe extern "C" fn cb_editor_idle<P: PluginExport>(ctx: *mut c_void) {
    // SAFETY: `gui_callback` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_callback::<P, ()>(ctx, "editor_idle", (), |inst| {
            if let Some(mut gui) = inst.gui.try_enter()
                && gui.open
                && let Some(editor) = gui.editor.as_mut()
            {
                editor.idle();
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Real-time allocation smoke test (for cross_format_contract / rt-paranoid)
// ---------------------------------------------------------------------------

/// Run one prepared AAX `process_native` block inside an `rt-paranoid` window
/// and verify zero allocations on the audio thread.
///
/// # Panics
///
/// Panics if instance creation or `process_native` fails.
pub fn rt_paranoid_smoke<P: PluginExport>() {
    let cbs = crate::callbacks::<P>();
    // SAFETY: A null sink is accepted, and `create_with_sink` has no other precondition.
    let ctx = unsafe { (cbs.create_with_sink)(std::ptr::null()) };
    assert!(!ctx.is_null(), "aax create_with_sink returned null");
    // SAFETY: `ctx` is the non-null instance created above.
    unsafe { (cbs.reset)(ctx, 48_000.0, 128) };

    let layout = primary_bus_layout::<P>();
    let n_in = layout.total_input_channels().max(2) as usize;
    let n_out = layout.total_output_channels().max(2) as usize;
    let in_bufs: Vec<Vec<f32>> = (0..n_in).map(|_| vec![0.25f32; 64]).collect();
    let mut out_bufs: Vec<Vec<f32>> = (0..n_out).map(|_| vec![0.0f32; 64]).collect();
    let in_ptrs: Vec<*const f32> = in_bufs.iter().map(Vec::as_ptr).collect();
    let mut out_ptrs: Vec<*mut f32> = out_bufs.iter_mut().map(Vec::as_mut_ptr).collect();
    let snap = MooseAaxTransportSnapshot {
        valid: 1,
        playing: 1,
        tempo: 120.0,
        time_sig_num: 4,
        time_sig_den: 4,
        ..MooseAaxTransportSnapshot::default()
    };

    for _ in 0..2 {
        // SAFETY: Live `ctx`; both pointer arrays hold one entry per declared channel, each a
        // 64-sample buffer that outlives the call, within the 128-frame reset. Events are null with
        // a zero count, and `snap` outlives the call.
        let status = unsafe {
            (cbs.process_native)(
                ctx,
                in_ptrs.as_ptr(),
                out_ptrs.as_mut_ptr(),
                u32::try_from(n_in).unwrap_or(2),
                u32::try_from(n_out).unwrap_or(2),
                1,
                1,
                64,
                std::ptr::null(),
                0,
                MOOSE_AAX_EVENT_END,
                &raw const snap,
            )
        };
        assert_eq!(status, MOOSE_AAX_EVENT_END);
        // SAFETY: Live `ctx` on the thread that ran `process_native`; `ev` is a local out slot.
        unsafe {
            (cbs.begin_output_events)(ctx, 64);
            let mut ev = MooseAaxNativeEvent::default();
            while (cbs.next_output_event)(ctx, &raw mut ev) == MOOSE_AAX_EVENT_EMITTED {}
            (cbs.finish_output_events)(ctx, MOOSE_AAX_EVENT_EMITTED);
        }
    }

    // SAFETY: `ctx` was created above and is destroyed exactly once.
    unsafe { (cbs.destroy)(ctx) };
}

#[cfg(test)]
mod transport_tests {
    use super::build_transport;
    use crate::ffi::{
        MOOSE_AAX_TRANSPORT_VALID_ANY, MOOSE_AAX_TRANSPORT_VALID_BAR_START,
        MOOSE_AAX_TRANSPORT_VALID_BEATS, MOOSE_AAX_TRANSPORT_VALID_LOOP,
        MOOSE_AAX_TRANSPORT_VALID_METER, MOOSE_AAX_TRANSPORT_VALID_PLAYING,
        MOOSE_AAX_TRANSPORT_VALID_SAMPLES, MOOSE_AAX_TRANSPORT_VALID_TEMPO,
        MooseAaxTransportSnapshot,
    };
    use moose_core::events::TransportValidity;

    #[test]
    fn aax_transport_preserves_independent_callback_validity() {
        // 1. No callbacks responded -> None.
        assert_eq!(
            build_transport(&MooseAaxTransportSnapshot::default(), 48_000.0),
            None
        );

        // 2. Only `GetCurrentTempo` succeeded: zeroed sample/beat/bar/playing
        //    fields MUST stay invalid instead of being promoted because 0 is finite.
        let tempo_only = MooseAaxTransportSnapshot {
            valid: MOOSE_AAX_TRANSPORT_VALID_ANY | MOOSE_AAX_TRANSPORT_VALID_TEMPO,
            tempo: 128.0,
            ..MooseAaxTransportSnapshot::default()
        };
        let info = build_transport(&tempo_only, 48_000.0).expect("tempo-only snapshot");
        assert_eq!(info.validity, TransportValidity::TEMPO);
        assert_eq!(info.valid_playing(), None);
        assert_eq!(info.valid_loop_active(), None);
        assert_eq!(info.valid_tempo(), Some(128.0));
        assert_eq!(info.valid_time_signature(), None);
        assert_eq!(info.valid_position_samples(), None);
        assert_eq!(info.valid_position_seconds(), None);
        assert_eq!(info.valid_position_beats(), None);
        assert_eq!(info.valid_bar_start_beats(), None);
        assert_eq!(info.valid_loop_range(), None);
        assert_eq!(info.valid_recording(), None);

        // 2b. Asymmetric: `IsTransportPlaying` succeeded while `GetCurrentLoopPosition`
        //     failed -> `PLAYING_STATE` is valid, `LOOP_ACTIVE` stays unset.
        let playing_without_loop = MooseAaxTransportSnapshot {
            valid: MOOSE_AAX_TRANSPORT_VALID_ANY | MOOSE_AAX_TRANSPORT_VALID_PLAYING,
            playing: 1,
            loop_active: 0,
            ..MooseAaxTransportSnapshot::default()
        };
        let info_playing =
            build_transport(&playing_without_loop, 48_000.0).expect("playing-only snapshot");
        assert_eq!(info_playing.validity, TransportValidity::PLAYING_STATE);
        assert_eq!(info_playing.valid_playing(), Some(true));
        assert_eq!(info_playing.valid_loop_active(), None);
        assert_eq!(info_playing.valid_loop_range(), None);

        // 2c. Asymmetric: `GetCurrentLoopPosition` succeeded while `IsTransportPlaying`
        //     failed -> `LOOP_ACTIVE` is valid, `PLAYING_STATE` stays unset.
        let loop_without_playing = MooseAaxTransportSnapshot {
            valid: MOOSE_AAX_TRANSPORT_VALID_ANY | MOOSE_AAX_TRANSPORT_VALID_LOOP,
            playing: 0,
            loop_active: 0,
            loop_start_beats: 4.0,
            loop_end_beats: 12.0,
            ..MooseAaxTransportSnapshot::default()
        };
        let info_loop = build_transport(&loop_without_playing, 48_000.0).expect("loop-only");
        assert_eq!(
            info_loop.validity,
            TransportValidity::LOOP_ACTIVE | TransportValidity::LOOP_RANGE
        );
        assert_eq!(info_loop.valid_playing(), None);
        assert_eq!(info_loop.valid_loop_active(), Some(false));
        assert_eq!(info_loop.valid_loop_range(), Some((4.0, 12.0)));

        // 3. All AAX callbacks succeeded: every supported flag is valid, and
        //    `RECORDING_STATE` stays unset (AAX_ITransport has no recording flag).
        let full = MooseAaxTransportSnapshot {
            valid: MOOSE_AAX_TRANSPORT_VALID_ANY
                | MOOSE_AAX_TRANSPORT_VALID_PLAYING
                | MOOSE_AAX_TRANSPORT_VALID_TEMPO
                | MOOSE_AAX_TRANSPORT_VALID_METER
                | MOOSE_AAX_TRANSPORT_VALID_SAMPLES
                | MOOSE_AAX_TRANSPORT_VALID_BEATS
                | MOOSE_AAX_TRANSPORT_VALID_BAR_START
                | MOOSE_AAX_TRANSPORT_VALID_LOOP,
            playing: 1,
            tempo: 135.0,
            time_sig_num: 6,
            time_sig_den: 8,
            position_samples: 48_000.0,
            position_beats: 8.5,
            bar_start_beats: 6.0,
            loop_active: 1,
            _pad: 0,
            loop_start_beats: 6.0,
            loop_end_beats: 12.0,
        };
        let info_full = build_transport(&full, 48_000.0).expect("full snapshot");
        assert!(info_full.playing);
        assert!(info_full.loop_active);
        assert_eq!(info_full.valid_playing(), Some(true));
        assert_eq!(info_full.valid_loop_active(), Some(true));
        assert_eq!(info_full.valid_tempo(), Some(135.0));
        assert_eq!(info_full.valid_time_signature(), Some((6, 8)));
        assert_eq!(info_full.valid_position_samples(), Some(48_000));
        assert_eq!(info_full.valid_position_seconds(), Some(1.0));
        assert_eq!(info_full.valid_position_beats(), Some(8.5));
        assert_eq!(info_full.valid_bar_start_beats(), Some(6.0));
        assert_eq!(info_full.valid_loop_range(), Some((6.0, 12.0)));
        assert!(
            info_full
                .validity
                .contains(TransportValidity::PLAYING_STATE | TransportValidity::LOOP_ACTIVE)
        );
        assert!(
            !info_full
                .validity
                .contains(TransportValidity::RECORDING_STATE)
        );

        // 4. Legacy `valid == 1` snapshot with only tempo+meter never marks
        //    zeroed sample/beat/bar fields valid.
        let legacy = MooseAaxTransportSnapshot {
            valid: MOOSE_AAX_TRANSPORT_VALID_ANY,
            playing: 1,
            tempo: 120.0,
            time_sig_num: 4,
            time_sig_den: 4,
            ..MooseAaxTransportSnapshot::default()
        };
        let info_legacy = build_transport(&legacy, 48_000.0).expect("legacy snapshot");
        assert_eq!(
            info_legacy.validity,
            TransportValidity::PLAYING_STATE
                | TransportValidity::TEMPO
                | TransportValidity::TIME_SIGNATURE
        );
    }
}
