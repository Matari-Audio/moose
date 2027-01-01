//! `clap_plugin` lifecycle callbacks: init, activate, process start and stop, reset, main-thread work.

use crate::catalog_sync;
use crate::context_menu;
use crate::data::ClapPluginData;
use crate::data::HostOutPtr;
use crate::gui::editor_context;
use crate::ports::apply_port_activation;
use crate::ports::host_rescan_audio_ports;
use crate::track_info;
use crate::voice_info;
use crate::{run_latched_audio_callback, run_latched_main_callback, try_data_from_plugin};

use clap_sys::ext::latency::CLAP_EXT_LATENCY;
use clap_sys::ext::log::{CLAP_EXT_LOG, CLAP_LOG_ERROR};
use clap_sys::ext::params::CLAP_EXT_PARAMS;
use clap_sys::ext::state::CLAP_EXT_STATE;
use clap_sys::ext::tail::CLAP_EXT_TAIL;
use clap_sys::ext::thread_check::CLAP_EXT_THREAD_CHECK;
use clap_sys::ext::thread_pool::CLAP_EXT_THREAD_POOL;
use clap_sys::ext::track_info::{CLAP_EXT_TRACK_INFO, CLAP_EXT_TRACK_INFO_COMPAT};
use clap_sys::plugin::clap_plugin;
use moose_core::bus::BusConfig;
use moose_core::bus_routing::{BusActivation, BusRouting};
use moose_core::config::{AudioConfig, ProcessMode};
use moose_core::export::PluginExport;
use moose_core::host_queue::{HostSignal, HostSink, dispatch};
use moose_core::main_thread::MenuTarget;
use moose_core::plugin::{PreparationConfig, PreparationFrameBound};
use moose_core::rt::RtSection;
use moose_core::thread::MainThread;
use moose_core::wrapper::{
    enter_plugin, finish_queued_state, run_extern_callback_latched, run_extern_callback_with,
};
use moose_params::Params;
use std::ffi::CStr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// Validated `clap_plugin` handle so FFI callbacks keep `unsafe` scoped to
/// raw-pointer resolution while running the callback body in safe code.
pub(crate) struct ClapCallback<'a, P: PluginExport>(Option<&'a ClapPluginData<P>>);

impl<P: PluginExport> ClapCallback<'_, P> {
    /// # Safety
    /// `plugin` is null or a `clap_plugin` created for `P` that remains live for this borrow.
    #[inline]
    pub(crate) unsafe fn from_raw(plugin: *const clap_plugin) -> Self {
        // SAFETY: caller contract.
        Self(unsafe { try_data_from_plugin::<P>(plugin) })
    }

    #[inline]
    pub(crate) fn extern_with<R: Copy>(
        self,
        action: &str,
        fallback: R,
        body: impl FnOnce(&ClapPluginData<P>) -> R,
    ) -> R {
        let Some(data) = self.0 else {
            return fallback;
        };
        run_extern_callback_with::<P, R>("CLAP", action, fallback, || body(data))
    }

    #[inline]
    pub(crate) fn main<R: Copy>(
        self,
        action: &str,
        fallback: R,
        body: impl FnOnce(&ClapPluginData<P>) -> R,
    ) -> R {
        let Some(data) = self.0 else {
            return fallback;
        };
        run_latched_main_callback::<P, R>(data, action, fallback, || body(data))
    }

    #[inline]
    pub(crate) fn audio<R: Copy>(
        self,
        action: &str,
        fallback: R,
        body: impl FnOnce(&ClapPluginData<P>) -> R,
    ) -> R {
        let Some(data) = self.0 else {
            return fallback;
        };
        run_latched_audio_callback::<P, R>(data, action, fallback, || body(data))
    }
}

/// Query the first matching host extension ID and cache it in `slot`.
///
/// # Safety
/// `host` is null or the live host; `get_extension` is `[thread-safe]`.
unsafe fn cache_host_ext<T: 'static>(
    host: crate::host_handle::HostHandle<crate::host_handle::Any>,
    slot: &mut *const T,
    ids: &[&CStr],
) {
    // SAFETY: caller contract.
    if let Some(ext) = ids.iter().find_map(|id| unsafe { host.extension::<T>(id) }) {
        *slot = ext;
    }
}

fn pregrow_channel_scratch<T>(scratch: &mut Vec<Vec<T>>, max_block: usize) {
    scratch.resize_with(scratch.capacity(), || Vec::with_capacity(max_block));
    for buf in scratch {
        if buf.capacity() < max_block {
            buf.reserve_exact(max_block - buf.len());
        }
    }
}

/// # Safety
/// `data` belongs to a live instance on a non-audio thread.
unsafe fn log_host_error<P: PluginExport>(data: &ClapPluginData<P>, msg: &str) {
    // SAFETY: caller contract.
    if !unsafe { data.host.log(data.host_log, CLAP_LOG_ERROR, msg) } {
        moose_core::log_line!("{msg}");
    }
}

// ---------------------------------------------------------------------------
// Plugin callbacks
//
// SAFETY for all unsafe extern "C" fn in this file:
// - `plugin` is the clap_plugin pointer returned by create_plugin_instance().
// - `(*plugin).plugin_data` is a Box::into_raw'd ClapPluginData<P>,
//   valid for the plugin's lifetime. The host guarantees it is not
//   freed until after clap_plugin.destroy() returns.
// - Audio-thread callbacks (process, start/stop_processing) have
//   exclusive access - the host never calls them concurrently.
// - Main-thread callbacks (init, destroy, activate, deactivate,
//   gui_*, params on main thread) are serialized by the host.
// - params_flush may be called from the audio thread while process
//   is not active, or from the main thread - never concurrently
//   with process().
// - Audio buffer pointers (inputs/outputs in clap_process) are
//   valid for the declared channel count × frame count. The host
//   guarantees non-aliasing between input and output buffers.
// ---------------------------------------------------------------------------

pub(crate) unsafe extern "C" fn clap_plugin_init<P: PluginExport>(
    plugin: *const clap_plugin,
) -> bool {
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data_ptr) = (unsafe {
        plugin
            .as_ref()
            .map(|p| p.plugin_data.cast::<ClapPluginData<P>>())
    })
    .filter(|p| !p.is_null()) else {
        return false;
    };
    // Refuse re-entry if an earlier panic already latched this instance.
    // SAFETY: `data_ptr` is non-null (checked above) and live; this shared read
    // completes before the exclusive `&mut` borrow below begins.
    if unsafe { (*data_ptr).panic_latch.is_failed() } {
        return false;
    }
    // Author `init` runs here; firewall it so a panic cannot unwind across
    // the C ABI and also trips `panic_latch` (false = "init failed").
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `data_ptr` is our live `ClapPluginData<P>` and `init` runs once
        // on the main thread before publication to any audio thread, so an
        // exclusive `&mut` to the whole struct is sound here.
        unsafe {
            let data = &mut *data_ptr;
            #[cfg(target_os = "linux")]
            crate::gui::warm_x11_probe();
            enter_plugin(&data.plugin).init();
            // Bind the signal first, then drop what `init` changed: the catalog
            // built next already holds it, and any later edit wakes us.
            data.catalog_signal = Some(catalog_sync::install_catalog_signal(data));
            let _ = data.params_arc.take_catalog_changes();
            let catalog = data.params_arc.param_catalog();
            data.audio.enter().catalog = Arc::clone(&catalog);
            #[cfg(feature = "clap-draft")]
            data.gain_reduction_param.store(
                crate::draft_ext::find_gain_reduction_param(&catalog, data.params_arc.as_ref()),
                Ordering::Release,
            );
            data.exposed = Mutex::new(catalog_sync::ExposedParams::new(
                catalog,
                data.params_arc.as_ref(),
            ));
            // Query host extensions (`get_extension` is `[thread-safe]`).
            let host = data.host;
            cache_host_ext(host, &mut data.host_params, &[CLAP_EXT_PARAMS]);
            cache_host_ext(host, &mut data.host_state, &[CLAP_EXT_STATE]);
            cache_host_ext(host, &mut data.host_latency, &[CLAP_EXT_LATENCY]);
            cache_host_ext(host, &mut data.host_tail, &[CLAP_EXT_TAIL]);
            cache_host_ext(
                host,
                &mut data.host_track_info,
                &[CLAP_EXT_TRACK_INFO, CLAP_EXT_TRACK_INFO_COMPAT],
            );
            cache_host_ext(host, &mut data.host_log, &[CLAP_EXT_LOG]);
            cache_host_ext(host, &mut data.host_thread_check, &[CLAP_EXT_THREAD_CHECK]);
            cache_host_ext(host, &mut data.host_thread_pool, &[CLAP_EXT_THREAD_POOL]);
            #[cfg(feature = "clap-draft")]
            cache_host_ext(
                host,
                &mut data.host_param_hovered,
                &[crate::draft::CLAP_EXT_PARAM_HOVERED],
            );
            // Do NOT eagerly query `clap.undo/4` here: CLAP specifies that
            // querying `CLAP_EXT_UNDO` disables implicit host undo snapshots from
            // `state.mark_dirty`. Resolve it lazily only when the plugin actually
            // starts reporting explicit change groups.
            data.host.debug_assert_main_thread(data.host_thread_check);
            if data.params_arc.wants_persist_notifications() {
                let queue = Arc::clone(&data.host_queue);
                let signal = Arc::new(moose_params::PersistChangeSignal::new(move || {
                    queue.signal(HostSignal::PERSIST);
                }));
                data.params_arc
                    .set_persist_change_signal(Arc::downgrade(&signal));
                data.persist_signal = Some(signal);
            }
            // SAFETY: `clap_plugin.init` is [main-thread] (plugin.h).
            let main = MainThread::assume();
            let data = &*data;
            let notifier = data.host_notifier.clone();
            data.with_hooks(&main, |hooks| hooks.connect(notifier));
            data.voice_info_supported
                .store(voice_info::query(data, &main).is_some(), Ordering::Relaxed);
            crate::context_menu::refresh_capability(data, &main);
            track_info::notify(data, &main);
            // GAP-2: the plugin's process waker may call the host from now on.
            data.process_wake.open();
            true
        }
    }));
    match outcome {
        Ok(ok) => ok,
        Err(payload) => {
            // SAFETY: The exclusive `&mut` borrow ended when `catch_unwind` unwound;
            // `data_ptr` is still live until `clap_plugin_destroy`.
            let data = unsafe { &*data_ptr };
            let _ = run_extern_callback_latched::<P, ()>(&data.panic_latch, "CLAP", "init", || {
                std::panic::resume_unwind(payload);
            });
            // SAFETY: `data` belongs to a live instance on the main thread.
            unsafe { report_latched_panic(data) };
            false
        }
    }
}

pub(crate) unsafe extern "C" fn clap_plugin_destroy<P: PluginExport>(plugin: *const clap_plugin) {
    if plugin.is_null() {
        return;
    }
    // SAFETY: `plugin` is non-null (checked above) and came from `create_plugin_instance`.
    // `destroy` is the last call, so taking back the boxes from `create` here frees them
    // exactly once.
    unsafe {
        // Wrap the drop in `catch_unwind`. Dropping the
        // `ClapPluginData` cascades into the editor's `Drop`,
        // which tears down the wgpu surface / `NSView` /
        // baseview / runloop timers. A panic anywhere in that
        // chain propagates across this `extern "C"` boundary as
        // UB - hosts catch it as an Obj-C exception,
        // `objc_exception_rethrow` can't recover, and
        // `std::terminate` aborts the host (the REAPER / Cubase
        // SIGABRT pattern). Hosts destroy instances routinely
        // mid-session - removing a plugin from a track, closing a
        // project - not just at quit, so catching here keeps a
        // live host alive; the instance is being torn down anyway.
        let plugin_ptr = plugin.cast_mut();
        let data_ptr = (*plugin).plugin_data.cast::<ClapPluginData<P>>();
        if data_ptr.is_null() {
            // `create_plugin_instance` always populates a non-null `plugin_data`; a null
            // `plugin_data` indicates a forged/zeroed struct, so do not free `plugin_ptr`.
            return;
        }
        (*plugin_ptr).plugin_data = std::ptr::null_mut();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Gate workers before any host/instance handle can be released.
            (*data_ptr).process_wake.close();
            if let Some(signal) = &(*data_ptr).persist_signal {
                signal.close();
            }
            if let Some(signal) = &(*data_ptr).catalog_signal {
                signal.close();
            }
            (*data_ptr).host_queue.close();
            (*data_ptr).deferred_offthread_resize.close();
            if let Some(mut gui) = (*data_ptr).gui.try_enter() {
                gui.editor_timer.stop((*data_ptr).host.as_ptr());
                #[cfg(all(target_os = "linux", feature = "clap-draft"))]
                crate::wayland_nested::unregister((*data_ptr).host.as_ptr(), &mut gui.nested);
            }
            #[cfg(feature = "clap-draft")]
            {
                let main = MainThread::assume();
                if let Some(ext) = *(*data_ptr).host_undo.borrow(&main) {
                    let host = (*data_ptr).host.on_main_thread(&main);
                    if let Some(subscribe) =
                        ext.as_ref().and_then(|undo| undo.set_wants_context_updates)
                    {
                        subscribe(host.as_raw(), false);
                    }
                    (*data_ptr).undo_groups.cancel_open_on_destroy(host, ext);
                }
            }
            report_latched_panic(&*data_ptr);
            drop(Box::from_raw(data_ptr));
        }));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(Box::from_raw(plugin_ptr));
        }));
    }
}

pub(crate) unsafe extern "C" fn clap_plugin_activate<P: PluginExport>(
    plugin: *const clap_plugin,
    sample_rate: f64,
    _min_frames_count: u32,
    max_frames_count: u32,
) -> bool {
    if !sample_rate.is_finite() || sample_rate <= 0.0 || max_frames_count == 0 {
        return false;
    }
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // Author `prepare` runs here; firewall it with `panic_latch` so a panic
    // cannot unwind across the C ABI and leaves the plugin latched (`false` =
    // "activate failed"). A clean activation is the recovery boundary that
    // clears a prior latch.
    let result =
        run_extern_callback_latched::<P, bool>(&data.panic_latch, "CLAP", "activate", || {
            // SAFETY: `data` is our live `ClapPluginData<P>`, and `activate` runs on
            // the main thread while the audio thread is idle.
            unsafe {
                data.host.debug_assert_main_thread(data.host_thread_check);
                let mut audio = data.audio.enter();
                audio.sample_rate = sample_rate;
                let max_block = max_frames_count as usize;
                audio.max_block_size = max_block;
                let params = audio.deferred_params.capacity();
                audio.event_list.reserve_automation(max_block, params);
                audio
                    .sub_event_scratch
                    .reserve_automation(max_block, params);
                let layouts = P::bus_layouts();
                let selected = (data.selected_config.load(Ordering::Relaxed) as usize)
                    .min(layouts.len().saturating_sub(1));
                audio.bus_routing = BusRouting::new();
                if let Some(layout) = layouts.get(selected) {
                    let bus_channels = |bus: &BusConfig| {
                        if bus.enabled {
                            bus.channels.channel_count()
                        } else {
                            0
                        }
                    };
                    if !layout.inputs.iter().all(|b| {
                        audio
                            .bus_routing
                            .push_input(bus_channels(b), BusActivation::Unknown)
                    }) || !layout.outputs.iter().all(|b| {
                        audio
                            .bus_routing
                            .push_output(bus_channels(b), BusActivation::Unknown)
                    }) {
                        return false;
                    }
                    apply_port_activation(&mut audio.bus_routing, data, layout);
                }
                let mode = ProcessMode::from_u8(data.render_mode.load(Ordering::Relaxed));
                {
                    let mut instance = enter_plugin(&data.plugin);
                    let config = PreparationConfig::new(
                        AudioConfig::new(sample_rate, max_block).with_process_mode(mode),
                        PreparationFrameBound::NegotiatedHost,
                    )
                    .with_host(data.host_identity.clone());
                    if instance.prepare(&config).is_err() {
                        return false;
                    }
                    data.pending_state
                        .set_block_interval(sample_rate, max_block);
                    data.snapshot.set_block_interval(sample_rate, max_block);
                    // Publish what the freshly prepared processor reports, so the
                    // host reads the real latency/tail before the first block - not
                    // the placeholder-rate value from create. CLAP 1.2 permits
                    // `clap_host_latency.changed` only `[main-thread & being-activated]`,
                    // so notify right here when activation changes latency.
                    let prev_latency = data.delay.latency();
                    let new_latency = instance.latency();
                    data.delay.publish(new_latency, instance.tail());
                    if new_latency != prev_latency {
                        // SAFETY: `clap_plugin.activate` is `[main-thread & being-activated]`.
                        let main = MainThread::assume();
                        data.host
                            .on_main_thread(&main)
                            .latency_changed(data.host_latency);
                    }
                }

                // Pre-grow the widening / narrowing scratch so no host wire /
                // plugin precision combination allocates on the audio thread.
                // Without this, the first block after `activate` hits the global
                // allocator inside `clap_plugin_process` to grow the outer Vec and
                // each channel's inner Vec - a real RT hazard. The outer-Vec
                // capacity is already reserved in `create_plugin`; here we push the
                // inner per-channel `Vec<P::Sample>`s up to `max_block_size` frames
                // so the per-block `.clear() + .reserve()` path never allocates.
                //
                // Unconditional, both directions: an f64 plugin converts whenever a
                // host sends f32, and an f32 plugin converts if a (non-compliant)
                // host sends f64 to a port that never advertised
                // `SUPPORTS_64BITS`. Pre-growing for the f32 plugin keeps that
                // defensive path allocation-free too; its scratch just stays unused
                // on the common zero-copy path.
                {
                    let scr = &mut *audio;
                    let max_out = scr.output_narrow.capacity();
                    pregrow_channel_scratch(&mut scr.input_widen, max_block);
                    pregrow_channel_scratch(&mut scr.output_narrow, max_block);
                    scr.host_out_ptrs.resize_with(max_out, || HostOutPtr::Null);
                }
                drop(audio);

                // Clear any prior panic latch only once preparation and scratch
                // sizing have completed without error or panic.
                data.panic_latch.clear_with(|msg| log_host_error(data, msg));
                data.active.store(true, Ordering::Release);
                true
            }
        });
    if let Some(ok) = result {
        ok
    } else {
        // SAFETY: `data` belongs to a live instance on the main thread.
        unsafe { report_latched_panic(data) };
        false
    }
}

pub(crate) unsafe extern "C" fn clap_plugin_deactivate<P: PluginExport>(
    plugin: *const clap_plugin,
) {
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    // Always mark inactive, clear wrapper-owned audio flags, and discard any
    // stranded `pending_state` blob when latched, so teardown and subsequent
    // re-activation see a clean inactive state and can never resurrect stale
    // queued state once `activate` clears `panic_latch`.
    run_extern_callback_with::<P, ()>("CLAP", "deactivate", (), || {
        // SAFETY: `data.host` is live for the instance's lifetime.
        unsafe { data.host.debug_assert_main_thread(data.host_thread_check) };
        data.active.store(false, Ordering::Release);
        data.processing.store(false, Ordering::Release);
        data.diagnostics.disarm_audio_process();
        if let Some(mut audio) = data.audio.try_enter() {
            audio.output_events.clear();
            audio.output_events.clear_overflow();
        }
        data.pending_state.mark_audio_inactive();
        data.snapshot.mark_audio_inactive();
        if data.feedback.clear_poly_mod() {
            data.feedback.wake_editor();
        }
        if data.panic_latch.is_failed() {
            while let Some(stale) = data.pending_state.pop() {
                data.pending_state.mark_applied(&stale, false);
            }
            data.pending_state.reclaim_retired();
        }
    });
    // Draining a stranded `pending_state` runs the author's `load_state`, and
    // `reset`/`sync_parameters` touch plugin state; short-circuit if already
    // latched, and trip `panic_latch` if any of them panics.
    run_latched_main_callback::<P, ()>(data, "deactivate", (), || {
        // A `state_load` while active queues its blob for the audio thread
        // to drain at the top of the next block. If the host deactivates
        // before that block runs (sample-rate / buffer change, offline
        // reconfigure right after a recall), the blob is stranded: it would
        // resurrect stale state on the next activate, overwriting any newer
        // state applied while inactive. Drain it now and apply synchronously
        // (uncontended - no audio thread is processing) so nothing survives
        // deactivate.
        {
            let mut instance = enter_plugin(&data.plugin);
            finish_queued_state(&mut *instance, &data.pending_state, |load| {
                let mut audio = data.audio.enter();
                audio
                    .deferred_params
                    .retain(|&(_, _, generation)| generation >= load);
                // Applying the queued recall restored older values.
                // Keep host reads and saves consistent with the edits
                // still due at offset zero after reactivation.
                for &(id, value, _) in &audio.deferred_params {
                    data.params_arc.set_plain(id, value);
                }
            });
        }
        // SAFETY: `plugin` is our live instance on the main thread while inactive.
        unsafe { clap_plugin_reset::<P>(plugin) };
        if data.panic_latch.is_failed() {
            return;
        }
        // Inactive now: publish a structure change or list update held back
        // while active (restart + RESCAN_ALL, CLAP params.h).
        // SAFETY: `clap_plugin.deactivate` is [main-thread & active] (plugin.h).
        let main = unsafe { MainThread::assume() };
        let rescan = !data.host_queue.take(HostSignal::PARAM_RESCAN).is_empty();
        // SAFETY: main thread, live instance, inactive.
        unsafe { catalog_sync::sync_parameters(data, &main, rescan) };
        if data.ports_rescan.swap(false, Ordering::Relaxed) {
            // SAFETY: main thread, live instance, inactive.
            unsafe { host_rescan_audio_ports(data, &main) };
        }
    });
}

pub(crate) unsafe extern "C" fn clap_plugin_start_processing<P: PluginExport>(
    plugin: *const clap_plugin,
) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    unsafe { ClapCallback::<P>::from_raw(plugin) }.audio("start_processing", false, |data| {
        if !data.active.load(Ordering::Acquire) {
            return false;
        }
        data.processing.store(true, Ordering::Release);
        data.diagnostics.request_arm_audio_process();
        true
    })
}

pub(crate) unsafe extern "C" fn clap_plugin_stop_processing<P: PluginExport>(
    plugin: *const clap_plugin,
) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    // Always clear wrapper-owned processing state even if latched.
    let _ =
        run_extern_callback_latched::<P, ()>(&data.panic_latch, "CLAP", "stop_processing", || {
            data.processing.store(false, Ordering::Release);
            data.diagnostics.request_disarm_audio_process();
            data.pending_state.mark_audio_inactive();
            data.snapshot.mark_audio_inactive();
            if data.feedback.clear_poly_mod() && data.feedback.has_waker() {
                data.host_queue.signal(HostSignal::EDITOR_WAKE);
            }
        });
}

pub(crate) unsafe extern "C" fn clap_plugin_reset<P: PluginExport>(plugin: *const clap_plugin) {
    // Author `reset` runs here on `[audio-thread]`: firewall it with an
    // RT-safe panic latch so a panic cannot unwind across the C ABI, prints
    // nothing on the audio thread, and latches subsequent callbacks.
    // SAFETY: `plugin` is null or our live instance.
    unsafe { ClapCallback::<P>::from_raw(plugin) }.audio("reset", (), |data| {
        // CLAP `reset` is [audio-thread]: strictly wait-free entry so a
        // misbehaving host overlapping lifecycle calls cannot park audio.
        let Some(mut audio) = data.audio.try_enter() else {
            return;
        };
        audio.output_events.clear();
        audio.output_events.clear_overflow();
        audio.sounding_notes.clear_all();
        data.params_arc.clear_modulations();
        data.feedback.clear_poly_mod();
        let mode = ProcessMode::from_u8(data.render_mode.load(Ordering::Relaxed));
        let Some(mut instance) = data.plugin.try_enter() else {
            return;
        };
        {
            // CLAP `reset` is [audio-thread]: the author's `reset` must not
            // allocate (rt-paranoid reports it). Sizing belongs in `prepare`.
            let _rt = RtSection::enter();
            instance.reset(
                &AudioConfig::new(audio.sample_rate, audio.max_block_size).with_process_mode(mode),
            );
        }
        // Latency stays as reported at `activate`: a latency change during
        // processing asks the host to restart, whereas tail changes notify
        // `[audio-thread]` `clap.tail.changed` directly without restarting.
    });
}

struct ClapSink<'a, P: PluginExport> {
    plugin: *const clap_plugin,
    data: &'a ClapPluginData<P>,
    main: &'a MainThread,
    host: crate::host_handle::HostHandle<crate::host_handle::MainThread>,
    active: bool,
    pending: HostSignal,
}

impl<P: PluginExport> HostSink for ClapSink<'_, P> {
    fn persist_changed(&mut self) {
        if let Some((id, value)) = self.data.params_arc.take_persist_change()
            && value.is_finite()
            && (0.0..=1.0).contains(&value)
            && self.data.params_arc.get_normalized(id).is_some()
        {
            // The ordinary gesture queue works independently of GUI creation.
            // SAFETY: `self.plugin` is live for the duration of `on_main_thread`.
            let context = unsafe { editor_context::<P>(self.plugin) };
            context.begin_edit(id);
            context.set_param(id, value);
            context.end_edit(id);
            // State dirtiness must also reach an inactive host that does not
            // implement params/request_flush.
            // SAFETY: main thread, live host handle.
            unsafe { self.host.mark_dirty(self.data.host_state) };
        }
    }

    fn mark_dirty(&mut self) {
        // SAFETY: main thread, live host handle.
        unsafe { self.host.mark_dirty(self.data.host_state) };
    }

    fn floating_closed(&mut self) {
        self.data.gui.enter().visible = false;
        // SAFETY: main thread, live host handle.
        unsafe { self.host.gui_closed(false) };
    }

    fn param_values_changed(&mut self) {
        self.pending |= HostSignal::PARAM_RESCAN;
    }

    fn note_names_changed(&mut self) {
        // SAFETY: main thread, live host handle.
        unsafe { self.host.note_name_changed() };
    }

    fn voice_info_changed(&mut self) {
        // SAFETY: main thread, live host handle.
        unsafe { self.host.voice_info_changed() };
    }

    fn audio_ports_changed(&mut self) {
        self.data.ports_rescan.store(true, Ordering::Relaxed);
        if self.active {
            self.pending |= HostSignal::RESTART;
        }
    }

    fn latency_changed(&mut self) {
        self.pending |= HostSignal::LATENCY;
    }

    /// CLAP emits `clap_host_tail.changed` directly on the audio thread inside
    /// `clap_plugin_process`; no main-thread tail notification is needed.
    fn tail_changed(&mut self) {}

    fn request_restart(&mut self) {
        self.pending |= HostSignal::RESTART;
    }

    fn editor_wake(&mut self) {
        crate::gui::drain_pending_viewport(self.data);
        self.data.feedback.wake_editor();
    }

    fn flush_signals(&mut self) {
        // Catalog changes, presentation revisions and value rescans. A
        // structure change requests a restart and is published inactive.
        // SAFETY: main thread, live instance.
        unsafe {
            catalog_sync::sync_parameters(
                self.data,
                self.main,
                self.pending.contains(HostSignal::PARAM_RESCAN),
            );
        }
        if !self.active && self.data.ports_rescan.swap(false, Ordering::Relaxed) {
            // SAFETY: main thread, live instance, inactive.
            unsafe { host_rescan_audio_ports(self.data, self.main) };
        }
        // CLAP 1.2 `clap_host_latency.changed` is `[main-thread & being-activated]`,
        // so an active latency change requests a restart and `activate` emits
        // `latency.changed` once the new latency is published.
        if self.pending.contains(HostSignal::LATENCY) && !self.host.is_null() && self.active {
            self.pending |= HostSignal::RESTART;
        }
        if self.pending.contains(HostSignal::RESTART) {
            // SAFETY: `request_restart` is [thread-safe].
            unsafe { self.host.as_any().request_restart() };
        }
    }

    fn context_menu(&mut self, target: MenuTarget, x: i32, y: i32) {
        context_menu::popup(self.data, self.main, target, x, y);
    }

    #[cfg(feature = "clap-draft")]
    fn param_hovered(&mut self, id: Option<u32>) {
        // SAFETY: main thread, live host handle and cached extension pointer.
        unsafe {
            crate::draft_ext::notify_param_hovered(self.host, self.data.host_param_hovered, id);
        }
    }

    #[cfg(feature = "clap-draft")]
    fn edit_group(&mut self, edge: moose_core::editor::EditGroup) {
        let ext = resolve_host_undo(self.data, self.main);
        // SAFETY: main thread, live host handle and resolved extension pointer.
        unsafe { crate::draft_ext::notify_edit_group(self.host, ext, edge, None) };
    }

    #[cfg(feature = "clap-draft")]
    fn request_undo(&mut self) {
        let ext = self
            .data
            .host_undo
            .borrow(self.main)
            .unwrap_or(std::ptr::null());
        // SAFETY: main thread, live host handle and resolved extension pointer.
        unsafe { crate::draft_ext::notify_request_undo(self.host, ext) };
    }

    #[cfg(feature = "clap-draft")]
    fn request_redo(&mut self) {
        let ext = self
            .data
            .host_undo
            .borrow(self.main)
            .unwrap_or(std::ptr::null());
        // SAFETY: main thread, live host handle and resolved extension pointer.
        unsafe { crate::draft_ext::notify_request_redo(self.host, ext) };
    }

    fn forward_xkb_key(&mut self, keycode: u32, keysym: u32, modifiers: u32, pressed: bool) {
        #[cfg(all(target_os = "linux", feature = "clap-draft"))]
        // SAFETY: main thread, live host handle.
        let _ = unsafe {
            crate::wayland_nested::forward_xkb_key(
                self.host.as_ptr(),
                keycode,
                keysym,
                modifiers,
                pressed,
            )
        };
        #[cfg(not(all(target_os = "linux", feature = "clap-draft")))]
        let _ = (keycode, keysym, modifiers, pressed);
    }
}

/// Lazily query `clap.undo/4` on the host main thread once the plugin actually
/// uses explicit undo operations, preserving implicit `state.mark_dirty` undo
/// for dirty-only plugins.
#[cfg(feature = "clap-draft")]
fn resolve_host_undo<P: PluginExport>(
    data: &ClapPluginData<P>,
    main: &MainThread,
) -> *const crate::draft::clap_host_undo {
    if let Some(ext) = *data.host_undo.borrow(main) {
        return ext;
    }
    // SAFETY: the explicit reporting feature is first activated on the main thread.
    unsafe {
        let ext = data
            .host
            .extension::<crate::draft::clap_host_undo>(crate::draft::CLAP_EXT_UNDO)
            .map_or(std::ptr::null(), std::ptr::from_ref);
        *data.host_undo.borrow_mut(main) = Some(ext);
        if let Some(subscribe) = ext.as_ref().and_then(|undo| undo.set_wants_context_updates) {
            subscribe(data.host.as_ptr(), true);
        }
        ext
    }
}

pub(crate) unsafe extern "C" fn clap_plugin_on_main_thread<P: PluginExport>(
    plugin: *const clap_plugin,
) {
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    // Always flush any latched panic report first so an audio-thread panic is
    // logged to the host even when subsequent callbacks short-circuit.
    // SAFETY: `data` belongs to a live instance on the main thread.
    unsafe { report_latched_panic(data) };
    let ran = data
        .main_callback
        .run(|| main_thread_pass::<P>(plugin, data));
    if !ran {
        // The work stays queued; the next raise wakes the host again.
        data.host_queue.disarm();
    }
}

/// One pass over everything the main thread owes the host.
fn main_thread_pass<P: PluginExport>(plugin: *const clap_plugin, data: &ClapPluginData<P>) {
    // Firewall the entire main-thread dispatch (hooks, persist, catalog sync,
    // context menus, draft undo/hover) so a panic cannot unwind across the C
    // ABI and trips `panic_latch`.
    run_latched_main_callback::<P, ()>(data, "on_main_thread", (), || {
        // SAFETY: `data.host` and `data.host_thread_check` are live on the main thread.
        unsafe { data.host.debug_assert_main_thread(data.host_thread_check) };
        // SAFETY: `clap_plugin.on_main_thread` is [main-thread] (plugin.h).
        let main = unsafe { MainThread::assume() };
        let host = data.host.on_main_thread(&main);
        if data.input_overflow.swap(false, Ordering::AcqRel) {
            // SAFETY: host and its optional log extension are live on the main thread.
            unsafe {
                log_host_error(
                    data,
                    "CLAP input event capacity exceeded. Some events were refused.",
                );
            }
        }
        // A queued load the audio thread rejected is rolled back here.
        if data.pending_state.rollback_failed(&*data.params_arc) {
            data.host_queue.signal_no_wake(HostSignal::PARAM_RESCAN);
        }
        // Everything raised from here on wakes the host again.
        let drain = data.host_queue.drain(&main);
        let mut sink = ClapSink {
            plugin,
            data,
            main: &main,
            host,
            active: data.active.load(Ordering::Relaxed),
            pending: HostSignal::empty(),
        };
        dispatch(drain, &mut sink);
        #[cfg(feature = "clap-draft")]
        match data.hovered_param.swap(0, Ordering::AcqRel) {
            0 => {}
            encoded => {
                let hovered = (encoded >= 2)
                    .then(|| u32::try_from(encoded - 2).ok())
                    .flatten();
                // SAFETY: main thread, live host handle and cached extension pointer.
                unsafe {
                    crate::draft_ext::notify_param_hovered(host, data.host_param_hovered, hovered);
                }
            }
        }
        #[cfg(feature = "clap-draft")]
        let undo_flush = if data.undo_groups.has_pending() {
            let ext = resolve_host_undo(data, &main);
            // SAFETY: main thread, live host handle and resolved extension.
            unsafe {
                data.undo_groups.drain_main_thread(
                    host,
                    ext,
                    data.host_params,
                    &data.gui_changes,
                    &data.gui_overflow,
                    &data.undo_save_state_override,
                    &main,
                )
            }
        } else {
            false
        };
        #[cfg(not(feature = "clap-draft"))]
        let undo_flush = false;
        let retry_flush = data.gui_changes.take_retry_pending();
        if undo_flush || retry_flush {
            if data.host_params.is_null() {
                // A host without clap.params can still consume gestures in process().
                // SAFETY: `host.as_ptr()` is null-checked via `as_ref()`; when non-null,
                // `request_process` is `[thread-safe]` and live for the instance.
                let raw_host = unsafe { host.as_ptr().as_ref() };
                if let Some(process) = raw_host.and_then(|raw| raw.request_process) {
                    // SAFETY: live host pointer, `[thread-safe]` callback.
                    unsafe { process(host.as_ptr()) };
                }
            } else {
                // SAFETY: `params.request_flush` is [thread-safe] and host is live.
                unsafe {
                    host.as_any()
                        .request_flush(crate::host_handle::HostParamsHandle::new(data.host_params));
                }
            }
        }
    });
}

/// Forward any latched panic message to the host's `clap.log` extension,
/// falling back to stderr when the host does not expose `clap.log`.
///
/// # Safety
/// `data` belongs to a live instance on a non-audio thread.
pub(crate) unsafe fn report_latched_panic<P: PluginExport>(data: &ClapPluginData<P>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        data.panic_latch.report_with(|msg| {
            // SAFETY: caller guarantees `data.host` and `data.host_log` are live.
            unsafe { log_host_error(data, msg) };
        });
    }));
}
