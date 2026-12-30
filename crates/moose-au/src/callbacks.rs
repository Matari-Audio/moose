//! C callbacks the AU shim calls: lifecycle, parameters, state and process.

use crate::au_process_capacity;
use crate::catalog::{self, AuExposedParams};
use crate::ffi::{
    AU_NATIVE_EVENT_MIDI1, AU_NATIVE_EVENT_SYSEX, AU_NATIVE_EVENT_UMP, AU_PARAM_EVENT_EXACT_OFFSET,
    AU_PARAM_EVENT_HAS_START_VALUE, AU_PROCESS_INVALID, AU_PROCESS_OK, AU_PROCESS_QUEUE_FULL,
    AuMidi2Event, AuMidiEvent, AuNativeEvent, AuParamEvent, AuParamEventV2, AuParamInfoOut,
    AuTransportSnapshot, MOOSE_AU_TRANSPORT_GRANULAR_MASK, MOOSE_AU_TRANSPORT_HAS_RECORDING,
    MOOSE_AU_TRANSPORT_STATE_CHANGED, MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO,
    MOOSE_AU_TRANSPORT_VALID_MUSICAL_TIME, MOOSE_AU_TRANSPORT_VALID_SAMPLE_TIME,
    MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE, MooseAuHostSink,
};
use crate::gui::{close_editor_in_session, free, malloc};
use crate::host_drain::{self, HostSink, RenderSignals};
use crate::instance::{
    ActiveAuRamp, AuAudio, AuGui, AuInstance, FeedbackEpoch, LIFECYCLE_ACTIVE, LIFECYCLE_INACTIVE,
    ParamNotifyQueue, ParamTrackEntry, drain_sysex_input, new_param_edit_seqs,
};
use crate::output_events::{NthCursor, UmpDrainCursor, typed_midi1_bytes};
use crate::state::StateLoadQueue;

use moose_core::buffer::RawBufferScratch;
use moose_core::c_abi_driver::{
    CAbiAudioBlock, EditorGestures, build_single_sidechain_bus_routing, format_param_to_c_buf,
    load_foreign_state_from_host_slice, load_render_mode, load_state_from_host_slice_with_context,
    parse_param_from_c_str, run_c_abi_audio_block, save_state_to_host_buf, zero_raw_outputs,
};
use moose_core::cast::{len_u32, sample_pos_i64};
use moose_core::config::{AudioConfig, ProcessMode};
use moose_core::events::{
    AuEventMetadata, EVENT_LIST_PREALLOC, Event, EventBody, EventList, ExactEvent, ExactEventBody,
    ExactEventMetadata, OutputEventDrain, PushError, RawMidi1, RawUmp, TransportInfo,
    TransportValidity,
};
use moose_core::export::PluginExport;
use moose_core::host_queue::{HostQueue, HostSignal};
use moose_core::info::{Automation, HostFormat, HostIdentity, MidiDialect};
use moose_core::main_thread::{HostNotifier, TrackInfo};
use moose_core::midi::decode_short_message;
use moose_core::plugin::{PreparationConfig, PreparationFrameBound};
use moose_core::rt::{RtSection, audit};
use moose_core::state;
use moose_core::tasks::InstanceContext;
use moose_core::thread::MainThreadCell;
use moose_core::ump::{
    SysExAssembler, SysExFeed, decode_ump_channel_voice_2, encode_ump_channel_voice_1,
    encode_ump_channel_voice_2,
};
use moose_core::wrapper::{
    PluginCell, apply_or_queue_state_with_context, apply_queued_state, copy_c_str, enter_plugin,
    finish_queued_state, run_audio_block_latched_for_mode, run_extern_callback_with,
};
use moose_core::{SYSEX_POOL_PREALLOC, TransportSlot};
use moose_params::{CatalogSignal, Params};
use std::ffi::{CStr, CString, c_void};
use std::os::raw::c_char;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

// ---------------------------------------------------------------------------
// Intentional leaks
//
// Every `CString::into_raw()` and `Vec::leak()` / `param_descs.leak()`
// in this file feeds a `*const c_char` (or `*const SomeDesc`) into a
// descriptor that the AU host caches for the process lifetime. Hosts
// re-read these pointers on demand (display, parameter sweeps,
// validation) - there's no signal back to Rust saying "you may free
// this now". Freeing is therefore unsound.
//
// The leak is bounded: O(plugin_count × (param_count + a few strings))
// per process, allocated once at registration time. No leak per audio
// callback, per render, per editor open. AU bundles get unloaded with
// the host process, which reclaims the allocation.
//
// `Box::into_raw(boxed_instance)` in `cb_create` follows the same
// pattern but is *paired* with `cb_destroy` reconstituting the Box -
// so it isn't a leak, just a C-lifetime handoff.
//
// ---------------------------------------------------------------------------
// C callback implementations (generic over P)
//
// SAFETY for all unsafe extern "C" fn below:
// - `ctx` is a *mut c_void created by Box::into_raw in cb_create().
//   Valid until cb_destroy() (called exactly once by the AU shim).
// - The AU v2 shim (au_v2_shim.c) and v3 shim (au_shim.m) own the
//   Rust context. The AU host guarantees: render callback on the
//   audio thread with exclusive access; all other callbacks on the
//   main thread, serialized.
// - Audio buffer pointers come from the host's AudioBufferList and
//   are valid for the declared channel count × frame count.
// - MIDI events come from MusicDeviceMIDIEvent (v2) or
//   AURenderEvent linked list (v3).
// ---------------------------------------------------------------------------

/// FFI boundary that runs plugin or wrapper code able to leave the instance
/// half-mutated. A null `ctx` returns `fallback`. A panic is contained,
/// trips the instance's `PanicLatch` (render outputs silence until the next
/// successful `reset`), and returns `fallback`. Never allocates or prints,
/// so the render thread may use it too.
///
/// # Safety
/// `ctx` is null or a live instance returned by `cb_create_with_sink`.
pub(crate) unsafe fn latched<P: PluginExport, R>(
    ctx: *mut c_void,
    action: &str,
    fallback: R,
    body: impl FnOnce(&AuInstance<P>) -> R,
) -> R {
    if ctx.is_null() {
        return fallback;
    }
    // SAFETY: Non-null, so the caller's contract makes it a live instance; only a shared
    // reference is formed.
    let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };
    moose_core::wrapper::run_extern_callback_latched::<P, R>(
        &inst.panic_latch,
        "au",
        action,
        || body(inst),
    )
    .unwrap_or(fallback)
}

/// Unlatched FFI boundary for read-only / non-destructive AU callbacks.
/// A null `ctx` or panic returns `fallback` without tripping `panic_latch`.
///
/// # Safety
/// `ctx` is null or a live instance returned by `cb_create_with_sink`.
unsafe fn unlatched<P: PluginExport, R>(
    ctx: *mut c_void,
    action: &str,
    fallback: R,
    body: impl FnOnce(&AuInstance<P>) -> R,
) -> R {
    if ctx.is_null() {
        return fallback;
    }
    // SAFETY: Non-null, so the caller's contract makes it a live instance; only a shared
    // reference is formed.
    let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };
    run_extern_callback_with::<P, R>("au", action, fallback, || body(inst))
}

pub(crate) fn adopt_render_catalog<P: PluginExport>(inst: &AuInstance<P>, audio: &mut AuAudio<P>) {
    let _ = inst.render_catalog.reclaim_retired();
    inst.render_catalog.adopt_if_updated(&mut audio.catalog);
    let _ = inst.render_catalog.reclaim_retired();
}

#[allow(clippy::too_many_lines)]
pub(crate) unsafe extern "C" fn cb_create_with_sink<P: PluginExport>(
    sink: *const MooseAuHostSink,
) -> *mut c_void {
    // `P::create` + author `init` + `main_thread().connect(...)` run here;
    // firewall them so a panic can't unwind across the C ABI (null = failed).
    run_extern_callback_with::<P, *mut c_void>("au", "create", std::ptr::null_mut(), || {
        // SAFETY: The adapter passes null or a `MooseAuHostSink` prefix whose `size` word is
        // readable, which is `HostSink::from_raw`'s contract.
        let host_sink = unsafe { HostSink::from_raw(sink) };
        // GAP-1: Au has no host-name query; name the host process.
        let host_identity = HostIdentity::from_process(HostFormat::Au);
        let mut plugin = P::create_for(InstanceContext::new(host_identity.clone()));
        plugin.init();
        let info = P::info();
        let in_pool = if info.accepts_midi_in {
            SYSEX_POOL_PREALLOC
        } else {
            0
        };
        let out_pool = if info.emits_midi {
            SYSEX_POOL_PREALLOC
        } else {
            0
        };
        let layouts = P::bus_layouts();
        let input_bus_count = layouts.first().map_or(0, |layout| layout.inputs.len());
        let output_bus_count = layouts.first().map_or(0, |layout| layout.outputs.len());
        let sidechain_channels = layouts
            .first()
            .and_then(|layout| layout.inputs.get(1))
            .map_or(0, |bus| bus.channels.channel_count());
        let params_arc = plugin.params_arc();
        let snapshot_slot = plugin.snapshot_slot();
        let wants_persist = params_arc.wants_persist_notifications();

        let render_signals = Arc::new(RenderSignals::default());
        let (host_dispatch, host_queue) =
                // SAFETY: `Dispatcher::new` has no preconditions beyond running inside `create`; a
                // `None` result fails instantiation below.
                if let Some((dispatch, wake)) = unsafe { host_drain::Dispatcher::new() } {
                    let signals = Arc::clone(&render_signals);
                    let queue = HostQueue::with_deferred_wake(wake, move || signals.defer());
                    (Some(dispatch), Arc::new(queue))
                } else {
                    // Without a main-queue wake, runtime delay and persist
                    // changes could never reach the host. Fail instantiation
                    // through the existing null-context error contract.
                    return std::ptr::null_mut();
                };

        let pending_state = StateLoadQueue::for_host(&snapshot_slot, &host_queue);
        let persist_signal = wants_persist.then(|| {
            let queue = Arc::clone(&host_queue);
            let signal = Arc::new(moose_params::PersistChangeSignal::new(move || {
                queue.signal(HostSignal::PERSIST);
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

        // Build the live exposed catalog AFTER `init` and `main_thread`
        // so instance-level defaults / dynamic slots are reflected.
        let Some(snapshot) = AuExposedParams::try_capture(params_arc.as_ref(), info.automation)
        else {
            host_queue.close();
            return std::ptr::null_mut();
        };
        let param_infos = snapshot.render_catalog();
        let exposed = Mutex::new(Arc::new(snapshot));

        let delay = moose_core::delay::ReportedDelay::new(plugin.latency(), plugin.tail());
        let (sysex_ready_q, sysex_free_q) = crate::instance::new_sysex_queues();
        let diagnostics = moose_core::diagnostics::SessionGuard::begin(
            moose_core::diagnostics::SessionInfo::from_plugin_info(&info, &host_identity),
        );
        moose_core::diagnostics::auto_dispatch_pending_reports(&diagnostics.plugin_id());
        let instance = Box::new(AuInstance::<P> {
            host_identity,
            persist_signal,
            catalog_signal,
            host_queue,
            render_signals,
            pending_context_name: Mutex::new(None),
            host_dispatch,
            main_thread,
            params_arc,
            exposed,
            meter_store: plugin.meter_store(),
            snapshot: snapshot_slot,
            task_spawner: plugin.task_spawner(),
            editor_builder: plugin.editor_builder(),
            plugin: PluginCell::new(plugin),
            delay,
            render_mode: AtomicU8::new(ProcessMode::Realtime.as_u8()),
            reset_pending: AtomicBool::new(false),
            prepared_flag: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            prepared_rate_bits: AtomicU64::new(0),
            prepared_max_frames: AtomicUsize::new(0),
            prepared_mode: AtomicU8::new(ProcessMode::Realtime.as_u8()),
            lifecycle_state: AtomicU8::new(LIFECYCLE_INACTIVE),
            #[cfg(any(not(target_vendor = "apple"), test))]
            owner_thread: std::thread::current().id(),
            lifecycle_lock: Mutex::new(()),
            render_catalog: moose_params::RenderCatalog::new(),
            global_edit_seq: AtomicU64::new(0),
            param_edit_seqs: new_param_edit_seqs(&param_infos),
            editor_gestures: EditorGestures::default(),
            param_out_queue: ParamNotifyQueue::new(EVENT_LIST_PREALLOC),
            automation: info.automation,
            input_bus_count,
            output_bus_count,
            sidechain_channels,
            plugin_id_hash: state::shared_plugin_state_hash(&info),
            audio: PluginCell::new(AuAudio {
                active_ramps: Vec::with_capacity(param_infos.len().max(64)),
                active_ramps_scratch: Vec::with_capacity(param_infos.len().max(64)),
                param_tracker: Vec::with_capacity(512),
                feedback_epoch: FeedbackEpoch::default(),
                catalog: param_infos,
                // Preallocate enough capacity for a full AUv2 shim block
                // (256 MIDI + 512 parameter events) plus ramp subdivisions.
                // A plugin with no MIDI/SysEx port skips the SysEx pool.
                event_list: EventList::with_capacity_and_pool(
                    EVENT_LIST_PREALLOC.max(1024),
                    in_pool,
                ),
                output_events: EventList::with_capacity_and_pool(EVENT_LIST_PREALLOC, out_pool),
                ump_drain_cursor: UmpDrainCursor::HEAD,
                midi_drain_cursor: NthCursor::HEAD,
                sysex_drain_cursor: NthCursor::HEAD,
                native_output_drain: OutputEventDrain::new(),
                native_output_carriers: 0,
                native_output_num_frames: 0,
                native_output_ump_protocol: 0,
                native_output_max_absolute_offset: u32::MAX,
                native_output_ump_time_valid: true,
                sub_event_scratch: EventList::with_capacity_and_pool(
                    EVENT_LIST_PREALLOC.max(1024),
                    in_pool,
                ),
                // `SysEx` input only reaches a plugin that takes MIDI: the
                // others skip the 128 KiB reassembly buffer.
                sysex_assembler: SysExAssembler::with_capacity(in_pool),
                sample_rate: 44100.0,
                max_block_size: 8192,
                prepared: false,
                prepared_mode: 0,
                scratch: RawBufferScratch::default(),
            }),
            gui: PluginCell::new(AuGui {
                editor_timer: None,
                editor: None,
                view: None,
            }),
            can_resize: AtomicBool::new(false),
            pending_resize: moose_core::editor::PendingSize::default(),
            transport_slot: TransportSlot::new(),
            pending_state,
            panic_latch: {
                let latch = moose_core::wrapper::PanicLatch::new();
                latch.bind_session(&diagnostics.handle());
                latch
            },
            sysex_ready: sysex_ready_q,
            sysex_free: sysex_free_q,
            legacy_key_cstrings: info
                .legacy_au_keys
                .iter()
                .filter_map(|k| CString::new(*k).ok())
                .collect(),
            diagnostics,
            host_sink,
        });
        let raw = Box::into_raw(instance);
        // SAFETY: `raw` is live until `finalize_destroy` unregisters and drops it.
        unsafe {
            crate::gui::register_diag_session(raw.cast::<c_void>(), (*raw).diagnostics.handle());
        }
        // SAFETY: `raw` came from `Box::into_raw` above and nothing else has seen it yet.
        // `activate` binds it to the dispatch source, whose drains dereference it only inside
        // `HostQueue::with_open`, and `finalize_destroy` closes that queue before freeing the
        // box.
        unsafe {
            if let Some(dispatch) = &(*raw).host_dispatch {
                dispatch.activate::<P>(Arc::clone(&(*raw).host_queue), raw.cast::<c_void>());
                if !(*raw).host_queue.pending().is_empty() {
                    dispatch.trigger_now();
                }
            }
        }
        raw.cast::<c_void>()
    })
}

pub(crate) unsafe extern "C" fn cb_destroy<P: PluginExport>(ctx: *mut c_void) {
    // SAFETY: The shim calls `destroy` once, with the non-null pointer `create_with_sink` returned.
    // Only shared references are formed before `finalize_destroy`, and finalization is deferred
    // when a drain on this thread still holds the instance open.
    unsafe {
        if !ctx.is_null() {
            let raw = ctx.cast::<AuInstance<P>>();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(signal) = &(*raw).persist_signal {
                    signal.close();
                }
                if let Some(signal) = &(*raw).catalog_signal {
                    signal.close();
                }
                // Stop any new `with_open` / wake calls immediately before
                // deciding whether to finalize now or after the active drain.
                (*raw).host_queue.begin_close();
            }));
            if crate::gui::defer_host_destroy(ctx) {
                return;
            }
            finalize_destroy::<P>(raw);
        }
    }
}

/// Complete instance teardown after any enclosing `HostQueue::with_open` drain
/// on the current thread has exited.
pub(crate) unsafe fn finalize_destroy<P: PluginExport>(raw: *mut AuInstance<P>) {
    // SAFETY: `raw` is the live instance from `cb_destroy`, finalized once. `close()` waits for
    // every `with_open` drain to return, so `Box::from_raw` frees memory no other thread can still
    // reach.
    unsafe {
        // Detach first so a host-cached container can never call back into
        // this instance; close any editor that was hidden rather than closed,
        // and drop our retain only after the editor (whose view lives inside
        // the container) is gone.
        let (view, editor) = {
            let mut gui = (*raw).gui.enter();
            let view = gui.take_view();
            let editor = gui.editor.take();
            (view, editor)
        };
        let was_open = view.as_ref().is_some_and(|v| v.open);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if was_open && let Some(mut editor) = editor {
                close_editor_in_session(&*raw, editor.as_mut());
            }
            (*raw).diagnostics.disarm_audio_process();
            crate::gui::unregister_diag_session(raw.cast::<c_void>());
            (*raw).host_queue.close();
            // Dropping `AuInstance` tears down dispatch sources, plugin, and
            // finally `host_sink` (invoking `release_user_data` last, after
            // every in-flight `with_open` has returned).
            drop(Box::from_raw(raw));
        }));
        // Detached above; drop the retain only now that the editor is gone.
        drop(view);
    }
}

pub(crate) unsafe extern "C" fn cb_set_active<P: PluginExport>(ctx: *mut c_void, active: u32) {
    // SAFETY: `latched` null-checks `ctx`, otherwise the live instance (module contract); its
    // mutable parts go through their own cells and locks.
    unsafe {
        latched::<P, ()>(ctx, "AU set_active", (), |inst| {
            let lifecycle = inst
                .lifecycle_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if active != 0 {
                if !inst.is_active()
                    && let Some(dispatch) = &inst.host_dispatch
                {
                    dispatch.start_render_polling(&inst.render_signals);
                }
                inst.lifecycle_state
                    .store(LIFECYCLE_ACTIVE, Ordering::Release);
                return;
            }

            inst.lifecycle_state
                .store(LIFECYCLE_INACTIVE, Ordering::Release);
            inst.processing.store(false, Ordering::Release);
            inst.diagnostics.disarm_audio_process();
            {
                let mut audio = inst.audio.enter();
                inst.prepared_flag.store(false, Ordering::Release);
                inst.reset_pending.store(false, Ordering::Release);
                reset_output_events(&mut audio);
                audio.prepared = false;
                audio.active_ramps.clear();
                audio.active_ramps_scratch.clear();
                adopt_render_catalog(inst, &mut audio);
                let mut plugin = enter_plugin(&inst.plugin);
                inst.pending_state.mark_audio_inactive();
                inst.snapshot.mark_audio_inactive();
                finish_queued_state(&mut *plugin, &inst.pending_state, |_| {});
            }
            if let Some(dispatch) = &inst.host_dispatch {
                dispatch.stop_render_polling();
            }
            drop(lifecycle);

            if inst.is_ui_thread() {
                let queue = Arc::clone(&inst.host_queue);
                host_drain::run_host_drain::<P>(&queue, ctx);
            } else if let Some(dispatch) = &inst.host_dispatch {
                dispatch.trigger_now();
            }
        });
    }
}

pub(crate) unsafe extern "C" fn cb_set_context_name<P: PluginExport>(
    ctx: *mut c_void,
    name_utf8: *const c_char,
) {
    let body = |inst: &AuInstance<P>| {
        let name = (!name_utf8.is_null())
            // SAFETY: `name_utf8` is non-null and NUL-terminated for this call.
            .then(|| unsafe { CStr::from_ptr(name_utf8) }.to_str().ok())
            .flatten()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut info = TrackInfo::new();
        info.name = name;
        *inst
            .pending_context_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(info);
        if let Some(dispatch) = &inst.host_dispatch {
            dispatch.trigger_now();
        }
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, ()>(ctx, "set_context_name", (), body) };
}

pub(crate) unsafe extern "C" fn cb_param_ids<P: PluginExport>(
    ctx: *mut c_void,
    out_ids: *mut u32,
    cap: u32,
) -> u32 {
    let body = |inst: &AuInstance<P>| {
        // SAFETY: The shim passes `out_ids` as null (count query) or an array of `cap` ids, which
        // is `write_ids`'s contract.
        unsafe { catalog::control_snapshot(ctx, &inst.exposed).write_ids(out_ids, cap) }
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, u32>(ctx, "param_ids", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_info_by_id<P: PluginExport>(
    ctx: *mut c_void,
    id: u32,
    out: *mut AuParamInfoOut,
) -> i32 {
    if out.is_null() {
        return 0;
    }
    let body = |inst: &AuInstance<P>| {
        let mut local = AuParamInfoOut::default();
        let found = catalog::control_snapshot(ctx, &inst.exposed).fill_info(id, &mut local);
        if found {
            // SAFETY: `out` is non-null (checked above) and is the shim's `AuParamInfoOut` slot.
            unsafe { out.write(local) };
        }
        i32::from(found)
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, i32>(ctx, "param_info_by_id", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_clump_name<P: PluginExport>(
    ctx: *mut c_void,
    clump_id: u32,
    out: *mut c_char,
    out_len: u32,
) -> u32 {
    if out.is_null() || out_len == 0 {
        return 0;
    }
    let body = |inst: &AuInstance<P>| {
        // SAFETY: `out` is non-null with `out_len > 0` and holds `out_len` writable bytes, which
        // is `write_clump_name`'s contract.
        unsafe {
            catalog::control_snapshot(ctx, &inst.exposed).write_clump_name(clump_id, out, out_len)
        }
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, u32>(ctx, "param_clump_name", 0, body) }
}

// Both cells are held. Consume before calling plugin code so a reentrant
// reset stays pending. Only retained ramps belong to the old timeline.
fn apply_pending_reset<P: PluginExport>(
    inst: &AuInstance<P>,
    audio: &mut AuAudio<P>,
    plugin: &mut P,
) {
    if inst.reset_pending.load(Ordering::Acquire)
        && inst.reset_pending.swap(false, Ordering::AcqRel)
    {
        audio.active_ramps.clear();
        audio.active_ramps_scratch.clear();
        let _rt = RtSection::enter();
        plugin.reset(
            &AudioConfig::new(audio.sample_rate, audio.max_block_size)
                .with_process_mode(ProcessMode::from_u8(audio.prepared_mode)),
        );
    }
}

pub(crate) unsafe extern "C" fn cb_reset<P: PluginExport>(
    ctx: *mut c_void,
    sample_rate: f64,
    max_frames: u32,
) {
    // SAFETY: Identical pointer and threading contract as `cb_reset_checked`.
    let _ = unsafe { cb_reset_checked::<P>(ctx, sample_rate, max_frames) };
}

pub(crate) unsafe extern "C" fn cb_reset_checked<P: PluginExport>(
    ctx: *mut c_void,
    sample_rate: f64,
    max_frames: u32,
) -> i32 {
    // Author `prepare` / `reset` runs here; firewall it so a panic can't unwind
    // across the C ABI. Returns 1 for preparation or an accepted reset, 0 on failure.
    // SAFETY: The shim calls `reset` only with a live context (`au_v2_shim.c` checks `rustCtx`
    // first); mutable state is reached through `audio`/`plugin` cells, with `try_enter` on the
    // render thread.
    unsafe {
        latched::<P, i32>(ctx, "AU reset", 0, |inst| {
            // Clamp host-supplied max_frames to a sane minimum.
            let max_frames = (max_frames as usize).max(1024);
            let mode_raw = inst.render_mode.load(Ordering::Relaxed);
            let mode = ProcessMode::from_u8(mode_raw);

            // The shim calls this from both `AudioUnitInitialize` (main thread)
            // and `AudioUnitReset`, which hosts may send from the render thread.
            // Detect a same-config reset atomically before entering any cell so a
            // render-thread `AudioUnitReset` never blocks even under host overlap.
            let likely_same_config = inst.prepared_flag.load(Ordering::Acquire)
                && inst.prepared_rate_bits.load(Ordering::Relaxed) == sample_rate.to_bits()
                && inst.prepared_max_frames.load(Ordering::Relaxed) == max_frames
                && inst.prepared_mode.load(Ordering::Relaxed) == mode_raw;
            let mut audio = if likely_same_config {
                // Publish first so a racing render can service the request.
                inst.reset_pending.store(true, Ordering::Release);
                let Some(guard) = inst.audio.try_enter() else {
                    return 1;
                };
                guard
            } else {
                inst.audio.enter()
            };

            #[allow(clippy::float_cmp, reason = "same host value, not arithmetic")]
            let same_config = audio.prepared
                && audio.sample_rate == sample_rate
                && audio.max_block_size == max_frames
                && audio.prepared_mode == mode_raw;
            reset_output_events(&mut audio);
            if same_config {
                if !likely_same_config {
                    inst.reset_pending.store(true, Ordering::Release);
                }
                if let Some(mut plugin) = inst.plugin.try_enter() {
                    let _render_signals = inst.render_signals.enter();
                    apply_pending_reset(inst, &mut audio, &mut *plugin);
                }
                return 1;
            }
            // A lifecycle transition raced the atomic snapshot. Never prepare
            // from the render-thread fast path.
            if likely_same_config {
                return 1;
            }
            audio.active_ramps.clear();
            audio.active_ramps_scratch.clear();
            inst.prepared_flag.store(false, Ordering::Release);
            inst.processing.store(false, Ordering::Release);
            inst.diagnostics.disarm_audio_process();
            audio.prepared = false;
            adopt_render_catalog(inst, &mut audio);
            audio.sample_rate = sample_rate;
            audio.max_block_size = max_frames;
            // Match the exact AU flattening: main + first sidechain input and
            // one main output across only the layouts AU actually advertises.
            // AUv3's transport-only dummy output stays in the Swift adapter and
            // is never exposed to Rust processing.
            let (num_in, num_out) = au_process_capacity(&P::bus_layouts());
            audio
                .scratch
                .ensure_capacity(num_in as usize, num_out as usize, max_frames);
            // Host-set offline flag (`kAudioUnitProperty_OfflineRender` /
            // `isRenderingOffline`), forwarded by the shim before the host
            // (re)initializes. Prepares the plugin for the render mode the
            // host is about to drive.
            {
                let mut plugin = enter_plugin(&inst.plugin);
                let config = PreparationConfig::new(
                    AudioConfig::new(sample_rate, max_frames).with_process_mode(mode),
                    PreparationFrameBound::NegotiatedHost,
                )
                .with_host(inst.host_identity.clone());
                if plugin.prepare(&config).is_err() {
                    // Stays unprepared: checked shims fail initialization and
                    // legacy shims output silence in `cb_process`.
                    return 0;
                }
                inst.pending_state
                    .set_block_interval(sample_rate, max_frames);
                inst.snapshot.set_block_interval(sample_rate, max_frames);
                inst.panic_latch.clear();
                // The activation: the only place the reported values change.
                inst.delay.publish(plugin.latency(), plugin.tail());
            }
            audio.prepared_mode = mode_raw;
            audio.prepared = true;
            inst.prepared_rate_bits
                .store(sample_rate.to_bits(), Ordering::Relaxed);
            inst.prepared_max_frames
                .store(max_frames, Ordering::Relaxed);
            inst.prepared_mode.store(mode_raw, Ordering::Relaxed);
            // Preparation supersedes any reset queued against the prior configuration.
            inst.reset_pending.store(false, Ordering::Release);
            inst.prepared_flag.store(true, Ordering::Release);
            1
        })
    }
}

/// Host toggled AU offline rendering. `mode` is a [`ProcessMode`]
/// discriminant; stash it so `cb_reset` (buffer / quality prep) and
/// every `cb_process` block pick it up. Unknown values fold to
/// `Realtime` via [`ProcessMode::from_u8`].
pub(crate) unsafe extern "C" fn cb_set_render_mode<P: PluginExport>(ctx: *mut c_void, mode: u32) {
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live; only an atomic is stored
    // through the shared reference.
    unsafe {
        unlatched::<P, ()>(ctx, "set_render_mode", (), |inst| {
            // Normalize through `from_u8` so an out-of-range discriminant
            // folds to `Realtime` before it reaches the audio thread.
            let disc = u8::try_from(mode).unwrap_or(0);
            inst.render_mode
                .store(ProcessMode::from_u8(disc).as_u8(), Ordering::Relaxed);
        });
    }
}

#[derive(Clone, Copy)]
struct RawEventSpan<T> {
    ptr: *const T,
    len: u32,
    overflow: u32,
}

impl<T> RawEventSpan<T> {
    const fn new(ptr: *const T, len: u32, overflow: u32) -> Self {
        Self { ptr, len, overflow }
    }

    /// Validate an optional host event slice and overflow flag from the AU shim.
    ///
    /// # Safety
    /// When `len > 0` and `ptr` is non-null, `ptr` points to `len` readable `T`s for the borrow.
    unsafe fn as_slice(&self) -> Result<&[T], u32> {
        if self.overflow != 0 {
            return Err(AU_PROCESS_QUEUE_FULL);
        }
        if self.len == 0 {
            return Ok(&[]);
        }
        if self.ptr.is_null() {
            return Err(AU_PROCESS_INVALID);
        }
        // SAFETY: Non-null with `len > 0`, guaranteed readable for the borrow by caller.
        Ok(unsafe { slice::from_raw_parts(self.ptr, self.len as usize) })
    }
}

#[derive(Clone, Copy)]
enum AuProcessInput {
    Legacy {
        midi: *const AuMidiEvent,
        midi_len: u32,
        ump: *const AuMidi2Event,
        ump_len: u32,
    },
    Native(RawEventSpan<AuNativeEvent>),
}

pub(crate) fn push_exact_with_fallback(
    list: &mut EventList,
    exact: ExactEvent,
    fallback: Event,
) -> Result<(), PushError> {
    if list.len() >= list.capacity() {
        list.try_push_exact(exact)
    } else {
        list.try_push_with_exact(fallback, exact)
    }
}

pub(crate) fn ump_word_count_for_type(word0: u32) -> u8 {
    match ((word0 >> 28) & 0x0f) as u8 {
        0x0 | 0x1 | 0x2 | 0x6 | 0x7 => 1,
        0x3 | 0x4 | 0x8 | 0x9 | 0xA => 2,
        0xB | 0xC => 3,
        _ => 4,
    }
}

pub(crate) fn ump_protocol_accepts(protocol: u8, message_type: u8) -> bool {
    match message_type {
        0x2 => protocol == 1,
        0x4 => protocol == 2,
        _ => matches!(protocol, 1 | 2),
    }
}

pub(crate) fn declared_input_protocol<P: PluginExport>() -> u8 {
    if P::info().midi_input_dialect == MidiDialect::Midi2 {
        2
    } else {
        1
    }
}

pub(crate) fn set_midi1_group(body: &mut EventBody, group: u8) {
    match body {
        EventBody::NoteOn { group: value, .. }
        | EventBody::NoteOff { group: value, .. }
        | EventBody::ControlChange { group: value, .. }
        | EventBody::Aftertouch { group: value, .. }
        | EventBody::ChannelPressure { group: value, .. }
        | EventBody::PitchBend { group: value, .. }
        | EventBody::ProgramChange { group: value, .. } => *value = group,
        _ => {}
    }
}

pub(crate) fn declared_input_port<P: PluginExport>(port: u16) -> Option<u8> {
    (port < u16::from(P::info().midi_input_ports))
        .then(|| u8::try_from(port).ok())
        .flatten()
}

#[allow(clippy::too_many_lines)]
pub(crate) fn push_native_input<P: PluginExport>(
    list: &mut EventList,
    assembler: &mut SysExAssembler,
    ev: &AuNativeEvent,
    num_frames: u32,
) -> u32 {
    if ev.sample_offset >= num_frames {
        return AU_PROCESS_INVALID;
    }
    match ev.kind {
        AU_NATIVE_EVENT_MIDI1 => {
            let Ok(len) = u8::try_from(ev.data_len) else {
                return AU_PROCESS_INVALID;
            };
            let Some(message) = RawMidi1::new(ev.midi, len) else {
                return AU_PROCESS_INVALID;
            };
            let exact = ExactEvent::new(
                ev.sample_offset,
                ExactEventBody::Midi1 {
                    port: ev.port,
                    message,
                },
            );
            let fallback =
                decode_short_message(ev.midi[0], ev.midi[1], ev.midi[2]).filter(|body| {
                    typed_midi1_bytes(body).is_some_and(|(bytes, data_len)| {
                        let Ok(len) = usize::try_from(data_len) else {
                            return false;
                        };
                        data_len == ev.data_len && bytes[..len] == ev.midi[..len]
                    })
                });
            if let Some((port, body)) = declared_input_port::<P>(ev.port).zip(fallback) {
                if push_exact_with_fallback(
                    list,
                    exact,
                    Event::on_port(ev.sample_offset, port, body),
                )
                .is_err()
                {
                    return AU_PROCESS_QUEUE_FULL;
                }
            } else if list.try_push_exact(exact).is_err() {
                return AU_PROCESS_QUEUE_FULL;
            }
            AU_PROCESS_OK
        }
        AU_NATIVE_EVENT_SYSEX => {
            if ev.sysex.is_null() && ev.data_len != 0 {
                return AU_PROCESS_INVALID;
            }
            let bytes = if ev.data_len == 0 {
                &[][..]
            } else {
                // SAFETY: `ev.sysex` was checked non-null for a non-zero `data_len`, and the shim
                // guarantees it points to `data_len` bytes for this render call.
                unsafe { slice::from_raw_parts(ev.sysex, ev.data_len as usize) }
            };
            let Some(bytes) = bytes
                .strip_prefix(&[0xF0])
                .and_then(|b| b.strip_suffix(&[0xF7]))
            else {
                return AU_PROCESS_INVALID;
            };
            let exact = ExactEvent::new(ev.sample_offset, ExactEventBody::SysEx { port: ev.port });
            let Ok(token) = list.try_push_exact_sysex_token(ev.sample_offset, bytes, exact) else {
                return AU_PROCESS_QUEUE_FULL;
            };
            if let Some(port) = declared_input_port::<P>(ev.port)
                && list
                    .try_push_exact_sysex_view_companion(token, ev.sample_offset, port)
                    .is_err()
            {
                return AU_PROCESS_QUEUE_FULL;
            }
            AU_PROCESS_OK
        }
        AU_NATIVE_EVENT_UMP => {
            let Ok(word_count) = u8::try_from(ev.data_len) else {
                return AU_PROCESS_INVALID;
            };
            let Some(packet) = RawUmp::new(ev.words, word_count) else {
                return AU_PROCESS_INVALID;
            };
            let Some(metadata) = AuEventMetadata::new(ev.protocol) else {
                return AU_PROCESS_INVALID;
            };
            let mt = ((ev.words[0] >> 28) & 0x0F) as u8;
            if word_count != ump_word_count_for_type(ev.words[0])
                || ev.protocol != declared_input_protocol::<P>()
                || !ump_protocol_accepts(ev.protocol, mt)
            {
                return AU_PROCESS_INVALID;
            }
            let exact = ExactEvent::new(
                ev.sample_offset,
                ExactEventBody::Ump {
                    port: ev.port,
                    packet,
                },
            )
            .with_metadata(ExactEventMetadata::Au(metadata));
            let group = ((ev.words[0] >> 24) & 0x0F) as u8;
            let fallback = match mt {
                0x2 if word_count == 1 => {
                    let mut body = decode_short_message(
                        ((ev.words[0] >> 16) & 0xFF) as u8,
                        ((ev.words[0] >> 8) & 0xFF) as u8,
                        (ev.words[0] & 0xFF) as u8,
                    );
                    if let Some(body) = body.as_mut() {
                        set_midi1_group(body, group);
                    }
                    body.filter(|body| {
                        encode_ump_channel_voice_1(body)
                            .is_some_and(|words| words[0] == ev.words[0])
                    })
                }
                0x4 if word_count == 2 => decode_ump_channel_voice_2(ev.words)
                    .filter(|body| encode_ump_channel_voice_2(body).as_ref() == Some(&ev.words)),
                _ => None,
            };
            if let Some((port, body)) = declared_input_port::<P>(ev.port).zip(fallback) {
                return if push_exact_with_fallback(
                    list,
                    exact,
                    Event::on_port(ev.sample_offset, port, body),
                )
                .is_ok()
                {
                    AU_PROCESS_OK
                } else {
                    AU_PROCESS_QUEUE_FULL
                };
            }
            let Ok(token) = list.try_push_exact_token(exact) else {
                return AU_PROCESS_QUEUE_FULL;
            };
            let feed = match (mt, word_count) {
                (0x3, 2) => {
                    assembler.push_sysex7_packet_on_route(ev.port, [ev.words[0], ev.words[1]])
                }
                (0x5, 4) => assembler.push_sysex8_packet_on_route(ev.port, ev.words),
                _ => return AU_PROCESS_OK,
            };
            if let (Some(port), SysExFeed::Complete(payload)) =
                (declared_input_port::<P>(ev.port), feed)
                && list
                    .try_push_sysex_exact_companion(token, ev.sample_offset, port, payload.bytes)
                    .is_err()
            {
                return AU_PROCESS_QUEUE_FULL;
            }
            AU_PROCESS_OK
        }
        _ => AU_PROCESS_INVALID,
    }
}

#[derive(Clone, Copy)]
enum AuParamInput {
    V1(RawEventSpan<AuParamEvent>),
    V2(RawEventSpan<AuParamEventV2>),
}

#[allow(clippy::too_many_arguments)]
fn emit_ramp_segment(
    events: &mut EventList,
    automation: Automation,
    param_id: u32,
    clipped_start: u32,
    clipped_end: u32,
    seg_start_val: f64,
    seg_end_val: f64,
    remaining_inputs: u32,
    overridden_at_end: bool,
) {
    let seg_len = clipped_end - clipped_start;
    if seg_len == 0 {
        return;
    }
    match automation {
        Automation::PerSample => {
            events.push(Event::new(
                clipped_start,
                EventBody::ParamRamp {
                    id: param_id,
                    start: seg_start_val,
                    end: seg_end_val,
                    len: seg_len,
                },
            ));
        }
        Automation::BlockSplit { min } => {
            let base_stride = min.max(32);
            let free_slots = len_u32(events.capacity().saturating_sub(events.len()));
            let terminal_slots = u32::from(!overridden_at_end);
            let max_pts = free_slots
                .saturating_sub(
                    remaining_inputs
                        .saturating_sub(1)
                        .saturating_add(terminal_slots),
                )
                .clamp(u32::from(overridden_at_end), 16);
            let stride = base_stride.max(seg_len.div_ceil(max_pts.max(1)));
            let mut offset = clipped_start;
            while max_pts != 0 && offset < clipped_end {
                let frac = f64::from(offset - clipped_start) / f64::from(seg_len);
                events.push(Event::new(
                    offset,
                    EventBody::ParamChange {
                        id: param_id,
                        value: seg_start_val + (seg_end_val - seg_start_val) * frac,
                    },
                ));
                offset = offset.saturating_add(stride);
            }
            if !overridden_at_end {
                events.push(Event::new(
                    clipped_end,
                    EventBody::ParamChange {
                        id: param_id,
                        value: seg_end_val,
                    },
                ));
            }
        }
    }
}

/// Convert unified v13 step/ramp parameter events into `EventList` entries
/// according to `automation`, continuing retained multi-slice `AUv3` ramps when
/// hosts deliver an `AUParameterEvent` only in its starting slice.
/// Allocation-free (audio-thread safe; uses preallocated `active_ramps` and
/// `tracker` capacities).
#[allow(clippy::too_many_lines)]
pub(crate) fn push_param_events_v2(
    events: &mut EventList,
    params: &dyn Params,
    automation: Automation,
    input: &[AuParamEventV2],
    num_frames: u32,
    active_ramps: &mut Vec<ActiveAuRamp>,
    tracker: &mut Vec<ParamTrackEntry>,
) -> (u32, bool) {
    let nf = i64::from(num_frames);
    let mut presentation_affected = false;

    // Validate all input events upfront before mutating `active_ramps` or
    // pushing into `events` so an invalid slice fails atomically.
    for ev in input {
        let has_start = ev.flags & AU_PARAM_EVENT_HAS_START_VALUE != 0;
        if !ev.end_value.is_finite() || (has_start && !ev.start_value.is_finite()) {
            return (AU_PROCESS_INVALID, presentation_affected);
        }
        if ev.duration_frames == 0 && (ev.start_offset < 0 || i64::from(ev.start_offset) >= nf) {
            return (AU_PROCESS_INVALID, presentation_affected);
        }
    }

    tracker.clear();

    let value_at = |tracker: &[ParamTrackEntry], id: u32, query_offset: u32| -> f64 {
        for entry in tracker.iter().rev() {
            if entry.id == id {
                if query_offset >= entry.end_offset || entry.end_offset <= entry.start_offset {
                    return entry.end_val;
                }
                if query_offset <= entry.start_offset {
                    return entry.start_val;
                }
                let frac = f64::from(query_offset - entry.start_offset)
                    / f64::from(entry.end_offset - entry.start_offset);
                return entry.start_val + (entry.end_val - entry.start_val) * frac;
            }
        }
        params.get_plain(id).unwrap_or(0.0)
    };
    let record_track = |tracker: &mut Vec<ParamTrackEntry>,
                        id: u32,
                        start_offset: u32,
                        end_offset: u32,
                        start_val: f64,
                        end_val: f64| {
        let entry = ParamTrackEntry {
            id,
            start_offset,
            end_offset,
            start_val,
            end_val,
        };
        if let Some(slot) = tracker.iter_mut().find(|slot| slot.id == id) {
            *slot = entry;
        } else if tracker.len() < tracker.capacity() {
            tracker.push(entry);
        }
    };
    let upsert_active_ramp = |ramps: &mut Vec<ActiveAuRamp>, ramp: ActiveAuRamp| -> bool {
        if let Some(slot) = ramps.iter_mut().find(|slot| slot.param_id == ramp.param_id) {
            *slot = ramp;
            true
        } else if ramps.len() < ramps.capacity() {
            ramps.push(ramp);
            true
        } else {
            false
        }
    };

    // Step A: continue any retained multi-slice AUv3 ramps into this slice.
    let mut keep = 0usize;
    let total_active = active_ramps.len();
    for i in 0..total_active {
        let mut ramp = active_ramps[i];
        if ramp.remaining_frames == 0 {
            continue;
        }
        // If the host explicitly delivered an event for this parameter at or
        // before frame 0 (either re-delivering the ramp or replacing it),
        // defer to `input` instead of double-emitting.
        if let Some(event) = input
            .iter()
            .find(|event| event.param_id == ramp.param_id && event.start_offset <= 0)
        {
            let repeats_ramp = event.duration_frames != 0
                && event.flags & AU_PARAM_EVENT_HAS_START_VALUE == 0
                && i64::from(event.start_offset) + i64::from(event.duration_frames)
                    == i64::from(ramp.remaining_frames)
                && f64::from(event.end_value).to_bits() == ramp.target_val.to_bits();
            if repeats_ramp || event.start_offset == 0 {
                record_track(
                    tracker,
                    ramp.param_id,
                    0,
                    0,
                    ramp.current_val,
                    ramp.current_val,
                );
            }
            continue;
        }
        if params.parameter_affects_presentation(ramp.param_id) {
            presentation_affected = true;
        }
        let stop_at = input
            .iter()
            .filter(|ev| {
                ev.param_id == ramp.param_id
                    && ev.start_offset > 0
                    && i64::from(ev.start_offset) < nf
            })
            .map(|ev| {
                #[allow(clippy::cast_sign_loss)]
                {
                    ev.start_offset as u32
                }
            })
            .min()
            .unwrap_or(num_frames);
        let seg_end = ramp.remaining_frames.min(stop_at);
        if seg_end > 0 {
            let frac = (f64::from(seg_end) / f64::from(ramp.remaining_frames)).clamp(0.0, 1.0);
            let seg_start_val = ramp.current_val;
            let seg_end_val = seg_start_val + (ramp.target_val - seg_start_val) * frac;
            record_track(
                tracker,
                ramp.param_id,
                0,
                seg_end,
                seg_start_val,
                seg_end_val,
            );
            // The emitter subtracts the segment being emitted from this count.
            let remaining_budget = len_u32(total_active - i + input.len());
            emit_ramp_segment(
                events,
                automation,
                ramp.param_id,
                0,
                seg_end,
                seg_start_val,
                seg_end_val,
                remaining_budget,
                stop_at != num_frames && seg_end == stop_at,
            );
            ramp.current_val = seg_end_val;
            ramp.remaining_frames -= seg_end;
        }
        if stop_at == num_frames && ramp.remaining_frames > 0 {
            active_ramps[keep] = ramp;
            keep += 1;
        }
    }
    active_ramps.truncate(keep);

    // Step B: process explicit parameter events delivered for this slice.
    for (idx, ev) in input.iter().enumerate() {
        let has_start = ev.flags & AU_PARAM_EVENT_HAS_START_VALUE != 0;
        if params.parameter_affects_presentation(ev.param_id) {
            presentation_affected = true;
        }

        let start = i64::from(ev.start_offset);
        let dur = i64::from(ev.duration_frames);
        let end = start + dur;

        if ev.duration_frames == 0 || end <= 0 {
            // Instant step, or a ramp that already completed before this block (snap at 0).
            #[allow(clippy::cast_sign_loss)]
            let offset = if ev.duration_frames == 0 {
                ev.start_offset as u32
            } else {
                0
            };
            let value = f64::from(ev.end_value);
            events.push(Event::new(
                offset,
                EventBody::ParamChange {
                    id: ev.param_id,
                    value,
                },
            ));
            active_ramps.retain(|r| r.param_id != ev.param_id);
            record_track(tracker, ev.param_id, offset, offset, value, value);
            continue;
        }
        if start >= nf {
            // Ramp begins in a future block; host delivers it there.
            continue;
        }

        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let clipped_start = start.max(0) as u32;
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let clipped_end = end.min(nf) as u32;

        // End this ramp cleanly if a later event in the same slice replaces
        // the same parameter before `clipped_end`.
        let next_override = input[idx + 1..]
            .iter()
            .filter(|later| {
                later.param_id == ev.param_id
                    && i64::from(later.start_offset) >= start
                    && i64::from(later.start_offset) < nf
                    && i64::from(later.start_offset) <= i64::from(clipped_end)
            })
            .map(|later| {
                #[allow(clippy::cast_sign_loss)]
                {
                    later.start_offset.max(0) as u32
                }
            })
            .min();
        let effective_end = next_override.unwrap_or(clipped_end);
        let seg_len = effective_end.saturating_sub(clipped_start);
        if seg_len == 0 {
            active_ramps.retain(|r| r.param_id != ev.param_id);
            continue;
        }

        let (seg_start_val, seg_end_val) = if has_start {
            let s = f64::from(ev.start_value);
            let e = f64::from(ev.end_value);
            #[allow(clippy::cast_precision_loss)]
            let d = dur as f64;
            #[allow(clippy::cast_precision_loss)]
            let t0 = (i64::from(clipped_start) - start) as f64 / d;
            #[allow(clippy::cast_precision_loss)]
            let t1 = (i64::from(effective_end) - start) as f64 / d;
            (s + (e - s) * t0, s + (e - s) * t1)
        } else {
            // AUv3 carries target + duration only: derive slope linearly from
            // the parameter's exact interpolated value at `clipped_start`.
            let cur = value_at(tracker, ev.param_id, clipped_start);
            #[allow(clippy::cast_precision_loss)]
            let remaining = (end - i64::from(clipped_start)) as f64;
            let frac = (f64::from(seg_len) / remaining).clamp(0.0, 1.0);
            (cur, cur + (f64::from(ev.end_value) - cur) * frac)
        };
        record_track(
            tracker,
            ev.param_id,
            clipped_start,
            effective_end,
            seg_start_val,
            seg_end_val,
        );

        // Retain AUv3 ramps that extend past this slice (and are not
        // superseded within this slice) so the next slice finishes the tail
        // even if the host does not re-deliver the event. Never drop a
        // continuation silently: report `AU_PROCESS_QUEUE_FULL` on overflow.
        if !has_start && end > nf && next_override.is_none() {
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let remaining_frames = (end - nf).min(i64::from(u32::MAX)) as u32;
            if !upsert_active_ramp(
                active_ramps,
                ActiveAuRamp {
                    param_id: ev.param_id,
                    current_val: seg_end_val,
                    target_val: f64::from(ev.end_value),
                    remaining_frames,
                },
            ) {
                return (AU_PROCESS_QUEUE_FULL, presentation_affected);
            }
        } else {
            active_ramps.retain(|r| r.param_id != ev.param_id);
        }

        emit_ramp_segment(
            events,
            automation,
            ev.param_id,
            clipped_start,
            effective_end,
            seg_start_val,
            seg_end_val,
            len_u32(input.len() - idx),
            next_override.is_some(),
        );
    }

    (AU_PROCESS_OK, presentation_affected)
}

pub(crate) unsafe extern "C" fn cb_process<P: PluginExport>(
    ctx: *mut c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    num_frames: u32,
    events: *const AuMidiEvent,
    num_events: u32,
    events2: *const AuMidi2Event,
    num_events2: u32,
    param_events: *const AuParamEvent,
    num_param_events: u32,
    transport_ptr: *const AuTransportSnapshot,
) {
    // SAFETY: Every argument is forwarded unchanged from the shim's render call, which guarantees
    // `cb_process_impl`'s contract (live `ctx`, channel pointer arrays sized to the channel counts,
    // each buffer `num_frames` long, event pointers null or sized to their counts).
    unsafe {
        let _ = cb_process_impl::<P>(
            ctx,
            inputs,
            outputs,
            num_input_channels,
            num_output_channels,
            num_frames,
            AuProcessInput::Legacy {
                midi: events,
                midi_len: num_events,
                ump: events2,
                ump_len: num_events2,
            },
            AuParamInput::V1(RawEventSpan::new(param_events, num_param_events, 0)),
            None,
            transport_ptr,
        );
    }
}

pub(crate) unsafe extern "C" fn cb_process_native<P: PluginExport>(
    ctx: *mut c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    num_frames: u32,
    events: *const AuNativeEvent,
    num_events: u32,
    input_overflow: u32,
    param_events: *const AuParamEvent,
    num_param_events: u32,
    param_overflow: u32,
    transport_ptr: *const AuTransportSnapshot,
) -> u32 {
    // SAFETY: Arguments forwarded unchanged from the shim's render call, which meets
    // `cb_process_impl`'s contract.
    unsafe {
        cb_process_impl::<P>(
            ctx,
            inputs,
            outputs,
            num_input_channels,
            num_output_channels,
            num_frames,
            AuProcessInput::Native(RawEventSpan::new(events, num_events, input_overflow)),
            AuParamInput::V1(RawEventSpan::new(
                param_events,
                num_param_events,
                param_overflow,
            )),
            None,
            transport_ptr,
        )
    }
}

pub(crate) unsafe extern "C" fn cb_process_native_v11<P: PluginExport>(
    ctx: *mut c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    input_bus_active: u32,
    output_bus_active: u32,
    num_frames: u32,
    events: *const AuNativeEvent,
    num_events: u32,
    input_overflow: u32,
    param_events: *const AuParamEvent,
    num_param_events: u32,
    param_overflow: u32,
    transport_ptr: *const AuTransportSnapshot,
) -> u32 {
    // SAFETY: Arguments forwarded unchanged from the shim's render call, which meets
    // `cb_process_impl`'s contract.
    unsafe {
        cb_process_impl::<P>(
            ctx,
            inputs,
            outputs,
            num_input_channels,
            num_output_channels,
            num_frames,
            AuProcessInput::Native(RawEventSpan::new(events, num_events, input_overflow)),
            AuParamInput::V1(RawEventSpan::new(
                param_events,
                num_param_events,
                param_overflow,
            )),
            Some((input_bus_active, output_bus_active)),
            transport_ptr,
        )
    }
}

pub(crate) unsafe extern "C" fn cb_process_native_v13<P: PluginExport>(
    ctx: *mut c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    input_bus_active: u32,
    output_bus_active: u32,
    num_frames: u32,
    events: *const AuNativeEvent,
    num_events: u32,
    input_overflow: u32,
    param_events: *const AuParamEventV2,
    num_param_events: u32,
    param_overflow: u32,
    transport_ptr: *const AuTransportSnapshot,
) -> u32 {
    // SAFETY: Arguments forwarded unchanged from the shim's render call, which meets
    // `cb_process_impl`'s contract.
    unsafe {
        cb_process_impl::<P>(
            ctx,
            inputs,
            outputs,
            num_input_channels,
            num_output_channels,
            num_frames,
            AuProcessInput::Native(RawEventSpan::new(events, num_events, input_overflow)),
            AuParamInput::V2(RawEventSpan::new(
                param_events,
                num_param_events,
                param_overflow,
            )),
            Some((input_bus_active, output_bus_active)),
            transport_ptr,
        )
    }
}

fn reset_output_events<P: PluginExport>(audio: &mut AuAudio<P>) {
    audio
        .native_output_drain
        .clear_block(&mut audio.output_events);
    audio.ump_drain_cursor = UmpDrainCursor::HEAD;
    audio.midi_drain_cursor = NthCursor::HEAD;
    audio.sysex_drain_cursor = NthCursor::HEAD;
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
unsafe fn cb_process_impl<P: PluginExport>(
    ctx: *mut c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    num_frames: u32,
    input: AuProcessInput,
    param_input: AuParamInput,
    bus_active: Option<(u32, u32)>,
    transport_ptr: *const AuTransportSnapshot,
) -> u32 {
    let nf = num_frames as usize;
    let mut process_status = AU_PROCESS_OK;
    if ctx.is_null() || (outputs.is_null() && num_output_channels > 0) {
        return AU_PROCESS_INVALID;
    }
    // SAFETY: `ctx` is non-null (checked above), so it is this wrapper's live instance.
    let (latch, process_mode) = unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        (&inst.panic_latch, load_render_mode(&inst.render_mode))
    };
    // SAFETY: `ctx` is the live instance and only a shared reference is formed; per-block state
    // goes through `try_enter` cells. Each `outputs.add(ch)` stays below `num_output_channels`, and
    // each non-null channel holds `num_frames` samples. Every event slice is built only after its
    // pointer was null-checked against a non-zero length, and `transport_ptr` is read only when
    // non-null.
    let ok = run_audio_block_latched_for_mode::<P, ()>(latch, "AU", process_mode, || unsafe {
        // Shared `&AuInstance` (never a whole-struct `&mut`) - the audio
        // scratch is reached through its ownership cell, so a concurrent
        // host-thread `&*ctx` (param reads, GUI) can't alias us.
        let inst = &*ctx.cast::<AuInstance<P>>();
        let num_frames = nf;

        // Strictly wait-free audio entry: if a misbehaving host overlaps a
        // main-thread lifecycle call with render, return `AU_PROCESS_INVALID`
        // (the shared error tail zeroes outputs) so the shim skips output-event
        // draining (which would otherwise re-emit the previous block's MIDI/SysEx).
        let Some(mut audio) = inst.audio.try_enter() else {
            process_status = AU_PROCESS_INVALID;
            return;
        };

        let _render_signals = inst.render_signals.enter();

        // Host called render before AU initialized us - sample rate
        // and smoothers haven't been primed. Zero outputs and bail. Same
        // after a panic until the next prepare (plugin state unknown).
        if !audio.prepared || inst.panic_latch.is_failed() {
            zero_raw_outputs(outputs, num_output_channels, num_frames);
            audio.event_list.clear();
            // Clear last block's output too: the shim drains
            // `output_*_count` unconditionally after every render, so
            // leaving these would re-deliver the previous block's
            // MIDI/SysEx (duplicated note-ons, stuck notes).
            reset_output_events(&mut audio);
            // Not prepared: discard any host-queued `SysEx`, recycling the
            // buffers so the queue can't accumulate stale messages.
            while let Some(slot) = inst.sysex_ready.pop() {
                let _ = inst.sysex_free.push(slot);
            }
            return;
        }

        // Start the output transaction before any author-controlled state or
        // DSP can panic. `clear` preserves the preceding delivery status for
        // this block to inspect; clearing the old overflow ensures a failed
        // current block cannot inherit an earlier block's staging failure.
        reset_output_events(&mut audio);

        // Strictly wait-free plugin entry: an uncontended `Acquire`, never
        // parking the audio thread. If a misbehaving host overlaps a
        // main-thread callback with render, zero outputs and bail cleanly.
        let Some(mut plugin) = inst.plugin.try_enter() else {
            zero_raw_outputs(outputs, num_output_channels, num_frames);
            return;
        };

        // Resolve contention before translating this slice's fresh events.
        apply_pending_reset(inst, &mut audio, &mut *plugin);

        // Arm `AudioProcessEnter` strictly when real audio rendering starts (wait-free,
        // zero allocations/locks) so AU validation/scanners or idle `AudioUnitInitialize`
        // never leave behind stale `audio_process_enter` sentinels.
        if !inst.processing.load(Ordering::Relaxed) && !inst.processing.swap(true, Ordering::AcqRel)
        {
            inst.diagnostics.request_arm_audio_process();
        }

        // Apply any pending state-load before per-block work so the
        // plugin sees consistent params and extra state for the
        // entire block. See `pending_state` field comment for the
        // queue-overflow policy.
        inst.pending_state.record_audio_block();
        // The shared rejection signal uses this instance's deferred render wake.
        apply_queued_state(&mut *plugin, &inst.pending_state);

        // Paranoid allocation check (the `rt-paranoid` feature): guard the
        // wrapper's per-block glue - event conversion, transport, process,
        // output encode, snapshot publish - as well as the plugin. Placed
        // after the state-load apply above, since `load_state` legitimately
        // allocates, and skipped in `ProcessMode::Offline`, where freewheeling
        // plugins are permitted to allocate. No-op and zero-sized when the
        // feature is off.
        let _rt = (!process_mode.is_offline()).then(RtSection::enter);

        // One reborrow of the scratch so the disjoint fields below (event
        // list, assembler, sub-block scratch, output events, build scratch)
        // can be borrowed simultaneously - the guard's `Deref` can't
        // split-borrow.
        let scr = &mut *audio;
        let _block_timing =
            latch.begin_audio_block_timing_for_mode(num_frames, scr.sample_rate, process_mode);
        if inst.render_catalog.adopt_if_updated(&mut scr.catalog) {
            inst.render_signals.mark();
        }

        // Start the block's event list fresh, then drain any `SysEx` the
        // host queued through `MusicDeviceSysEx` (the shim's `au_v2_sysex`
        // → `cb_au_push_sysex_input`). That callback may run on any host
        // thread, so it queues rather than touching this scratch: pop each
        // recycled buffer, copy its bytes into the pre-allocated event
        // pool, return the buffer to the free list. Lock-free, no alloc or
        // free on the audio thread. AU v3 `SysEx` arrives in-line via
        // `events2` below instead.
        scr.event_list.clear();
        scr.event_list.clear_overflow();
        drain_sysex_input(&inst.sysex_ready, &inst.sysex_free, &mut scr.event_list);
        scr.sysex_assembler.reset();
        match input {
            AuProcessInput::Legacy {
                midi,
                midi_len,
                ump,
                ump_len,
            } => {
                if !midi.is_null() && midi_len > 0 {
                    for ev in slice::from_raw_parts(midi, midi_len as usize) {
                        if let Some(body) = decode_short_message(ev.status, ev.data1, ev.data2) {
                            scr.event_list.push(Event::new(ev.sample_offset, body));
                        }
                    }
                }
                if !ump.is_null() && ump_len > 0 {
                    for ev in slice::from_raw_parts(ump, ump_len as usize) {
                        if let Some(body) = decode_ump_channel_voice_2(ev.words) {
                            scr.event_list.push(Event::new(ev.sample_offset, body));
                        }
                    }
                }
            }
            AuProcessInput::Native(span) => {
                let slice = match span.as_slice() {
                    Ok(slice) => slice,
                    Err(status) => {
                        process_status = status;
                        return;
                    }
                };
                for event in slice {
                    let status = push_native_input::<P>(
                        &mut scr.event_list,
                        &mut scr.sysex_assembler,
                        event,
                        len_u32(num_frames),
                    );
                    if status != AU_PROCESS_OK {
                        process_status = status;
                        return;
                    }
                }
            }
        }

        // Ramp staging can read the current parameter for its starting value.
        // Capture the async edit cutoff before staging makes any such read.
        scr.feedback_epoch.edits = inst.current_edit_seq();
        let mut presentation_affected = false;
        let mut staged_v2_ramps = false;
        let mut exact_ramp_boundaries = false;
        let mut exact_step_boundaries = false;
        let (steps, ramps) = match &param_input {
            AuParamInput::V1(span) => {
                let pe_slice = match span.as_slice() {
                    Ok(slice) => slice,
                    Err(status) => {
                        process_status = status;
                        return;
                    }
                };
                for pe in pe_slice {
                    if pe.sample_offset >= len_u32(num_frames) {
                        process_status = AU_PROCESS_INVALID;
                        return;
                    }
                    if inst.params_arc.parameter_affects_presentation(pe.param_id) {
                        presentation_affected = true;
                    }
                    scr.event_list.push(Event::new(
                        pe.sample_offset,
                        EventBody::ParamChange {
                            id: pe.param_id,
                            value: f64::from(pe.value),
                        },
                    ));
                }
                (pe_slice, &[][..])
            }
            AuParamInput::V2(span) => {
                let pe_slice = match span.as_slice() {
                    Ok(slice) => slice,
                    Err(status) => {
                        process_status = status;
                        return;
                    }
                };
                if !pe_slice.is_empty() || !scr.active_ramps.is_empty() {
                    exact_ramp_boundaries = !scr.active_ramps.is_empty()
                        || pe_slice.iter().any(|event| event.duration_frames != 0);
                    exact_step_boundaries = pe_slice.iter().any(|event| {
                        event.start_offset > 0 && event.flags & AU_PARAM_EVENT_EXACT_OFFSET != 0
                    });
                    // Stage ramp mutations into `active_ramps_scratch` and commit
                    // only after input staging succeeds so a rejected slice never
                    // loses in-flight multi-slice AUv3 ramps.
                    scr.active_ramps_scratch.clear();
                    scr.active_ramps_scratch
                        .extend_from_slice(&scr.active_ramps);
                    let (status, affected) = push_param_events_v2(
                        &mut scr.event_list,
                        inst.params_arc.as_ref(),
                        inst.automation,
                        pe_slice,
                        len_u32(num_frames),
                        &mut scr.active_ramps_scratch,
                        &mut scr.param_tracker,
                    );
                    presentation_affected |= affected;
                    if status != AU_PROCESS_OK {
                        process_status = status;
                        return;
                    }
                    staged_v2_ramps = true;
                }
                (&[][..], pe_slice)
            }
        };
        if scr.event_list.overflow().is_some() {
            process_status = AU_PROCESS_QUEUE_FULL;
            return;
        }

        scr.event_list.ensure_sorted_by_offset();

        // Build AudioBuffer from raw pointers, reusing the per-instance scratch.
        debug_assert!(
            num_frames <= scr.max_block_size,
            "host violated AU contract: render() got {num_frames} frames \
             but kAudioUnitProperty_MaximumFramesPerSlice declared max {}",
            scr.max_block_size
        );
        // Fail safe in release: `scratch` is only pre-grown to
        // `max_block_size` (in `cb_reset`), so a host rendering more frames
        // than it declared - or after changing the max without
        // reinitializing - would make `scratch.build` grow on demand (heap
        // alloc + memcpy) on the audio thread, exactly the RT violation the
        // wrapper otherwise avoids. Report an invalid render instead of
        // allocating; the shared error tail below zeroes the outputs.
        if num_frames > scr.max_block_size {
            scr.event_list.clear();
            // Clear last block's output too: the shim drains
            // `output_*_count` unconditionally after every render, so
            // leaving these would re-deliver the previous block's
            // MIDI/SysEx (duplicated note-ons, stuck notes).
            reset_output_events(scr);
            process_status = AU_PROCESS_INVALID;
            return;
        }

        // Input slice is accepted: commit staged multi-slice ramp state and
        // advance per-parameter edit sequences for explicit host param events
        // so stale queued feedback from earlier blocks cannot undo them.
        if staged_v2_ramps {
            std::mem::swap(&mut scr.active_ramps, &mut scr.active_ramps_scratch);
        }
        for pe in steps {
            inst.accept_automation(pe.param_id);
        }
        for pe in ramps {
            if i64::from(pe.start_offset) < i64::from(len_u32(num_frames)) {
                inst.accept_automation(pe.param_id);
            }
        }
        scr.feedback_epoch.automation = inst.current_edit_seq();
        let bus_routing = build_single_sidechain_bus_routing(
            inst.input_bus_count,
            inst.output_bus_count,
            num_input_channels,
            num_output_channels,
            inst.sidechain_channels,
            bus_active,
        );

        let transport = if transport_ptr.is_null() {
            TransportInfo::default()
        } else {
            build_transport_info(&*transport_ptr, scr.sample_rate)
        };
        inst.transport_slot.write(&transport);

        run_c_abi_audio_block(&mut CAbiAudioBlock {
            plugin: &mut *plugin,
            params: inst.params_arc.as_ref(),
            scratch: &mut scr.scratch,
            inputs,
            outputs,
            num_input_channels,
            num_output_channels,
            num_frames: len_u32(num_frames),
            event_list: &scr.event_list,
            sub_event_scratch: &mut scr.sub_event_scratch,
            output_events: &mut scr.output_events,
            transport,
            sample_rate: scr.sample_rate,
            process_mode,
            catalog: &scr.catalog,
            automation: if (exact_ramp_boundaries || exact_step_boundaries)
                && matches!(inst.automation, Automation::BlockSplit { .. })
            {
                // Preserve scheduled AUv2 steps and the boundaries emitted
                // by the ramp generator, which spaces intermediate points itself.
                Automation::BlockSplit { min: 1 }
            } else {
                inst.automation
            },
            bus_routing,
        });
        if exact_ramp_boundaries && matches!(inst.automation, Automation::BlockSplit { .. }) {
            for event in scr
                .event_list
                .iter()
                .filter(|event| event.sample_offset == len_u32(num_frames))
            {
                if let EventBody::ParamChange { id, value } = event.body {
                    inst.params_arc.set_plain(id, value);
                }
            }
        }
        if inst
            .delay
            .observe_and_signal_no_wake(plugin.latency(), plugin.tail(), &inst.host_queue)
        {
            inst.render_signals.mark();
        }
        if presentation_affected {
            inst.host_queue.signal_no_wake(HostSignal::PRESENTATION);
            inst.render_signals.mark();
        }
    })
    .is_some();
    if !ok {
        // SAFETY: `ctx` was null-checked on entry and points to the live instance.
        if let Some(mut audio) = unsafe { &*ctx.cast::<AuInstance<P>>() }.audio.try_enter() {
            let scr = &mut *audio;
            scr.native_output_drain.abort(&mut scr.output_events);
        }
        process_status = AU_PROCESS_INVALID;
    }
    if !ok || process_status != AU_PROCESS_OK {
        // SAFETY: `outputs` holds `num_output_channels` channel pointers, each `nf` frames long or
        // null (the shim's render contract), and `zero_raw_outputs` skips null entries.
        unsafe { zero_raw_outputs(outputs, num_output_channels, nf) };
    }
    process_status
}

/// Test-only smoke helper for the `rt-paranoid` CI gate: drives a few
/// real process blocks through this wrapper's per-block glue via the
/// shared `cb_process` body (null events / param events / transport,
/// small stereo buffers), returning the steady-state audio-thread
/// allocation count (0 = clean). Vacuously 0 unless the `rt-paranoid`
/// feature installs the checking allocator. Not public API.
#[doc(hidden)]
#[must_use]
pub fn rt_paranoid_smoke<P: PluginExport>() -> u32 {
    const FRAMES: u32 = 512;
    const CH: u32 = 2;
    let frames = FRAMES as usize;
    // SAFETY: constructs, drives, and destroys its own instance; all
    // pointers below outlive each `cb_process` call, buffers sized to
    // `FRAMES`, and the event / param / transport pointers are null
    // (which `cb_process` tolerates).
    unsafe {
        let ctx = cb_create_with_sink::<P>(std::ptr::null());
        cb_reset::<P>(ctx, 48_000.0, FRAMES);

        let in_left = vec![0.5f32; frames];
        let in_right = vec![0.5f32; frames];
        let mut out_left = vec![0f32; frames];
        let mut out_right = vec![0f32; frames];
        let in_ptrs: [*const f32; 2] = [in_left.as_ptr(), in_right.as_ptr()];
        let mut out_ptrs: [*mut f32; 2] = [out_left.as_mut_ptr(), out_right.as_mut_ptr()];

        let mut count = 0;
        for _ in 0..3 {
            let ((), n) = audit(|| {
                cb_process::<P>(
                    ctx,
                    in_ptrs.as_ptr(),
                    out_ptrs.as_mut_ptr(),
                    CH,
                    CH,
                    FRAMES,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                );
            });
            count = n;
        }

        assert!(
            out_left.iter().any(|s| s.abs() > 0.0),
            "au smoke: process did not run (output stayed zero)"
        );
        cb_destroy::<P>(ctx);
        count
    }
}

pub(crate) unsafe extern "C" fn cb_param_count<P: PluginExport>(ctx: *mut c_void) -> u32 {
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live; only a shared reference is
    // formed.
    unsafe {
        unlatched::<P, u32>(ctx, "param_count", 0, |inst| {
            len_u32(catalog::control_snapshot(ctx, &inst.exposed).len())
        })
    }
}

pub(crate) unsafe extern "C" fn cb_param_get_value<P: PluginExport>(
    ctx: *mut c_void,
    id: u32,
) -> f64 {
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live; parameter reads are atomic
    // through `params_arc`.
    unsafe {
        unlatched::<P, f64>(ctx, "param_get_value", 0.0, |inst| {
            inst.params_arc.get_plain(id).unwrap_or(0.0)
        })
    }
}

pub(crate) unsafe extern "C" fn cb_param_set_value<P: PluginExport>(
    ctx: *mut c_void,
    id: u32,
    value: f64,
) {
    // The write goes through atomics and `edit_param`'s sequence slot.
    // SAFETY: `latched` null-checks `ctx`; otherwise it is the live instance.
    unsafe {
        latched::<P, ()>(ctx, "AU param_set_value", (), |inst| {
            let off_ui_active = inst.is_active() && !inst.is_ui_thread();
            // Process feedback is already committed on the UI thread. Replaying
            // its host echo here could overwrite a host edit after the drain
            // checked its sequence. Skip the TLS echo check off the UI thread.
            if off_ui_active || !crate::gui::take_feedback_echo(ctx, id, value) {
                inst.edit_param(id, || inst.params_arc.set_plain(id, value));
            }
            if inst.params_arc.parameter_affects_presentation(id) {
                if off_ui_active {
                    // Audio-thread writes (shim bypass, AUv2 AudioUnitSetParameter /
                    // AudioUnitScheduleParameters) must not invoke libdispatch wakes
                    // inline; the active 30 Hz render timer drains `render_signals`.
                    inst.host_queue.signal_no_wake(HostSignal::PRESENTATION);
                    inst.render_signals.mark();
                } else {
                    inst.host_queue.signal(HostSignal::PRESENTATION);
                }
            }
        });
    }
}

pub(crate) unsafe extern "C" fn cb_param_format_value<P: PluginExport>(
    ctx: *mut c_void,
    id: u32,
    value: f64,
    out: *mut c_char,
    out_len: u32,
) -> u32 {
    let body = |inst: &AuInstance<P>| {
        if let Some(snapshot) = catalog::scoped_snapshot(ctx, &inst.exposed)
            && let Some(label) = snapshot.choice_label(id, value)
        {
            if out.is_null() || out_len == 0 {
                return 0;
            }
            // SAFETY: `out` is non-null with `out_len > 0` and `copy_c_str` writes at most
            // `out_len` bytes.
            return len_u32(unsafe { copy_c_str(out, out_len as usize, label) });
        }
        // SAFETY: `format_param_to_c_buf` null-checks `out` against `out_len` before writing.
        unsafe { format_param_to_c_buf(inst.params_arc.as_ref(), id, value, out, out_len) }
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, u32>(ctx, "format_value", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_param_parse_value<P: PluginExport>(
    ctx: *mut c_void,
    id: u32,
    text: *const c_char,
    out_plain: *mut f64,
) -> i32 {
    let body = |inst: &AuInstance<P>| {
        // SAFETY: `parse_param_from_c_str` null-checks `text` and `out_plain`.
        unsafe { parse_param_from_c_str(inst.params_arc.as_ref(), id, text, out_plain) }
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, i32>(ctx, "parse_value", 0, body) }
}

pub(crate) unsafe extern "C" fn cb_state_save<P: PluginExport>(
    ctx: *mut c_void,
    out_data: *mut *mut u8,
    out_len: *mut u32,
) {
    if out_data.is_null() || out_len.is_null() {
        return;
    }
    // SAFETY: Both out-pointers are non-null (checked above) and the shim's locals.
    unsafe {
        *out_data = std::ptr::null_mut();
        *out_len = 0;
    }
    let body = |inst: &AuInstance<P>| {
        // SAFETY: `malloc`/`free` are the C allocator pair the shim returns through
        // `cb_state_free`.
        if let Some((ptr, len)) = unsafe {
            save_state_to_host_buf(
                &inst.plugin,
                &inst.params_arc,
                &inst.snapshot,
                &inst.pending_state,
                inst.plugin_id_hash,
                false,
                malloc,
                free,
            )
        } {
            // SAFETY: Both out-pointers are non-null (checked above) and writable.
            unsafe {
                *out_data = ptr;
                *out_len = len;
            }
        }
    };
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live.
    unsafe { unlatched::<P, ()>(ctx, "save_state", (), body) };
}

/// # Safety
/// `ctx` is null or a live `AuInstance<P>`; when `data` is non-null it points
/// to `len` readable bytes for this call.
unsafe fn load_state_slice<P: PluginExport>(
    ctx: *mut c_void,
    action: &str,
    data: *const u8,
    len: u32,
    decode: impl FnOnce(
        &AuInstance<P>,
        &[u8],
    ) -> Option<(
        state::DeserializedState,
        state::ParamsBackup,
        state::StateContext,
    )>,
) -> i32 {
    if data.is_null() || len == 0 {
        return 0;
    }
    let body = |inst: &AuInstance<P>| {
        // SAFETY: `data` is non-null with `len > 0` (checked above) and holds `len` readable
        // bytes for this call.
        let blob = unsafe { slice::from_raw_parts(data, len as usize) };
        let Some((deserialized, backup, context)) = decode(inst, blob) else {
            return 0;
        };
        if !load_custom_state(inst, deserialized, &backup, context) {
            return 0;
        }
        if let Some(mut gui) = inst.gui.try_enter()
            && let Some(ref mut editor) = gui.editor
        {
            editor.state_changed();
        }
        1
    };
    // SAFETY: `latched` null-checks `ctx` and otherwise borrows the shim's live instance.
    // A panic mid-load trips the latch: params may be half-restored.
    unsafe { latched::<P, i32>(ctx, action, 0, body) }
}

pub(crate) unsafe extern "C" fn cb_state_load<P: PluginExport>(
    ctx: *mut c_void,
    data: *const u8,
    len: u32,
) -> i32 {
    // SAFETY: `ctx` and `data`/`len` follow `load_state_slice`'s contract.
    unsafe {
        load_state_slice::<P>(ctx, "AU load_state", data, len, |inst, blob| {
            load_state_from_host_slice_with_context::<P>(
                blob,
                inst.plugin_id_hash,
                state::PluginFormat::Au,
                Some("truce_state"),
                &inst.params_arc,
            )
        })
    }
}

pub(crate) unsafe extern "C" fn cb_legacy_state_key_count<P: PluginExport>(
    ctx: *mut c_void,
) -> u32 {
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live; only a shared reference is
    // formed.
    unsafe {
        unlatched::<P, u32>(ctx, "legacy_state_key_count", 0, |inst| {
            len_u32(inst.legacy_key_cstrings.len())
        })
    }
}

pub(crate) unsafe extern "C" fn cb_legacy_state_key_at<P: PluginExport>(
    ctx: *mut c_void,
    index: u32,
) -> *const c_char {
    // SAFETY: `ctx` is null-checked by `unlatched` and otherwise live. The returned pointer
    // borrows a `CString` owned by the instance, valid until `destroy`.
    unsafe {
        unlatched::<P, *const c_char>(ctx, "legacy_state_key_at", std::ptr::null(), |inst| {
            inst.legacy_key_cstrings
                .get(index as usize)
                .map_or(std::ptr::null(), |k| k.as_ptr())
        })
    }
}

/// Bytes found under a legacy `ClassInfo` key (moose's own entry was
/// absent): offer them to the plugin's `migrate_state` hook and ride
/// the normal restore pipeline on acceptance. Returns 1 when the
/// plugin translated the bytes, 0 when it didn't recognize them.
pub(crate) unsafe extern "C" fn cb_state_load_foreign<P: PluginExport>(
    ctx: *mut c_void,
    key: *const c_char,
    data: *const u8,
    len: u32,
) -> i32 {
    if key.is_null() {
        return 0;
    }
    let decode = |inst: &AuInstance<P>, bytes: &[u8]| {
        // SAFETY: `key` is non-null (checked above) and NUL-terminated for this call.
        let key = unsafe { CStr::from_ptr(key) }.to_str().ok()?;
        let (deserialized, backup) = load_foreign_state_from_host_slice::<P>(
            state::PluginFormat::Au,
            Some(key),
            bytes,
            &inst.params_arc,
        )?;
        Some((deserialized, backup, state::StateContext::Unknown))
    };
    // SAFETY: `ctx` and `data`/`len` follow `load_state_slice`'s contract.
    unsafe { load_state_slice::<P>(ctx, "AU migrate_state", data, len, decode) }
}

fn report_state_load_rejected(err: &state::StateLoadError) -> bool {
    eprintln!("[moose AU] state load rejected by load_state: {err}");
    moose_core::diagnostics::record_error("state.load_rejected", &err.to_string());
    false
}

/// Custom part of an AU state load, through the render-thread queue (AU has
/// no trusted stopped signal). `false`: the plugin's `load_state` rejected
/// it and params and `#[persist]` were put back; report the error.
pub(crate) fn load_custom_state<P: PluginExport>(
    inst: &AuInstance<P>,
    deserialized: state::DeserializedState,
    backup: &state::ParamsBackup,
    context: state::StateContext,
) -> bool {
    // Fast-path only when the adapter explicitly confirmed this instance is
    // inactive (v13 `create_with_sink` / `cb_set_active(0)`). Legacy
    // `cb_create` instances stay `LIFECYCLE_UNKNOWN` and always queue.
    if inst.is_known_inactive() {
        let _lifecycle = inst
            .lifecycle_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if inst.is_known_inactive() {
            return apply_or_queue_state_with_context(
                &inst.plugin,
                &*inst.params_arc,
                &inst.snapshot,
                &inst.pending_state,
                deserialized,
                backup,
                true,
                context,
            )
            .map_or_else(|e| report_state_load_rejected(&e), |()| true);
        }
    }

    match apply_or_queue_state_with_context(
        &inst.plugin,
        &*inst.params_arc,
        &inst.snapshot,
        &inst.pending_state,
        deserialized,
        backup,
        false,
        context,
    ) {
        Ok(()) => {
            // If `cb_set_active(0)` raced while we were queuing or waiting,
            // drain any stranded `pending_state` now under `lifecycle_lock`.
            if inst.is_known_inactive() {
                let _lifecycle = inst
                    .lifecycle_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if inst.is_known_inactive() {
                    let mut plugin = enter_plugin(&inst.plugin);
                    if let Some(Err(e)) =
                        finish_queued_state(&mut *plugin, &inst.pending_state, |_| {})
                    {
                        return report_state_load_rejected(&e);
                    }
                }
            }
            true
        }
        Err(e) => report_state_load_rejected(&e),
    }
}

pub(crate) fn build_transport_info(t: &AuTransportSnapshot, sample_rate: f64) -> TransportInfo {
    if t.valid == 0 {
        return TransportInfo::default();
    }

    let flags = t.valid;
    let granular = flags & MOOSE_AU_TRANSPORT_GRANULAR_MASK != 0;
    let has_beat_tempo = flags & MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO != 0;
    let has_musical_time = flags & MOOSE_AU_TRANSPORT_VALID_MUSICAL_TIME != 0;
    let has_transport_state = flags & MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE != 0;
    let has_sample_time = flags & MOOSE_AU_TRANSPORT_VALID_SAMPLE_TIME != 0;
    let has_sr = sample_rate.is_finite() && sample_rate > 0.0;

    let mut validity = TransportValidity::empty();

    if granular {
        if has_beat_tempo {
            if t.tempo.is_finite() && t.tempo > 0.0 {
                validity |= TransportValidity::TEMPO;
            }
            if t.position_beats.is_finite() {
                validity |= TransportValidity::BEAT_POSITION;
            }
        }
        if has_musical_time {
            if t.time_sig_num > 0 && t.time_sig_den > 0 {
                validity |= TransportValidity::TIME_SIGNATURE;
            }
            if t.bar_start_beats.is_finite() {
                validity |= TransportValidity::BAR_START;
            }
        }
        if has_transport_state {
            validity |= TransportValidity::PLAYING_STATE | TransportValidity::LOOP_ACTIVE;
            if flags & MOOSE_AU_TRANSPORT_HAS_RECORDING != 0 {
                validity |= TransportValidity::RECORDING_STATE;
            }
            if t.position_samples.is_finite() {
                validity |= TransportValidity::POSITION_SAMPLES;
                if has_sr {
                    validity |= TransportValidity::POSITION_SECONDS;
                }
            }
            if t.loop_start_beats.is_finite()
                && t.loop_end_beats.is_finite()
                && (t.loop_active != 0 || t.loop_end_beats > t.loop_start_beats)
            {
                validity |= TransportValidity::LOOP_RANGE;
            }
        } else if has_sample_time && t.position_samples.is_finite() {
            validity |= TransportValidity::POSITION_SAMPLES;
            if has_sr {
                validity |= TransportValidity::POSITION_SECONDS;
            }
        }
    } else {
        // Legacy shim/caller passing `valid == 1` without per-callback flags.
        validity |= TransportValidity::PLAYING_STATE | TransportValidity::LOOP_ACTIVE;
        if t.recording != 0 {
            validity |= TransportValidity::RECORDING_STATE;
        }
        if t.tempo.is_finite() && t.tempo > 0.0 {
            validity |= TransportValidity::TEMPO;
            if t.position_beats.is_finite() {
                validity |= TransportValidity::BEAT_POSITION;
            }
        }
        if t.time_sig_num > 0 && t.time_sig_den > 0 {
            validity |= TransportValidity::TIME_SIGNATURE;
            if t.bar_start_beats.is_finite() {
                validity |= TransportValidity::BAR_START;
            }
        }
        if t.position_samples.is_finite() {
            validity |= TransportValidity::POSITION_SAMPLES;
            if has_sr {
                validity |= TransportValidity::POSITION_SECONDS;
            }
        }
        if t.loop_start_beats.is_finite()
            && t.loop_end_beats.is_finite()
            && (t.loop_active != 0 || t.loop_end_beats > t.loop_start_beats)
        {
            validity |= TransportValidity::LOOP_RANGE;
        }
    }

    let position_seconds = if has_sr && validity.contains(TransportValidity::POSITION_SAMPLES) {
        t.position_samples / sample_rate
    } else {
        0.0
    };

    TransportInfo {
        playing: t.playing != 0,
        recording: t.recording != 0,
        tempo: t.tempo,
        // The two `as u8` casts are post-clamped to `0..=255`.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        time_sig_num: t.time_sig_num.clamp(0, i32::from(u8::MAX)) as u8,
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        time_sig_den: t.time_sig_den.clamp(0, i32::from(u8::MAX)) as u8,
        position_samples: sample_pos_i64(t.position_samples),
        position_seconds,
        position_beats: t.position_beats,
        bar_start_beats: t.bar_start_beats,
        bar_number: None,
        tempo_inc_per_sample: 0.0,
        loop_active: t.loop_active != 0,
        loop_start_beats: t.loop_start_beats,
        loop_end_beats: t.loop_end_beats,
        transport_changed: flags & MOOSE_AU_TRANSPORT_STATE_CHANGED != 0,
        validity,
    }
}

pub(crate) unsafe extern "C" fn cb_state_free(data: *mut u8, _len: u32) {
    // SAFETY: `data` is null or a buffer `cb_state_save` allocated with `malloc` and handed to the
    // shim, which returns it here once.
    unsafe {
        if !data.is_null() {
            free(data.cast::<c_void>());
        }
    }
}

#[cfg(test)]
mod transport_tests {
    use super::build_transport_info;
    use crate::ffi::{
        AuTransportSnapshot, MOOSE_AU_TRANSPORT_HAS_RECORDING, MOOSE_AU_TRANSPORT_STATE_CHANGED,
        MOOSE_AU_TRANSPORT_VALID_ANY, MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO,
        MOOSE_AU_TRANSPORT_VALID_MUSICAL_TIME, MOOSE_AU_TRANSPORT_VALID_SAMPLE_TIME,
        MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE,
    };
    use moose_core::events::TransportValidity;

    #[test]
    fn au_transport_preserves_independent_callback_validity_and_changed_flag() {
        // 1. No callbacks responded (`valid == 0`).
        let empty = build_transport_info(&AuTransportSnapshot::default(), 48_000.0);
        assert_eq!(empty.validity, TransportValidity::empty());
        assert!(!empty.transport_changed);

        // 2. Only `beatAndTempoProc` + render `mSampleTime` responded (no meter or transport state).
        let beat_only = AuTransportSnapshot {
            valid: MOOSE_AU_TRANSPORT_VALID_ANY
                | MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO
                | MOOSE_AU_TRANSPORT_VALID_SAMPLE_TIME,
            tempo: 132.0,
            position_beats: 4.5,
            position_samples: 24_000.0,
            ..AuTransportSnapshot::default()
        };
        let info = build_transport_info(&beat_only, 48_000.0);
        assert_eq!(info.valid_tempo(), Some(132.0));
        assert_eq!(info.valid_position_beats(), Some(4.5));
        assert_eq!(info.valid_position_samples(), Some(24_000));
        assert_eq!(info.valid_position_seconds(), Some(0.5));
        assert_eq!(info.valid_time_signature(), None);
        assert_eq!(info.valid_bar_start_beats(), None);
        assert_eq!(info.valid_bar_number(), None);
        assert_eq!(info.valid_loop_range(), None);
        assert!(!info.validity.contains(TransportValidity::PLAYING_STATE));
        assert!(!info.validity.contains(TransportValidity::LOOP_ACTIVE));
        assert_eq!(info.valid_playing(), None);
        assert_eq!(info.valid_loop_active(), None);

        // 3. Full AUv2 v2 / AUv3 callbacks including `HAS_RECORDING` and `STATE_CHANGED`.
        let full = AuTransportSnapshot {
            valid: MOOSE_AU_TRANSPORT_VALID_ANY
                | MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO
                | MOOSE_AU_TRANSPORT_VALID_MUSICAL_TIME
                | MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE
                | MOOSE_AU_TRANSPORT_HAS_RECORDING
                | MOOSE_AU_TRANSPORT_STATE_CHANGED,
            playing: 1,
            recording: 1,
            loop_active: 1,
            time_sig_num: 5,
            time_sig_den: 4,
            tempo: 110.0,
            position_samples: 96_000.0,
            position_beats: 10.0,
            bar_start_beats: 10.0,
            loop_start_beats: 5.0,
            loop_end_beats: 15.0,
        };
        let info_full = build_transport_info(&full, 48_000.0);
        assert!(info_full.playing);
        assert!(info_full.recording);
        assert!(info_full.loop_active);
        assert!(info_full.transport_changed);
        assert_eq!(info_full.valid_recording(), Some(true));
        assert_eq!(info_full.valid_tempo(), Some(110.0));
        assert_eq!(info_full.valid_time_signature(), Some((5, 4)));
        assert_eq!(info_full.valid_position_beats(), Some(10.0));
        assert_eq!(info_full.valid_bar_start_beats(), Some(10.0));
        assert_eq!(info_full.valid_loop_range(), Some((5.0, 15.0)));
        assert_eq!(info_full.valid_position_samples(), Some(96_000));
        assert_eq!(info_full.valid_position_seconds(), Some(2.0));
        assert!(info_full.validity.contains(
            TransportValidity::PLAYING_STATE
                | TransportValidity::RECORDING_STATE
                | TransportValidity::LOOP_ACTIVE
        ));
        assert_eq!(info_full.valid_playing(), Some(true));
        assert_eq!(info_full.valid_loop_active(), Some(true));

        // 3b. AUv2 legacy v1 `transportStateProc` reports playback/loop/samples
        // without `HAS_RECORDING` -> `PLAYING_STATE` valid, `RECORDING_STATE` unset.
        let v1_state = AuTransportSnapshot {
            valid: MOOSE_AU_TRANSPORT_VALID_ANY | MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE,
            playing: 1,
            recording: 0,
            loop_active: 0,
            position_samples: 48_000.0,
            ..AuTransportSnapshot::default()
        };
        let info_v1 = build_transport_info(&v1_state, 48_000.0);
        assert!(info_v1.playing);
        assert!(info_v1.validity.contains(TransportValidity::PLAYING_STATE));
        assert!(info_v1.validity.contains(TransportValidity::LOOP_ACTIVE));
        assert_eq!(info_v1.valid_playing(), Some(true));
        assert_eq!(info_v1.valid_loop_active(), Some(false));
        assert!(
            !info_v1
                .validity
                .contains(TransportValidity::RECORDING_STATE)
        );
        assert_eq!(info_v1.valid_recording(), None);

        // 4. Legacy `valid == 1` caller stays compatible without granular bits.
        let legacy = AuTransportSnapshot {
            valid: MOOSE_AU_TRANSPORT_VALID_ANY,
            playing: 1,
            tempo: 120.0,
            time_sig_num: 4,
            time_sig_den: 4,
            position_samples: 48_000.0,
            position_beats: 2.0,
            bar_start_beats: 0.0,
            ..AuTransportSnapshot::default()
        };
        let info_legacy = build_transport_info(&legacy, 48_000.0);
        assert_eq!(info_legacy.valid_tempo(), Some(120.0));
        assert_eq!(info_legacy.valid_time_signature(), Some((4, 4)));
        assert_eq!(info_legacy.valid_position_beats(), Some(2.0));
        assert_eq!(info_legacy.valid_bar_start_beats(), Some(0.0));
        assert_eq!(info_legacy.valid_loop_range(), None);
    }
}
