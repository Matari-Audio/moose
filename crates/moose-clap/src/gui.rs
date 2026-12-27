//! Extension: `clap.gui`, plus the editor context and instance accessors.

use crate::context_menu;
use crate::data::GuiMode;
use crate::note_name;
use crate::param_indication;
use crate::params_ext::make_params_extension;
use crate::ports::configurable_ports_apply;
use crate::ports::configurable_ports_can_apply;
use crate::ports::make_audio_ports_config_extension;
use crate::ports::make_audio_ports_extension;
use crate::ports::make_note_ports_extension;
use crate::ports::ports_activation_set_active;
use crate::ports::ports_activation_while_processing;
use crate::ports::{
    ambisonic_get_config, ambisonic_is_config_supported, has_ambisonic_bus, surround_map,
    surround_mask,
};
use crate::remote_controls::make_remote_controls_extension;
use crate::resolved_name;
use crate::state_ext::make_preset_load_extension;
use crate::state_ext::make_state_extension;
use crate::state_ext::state_context_load;
use crate::state_ext::state_context_save;
use crate::track_info;
use crate::voice_info;
#[cfg(all(target_os = "linux", feature = "clap-draft"))]
use crate::wayland_nested;
use crate::{run_latched_main_callback, try_data_from_plugin};

pub(crate) use crate::host_context::editor_context;
use clap_sys::ext::ambisonic::{
    CLAP_EXT_AMBISONIC, CLAP_EXT_AMBISONIC_COMPAT, clap_plugin_ambisonic,
};
use clap_sys::ext::audio_ports::{CLAP_EXT_AUDIO_PORTS, clap_plugin_audio_ports};
use clap_sys::ext::audio_ports_activation::{
    CLAP_EXT_AUDIO_PORTS_ACTIVATION, CLAP_EXT_AUDIO_PORTS_ACTIVATION_COMPAT,
    clap_plugin_audio_ports_activation,
};
use clap_sys::ext::audio_ports_config::{
    CLAP_EXT_AUDIO_PORTS_CONFIG, clap_plugin_audio_ports_config,
};
use clap_sys::ext::configurable_audio_ports::{
    CLAP_EXT_CONFIGURABLE_AUDIO_PORTS, CLAP_EXT_CONFIGURABLE_AUDIO_PORTS_COMPAT,
    clap_plugin_configurable_audio_ports,
};
use clap_sys::ext::context_menu::{
    CLAP_EXT_CONTEXT_MENU, CLAP_EXT_CONTEXT_MENU_COMPAT, clap_plugin_context_menu,
};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_plugin_latency};
use clap_sys::ext::note_name::{CLAP_EXT_NOTE_NAME, clap_plugin_note_name};
use clap_sys::ext::note_ports::{CLAP_EXT_NOTE_PORTS, clap_plugin_note_ports};
use clap_sys::ext::param_indication::{
    CLAP_EXT_PARAM_INDICATION, CLAP_EXT_PARAM_INDICATION_COMPAT, clap_plugin_param_indication,
};
use clap_sys::ext::params::{CLAP_EXT_PARAMS, clap_plugin_params};
use clap_sys::ext::preset_load::{
    CLAP_EXT_PRESET_LOAD, CLAP_EXT_PRESET_LOAD_COMPAT, clap_plugin_preset_load,
};
use clap_sys::ext::remote_controls::{
    CLAP_EXT_REMOTE_CONTROLS, CLAP_EXT_REMOTE_CONTROLS_COMPAT, clap_plugin_remote_controls,
};
use clap_sys::ext::render::{
    CLAP_EXT_RENDER, CLAP_RENDER_OFFLINE, clap_plugin_render, clap_plugin_render_mode,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::ext::state_context::{CLAP_EXT_STATE_CONTEXT, clap_plugin_state_context};
use clap_sys::ext::surround::{CLAP_EXT_SURROUND, CLAP_EXT_SURROUND_COMPAT, clap_plugin_surround};
use clap_sys::ext::tail::{CLAP_EXT_TAIL, clap_plugin_tail};
use clap_sys::ext::thread_pool::{CLAP_EXT_THREAD_POOL, clap_plugin_thread_pool};
use clap_sys::ext::timer_support::{CLAP_EXT_TIMER_SUPPORT, clap_plugin_timer_support};
use clap_sys::ext::track_info::{
    CLAP_EXT_TRACK_INFO, CLAP_EXT_TRACK_INFO_COMPAT, clap_plugin_track_info,
};
use clap_sys::ext::voice_info::{CLAP_EXT_VOICE_INFO, clap_plugin_voice_info};
use clap_sys::plugin::clap_plugin;
use moose_core::config::ProcessMode;
use moose_core::editor::{Editor, RawWindowHandle, fit_logical_size};
use moose_core::export::PluginExport;
use moose_core::host_queue::{HostQueue, HostSignal};
use moose_core::wrapper::{run_extern_callback_latched, run_extern_callback_with};
use std::ffi::{CStr, c_char, c_void};
use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Fallback delay before applying an off-main-thread accepted `request_resize`
/// when a silent-`true` CLAP host never sends `gui_set_size`.
///
/// Async hosts (e.g. Linux X11 DAWs) return `true` from `[thread-safe]`
/// `request_resize` and deliver `gui_set_size` on the host main thread a few
/// milliseconds later. Waiting briefly avoids racing ahead of the host's
/// asynchronous `gui_set_size` and causing `N -> N-1 -> N` grip-drag bounces,
/// while still honoring CLAP's silent-`true` contract if the host never calls
/// `gui_set_size`.
pub(crate) const OFF_THREAD_RESIZE_FALLBACK_DELAY: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
struct PendingOffThreadResize {
    pw: u32,
    ph: u32,
    seq_at_request: u64,
    deadline: Instant,
}

#[derive(Default)]
struct DeferredResizeInner {
    pending: Option<PendingOffThreadResize>,
    wake_queue: Option<Arc<HostQueue>>,
    waiter_active: bool,
    closed: bool,
}

/// Coalescing timed fallback for off-main-thread accepted CLAP `request_resize`
/// calls that did not receive a synchronous `gui_set_size`.
pub(crate) struct DeferredOffThreadResize {
    state: Arc<(Mutex<DeferredResizeInner>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for DeferredOffThreadResize {
    fn default() -> Self {
        Self::new()
    }
}

impl DeferredOffThreadResize {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(DeferredResizeInner::default()), Condvar::new())),
            worker: Mutex::new(None),
        }
    }

    /// Record the latest off-main-thread accepted physical `(pw, ph)` and arm
    /// a single coalescing timer to wake the host main thread if no
    /// `gui_set_size` arrives before [`OFF_THREAD_RESIZE_FALLBACK_DELAY`].
    pub(crate) fn arm(&self, pw: u32, ph: u32, seq_at_request: u64, host_queue: Arc<HostQueue>) {
        let should_spawn = {
            let mut inner = self.state.0.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.closed {
                return;
            }
            inner.pending = Some(PendingOffThreadResize {
                pw,
                ph,
                seq_at_request,
                deadline: Instant::now() + OFF_THREAD_RESIZE_FALLBACK_DELAY,
            });
            inner.wake_queue = Some(host_queue);
            if inner.waiter_active {
                false
            } else {
                inner.waiter_active = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let mut slot = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev) = slot.take() {
            let _ = prev.join();
        }
        let state = Arc::clone(&self.state);
        if let Ok(handle) = std::thread::Builder::new()
            .name("moose-clap-resize-fallback".into())
            .spawn(move || {
                loop {
                    let wake = {
                        let mut inner = state.0.lock().unwrap_or_else(PoisonError::into_inner);
                        if inner.closed {
                            inner.waiter_active = false;
                            return;
                        }
                        let Some(pending) = inner.pending else {
                            inner.waiter_active = false;
                            return;
                        };
                        let now = Instant::now();
                        if now < pending.deadline {
                            let wait = pending.deadline.saturating_duration_since(now);
                            let (guard, _) = state
                                .1
                                .wait_timeout(inner, wait)
                                .unwrap_or_else(PoisonError::into_inner);
                            drop(guard);
                            continue;
                        }
                        inner.waiter_active = false;
                        inner.wake_queue.take()
                    };
                    if let Some(queue) = wake {
                        queue.signal(HostSignal::EDITOR_WAKE);
                    }
                    return;
                }
            })
        {
            *slot = Some(handle);
        } else {
            // Thread spawn failed (OS resource limit): fall back to waking
            // the main thread directly once without blocking.
            let wake = {
                let mut inner = self.state.0.lock().unwrap_or_else(PoisonError::into_inner);
                inner.waiter_active = false;
                inner.wake_queue.take()
            };
            if let Some(queue) = wake {
                queue.signal(HostSignal::EDITOR_WAKE);
            }
        }
    }

    /// Cancel any pending off-thread fallback (e.g. once the host delivers
    /// `gui_set_size` or the editor closes).
    pub(crate) fn cancel(&self) {
        let mut inner = self.state.0.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.pending.is_some() || inner.wake_queue.is_some() {
            inner.pending = None;
            inner.wake_queue = None;
            self.state.1.notify_all();
        }
    }

    /// Permanently close and join any active fallback waiter during plugin
    /// teardown so no thread outlives the instance or module.
    pub(crate) fn close(&self) {
        {
            let mut inner = self.state.0.lock().unwrap_or_else(PoisonError::into_inner);
            inner.closed = true;
            inner.pending = None;
            inner.wake_queue = None;
            self.state.1.notify_all();
        }
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Whether a deferred off-thread resize has reached its fallback deadline
    /// with no intervening host `gui_set_size`.
    #[must_use]
    pub(crate) fn has_due(&self, current_seq: u64) -> bool {
        let inner = self.state.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .pending
            .is_some_and(|p| p.seq_at_request == current_seq && Instant::now() >= p.deadline)
    }

    /// Take the deferred off-thread resize if its fallback deadline has elapsed
    /// and no host `gui_set_size` arrived in the meantime.
    #[must_use]
    pub(crate) fn take_if_due(&self, current_seq: u64) -> Option<(u32, u32)> {
        let mut inner = self.state.0.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = inner.pending?;
        if pending.seq_at_request != current_seq {
            inner.pending = None;
            inner.wake_queue = None;
            self.state.1.notify_all();
            return None;
        }
        if Instant::now() < pending.deadline {
            return None;
        }
        inner.pending = None;
        inner.wake_queue = None;
        self.state.1.notify_all();
        Some((pending.pw, pending.ph))
    }
}

impl Drop for DeferredOffThreadResize {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// GUI extension
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
use clap_sys::ext::gui::CLAP_WINDOW_API_COCOA;
#[cfg(target_os = "windows")]
use clap_sys::ext::gui::CLAP_WINDOW_API_WIN32;
use clap_sys::ext::gui::{
    CLAP_EXT_GUI, clap_gui_resize_hints, clap_host_gui, clap_plugin_gui, clap_window,
};
#[cfg(target_os = "linux")]
use clap_sys::ext::gui::{CLAP_WINDOW_API_WAYLAND, CLAP_WINDOW_API_X11};

pub(crate) unsafe extern "C" fn gui_is_api_supported<P: PluginExport>(
    plugin: *const clap_plugin,
    api: *const c_char,
    is_floating: bool,
) -> bool {
    if api.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "gui_is_api_supported", false, || {
        // SAFETY: `api` is non-null (checked above) and NUL-terminated per CLAP.
        let api = unsafe { CStr::from_ptr(api) };
        #[cfg(not(target_os = "linux"))]
        let _ = data;
        #[cfg(target_os = "linux")]
        if api == CLAP_WINDOW_API_WAYLAND {
            if !is_floating {
                return false;
            }
            let mut gui = data.gui.enter();
            if gui.editor.is_none() {
                gui.editor = (data.editor_builder)(data.params_arc.clone());
            }
            return gui
                .editor
                .as_ref()
                .is_some_and(|editor| editor.supports_floating_wayland());
        }
        #[cfg(target_os = "linux")]
        if api == CLAP_WINDOW_API_X11 && is_floating {
            let mut gui = data.gui.enter();
            if gui.editor.is_none() {
                gui.editor = (data.editor_builder)(data.params_arc.clone());
            }
            return gui
                .editor
                .as_ref()
                .is_some_and(|editor| editor.supports_floating_x11());
        }
        #[cfg(all(target_os = "linux", feature = "clap-draft"))]
        if api == wayland_nested::API {
            // SAFETY: `data.host` is live for the instance's lifetime.
            let supported = unsafe { wayland_nested::host_supports(data.host.as_ptr()) };
            if is_floating || !supported {
                return false;
            }
            let mut gui = data.gui.enter();
            if gui.editor.is_none() {
                gui.editor = (data.editor_builder)(data.params_arc.clone());
            }
            return gui
                .editor
                .as_ref()
                .is_some_and(|editor| editor.supports_wayland_embedding());
        }
        if is_floating {
            return false;
        }
        #[cfg(target_os = "macos")]
        if api == CLAP_WINDOW_API_COCOA {
            return true;
        }
        #[cfg(target_os = "windows")]
        if api == CLAP_WINDOW_API_WIN32 {
            return true;
        }
        #[cfg(target_os = "linux")]
        if api == CLAP_WINDOW_API_X11 {
            return true;
        }
        false
    })
}

pub(crate) unsafe extern "C" fn gui_get_preferred_api<P: PluginExport>(
    plugin: *const clap_plugin,
    api: *mut *const c_char,
    is_floating: *mut bool,
) -> bool {
    if api.is_null() || is_floating.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "gui_get_preferred_api", false, || {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `api` and `is_floating` are non-null writable out-pointers.
            unsafe {
                *api = CLAP_WINDOW_API_COCOA.as_ptr();
                *is_floating = false;
            }
            return true;
        }
        #[cfg(target_os = "windows")]
        {
            // SAFETY: `api` and `is_floating` are non-null writable out-pointers.
            unsafe {
                *api = CLAP_WINDOW_API_WIN32.as_ptr();
                *is_floating = false;
            }
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            // Embedded X11 whenever an X server (incl. XWayland) is reachable:
            // embedding hosts such as Bitwig follow this preference and never
            // show a floating window. Floating Wayland stays available to
            // hosts that request it, and is preferred only when no X11 server
            // is reachable.
            if wayland_display_present() && cached_x11_reachability() == Some(false) {
                // SAFETY: `plugin` is live and `CLAP_WINDOW_API_WAYLAND` is a static CStr.
                if unsafe {
                    gui_is_api_supported::<P>(plugin, CLAP_WINDOW_API_WAYLAND.as_ptr(), true)
                } {
                    // SAFETY: `api` and `is_floating` are non-null writable out-pointers.
                    unsafe {
                        *api = CLAP_WINDOW_API_WAYLAND.as_ptr();
                        *is_floating = true;
                    }
                    return true;
                }
            }
            // SAFETY: `api` and `is_floating` are non-null writable out-pointers.
            unsafe {
                *api = CLAP_WINDOW_API_X11.as_ptr();
                *is_floating = false;
            }
            return true;
        }
        #[allow(unreachable_code)]
        false
    })
}

/// Resolve the window API for `gui_create`. CLAP allows a null or empty
/// `api` when `is_floating` is true, in which case the plugin picks a
/// supported floating API on the current platform; embedded GUIs must
/// specify one.
unsafe fn resolve_create_api<P: PluginExport>(
    plugin: *const clap_plugin,
    api: *const c_char,
    is_floating: bool,
) -> Option<*const c_char> {
    // SAFETY: `api` is non-null, and a CLAP API id is NUL-terminated, so its first byte is
    // readable.
    if !api.is_null() && unsafe { *api } != 0 {
        // SAFETY: Same live `plugin` and a non-empty NUL-terminated `api`.
        return unsafe { gui_is_api_supported::<P>(plugin, api, is_floating) }.then_some(api);
    }
    if !is_floating {
        return None;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: The host calls this with the live `clap_plugin` from `create_plugin_instance`, so
    // `try_data_from_plugin` yields its `ClapPluginData<P>`; `api` is null here, and each
    // candidate is a static C string.
    unsafe {
        let candidates = if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
            [
                CLAP_WINDOW_API_WAYLAND.as_ptr(),
                CLAP_WINDOW_API_X11.as_ptr(),
            ]
        } else {
            [
                CLAP_WINDOW_API_X11.as_ptr(),
                CLAP_WINDOW_API_WAYLAND.as_ptr(),
            ]
        };
        candidates
            .into_iter()
            .find(|&candidate| gui_is_api_supported::<P>(plugin, candidate, true))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = plugin;
        None
    }
}

pub(crate) unsafe extern "C" fn gui_create<P: PluginExport>(
    plugin: *const clap_plugin,
    api: *const c_char,
    is_floating: bool,
) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // The editor builder is author code; firewall and latch its construction so
    // a panic can't unwind across the C ABI (false = "no editor created").
    run_latched_main_callback::<P, bool>(data, "gui_create", false, || {
        data.scale.record_ui_thread();
        // SAFETY: `plugin` is live and `api` is null or NUL-terminated per CLAP.
        let Some(api) = (unsafe { resolve_create_api::<P>(plugin, api, is_floating) }) else {
            return false;
        };
        let mut gui = data.gui.enter();
        // SAFETY: `resolve_create_api` only returns a non-null NUL-terminated API string.
        let api_cstr = unsafe { CStr::from_ptr(api) };
        #[cfg(all(target_os = "linux", feature = "clap-draft"))]
        let nested = api_cstr == wayland_nested::API;
        #[cfg(not(all(target_os = "linux", feature = "clap-draft")))]
        let nested = false;
        let mode = if nested {
            GuiMode::WaylandNested
        } else if !is_floating {
            GuiMode::Embedded
        } else if api_cstr.to_bytes() == b"x11" {
            GuiMode::FloatingX11
        } else {
            GuiMode::FloatingWayland
        };
        if gui.gui_created {
            return gui.mode == mode;
        }
        // Built through the cached lock-free editor factory, so opening
        // the GUI never stalls the audio thread (and `--shell` rebuilds
        // from the reloaded dylib).
        if gui.editor.is_none() {
            gui.editor = (data.editor_builder)(data.params_arc.clone());
        }
        data.scale
            .set_can_resize(gui.editor.as_ref().is_some_and(|e| e.can_resize()));
        gui.mode = mode;
        gui.below_min_pushed_back = false;
        data.floating_mode.store(is_floating, Ordering::Release);
        // Floating and nested windows take their scale from the window system.
        if is_floating || nested {
            data.scale.clear_host();
            data.scale.clear_applied_host_scale();
        }
        gui.title = resolved_name(&data.info).into();
        // Each `create` builds a fresh editor, but the host's scale lives
        // on the instance and outlives `destroy`. A host that sets it only
        // once, or calls `set_scale` before `create`, would leave the new
        // editor at 1.0 inside the host-scaled frame `gui_get_size`
        // reports, so replay it. VST3's `cb_gui_open` does the same.
        if let (Some(scale), Some(editor)) = (data.scale.host(), gui.editor.as_mut()) {
            editor.set_scale_factor(scale);
            data.scale.set_applied_host_scale(scale);
        }
        if let Some(ref editor) = gui.editor {
            let (lw, lh) = editor.size();
            let (pw, ph) = data.scale.logical_to_phys(lw, lh);
            data.scale.store_last_phys_size(pw, ph);
        }
        gui.gui_created = gui.editor.is_some();
        // SAFETY: `clap_plugin_gui.create` is `[main-thread]`.
        let main = unsafe { moose_core::thread::MainThread::assume() };
        crate::context_menu::refresh_capability(data, &main);
        gui.gui_created
    })
}

pub(crate) unsafe extern "C" fn gui_destroy<P: PluginExport>(plugin: *const clap_plugin) {
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    // Teardown always runs even when `panic_latch` is already set so editor
    // windows and host registrations are released cleanly; any panic during
    // teardown is caught, latches `panic_latch`, and is reported.
    if run_extern_callback_latched::<P, ()>(&data.panic_latch, "CLAP", "gui_destroy", || {
        // Take the editor out under the cell guard, then release the guard
        // before tearing it down so author teardown code can't re-enter the
        // cell (e.g. a stray `request_resize`).
        let editor = {
            let mut gui = data.gui.enter();
            data.deferred_offthread_resize.cancel();
            data.floating_visible.store(false, Ordering::Release);
            let _ = data.host_queue.take(HostSignal::FLOATING_CLOSED);
            gui.visible = false;
            gui.gui_created = false;
            gui.below_min_pushed_back = false;
            gui.editor_timer.set_parent_view(0);
            // SAFETY: `data.host` is live for the instance's lifetime on the main thread.
            unsafe {
                gui.editor_timer.stop(data.host.as_ptr());
            }
            #[cfg(all(target_os = "linux", feature = "clap-draft"))]
            // SAFETY: `data.host` is live for the instance's lifetime on the main thread.
            unsafe {
                wayland_nested::unregister(data.host.as_ptr(), &mut gui.nested);
            }
            gui.editor.take()
        };
        if let Some(mut editor) = editor {
            let diag = data.diagnostics.handle();
            moose_core::diagnostics::with_active_session(&diag, || {
                editor.close();
            });
            // Cancel again after `editor.close()` so an in-flight off-thread resize
            // emitted while the editor was tearing down cannot arm a fallback for a
            // subsequent editor reopen.
            data.deferred_offthread_resize.cancel();
            data.diagnostics.record_editor_close_ok();
        }
    })
    .is_none()
    {
        // SAFETY: `data` belongs to a live instance on the main thread.
        unsafe { crate::plugin::report_latched_panic(data) };
    }
}

pub(crate) unsafe extern "C" fn gui_set_scale<P: PluginExport>(
    plugin: *const clap_plugin,
    scale: f64,
) -> bool {
    // macOS: the Cocoa GUI API is in logical points and AppKit applies
    // the backing scale, so refuse (the spec's answer for "the OS
    // handles scaling"). Accepting would divide host sizes by it.
    if cfg!(target_os = "macos") || !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `Editor::set_scale_factor` is author code; firewall and latch it so a
    // panic can't unwind across the C ABI (false = "scale not applied").
    run_latched_main_callback::<P, bool>(data, "gui_set_scale", false, || {
        data.scale.record_ui_thread();
        if data.floating_mode.load(Ordering::Acquire) {
            return false;
        }
        let scale = scale.clamp(
            moose_core::editor::MIN_EDITOR_SCALE,
            moose_core::editor::MAX_EDITOR_SCALE,
        );
        // Store host DPI atomically BEFORE `try_enter()` so scale updates
        // delivered while `data.gui` is contended are never dropped.
        let changed = data.scale.host() != Some(scale);
        data.scale.set_host(scale);
        let Some(mut gui) = data.gui.try_enter() else {
            data.host_queue.signal(HostSignal::EDITOR_WAKE);
            return true;
        };
        if gui.mode != GuiMode::Embedded {
            data.scale.clear_host();
            data.scale.clear_applied_host_scale();
            return false;
        }
        let Some(editor) = gui.editor.as_mut() else {
            return true;
        };
        editor.set_scale_factor(scale);
        data.scale.set_applied_host_scale(scale);
        // An open window's physical size follows the scale; tell the host so
        // its frame matches (it need not re-query `get_size` on its own).
        let (lw, lh) = editor.size();
        let (pw, ph) = data.scale.logical_to_phys(lw, lh);
        data.scale.store_last_phys_size(pw, ph);
        let open = editor.is_open() && gui.gui_created;
        let view_scale = data.scale.view_rect_scale();
        drop(gui);
        if changed && open && lw > 0 && lh > 0 {
            // SAFETY: `data` belongs to a live instance for its lifetime.
            let _ = unsafe { request_host_resize_for_data(data, view_scale, lw, lh) };
        }
        true
    })
}

pub(crate) unsafe extern "C" fn gui_get_size<P: PluginExport>(
    plugin: *const clap_plugin,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    if width.is_null() || height.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `Editor::size` is author code; firewall and latch it so a panic can't
    // unwind across the C ABI (false = "size unavailable").
    run_latched_main_callback::<P, bool>(data, "gui_get_size", false, || {
        data.scale.record_ui_thread();
        // Re-entered while an outer GUI callback holds the cell (mid-resize):
        // report the size the plugin just requested through `request_resize`
        // (or the last cached physical size), leaving the host's value when
        // there is none - never re-enter the cell.
        let Some(mut gui) = data.gui.try_enter() else {
            let Some((pw, ph)) = data.scale.busy_phys_size() else {
                return false;
            };
            // SAFETY: `width` and `height` are non-null (checked on entry) and writable.
            unsafe {
                *width = pw;
                *height = ph;
            }
            return true;
        };
        // Replay any pending host scale and apply a resize stashed while the
        // cell was busy (or an overdue off-thread silent-`true` fallback)
        // before reporting.
        let pending = data.scale.take_pending_resize();
        let overdue_fallback = if pending.is_none() {
            data.deferred_offthread_resize
                .take_if_due(data.scale.set_size_seq())
        } else {
            None
        };
        if let Some(editor) = gui.editor.as_mut() {
            if let Some(scale) = data.scale.host()
                && data.scale.applied_host_scale() != Some(scale)
            {
                editor.set_scale_factor(scale);
                data.scale.set_applied_host_scale(scale);
            }
            data.scale.note_window(editor.as_ref());
            if let Some((pw, ph)) = pending {
                apply_physical_resize(editor.as_mut(), pw, ph, data.scale.view_rect_scale());
            } else if let Some((pw, ph)) = overdue_fallback {
                apply_physical_resize_if_changed(
                    editor.as_mut(),
                    pw,
                    ph,
                    data.scale.view_rect_scale(),
                );
            }
        }
        if let Some(ref editor) = gui.editor {
            data.scale.note_window(editor.as_ref());
            let (w, h) = editor.size();
            // Like VST3, the CLAP spec describes gui size as pixels, but
            // macOS AppKit handles Retina backing automatically. On macOS
            // `view_rect_scale()` is always 1.0 (logical points); on
            // Windows/Linux it uses `effective()` (default 1.0 if the host
            // never called `gui.set_scale`).
            let (pw, ph) = data.scale.logical_to_phys(w, h);
            data.scale.store_last_phys_size(pw, ph);
            // SAFETY: `width` and `height` are non-null (checked on entry) and writable.
            unsafe {
                *width = pw;
                *height = ph;
            }
            return true;
        }
        false
    })
}

pub(crate) unsafe extern "C" fn gui_can_resize<P: PluginExport>(
    plugin: *const clap_plugin,
) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `Editor::can_resize` is author code; firewall and latch it (false = "not resizable").
    // Hosts on Windows/macOS (e.g. PreSonus Studio Pro) can synchronously re-enter
    // `gui_can_resize` while `gui_set_parent` or `on_timer` already holds `data.gui`;
    // answer from the cached atomic instead of panicking on `PluginCell::enter()`.
    run_latched_main_callback::<P, bool>(data, "gui_can_resize", false, || {
        if let Some(gui) = data.gui.try_enter() {
            let can = gui.editor.as_ref().is_some_and(|e| e.can_resize());
            data.scale.set_can_resize(can);
            can
        } else {
            data.scale.can_resize()
        }
    })
}

pub(crate) unsafe extern "C" fn gui_set_parent<P: PluginExport>(
    plugin: *const clap_plugin,
    window: *const clap_window,
) -> bool {
    if window.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `editor.open` is author GUI-construction code; firewall and latch it so a
    // panic can't unwind across the C ABI (false = "parenting failed").
    run_latched_main_callback::<P, bool>(data, "gui_set_parent", false, || {
        // SAFETY: `plugin` is live and `window` is non-null (checked above).
        unsafe { gui_set_parent_inner::<P>(plugin, data, window) }
    })
}

pub(crate) unsafe fn gui_set_parent_inner<P: PluginExport>(
    plugin: *const clap_plugin,
    data: &crate::data::ClapPluginData<P>,
    window: *const clap_window,
) -> bool {
    // SAFETY: `data` is the live `ClapPluginData<P>` for `plugin`. `window` is null-checked before
    // `(*window).api` is read, and the host keeps the parent window alive until `gui_destroy`.
    unsafe {
        data.scale.record_ui_thread();
        if window.is_null() || !gui_is_api_supported::<P>(plugin, (*window).api, false) {
            return false;
        }
        let mut gui = data.gui.enter();
        if !gui.gui_created || gui.mode != GuiMode::Embedded {
            return false;
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        gui.editor_timer.stop(data.host.as_ptr());
        gui.editor_timer.set_parent_view(0);
        let Some(editor) = gui.editor.as_mut() else {
            return false;
        };

        #[cfg(target_os = "macos")]
        let parent_ptr = (*window).specific.cocoa;
        #[cfg(target_os = "windows")]
        let parent_ptr = (*window).specific.win32;
        #[cfg(target_os = "linux")]
        let parent_ptr = (*window).specific.ptr;

        if parent_ptr.is_null() {
            return false;
        }

        let context = editor_context::<P>(plugin);

        #[cfg(target_os = "macos")]
        let handle = RawWindowHandle::AppKit(parent_ptr);
        #[cfg(target_os = "windows")]
        let handle = RawWindowHandle::Win32(parent_ptr);
        #[cfg(target_os = "linux")]
        let handle = RawWindowHandle::X11(parent_ptr as u64);

        let diag = data.diagnostics.handle();
        data.diagnostics.milestone(
            moose_core::diagnostics::Milestone::EditorOpenEnter,
            "clap_embedded",
        );
        moose_core::diagnostics::with_active_session(&diag, || {
            editor.open(handle, context);
        });
        // `set_parent` "returns true on success": no window, no success.
        if !editor.is_open() {
            gui.editor_timer.set_parent_view(0);
            return false;
        }
        // Discover the monitor DPI right after `editor.open()`, replay any
        // host scale (including one stored while `gui` was contended), update
        // cached capabilities/size, and drain any stashed pending resize.
        let first_window_dpi = data.scale.note_window_first_dpi(editor.as_ref());
        if let Some(scale) = data.scale.host() {
            editor.set_scale_factor(scale);
            data.scale.set_applied_host_scale(scale);
        }
        data.scale.set_can_resize(editor.can_resize());
        let mut drained_pending_resize = false;
        if let Some((pw, ph)) = data.scale.take_pending_resize() {
            apply_physical_resize(editor.as_mut(), pw, ph, data.scale.view_rect_scale());
            drained_pending_resize = true;
        }
        let (lw, lh) = editor.size();
        let (pw, ph) = data.scale.logical_to_phys(lw, lh);
        data.scale.store_last_phys_size(pw, ph);
        let view_scale = data.scale.view_rect_scale();
        gui.visible = true;
        gui.editor_timer.set_parent_view(parent_ptr as usize);
        // Embedded macOS/Windows editors run on the host main thread and need a
        // ~60 Hz timer pump (host `clap.timer-support`, or OS fallback).
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let _ = gui.editor_timer.start::<P>(data.host.as_ptr(), plugin);
        // Creating the native window invalidates the host's cached capability.
        context_menu::refresh_capability(data, &moose_core::thread::MainThread::assume());
        // baseview attaches its child NSView at the parent's
        // `(0, 0)`. NSView's coordinate system is unflipped, so
        // `(0, 0)` is the parent's bottom-left - which renders the
        // editor anchored to the bottom-left of Reaper's plugin
        // area when Reaper opens the window at a size larger than
        // the editor's natural dimensions (the common case for
        // backends whose `editor.set_size` doesn't actually apply,
        // e.g. vizia: Reaper falls back to a default plugin-window
        // size and our child sits in the corner of all that extra
        // space). Re-anchor the child to the parent's top with a
        // fully-fixed autoresize mask (`0`) - the parent grows the
        // empty space below/right of the child rather than dragging
        // the child along. We re-pin per-frame from the editor
        // (`reanchor_to_superview_top` in `on_frame`) since
        // baseview's `setFrameSize:` notifications during embed can
        // override the origin we set here.
        #[cfg(target_os = "macos")]
        if !data.scale.can_resize() {
            anchor_child_to_top(parent_ptr);
        }
        drop(gui);
        // If `note_window` just transitioned `window` from `None` to `Some(dpi)`
        // (`dpi != 1.0`) while the host sent no content scale, ask the host to
        // resize its HWND/X11 frame to physical pixels instead of clipping at 1.0x.
        if !drained_pending_resize
            && !cfg!(target_os = "macos")
            && first_window_dpi.is_some()
            && lw > 0
            && lh > 0
        {
            let _ = request_host_resize_for_data(data, view_scale, lw, lh);
        }
        true
    }
}

/// Compute top-anchored Cocoa origin `y` and autoresizing mask for a fixed-size
/// subview inside a flipped (`origin.y = 0` at top) or unflipped (`origin.y = 0`
/// at bottom) parent `NSView`.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn top_anchor_y_and_mask(parent_h: f64, child_h: f64, is_flipped: bool) -> (f64, u64) {
    const NSVIEW_MAX_X_MARGIN: u64 = 4;
    const NSVIEW_MIN_Y_MARGIN: u64 = 8;
    const NSVIEW_MAX_Y_MARGIN: u64 = 32;
    if is_flipped {
        (0.0, NSVIEW_MAX_Y_MARGIN | NSVIEW_MAX_X_MARGIN)
    } else {
        (
            parent_h - child_h,
            NSVIEW_MIN_Y_MARGIN | NSVIEW_MAX_X_MARGIN,
        )
    }
}

/// Move every direct subview of `parent` so its top edge sits at
/// the parent's top in Cocoa coordinates (`y = 0.0` when `[parent isFlipped]`,
/// `parent_h - child_h` when unflipped). Pinning keeps the bottom and right
/// margins flexible so a larger parent grows empty space below and to the right
/// of the fixed-size child rather than dragging the child along.
///
/// # Safety
///
/// `parent` is null or a live `NSView`, and this runs on the main thread.
#[cfg(target_os = "macos")]
pub(crate) unsafe fn anchor_child_to_top(parent: *mut c_void) {
    use objc2::runtime::AnyObject;
    use objc2::{Encode, Encoding, msg_send};
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsPoint {
        x: f64,
        y: f64,
    }
    // SAFETY: `NsPoint` is `#[repr(C)]` with two `f64`s, exactly the layout of `CGPoint` that this
    // encoding names.
    unsafe impl Encode for NsPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsSize {
        width: f64,
        height: f64,
    }
    // SAFETY: `NsSize` is `#[repr(C)]` with two `f64`s, exactly the layout of `CGSize` that this
    // encoding names.
    unsafe impl Encode for NsSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }
    // SAFETY: `NsRect` is `#[repr(C)]` with an `NsPoint` then an `NsSize`, exactly `CGRect`'s
    // layout.
    unsafe impl Encode for NsRect {
        const ENCODING: Encoding =
            Encoding::Struct("CGRect", &[NsPoint::ENCODING, NsSize::ENCODING]);
    }
    if parent.is_null() {
        return;
    }
    // SAFETY: `parent` is non-null and, per the caller's contract, the host's live `NSView`, used
    // on the main thread. Every message sent here (`isFlipped`, `frame`, `subviews`, `count`,
    // `objectAtIndex:`, `setFrameOrigin:`, `setAutoresizingMask:`) exists on `NSView`/`NSArray`
    // with the declared return types, and the null results are checked.
    unsafe {
        let parent_obj = parent.cast::<AnyObject>();
        let is_flipped: bool = msg_send![parent_obj, isFlipped];
        let parent_frame: NsRect = msg_send![parent_obj, frame];
        let subviews: *mut AnyObject = msg_send![parent_obj, subviews];
        if subviews.is_null() {
            return;
        }
        let count: usize = msg_send![subviews, count];
        for i in 0..count {
            let child: *mut AnyObject = msg_send![subviews, objectAtIndex: i];
            if child.is_null() {
                continue;
            }
            let child_frame: NsRect = msg_send![child, frame];
            let (y, mask) = top_anchor_y_and_mask(
                parent_frame.size.height,
                child_frame.size.height,
                is_flipped,
            );
            let new_origin = NsPoint {
                x: child_frame.origin.x,
                y,
            };
            let _: () = msg_send![child, setFrameOrigin: new_origin];
            let _: () = msg_send![child, setAutoresizingMask: mask];
        }
    }
}

pub(crate) unsafe extern "C" fn gui_show<P: PluginExport>(plugin: *const clap_plugin) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "gui_show", false, || {
        data.scale.record_ui_thread();
        let Some(mut gui) = data.gui.try_enter() else {
            return false;
        };
        if !gui.gui_created {
            return false;
        }
        if matches!(gui.mode, GuiMode::Embedded | GuiMode::WaylandNested) {
            if !gui.visible
                && let Some(editor) = gui.editor.as_mut()
            {
                let _ = editor.set_visible(true);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if gui.mode == GuiMode::Embedded
                && !gui.visible
                && gui.editor.as_ref().is_some_and(|e| e.is_open())
            {
                // SAFETY: `data.host` and `plugin` are live on the main thread.
                let _ = unsafe { gui.editor_timer.start::<P>(data.host.as_ptr(), plugin) };
            }
            gui.visible = true;
            return true;
        }
        if gui.visible && data.floating_visible.load(Ordering::Acquire) {
            return true;
        }
        gui.visible = false;
        let title = gui.title.clone();
        let mode = gui.mode;
        let Some(editor) = gui.editor.as_mut() else {
            return false;
        };
        if editor.is_open() && editor.set_visible(true) {
            data.floating_visible.store(true, Ordering::Release);
            gui.visible = true;
            return true;
        }
        let visible = data.floating_visible.clone();
        let queue = Arc::clone(&data.host_queue);
        visible.store(true, Ordering::Release);
        let on_close: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if visible.swap(false, Ordering::AcqRel) {
                // `gui.closed` is [main-thread].
                queue.signal(HostSignal::FLOATING_CLOSED);
            }
        });
        let diag = data.diagnostics.handle();
        data.diagnostics.milestone(
            moose_core::diagnostics::Milestone::EditorOpenEnter,
            "clap_floating",
        );
        let opened = moose_core::diagnostics::with_active_session(&diag, || match mode {
            GuiMode::FloatingX11 => {
                // SAFETY: `plugin` is live for the instance's lifetime.
                let ctx = unsafe { editor_context::<P>(plugin) };
                editor.open_floating_x11(ctx, &title, on_close)
            }
            GuiMode::FloatingWayland => {
                // SAFETY: `plugin` is live for the instance's lifetime.
                let ctx = unsafe { editor_context::<P>(plugin) };
                editor.open_floating_wayland(ctx, &title, on_close)
            }
            GuiMode::Embedded | GuiMode::WaylandNested => false,
        });
        data.floating_visible.store(opened, Ordering::Release);
        data.scale.note_window(editor.as_ref());
        gui.visible = opened;
        opened
    })
}

pub(crate) unsafe extern "C" fn gui_hide<P: PluginExport>(plugin: *const clap_plugin) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "gui_hide", false, || {
        let Some(mut gui) = data.gui.try_enter() else {
            return false;
        };
        if !gui.gui_created {
            return false;
        }
        let floating = matches!(gui.mode, GuiMode::FloatingX11 | GuiMode::FloatingWayland);
        if floating {
            data.floating_visible.store(false, Ordering::Release);
        }
        if let Some(editor) = gui.editor.as_mut()
            && !editor.set_visible(false)
            && floating
            && editor.is_open()
        {
            // Legacy floating editors that do not implement native `set_visible`
            // only support closing on hide and reopening on show.
            let diag = data.diagnostics.handle();
            moose_core::diagnostics::with_active_session(&diag, || {
                editor.close();
            });
            data.diagnostics.record_editor_close_ok();
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if gui.mode == GuiMode::Embedded {
            // SAFETY: `data.host` is live on the main thread.
            unsafe {
                gui.editor_timer.stop(data.host.as_ptr());
            }
        }
        gui.visible = false;
        true
    })
}

/// Reports horizontal/vertical/aspect-ratio constraints from the
/// editor. Returns `false` when the editor isn't resizable (Bitwig's
/// probe-call still gets a meaningful `false`, not a `None` slot).
pub(crate) unsafe extern "C" fn gui_get_resize_hints<P: PluginExport>(
    plugin: *const clap_plugin,
    hints: *mut clap_gui_resize_hints,
) -> bool {
    if hints.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `Editor::can_resize` / `aspect_ratio` are author code; firewall and latch
    // them (false = "no hints").
    run_latched_main_callback::<P, bool>(data, "gui_get_resize_hints", false, || {
        let Some(gui) = data.gui.try_enter() else {
            return false;
        };
        let Some(editor) = gui.editor.as_ref() else {
            return false;
        };
        if !editor.can_resize() {
            return false;
        }
        let (aw, ah) = editor.aspect_ratio().unwrap_or((0, 0));
        let (min, max) = (editor.min_size(), editor.max_size());
        let out = clap_gui_resize_hints {
            can_resize_horizontally: min.0 < max.0,
            can_resize_vertically: min.1 < max.1,
            preserve_aspect_ratio: editor.aspect_ratio().is_some(),
            aspect_ratio_width: aw,
            aspect_ratio_height: ah,
        };
        // SAFETY: `hints` is non-null (checked on entry) and writable per CLAP.
        unsafe { ptr::write(hints, out) };
        true
    })
}

/// Forward a platform transient parent window handle to the editor.
///
/// CLAP defines no exported Wayland display connection or xdg-foreign token for
/// `CLAP_WINDOW_API_WAYLAND`, so raw Wayland transient handles are rejected
/// (`false`) rather than treating a foreign `wl_surface*` as our own object.
pub(crate) unsafe extern "C" fn gui_set_transient<P: PluginExport>(
    plugin: *const clap_plugin,
    window: *const clap_window,
) -> bool {
    if window.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "gui_set_transient", false, || {
        // SAFETY: `window` was checked non-null above and is live for this call per CLAP.
        let win = unsafe { &*window };
        if win.api.is_null() {
            return false;
        }
        // SAFETY: `win.api` is non-null and NUL-terminated per CLAP.
        let api = unsafe { CStr::from_ptr(win.api) };

        let handle = {
            #[cfg(target_os = "macos")]
            {
                if api == CLAP_WINDOW_API_COCOA {
                    // SAFETY: `api` matched Cocoa, so `specific.cocoa` is the active union field.
                    let ptr = unsafe { win.specific.cocoa };
                    (!ptr.is_null()).then_some(RawWindowHandle::AppKit(ptr))
                } else {
                    None
                }
            }
            #[cfg(target_os = "windows")]
            {
                if api == CLAP_WINDOW_API_WIN32 {
                    // SAFETY: `api` matched Win32, so `specific.win32` is the active union field.
                    let ptr = unsafe { win.specific.win32 };
                    (!ptr.is_null()).then_some(RawWindowHandle::Win32(ptr))
                } else {
                    None
                }
            }
            #[cfg(target_os = "linux")]
            {
                if api == CLAP_WINDOW_API_X11 {
                    // SAFETY: `api` matched X11, so reading the pointer-sized union slot yields
                    // the X11 Window ID without relying on target-dependent `c_ulong` width.
                    let ptr = unsafe { win.specific.ptr };
                    (!ptr.is_null()).then_some(RawWindowHandle::X11(ptr as u64))
                } else {
                    // CLAP's `wayland` API carries a foreign `wl_surface*` on the host's
                    // connection; refuse it here (xdg-foreign uses `clap.gui-xdg-foreign-v2`).
                    let _ = CLAP_WINDOW_API_WAYLAND;
                    None
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
            {
                let _ = api;
                None
            }
        };

        let Some(handle) = handle else {
            return false;
        };
        let Some(mut gui) = data.gui.try_enter() else {
            return false;
        };
        if !gui.gui_created {
            return false;
        }
        gui.editor
            .as_mut()
            .is_some_and(|editor| editor.set_transient(handle))
    })
}

/// Retain a floating title before show and apply changes to an open toplevel.
pub(crate) unsafe extern "C" fn gui_suggest_title<P: PluginExport>(
    plugin: *const clap_plugin,
    title: *const c_char,
) {
    if title.is_null() {
        return;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "gui_suggest_title", (), || {
        let Some(mut gui) = data.gui.try_enter() else {
            return;
        };
        // SAFETY: `title` is non-null (checked on entry) and NUL-terminated per CLAP.
        gui.title = unsafe { CStr::from_ptr(title) }
            .to_string_lossy()
            .into_owned();
        let title = gui.title.clone();
        if gui.mode != GuiMode::Embedded
            && let Some(editor) = gui.editor.as_mut()
        {
            editor.set_floating_title(&title);
        }
    });
}

/// Drain any pending host scale or stashed physical resize when `data.gui` is
/// free (suitable for `on_main_thread` / `editor_wake`).
#[allow(
    dead_code,
    reason = "callable from main-thread wake paths and unit tests"
)]
pub(crate) fn drain_pending_viewport<P: PluginExport>(data: &crate::data::ClapPluginData<P>) {
    data.scale.record_ui_thread();
    let seq = data.scale.set_size_seq();
    if !data.scale.has_pending_host_scale()
        && data.scale.peek_pending_resize().is_none()
        && !data.deferred_offthread_resize.has_due(seq)
    {
        return;
    }
    let Some(mut gui) = data.gui.try_enter() else {
        data.host_queue.signal(HostSignal::EDITOR_WAKE);
        return;
    };
    let Some(editor) = gui.editor.as_mut() else {
        return;
    };
    let mut scale_changed = false;
    if let Some(scale) = data.scale.host()
        && data.scale.applied_host_scale() != Some(scale)
    {
        editor.set_scale_factor(scale);
        data.scale.set_applied_host_scale(scale);
        scale_changed = true;
    }
    data.scale.note_window(editor.as_ref());
    let mut drained_resize = false;
    if let Some((pw, ph)) = data.scale.take_pending_resize() {
        data.deferred_offthread_resize.cancel();
        apply_physical_resize(editor.as_mut(), pw, ph, data.scale.view_rect_scale());
        drained_resize = true;
    } else if let Some((pw, ph)) = data
        .deferred_offthread_resize
        .take_if_due(data.scale.set_size_seq())
    {
        apply_physical_resize_if_changed(editor.as_mut(), pw, ph, data.scale.view_rect_scale());
        drained_resize = true;
    }
    let (lw, lh) = editor.size();
    let (pw, ph) = data.scale.logical_to_phys(lw, lh);
    data.scale.store_last_phys_size(pw, ph);
    let open = editor.is_open() && gui.gui_created && gui.mode == GuiMode::Embedded;
    let view_scale = data.scale.view_rect_scale();
    drop(gui);
    if scale_changed && !drained_resize && open && lw > 0 && lh > 0 {
        // SAFETY: `data` belongs to a live instance for its lifetime.
        let _ = unsafe { request_host_resize_for_data(data, view_scale, lw, lh) };
    }
}

/// Determine whether the calling thread is the CLAP main thread: consult
/// `clap_host_thread_check::is_main_thread` (`[thread-safe]`) when exposed by
/// the host, falling back to `data.scale.is_ui_thread()`.
///
/// # Safety
/// `data` belongs to a live `ClapPluginData<P>` instance.
pub(crate) unsafe fn is_clap_main_thread<P: PluginExport>(
    data: &crate::data::ClapPluginData<P>,
) -> bool {
    let host_ptr = data.host.as_ptr();
    if !host_ptr.is_null() && !data.host_thread_check.is_null() {
        // SAFETY: `host_ptr` and `data.host_thread_check` are live for the instance's lifetime,
        // and `is_main_thread` is `[thread-safe]` per CLAP `ext/thread-check.h`.
        if let Some(check) = unsafe { (*data.host_thread_check).is_main_thread } {
            // SAFETY: `check` is `[thread-safe]` on `host_ptr`.
            return unsafe { check(host_ptr) };
        }
    }
    data.scale.is_ui_thread()
}

/// Ask the host to resize its window to logical `(lw, lh)` via
/// `clap_host_gui.request_resize`, handling hosts that return `true` without
/// synchronously calling `gui_set_size` (explicitly permitted by CLAP `gui.h`):
/// - Tracks `(pw, ph)` via `begin_in_flight_request` so a re-entrant
///   `gui_get_size` while `data.gui` is contended reports `(pw, ph)`.
/// - On the main thread, when `request_resize` returns `true` and
///   `set_size_seq` did NOT increment synchronously, applies `(pw, ph)`
///   immediately if `data.gui.try_enter()` succeeds, else stashes `(pw, ph)`
///   and raises `HostSignal::EDITOR_WAKE`.
/// - Off the main thread (e.g. Linux X11 editor threads), never eagerly stashes
///   or forces `editor.set_size` on return — waits for the host's asynchronous
///   `gui_set_size` (or parent X11 resize) and arms a timed fallback
///   ([`DeferredOffThreadResize`]) only if the host never sends `gui_set_size`.
///
/// # Safety
/// `data` belongs to a live `ClapPluginData<P>` instance.
pub(crate) unsafe fn request_host_resize_for_data<P: PluginExport>(
    data: &crate::data::ClapPluginData<P>,
    host_scale: f64,
    lw: u32,
    lh: u32,
) -> bool {
    if lw == 0 || lh == 0 {
        return false;
    }
    // SAFETY: `data.host` is live; `clap_host_gui.request_resize` is `[thread-safe & !floating]`.
    let (accepted, pw, ph, seq_before) = unsafe {
        let Some(host_gui) = data.host.extension::<clap_host_gui>(CLAP_EXT_GUI) else {
            return false;
        };
        let Some(req) = host_gui.request_resize else {
            return false;
        };
        let scale = if cfg!(target_os = "macos") {
            1.0
        } else {
            host_scale
        };
        let (pw, ph) = scale_logical_to_physical(lw, lh, scale);
        let seq_before = data.scale.set_size_seq();
        let _in_flight = data.scale.begin_in_flight_request(pw, ph);
        let ok = req(data.host.as_ptr(), pw, ph);
        (ok, pw, ph, seq_before)
    };
    if accepted && data.scale.set_size_seq() == seq_before {
        // SAFETY: `data` belongs to the live instance.
        let on_main = unsafe { is_clap_main_thread(data) };
        if on_main {
            if let Some(mut gui) = data.gui.try_enter() {
                if data.scale.set_size_seq() == seq_before {
                    data.scale.clear_pending_resize();
                    data.deferred_offthread_resize.cancel();
                    if let Some(editor) = gui.editor.as_mut() {
                        if let Some(scale) = data.scale.host()
                            && data.scale.applied_host_scale() != Some(scale)
                        {
                            editor.set_scale_factor(scale);
                            data.scale.set_applied_host_scale(scale);
                        }
                        data.scale.note_window(editor.as_ref());
                        apply_physical_resize(
                            editor.as_mut(),
                            pw,
                            ph,
                            data.scale.view_rect_scale(),
                        );
                        let adopted = editor.size();
                        let phys = data.scale.logical_to_phys(adopted.0, adopted.1);
                        data.scale.store_last_phys_size(phys.0, phys.1);
                    }
                }
            } else if data.scale.set_size_seq() == seq_before {
                data.deferred_offthread_resize.cancel();
                data.scale.stash_pending_resize(pw, ph);
                data.host_queue.signal(HostSignal::EDITOR_WAKE);
            }
        } else if data.scale.set_size_seq() == seq_before {
            data.deferred_offthread_resize
                .arm(pw, ph, seq_before, Arc::clone(&data.host_queue));
        }
    }
    accepted
}

/// Host commits a new size. When the editor opts into resizing,
/// delegate to `Editor::set_size`; otherwise accept only the
/// editor's current fixed size (Bitwig probe-quirk - see
/// `gui_get_resize_hints` rationale).
pub(crate) unsafe extern "C" fn gui_set_size<P: PluginExport>(
    plugin: *const clap_plugin,
    width: u32,
    height: u32,
) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `Editor::set_size` / `can_resize` / `size` are author code; firewall and
    // latch them (false = "size rejected").
    run_latched_main_callback::<P, bool>(data, "gui_set_size", false, || {
        data.scale.record_ui_thread();
        data.scale.bump_set_size_seq();
        data.deferred_offthread_resize.cancel();
        // A host answering a plugin `request_resize` (`request_host_resize_for_data`)
        // synchronously calls `set_size` back here while an outer GUI callback
        // (open / set_scale / a re-entrant set_size) still holds the cell.
        // `try_enter` avoids the same-thread aliasing re-entry: apply when
        // free, else stash for `gui_get_size` / wake to apply once free.
        let Some(mut gui) = data.gui.try_enter() else {
            data.scale.stash_pending_resize(width, height);
            data.host_queue.signal(HostSignal::EDITOR_WAKE);
            return true;
        };
        // A direct `gui_set_size` supersedes any stale deferred resize.
        data.scale.clear_pending_resize();
        let crate::data::ClapGui {
            editor,
            below_min_pushed_back,
            ..
        } = &mut *gui;
        let Some(editor) = editor.as_mut() else {
            return false;
        };
        if let Some(scale) = data.scale.host()
            && data.scale.applied_host_scale() != Some(scale)
        {
            editor.set_scale_factor(scale);
            data.scale.set_applied_host_scale(scale);
        }
        data.scale.note_window(editor.as_ref());
        let view_scale = data.scale.view_rect_scale();
        if editor.can_resize() {
            // Host passes physical points (logical points on macOS); moose works
            // in logical. Divide by `view_rect_scale()` before handing to the
            // editor so `set_size` receives the same units `size()` returns.
            // Fit the largest on-ratio box inside `[min_size, max_size]`.
            // When the host requests a size below `min_size()` on either axis,
            // latch push-back to a single `request_resize` until the host
            // returns at or above `min_size()` on both axes so a host that
            // rejects or echoes below-min sizes cannot spin into a ping-pong
            // loop, while keeping above-min off-ratio drags and rounding
            // convergence responsive.
            let req = scale_physical_to_logical(width, height, view_scale);
            let (lw, lh) = fit_logical_size(req.0, req.1, editor.as_ref());
            let (min_w, min_h) = editor.min_size();
            let below_min = req.0 < min_w.max(1) || req.1 < min_h.max(1);
            let should_push_back = if below_min {
                let first = !*below_min_pushed_back;
                *below_min_pushed_back = true;
                first
            } else {
                *below_min_pushed_back = false;
                true
            };
            let accepted = editor.set_size(lw, lh);
            let adopted = editor.size();
            let (pw, ph) = data.scale.logical_to_phys(adopted.0, adopted.1);
            data.scale.store_last_phys_size(pw, ph);
            drop(gui);
            if accepted && should_push_back && adopted != req {
                // SAFETY: `data` belongs to a live instance for its lifetime.
                let _ =
                    unsafe { request_host_resize_for_data(data, view_scale, adopted.0, adopted.1) };
            }
            accepted
        } else {
            // Drop the editor borrow before `gui_get_size` re-enters the cell.
            drop(gui);
            let mut current_w: u32 = 0;
            let mut current_h: u32 = 0;
            // SAFETY: `plugin` is live and `current_w`/`current_h` are local out slots.
            if !unsafe { gui_get_size::<P>(plugin, &raw mut current_w, &raw mut current_h) } {
                return false;
            }
            width == current_w && height == current_h
        }
    })
}

/// Host asks "what's the nearest size you can render at?". CLAP
/// defines this as "clamp to acceptable", not "reject if not exact".
/// Resizable editors clamp to `min_size` / `max_size` and apply the
/// `aspect_ratio` constraint; fixed-size editors snap to current.
pub(crate) unsafe extern "C" fn gui_adjust_size<P: PluginExport>(
    plugin: *const clap_plugin,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    if width.is_null() || height.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // `Editor::can_resize` / `size` are author code; firewall and latch them
    // (false = "no adjustment").
    run_latched_main_callback::<P, bool>(data, "gui_adjust_size", false, || {
        // `try_enter`, not `enter`: a host may query the nearest valid size
        // while an outer GUI callback holds the cell mid resize round-trip
        // (same hazard the `gui_set_size` / `gui_get_size` siblings guard).
        // When busy, leave the host's requested `*width`/`*height` unchanged
        // rather than forming a second `&mut`.
        let Some(gui) = data.gui.try_enter() else {
            return false;
        };
        let Some(editor) = gui.editor.as_ref() else {
            return false;
        };
        data.scale.note_window(editor.as_ref());
        let view_scale = data.scale.view_rect_scale();
        if editor.can_resize() {
            // SAFETY: `width` and `height` are non-null readable/writable in/out pointers.
            let (in_w, in_h) = unsafe { (*width, *height) };
            let req = scale_physical_to_logical(in_w, in_h, view_scale);
            let (lw, lh) = fit_logical_size(req.0, req.1, editor.as_ref());
            // Convert clamped logical back to physical for the host.
            let (pw, ph) = scale_logical_to_physical(lw, lh, view_scale);
            // SAFETY: `width` and `height` are non-null writable out-pointers.
            unsafe {
                *width = pw;
                *height = ph;
            }
            true
        } else {
            // Drop the editor borrow before `gui_get_size` re-enters the cell.
            drop(gui);
            let mut current_w: u32 = 0;
            let mut current_h: u32 = 0;
            // SAFETY: `plugin` is live and `current_w`/`current_h` are local out slots.
            if !unsafe { gui_get_size::<P>(plugin, &raw mut current_w, &raw mut current_h) } {
                return false;
            }
            // SAFETY: `width` and `height` are non-null writable out-pointers.
            unsafe {
                *width = current_w;
                *height = current_h;
            }
            true
        }
    })
}

/// Convert physical points (what the host passes in resize APIs)
/// to logical points (what `Editor` works in). CLAP host scale is
/// 1.0 when the host hasn't called `set_scale`.
pub(crate) fn scale_physical_to_logical(pw: u32, ph: u32, host_scale: f64) -> (u32, u32) {
    moose_core::editor::phys_to_logical(pw, ph, host_scale)
}

/// Apply an accepted physical `(w, h)` to the editor: convert to logical
/// points, fit to the editor's on-ratio box when resizable, and `set_size`.
/// Shared by `gui_set_size`, silent-`true` `request_host_resize_for_data`, and
/// the deferred-resize drain in `gui_get_size` / `gui_set_parent_inner` /
/// `drain_pending_viewport` (including discrete-preset `!can_resize()` plugins
/// whose `request_resize` was accepted silently by the host).
pub(crate) fn apply_physical_resize(editor: &mut dyn Editor, w: u32, h: u32, host_scale: f64) {
    let (lw, lh) = scale_physical_to_logical(w, h, host_scale);
    if editor.can_resize() {
        let (cw, ch) = fit_logical_size(lw, lh, editor);
        editor.set_size(cw, ch);
    } else {
        editor.set_size(lw, lh);
    }
}

/// Apply an overdue off-thread fallback physical `(w, h)` only when the editor
/// has not already converged to the fitted logical size (e.g. via a native X11
/// parent resize).
fn apply_physical_resize_if_changed(editor: &mut dyn Editor, w: u32, h: u32, host_scale: f64) {
    let (lw, lh) = scale_physical_to_logical(w, h, host_scale);
    let target = if editor.can_resize() {
        fit_logical_size(lw, lh, editor)
    } else {
        (lw, lh)
    };
    if editor.size() != target {
        editor.set_size(target.0, target.1);
    }
}

/// Inverse of `scale_physical_to_logical`.
pub(crate) fn scale_logical_to_physical(lw: u32, lh: u32, host_scale: f64) -> (u32, u32) {
    moose_core::editor::logical_to_phys(lw, lh, host_scale)
}

pub(crate) fn make_gui_extension<P: PluginExport>() -> clap_plugin_gui {
    clap_plugin_gui {
        is_api_supported: Some(gui_is_api_supported::<P>),
        get_preferred_api: Some(gui_get_preferred_api::<P>),
        create: Some(gui_create::<P>),
        destroy: Some(gui_destroy::<P>),
        set_scale: Some(gui_set_scale::<P>),
        get_size: Some(gui_get_size::<P>),
        can_resize: Some(gui_can_resize::<P>),
        get_resize_hints: Some(gui_get_resize_hints::<P>),
        adjust_size: Some(gui_adjust_size::<P>),
        set_size: Some(gui_set_size::<P>),
        set_parent: Some(gui_set_parent::<P>),
        set_transient: Some(gui_set_transient::<P>),
        suggest_title: Some(gui_suggest_title::<P>),
        show: Some(gui_show::<P>),
        hide: Some(gui_hide::<P>),
    }
}

// ---------------------------------------------------------------------------
// get_extension
// ---------------------------------------------------------------------------

/// Holds the static extension structs. One per monomorphization, which is fine
/// because we only have one plugin type per shared library.
pub(crate) struct Extensions<P: PluginExport> {
    pub(crate) params: clap_plugin_params,
    pub(crate) remote_controls: clap_plugin_remote_controls,
    pub(crate) state: clap_plugin_state,
    pub(crate) state_context: clap_plugin_state_context,
    pub(crate) preset_load: clap_plugin_preset_load,
    pub(crate) audio_ports: clap_plugin_audio_ports,
    pub(crate) audio_ports_config: clap_plugin_audio_ports_config,
    pub(crate) configurable_audio_ports: clap_plugin_configurable_audio_ports,
    pub(crate) audio_ports_activation: clap_plugin_audio_ports_activation,
    pub(crate) surround: clap_plugin_surround,
    pub(crate) ambisonic: clap_plugin_ambisonic,
    pub(crate) note_ports: clap_plugin_note_ports,
    pub(crate) gui: clap_plugin_gui,
    pub(crate) timer_support: clap_plugin_timer_support,
    pub(crate) latency: clap_plugin_latency,
    pub(crate) tail: clap_plugin_tail,
    pub(crate) thread_pool: clap_plugin_thread_pool,
    pub(crate) render: clap_plugin_render,
    pub(crate) track_info: clap_plugin_track_info,
    pub(crate) note_name: clap_plugin_note_name,
    pub(crate) voice_info: clap_plugin_voice_info,
    pub(crate) param_indication: clap_plugin_param_indication,
    pub(crate) context_menu: clap_plugin_context_menu,
    #[cfg(feature = "clap-draft")]
    pub(crate) params_origin: crate::draft::clap_plugin_params_origin,
    #[cfg(feature = "clap-draft")]
    pub(crate) undo_context: crate::draft::clap_plugin_undo_context,
    #[cfg(feature = "clap-draft")]
    pub(crate) gain_adjustment_metering: crate::draft::clap_plugin_gain_adjustment_metering,
    pub(crate) _phantom: PhantomData<P>,
}

pub(crate) unsafe extern "C" fn latency_get<P: PluginExport>(plugin: *const clap_plugin) -> u32 {
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return 0;
    };
    data.delay.latency()
}

pub(crate) unsafe extern "C" fn tail_get<P: PluginExport>(plugin: *const clap_plugin) -> u32 {
    // SAFETY: `plugin` is null or the live `clap_plugin` from `create_plugin_instance`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return 0;
    };
    data.delay.tail()
}

/// `clap.render`: we have no hard realtime requirement - the plugin can
/// render offline. Returning `false` lets hosts drive an offline bounce.
pub(crate) unsafe extern "C" fn render_has_hard_realtime<P: PluginExport>(
    _plugin: *const clap_plugin,
) -> bool {
    false
}

/// `clap.render::set`: the host announces realtime vs offline. Store the
/// mode; `activate` re-preps with it (hosts deactivate before an offline
/// bounce), and each `process` block reads it for the per-block mode.
pub(crate) unsafe extern "C" fn render_set<P: PluginExport>(
    plugin: *const clap_plugin,
    mode: clap_plugin_render_mode,
) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "render_set", false, || {
        let pm = if mode == CLAP_RENDER_OFFLINE {
            ProcessMode::Offline
        } else {
            ProcessMode::Realtime
        };
        data.render_mode.store(pm.as_u8(), Ordering::Relaxed);
        true
    })
}

impl<P: PluginExport> Extensions<P> {
    pub(crate) fn new() -> Self {
        Self {
            params: make_params_extension::<P>(),
            remote_controls: make_remote_controls_extension::<P>(),
            state: make_state_extension::<P>(),
            state_context: clap_plugin_state_context {
                save: Some(state_context_save::<P>),
                load: Some(state_context_load::<P>),
            },
            preset_load: make_preset_load_extension::<P>(),
            audio_ports: make_audio_ports_extension::<P>(),
            audio_ports_config: make_audio_ports_config_extension::<P>(),
            configurable_audio_ports: clap_plugin_configurable_audio_ports {
                can_apply_configuration: Some(configurable_ports_can_apply::<P>),
                apply_configuration: Some(configurable_ports_apply::<P>),
            },
            audio_ports_activation: clap_plugin_audio_ports_activation {
                can_activate_while_processing: Some(ports_activation_while_processing),
                set_active: Some(ports_activation_set_active::<P>),
            },
            surround: clap_plugin_surround {
                is_channel_mask_supported: Some(surround_mask::<P>),
                get_channel_map: Some(surround_map::<P>),
            },
            ambisonic: clap_plugin_ambisonic {
                is_config_supported: Some(ambisonic_is_config_supported::<P>),
                get_config: Some(ambisonic_get_config::<P>),
            },
            note_ports: make_note_ports_extension::<P>(),
            gui: make_gui_extension::<P>(),
            timer_support: crate::timer::make_extension::<P>(),
            latency: clap_plugin_latency {
                get: Some(latency_get::<P>),
            },
            tail: clap_plugin_tail {
                get: Some(tail_get::<P>),
            },
            thread_pool: clap_plugin_thread_pool {
                exec: Some(crate::process::thread_pool_exec::<P>),
            },
            render: clap_plugin_render {
                has_hard_realtime_requirement: Some(render_has_hard_realtime::<P>),
                set: Some(render_set::<P>),
            },
            track_info: track_info::make_extension::<P>(),
            note_name: note_name::make_extension::<P>(),
            voice_info: voice_info::make_extension::<P>(),
            param_indication: param_indication::make_extension::<P>(),
            context_menu: context_menu::make_extension::<P>(),
            #[cfg(feature = "clap-draft")]
            params_origin: crate::draft_ext::make_params_origin_extension::<P>(),
            #[cfg(feature = "clap-draft")]
            undo_context: crate::draft_ext::make_undo_context_extension::<P>(),
            #[cfg(feature = "clap-draft")]
            gain_adjustment_metering: crate::draft_ext::make_gain_adjustment_metering_extension::<P>(
            ),
            _phantom: PhantomData,
        }
    }
}

pub(crate) unsafe extern "C" fn clap_plugin_get_extension<P: PluginExport>(
    plugin: *const clap_plugin,
    id: *const c_char,
) -> *const c_void {
    if id.is_null() {
        return ptr::null();
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return ptr::null();
    };
    run_extern_callback_with::<P, *const c_void>("CLAP", "get_extension", ptr::null(), || {
        // SAFETY: `id` is non-null (checked above) and NUL-terminated per CLAP.
        let ext_id = unsafe { CStr::from_ptr(id) };
        let extensions = &data.extensions;

        if ext_id == CLAP_EXT_PARAMS {
            return (&raw const extensions.params).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_REMOTE_CONTROLS || ext_id == CLAP_EXT_REMOTE_CONTROLS_COMPAT {
            let generated = (&raw const extensions.remote_controls).cast::<c_void>();
            return run_extern_callback_with::<P, *const c_void>(
                "CLAP",
                "remote controls",
                generated,
                || {
                    P::clap_extension(CLAP_EXT_REMOTE_CONTROLS)
                        .map_or(generated, moose_core::export::CustomClapExtension::as_ptr)
                },
            );
        }
        if ext_id == CLAP_EXT_STATE {
            return (&raw const extensions.state).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_STATE_CONTEXT {
            return (&raw const extensions.state_context).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_PRESET_LOAD || ext_id == CLAP_EXT_PRESET_LOAD_COMPAT {
            return (&raw const extensions.preset_load).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_AUDIO_PORTS {
            return (&raw const extensions.audio_ports).cast::<c_void>();
        }
        // Only advertise config switching when there's more than one
        // layout to switch between; a single-layout plugin is fully
        // described by `audio_ports` alone.
        if ext_id == CLAP_EXT_AUDIO_PORTS_CONFIG {
            return if P::bus_layouts().len() > 1 {
                (&raw const extensions.audio_ports_config).cast::<c_void>()
            } else {
                ptr::null()
            };
        }
        if ext_id == CLAP_EXT_CONFIGURABLE_AUDIO_PORTS
            || ext_id == CLAP_EXT_CONFIGURABLE_AUDIO_PORTS_COMPAT
        {
            return (&raw const extensions.configurable_audio_ports).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_AUDIO_PORTS_ACTIVATION
            || ext_id == CLAP_EXT_AUDIO_PORTS_ACTIVATION_COMPAT
        {
            return (&raw const extensions.audio_ports_activation).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_SURROUND || ext_id == CLAP_EXT_SURROUND_COMPAT {
            return (&raw const extensions.surround).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_AMBISONIC || ext_id == CLAP_EXT_AMBISONIC_COMPAT {
            return if has_ambisonic_bus::<P>() {
                (&raw const extensions.ambisonic).cast::<c_void>()
            } else {
                ptr::null()
            };
        }
        if ext_id == CLAP_EXT_NOTE_PORTS {
            return (&raw const extensions.note_ports).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_GUI {
            return (&raw const extensions.gui).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_TIMER_SUPPORT {
            return (&raw const extensions.timer_support).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_LATENCY {
            return (&raw const extensions.latency).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_TAIL {
            return (&raw const extensions.tail).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_THREAD_POOL {
            return (&raw const extensions.thread_pool).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_RENDER {
            return (&raw const extensions.render).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_TRACK_INFO || ext_id == CLAP_EXT_TRACK_INFO_COMPAT {
            return (&raw const extensions.track_info).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_NOTE_NAME {
            return (&raw const extensions.note_name).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_VOICE_INFO {
            return if data.voice_info_supported.load(Ordering::Relaxed) {
                (&raw const extensions.voice_info).cast::<c_void>()
            } else {
                ptr::null()
            };
        }
        if ext_id == CLAP_EXT_PARAM_INDICATION || ext_id == CLAP_EXT_PARAM_INDICATION_COMPAT {
            return (&raw const extensions.param_indication).cast::<c_void>();
        }
        if ext_id == CLAP_EXT_CONTEXT_MENU || ext_id == CLAP_EXT_CONTEXT_MENU_COMPAT {
            return (&raw const extensions.context_menu).cast::<c_void>();
        }
        #[cfg(feature = "clap-draft")]
        if ext_id == crate::draft::CLAP_EXT_PARAMS_ORIGIN {
            return (&raw const extensions.params_origin).cast::<c_void>();
        }
        #[cfg(feature = "clap-draft")]
        if ext_id == crate::draft::CLAP_EXT_UNDO_CONTEXT {
            return (&raw const extensions.undo_context).cast::<c_void>();
        }
        #[cfg(feature = "clap-draft")]
        if ext_id == crate::draft::CLAP_EXT_GAIN_ADJUSTMENT_METERING
            && data.gain_reduction_param.load(Ordering::Acquire) != 0
        {
            return (&raw const extensions.gain_adjustment_metering).cast::<c_void>();
        }
        #[cfg(all(target_os = "linux", feature = "clap-draft"))]
        if let Some(ext) = wayland_nested::extension::<P>(ext_id) {
            return ext;
        }
        run_extern_callback_with::<P, *const c_void>(
            "CLAP",
            "custom extension",
            ptr::null(),
            || {
                P::clap_extension(ext_id)
                    .map_or(ptr::null(), moose_core::export::CustomClapExtension::as_ptr)
            },
        )
    })
}

/// Read an instance's shared parameter store without taking the DSP cell.
///
/// This remains available while processing. Panics are contained. The callback
/// must follow the thread and realtime rules of the operations it performs.
///
/// # Safety
/// `plugin` must be null or a live CLAP instance created for `P`. The host must
/// not destroy the instance until this call returns.
pub unsafe fn try_with_params<P: PluginExport, R>(
    plugin: *const clap_plugin,
    callback: impl FnOnce(&P::Params) -> R,
) -> Option<R> {
    // SAFETY: The caller guarantees the pointer and its lifetime.
    let data = unsafe { try_data_from_plugin::<P>(plugin)? };
    if data.panic_latch.is_failed() {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&data.params_arc))).ok()
}

/// Access an inactive instance's concrete DSP state without blocking.
///
/// The callback must run on the CLAP main thread. Active, busy, dynamic-shell,
/// and mismatched-state instances return `None`. Panics are contained.
///
/// # Safety
/// `plugin` must be null or a live CLAP instance created for `P`. The host must
/// serialize this call with its main-thread lifecycle callbacks and destruction.
pub unsafe fn try_with_dsp_state<P: PluginExport, T: 'static, R>(
    plugin: *const clap_plugin,
    callback: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    // SAFETY: the caller supplies the matching live instance and serialization.
    unsafe { access_dsp_state::<P, T, R>(plugin, DspAccess::Inactive, callback) }
}

/// Access concrete DSP state while processing is stopped, without blocking.
///
/// Active instances are accepted after `stop_processing`, allowing worker
/// settlement before a same-activation reset. Running, busy, dynamic-shell,
/// and mismatched-state instances return `None`. Panics are contained.
///
/// # Safety
/// `plugin` must be null or a live CLAP instance created for `P`. Call on the
/// CLAP main thread, serialized with every lifecycle callback and destruction.
/// The host must not restart processing until the callback returns.
pub unsafe fn try_with_stopped_dsp_state<P: PluginExport, T: 'static, R>(
    plugin: *const clap_plugin,
    callback: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    // SAFETY: the caller supplies the matching live instance and serialization.
    unsafe { access_dsp_state::<P, T, R>(plugin, DspAccess::Stopped, callback) }
}

#[derive(Clone, Copy)]
pub(crate) enum DspAccess {
    Inactive,
    Stopped,
}

pub(crate) unsafe fn access_dsp_state<P: PluginExport, T: 'static, R>(
    plugin: *const clap_plugin,
    access: DspAccess,
    callback: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    // SAFETY: The caller guarantees `plugin` is null or a live instance on the main thread.
    let data = unsafe { try_data_from_plugin::<P>(plugin)? };
    if data.panic_latch.is_failed() {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let unavailable = match access {
            DspAccess::Inactive => data.active.load(Ordering::Acquire),
            DspAccess::Stopped => data.processing.load(Ordering::Acquire),
        };
        if unavailable {
            return None;
        }
        let mut instance = data.plugin.try_enter()?;
        let mut callback = Some(callback);
        let mut result = None;
        instance.with_dsp_state(&mut |state| {
            if let (Some(state), Some(callback)) = (state.downcast_mut::<T>(), callback.take()) {
                result = Some(callback(state));
            }
        });
        result
    }))
    .ok()
    .flatten()
}

#[cfg(target_os = "linux")]
fn wayland_display_present() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

#[cfg(target_os = "linux")]
pub(crate) fn warm_x11_probe() {
    if wayland_display_present() {
        let _ = cached_x11_reachability();
    }
}

#[cfg(target_os = "linux")]
fn cached_x11_reachability() -> Option<bool> {
    use std::sync::Mutex;

    static PROBE: Mutex<X11Probe> = Mutex::new(X11Probe {
        in_flight: false,
        completed: None,
    });
    let Some(display) = std::env::var_os("DISPLAY").filter(|v| !v.is_empty()) else {
        return Some(false);
    };
    X11Probe::query(&PROBE, display, |display| {
        x11_display_reachable_in_dir(Some(display), std::path::Path::new("/tmp/.X11-unix"))
    })
}

#[cfg(target_os = "linux")]
struct X11Probe {
    in_flight: bool,
    completed: Option<(std::ffi::OsString, std::time::Instant, bool)>,
}

#[cfg(target_os = "linux")]
impl X11Probe {
    fn query(
        cache: &'static std::sync::Mutex<Self>,
        display: std::ffi::OsString,
        probe: impl FnOnce(&std::ffi::OsStr) -> bool + Send + 'static,
    ) -> Option<bool> {
        let mut state = cache.try_lock().ok()?;
        let previous = state
            .completed
            .as_ref()
            .filter(|(key, _, _)| *key == display);
        let reachable = previous.map(|(_, _, reachable)| *reachable);
        if state.in_flight
            || previous.is_some_and(|(_, at, _)| at.elapsed() < std::time::Duration::from_secs(1))
        {
            return reachable;
        }
        // A system resolver can outlive this instance and even the host's
        // final CLAP deinit. Never leave detached work in an unloadable image.
        if !moose_core::tasks::pin_linux_image_for_detached_work() {
            return reachable;
        }
        state.in_flight = true;
        drop(state);
        let spawned = std::thread::Builder::new()
            .name("moose-x11-probe".into())
            .spawn(move || {
                let reachable = probe(&display);
                let mut state = cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.completed = Some((display, std::time::Instant::now(), reachable));
                state.in_flight = false;
            });
        if spawned.is_err() {
            cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .in_flight = false;
        }
        // No result yet means negotiation keeps the embedded X11 default.
        reachable
    }
}

#[cfg(target_os = "linux")]
fn x11_display_reachable_in_dir(
    display: Option<&std::ffi::OsStr>,
    socket_dir: &std::path::Path,
) -> bool {
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr as UnixSocketAddr, UnixStream};
    use std::path::Path;
    use std::time::Duration;

    const TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(50);

    let Some(display) = display else {
        return false;
    };
    if display.is_empty() {
        return false;
    }

    // Absolute socket path (e.g. launchd or custom Unix socket path).
    let raw_path = Path::new(display);
    if raw_path.is_absolute() {
        return UnixStream::connect(raw_path).is_ok();
    }

    let Some(spec) = display.to_str() else {
        return false;
    };

    // Standard X11 DISPLAY syntax: `[protocol/]host:display[.screen]`.
    let Some((host_part, disp_part)) = spec.rsplit_once(':') else {
        return false;
    };
    let disp_str = disp_part.split('.').next().unwrap_or("");
    if disp_str.is_empty() || !disp_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(display_num) = disp_str.parse::<u16>() else {
        return false;
    };

    let (proto, host) = match host_part.split_once('/') {
        Some((p, h)) => (Some(p), h),
        None => (None, host_part),
    };

    let try_local_unix = |num: u16| -> bool {
        let sock_path = socket_dir.join(format!("X{num}"));
        if UnixStream::connect(&sock_path).is_ok() {
            return true;
        }
        // Linux Xorg / XWayland also listens in the abstract namespace.
        if socket_dir == Path::new("/tmp/.X11-unix") {
            let abstract_name = format!("/tmp/.X11-unix/X{num}");
            if let Ok(addr) = UnixSocketAddr::from_abstract_name(abstract_name.as_bytes())
                && UnixStream::connect_addr(&addr).is_ok()
            {
                return true;
            }
        }
        false
    };

    let try_tcp = |target_host: &str, num: u16| -> bool {
        let Some(port) = 6000u16.checked_add(num) else {
            return false;
        };
        let addrs: Vec<SocketAddr> = if target_host == "localhost" {
            vec![
                SocketAddr::from(([127, 0, 0, 1], port)),
                SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
            ]
        } else {
            match (target_host, port).to_socket_addrs() {
                Ok(iter) => iter.collect(),
                Err(_) => return false,
            }
        };
        addrs
            .into_iter()
            .any(|addr| TcpStream::connect_timeout(&addr, TCP_PROBE_TIMEOUT).is_ok())
    };

    match (proto, host) {
        (Some("unix"), _) | (None, "" | "unix") => try_local_unix(display_num),
        (Some("tcp" | "inet" | "inet6") | None, h) if !h.is_empty() => try_tcp(h, display_num),
        _ => false,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod x11_probe_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;

    #[test]
    #[cfg(not(miri))]
    fn pending_probe_does_not_block_queries_or_reuse_a_different_display() {
        use std::sync::{Mutex, mpsc};
        use std::time::{Duration, Instant};

        static CACHE: Mutex<X11Probe> = Mutex::new(X11Probe {
            in_flight: false,
            completed: None,
        });
        let (started, running) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel();
        let query = |display: &str| {
            X11Probe::query(&CACHE, display.into(), |_| {
                panic!("unexpected second probe")
            })
        };
        assert_eq!(
            X11Probe::query(&CACHE, "slow-host:0".into(), move |_| {
                started.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                true
            }),
            None
        );
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(query("slow-host:0"), None);
        assert_eq!(query("other-host:0"), None);
        unblock.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while query("slow-host:0") != Some(true) {
            assert!(Instant::now() < deadline, "probe result was not published");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            X11Probe::query(&CACHE, "other-host:0".into(), |_| false),
            None
        );
    }

    fn temp_socket_dir(label: &str) -> std::path::PathBuf {
        // Keep the socket path well below Linux's 108-byte `SUN_LEN` even when
        // `TMPDIR` points to a deeply nested sandbox directory.
        let base = std::path::Path::new("/tmp");
        let root = if base.is_dir() {
            base.to_path_buf()
        } else {
            std::env::temp_dir()
        };
        let dir = root.join(format!("mclap-x11-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_missing_and_malformed_display_are_unreachable() {
        let dir = temp_socket_dir("malformed");
        assert!(!x11_display_reachable_in_dir(None, &dir));
        assert!(!x11_display_reachable_in_dir(Some(OsStr::new("")), &dir));
        assert!(!x11_display_reachable_in_dir(
            Some(OsStr::new("not-a-display")),
            &dir
        ));
        assert!(!x11_display_reachable_in_dir(Some(OsStr::new(":")), &dir));
        assert!(!x11_display_reachable_in_dir(
            Some(OsStr::new(":abc")),
            &dir
        ));
        assert!(!x11_display_reachable_in_dir(
            Some(OsStr::new("bogus/host:0")),
            &dir
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probes_live_vs_missing_unix_display_socket() {
        let dir = temp_socket_dir("unix");
        // Missing display socket must report unreachable even though DISPLAY is non-empty.
        assert!(!x11_display_reachable_in_dir(Some(OsStr::new(":42")), &dir));

        let sock_path = dir.join("X42");
        let listener = UnixListener::bind(&sock_path).unwrap();

        assert!(x11_display_reachable_in_dir(Some(OsStr::new(":42")), &dir));
        assert!(x11_display_reachable_in_dir(
            Some(OsStr::new(":42.0")),
            &dir
        ));
        assert!(x11_display_reachable_in_dir(
            Some(OsStr::new("unix:42")),
            &dir
        ));
        assert!(x11_display_reachable_in_dir(
            Some(OsStr::new("unix/:42.1")),
            &dir
        ));
        // Absolute socket path form.
        assert!(x11_display_reachable_in_dir(
            Some(sock_path.as_os_str()),
            &dir
        ));
        assert!(!x11_display_reachable_in_dir(
            Some(dir.join("X99").as_os_str()),
            &dir
        ));

        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probes_localhost_tcp_display_socket() {
        let dir = temp_socket_dir("tcp");
        // Pick an ephemeral localhost port >= 6000 so `display_num = port - 6000`.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        if let Some(display_num) = port.checked_sub(6000) {
            let spec = format!("localhost:{display_num}.0");
            assert!(x11_display_reachable_in_dir(Some(OsStr::new(&spec)), &dir));
            let unix = UnixListener::bind(dir.join(format!("X{display_num}"))).unwrap();
            drop(listener);
            assert!(x11_display_reachable_in_dir(
                Some(OsStr::new(&format!(":{display_num}"))),
                &dir,
            ));
            assert!(!x11_display_reachable_in_dir(Some(OsStr::new(&spec)), &dir));
            drop(unix);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod silent_resize_and_anchor_tests {
    use super::*;
    use crate::host_value_fixture::TestPlugin;
    use crate::plugin::{clap_plugin_destroy, clap_plugin_init, clap_plugin_on_main_thread};
    use crate::{CLAP_VERSION, DescriptorHolder, create_plugin_instance, data_from_plugin};
    use clap_sys::host::clap_host;
    use moose_core::PluginRuntime;
    use moose_core::editor::PluginContext;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32};

    #[derive(Clone, Copy)]
    enum HostResizeBehavior {
        SilentTrue,
        SilentTrueWithReentrantGetSize,
        SyncClamp(u32, u32),
        Reject,
    }

    struct HostState {
        behavior: Mutex<HostResizeBehavior>,
        plugin: Mutex<*const clap_plugin>,
        requested: Mutex<Vec<(u32, u32)>>,
        reentrant_size: Mutex<Option<(u32, u32)>>,
        callbacks_requested: AtomicU32,
    }

    // SAFETY: Raw `*const clap_plugin` inside `HostState` is only accessed during synchronous
    // host callbacks while the test owns the live instance.
    unsafe impl Send for HostState {}
    // SAFETY: Synchronized via `Mutex` and atomics for the test's lifetime.
    unsafe impl Sync for HostState {}

    unsafe extern "C" fn host_request_callback(host: *const clap_host) {
        // SAFETY: `host_data` points to `HostState` alive for the test.
        let state = unsafe { &*(*host).host_data.cast::<HostState>() };
        state.callbacks_requested.fetch_add(1, Ordering::AcqRel);
    }

    unsafe extern "C" fn host_request_resize(
        host: *const clap_host,
        width: u32,
        height: u32,
    ) -> bool {
        // SAFETY: `host_data` points to `HostState` alive for the test.
        let state = unsafe { &*(*host).host_data.cast::<HostState>() };
        state.requested.lock().unwrap().push((width, height));
        let behavior = *state.behavior.lock().unwrap();
        let plugin = *state.plugin.lock().unwrap();
        match behavior {
            HostResizeBehavior::SilentTrue => true,
            HostResizeBehavior::SilentTrueWithReentrantGetSize => {
                let mut gw = 0u32;
                let mut gh = 0u32;
                // SAFETY: `plugin` is the live instance under test.
                if unsafe { gui_get_size::<TestPlugin>(plugin, &raw mut gw, &raw mut gh) } {
                    *state.reentrant_size.lock().unwrap() = Some((gw, gh));
                }
                true
            }
            HostResizeBehavior::SyncClamp(cw, ch) => {
                // SAFETY: `plugin` is the live instance under test.
                let _ = unsafe { gui_set_size::<TestPlugin>(plugin, cw, ch) };
                true
            }
            HostResizeBehavior::Reject => false,
        }
    }

    unsafe extern "C" fn host_get_extension(
        _: *const clap_host,
        name: *const c_char,
    ) -> *const c_void {
        static GUI_EXT: clap_host_gui = clap_host_gui {
            resize_hints_changed: None,
            request_resize: Some(host_request_resize),
            request_show: None,
            request_hide: None,
            closed: None,
        };
        // SAFETY: `name` is a NUL-terminated extension ID.
        if unsafe { CStr::from_ptr(name) } == CLAP_EXT_GUI {
            (&raw const GUI_EXT).cast()
        } else {
            ptr::null()
        }
    }

    struct ResizeProbeEditor {
        size: (u32, u32),
        resizable: bool,
        open: Arc<AtomicBool>,
        set_size_log: Arc<Mutex<Vec<(u32, u32)>>>,
    }

    impl Editor for ResizeProbeEditor {
        fn size(&self) -> (u32, u32) {
            self.size
        }
        fn can_resize(&self) -> bool {
            self.resizable
        }
        fn min_size(&self) -> (u32, u32) {
            (300, 200)
        }
        fn max_size(&self) -> (u32, u32) {
            (1600, 1200)
        }
        fn set_size(&mut self, width: u32, height: u32) -> bool {
            self.size = (width, height);
            self.set_size_log.lock().unwrap().push((width, height));
            true
        }
        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
            self.open.store(true, Ordering::Release);
        }
        fn is_open(&self) -> bool {
            self.open.load(Ordering::Acquire)
        }
        fn close(&mut self) {
            self.open.store(false, Ordering::Release);
        }
    }

    #[test]
    fn clap_off_thread_request_resize_does_not_bounce_on_late_older_set_size() {
        let state = HostState {
            behavior: Mutex::new(HostResizeBehavior::SilentTrue),
            plugin: Mutex::new(ptr::null()),
            requested: Mutex::new(Vec::new()),
            reentrant_size: Mutex::new(None),
            callbacks_requested: AtomicU32::new(0),
        };
        let set_size_log = Arc::new(Mutex::new(Vec::new()));
        // SAFETY: Test owns host, descriptor, and plugin instance until `clap_plugin_destroy`.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.host_data = (&raw const state).cast_mut().cast();
            host.get_extension = Some(host_get_extension);
            host.request_callback = Some(host_request_callback);

            let descriptor = DescriptorHolder::new(&TestPlugin::info());
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(!plugin.is_null());
            *state.plugin.lock().unwrap() = plugin;
            assert!(clap_plugin_init::<TestPlugin>(plugin));

            let data = data_from_plugin::<TestPlugin>(plugin);
            data.scale.record_ui_thread();
            {
                let mut gui = data.gui.enter();
                gui.editor = Some(Box::new(ResizeProbeEditor {
                    size: (500, 400),
                    resizable: true,
                    open: Arc::new(AtomicBool::new(true)),
                    set_size_log: Arc::clone(&set_size_log),
                }));
                gui.gui_created = true;
                gui.mode = GuiMode::Embedded;
            }
            data.scale.set_can_resize(true);
            let ctx = editor_context::<TestPlugin>(plugin);

            // Simulate an off-main-thread X11 editor issuing two rapid grip-drag
            // `request_resize` calls (N-1 then N) to an async CLAP host that returns
            // `true` immediately and delivers `gui_set_size` asynchronously on main.
            let ctx_worker = ctx.clone();
            std::thread::spawn(move || {
                assert!(ctx_worker.request_resize(600, 480));
                assert!(ctx_worker.request_resize(700, 560));
            })
            .join()
            .expect("worker resize");

            // Must NOT eagerly stash into `pending_resize` or prematurely force
            // `editor.set_size(700, 560)` before the host's async `gui_set_size` arrives.
            assert_eq!(
                data.scale.peek_pending_resize(),
                None,
                "off-thread accepted request_resize must not eagerly stash pending_resize"
            );
            clap_plugin_on_main_thread::<TestPlugin>(plugin);
            assert!(
                set_size_log.lock().unwrap().is_empty(),
                "on_main_thread before fallback delay must not prematurely call editor.set_size: {:?}",
                *set_size_log.lock().unwrap()
            );

            // Now the host's older asynchronous `gui_set_size(N-1)` arrives, followed by `N`.
            assert!(gui_set_size::<TestPlugin>(plugin, 600, 480));
            assert!(gui_set_size::<TestPlugin>(plugin, 700, 560));

            assert_eq!(
                *set_size_log.lock().unwrap(),
                vec![(600, 480), (700, 560)],
                "editor must transition monotonically without N -> N-1 -> N bounce"
            );

            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }

    #[test]
    fn clap_silent_true_request_resize_applies_or_defers_without_clobbering_sync_set_size() {
        let state = HostState {
            behavior: Mutex::new(HostResizeBehavior::SilentTrue),
            plugin: Mutex::new(ptr::null()),
            requested: Mutex::new(Vec::new()),
            reentrant_size: Mutex::new(None),
            callbacks_requested: AtomicU32::new(0),
        };
        // SAFETY: Test owns host, descriptor, and plugin instance until `clap_plugin_destroy`.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.host_data = (&raw const state).cast_mut().cast();
            host.get_extension = Some(host_get_extension);
            host.request_callback = Some(host_request_callback);

            let descriptor = DescriptorHolder::new(&TestPlugin::info());
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(!plugin.is_null());
            *state.plugin.lock().unwrap() = plugin;
            assert!(clap_plugin_init::<TestPlugin>(plugin));

            let data = data_from_plugin::<TestPlugin>(plugin);
            {
                let mut gui = data.gui.enter();
                gui.editor = Some(Box::new(ResizeProbeEditor {
                    size: (500, 400),
                    resizable: true,
                    open: Arc::new(AtomicBool::new(true)),
                    set_size_log: Arc::new(Mutex::new(Vec::new())),
                }));
                gui.gui_created = true;
                gui.mode = GuiMode::Embedded;
            }
            data.scale.set_can_resize(true);
            let ctx = editor_context::<TestPlugin>(plugin);

            // 1. Main-thread silent-`true` when `gui` is free: applies immediately.
            assert!(ctx.request_resize(800, 600));
            let (mut w, mut h) = (0, 0);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (800, 600));

            // 2. Main-thread silent-`true` while `gui` is held (e.g. inside `on_timer`):
            //    re-entrant `gui_get_size` observes `in_flight_request_phys`, and the
            //    stashed resize drains on `on_main_thread` via `EDITOR_WAKE`.
            *state.behavior.lock().unwrap() = HostResizeBehavior::SilentTrueWithReentrantGetSize;
            state.callbacks_requested.store(0, Ordering::Release);
            {
                let _held = data.gui.enter();
                assert!(ctx.request_resize(960, 720));
                assert_eq!(*state.reentrant_size.lock().unwrap(), Some((960, 720)));
                assert_eq!(data.scale.peek_pending_resize(), Some((960, 720)));
                assert!(state.callbacks_requested.load(Ordering::Acquire) >= 1);
            }
            clap_plugin_on_main_thread::<TestPlugin>(plugin);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (960, 720));

            // 3. Off-main-thread silent-`true`: does NOT eagerly stash or apply
            //    synchronously (avoiding `N -> N-1 -> N` bounces on async X11
            //    hosts), and wakes + applies after the timed fallback when the
            //    host never sends `gui_set_size`.
            *state.behavior.lock().unwrap() = HostResizeBehavior::SilentTrue;
            state.callbacks_requested.store(0, Ordering::Release);
            let ctx_worker = ctx.clone();
            assert!(
                std::thread::spawn(move || ctx_worker.request_resize(1024, 768))
                    .join()
                    .expect("worker resize")
            );
            assert_eq!(data.scale.peek_pending_resize(), None);
            clap_plugin_on_main_thread::<TestPlugin>(plugin);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!(
                (w, h),
                (960, 720),
                "off-thread silent-true must wait for host set_size before fallback deadline"
            );
            let deadline =
                Instant::now() + OFF_THREAD_RESIZE_FALLBACK_DELAY + Duration::from_secs(1);
            while state.callbacks_requested.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "timed off-thread resize fallback did not wake host main thread"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            clap_plugin_on_main_thread::<TestPlugin>(plugin);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (1024, 768));

            // 4. Synchronous host-clamped `gui_set_size` (both free and contended):
            //    `set_size_seq` increments before `try_enter`, so silent-`true` fallback
            //    must NEVER overwrite the host's clamped `(700, 500)`.
            *state.behavior.lock().unwrap() = HostResizeBehavior::SyncClamp(700, 500);
            let seq0 = data.scale.set_size_seq();
            assert!(ctx.request_resize(1200, 900));
            assert!(data.scale.set_size_seq() > seq0);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (700, 500));

            *state.behavior.lock().unwrap() = HostResizeBehavior::SyncClamp(640, 480);
            {
                let _held = data.gui.enter();
                assert!(ctx.request_resize(1400, 1000));
                assert_eq!(
                    data.scale.peek_pending_resize(),
                    Some((640, 480)),
                    "host-clamped sync set_size while busy must not be overwritten by requested (1400, 1000)"
                );
            }
            clap_plugin_on_main_thread::<TestPlugin>(plugin);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (640, 480));

            // 5. Rejected `request_resize` leaves size unchanged.
            *state.behavior.lock().unwrap() = HostResizeBehavior::Reject;
            assert!(!ctx.request_resize(900, 600));
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (640, 480));

            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }

    #[test]
    fn top_anchor_handles_flipped_and_unflipped_cocoa_superviews() {
        let (y_unflipped, mask_unflipped) = top_anchor_y_and_mask(600.0, 400.0, false);
        assert!((y_unflipped - 200.0).abs() < f64::EPSILON);
        assert_eq!(mask_unflipped, 8 | 4);

        let (y_flipped, mask_flipped) = top_anchor_y_and_mask(600.0, 400.0, true);
        assert!(y_flipped.abs() < f64::EPSILON);
        assert_eq!(mask_flipped, 32 | 4);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn clap_gui_hide_resize_show_destroy_double_close_and_transient() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        struct LifecycleEditor {
            open: bool,
            size: (u32, u32),
            vis_log: Arc<Mutex<Vec<bool>>>,
            close_count: Arc<AtomicUsize>,
            state_preserved: Arc<AtomicBool>,
            transient_count: Arc<AtomicUsize>,
        }

        impl Editor for LifecycleEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }

            fn open(&mut self, _parent: RawWindowHandle, _ctx: moose_core::editor::PluginContext) {
                self.open = true;
            }

            fn is_open(&self) -> bool {
                self.open
            }

            fn can_resize(&self) -> bool {
                true
            }

            fn set_size(&mut self, width: u32, height: u32) -> bool {
                self.size = (width, height);
                true
            }

            fn set_visible(&mut self, visible: bool) -> bool {
                self.vis_log.lock().unwrap().push(visible);
                true
            }

            fn set_transient(&mut self, _parent: RawWindowHandle) -> bool {
                self.transient_count.fetch_add(1, Ordering::SeqCst);
                true
            }

            fn close(&mut self) {
                self.open = false;
                self.state_preserved.store(false, Ordering::SeqCst);
                self.close_count.fetch_add(1, Ordering::SeqCst);
            }
        }

        let vis_log = Arc::new(Mutex::new(Vec::new()));
        let close_count = Arc::new(AtomicUsize::new(0));
        let state_preserved = Arc::new(AtomicBool::new(true));
        let transient_count = Arc::new(AtomicUsize::new(0));

        let host = clap_host {
            clap_version: clap_sys::version::CLAP_VERSION,
            host_data: ptr::null_mut(),
            name: c"test".as_ptr(),
            vendor: c"test".as_ptr(),
            url: c"https://example.invalid".as_ptr(),
            version: c"1.0".as_ptr(),
            get_extension: None,
            request_restart: None,
            request_process: None,
            request_callback: None,
        };

        let descriptor = DescriptorHolder::new(&TestPlugin::info());
        // SAFETY: `descriptor` and `host` outlive `plugin`, which is destroyed once at the end.
        unsafe {
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(!plugin.is_null());
            assert!(clap_plugin_init::<TestPlugin>(plugin));
            let data = try_data_from_plugin::<TestPlugin>(plugin).unwrap();
            {
                let mut gui = data.gui.enter();
                gui.editor = Some(Box::new(LifecycleEditor {
                    open: false,
                    size: (600, 400),
                    vis_log: Arc::clone(&vis_log),
                    close_count: Arc::clone(&close_count),
                    state_preserved: Arc::clone(&state_preserved),
                    transient_count: Arc::clone(&transient_count),
                }));
            }

            #[cfg(target_os = "linux")]
            let api = CLAP_WINDOW_API_X11.as_ptr();
            #[cfg(target_os = "macos")]
            let api = CLAP_WINDOW_API_COCOA.as_ptr();
            #[cfg(target_os = "windows")]
            let api = CLAP_WINDOW_API_WIN32.as_ptr();

            assert!(gui_create::<TestPlugin>(plugin, api, false));

            // Attach parent window and verify `parent_view` is tracked.
            let mut parent_token: u8 = 0;
            let parent_ptr = (&raw mut parent_token).cast::<c_void>();
            let mut win: clap_window = std::mem::zeroed();
            win.api = api;
            #[cfg(target_os = "linux")]
            {
                win.specific.ptr = parent_ptr;
            }
            #[cfg(target_os = "macos")]
            {
                win.specific.cocoa = parent_ptr;
            }
            #[cfg(target_os = "windows")]
            {
                win.specific.win32 = parent_ptr;
            }
            assert!(gui_set_parent::<TestPlugin>(plugin, &raw const win));
            assert_eq!(
                data.gui.enter().editor_timer.parent_view(),
                parent_ptr as usize
            );

            // `gui_set_transient` forwards valid platform window handle and rejects null/Wayland.
            assert!(gui_set_transient::<TestPlugin>(plugin, &raw const win));
            assert_eq!(transient_count.load(Ordering::SeqCst), 1);
            assert!(!gui_set_transient::<TestPlugin>(plugin, ptr::null()));
            #[cfg(target_os = "linux")]
            {
                let mut wl_win: clap_window = std::mem::zeroed();
                wl_win.api = CLAP_WINDOW_API_WAYLAND.as_ptr();
                wl_win.specific.ptr = parent_ptr;
                assert!(!gui_set_transient::<TestPlugin>(plugin, &raw const wl_win));
            }

            // Hide preserves editor state and calls `set_visible(false)` without closing.
            assert!(gui_hide::<TestPlugin>(plugin));
            assert_eq!(*vis_log.lock().unwrap(), vec![false]);
            assert_eq!(close_count.load(Ordering::SeqCst), 0);
            assert!(state_preserved.load(Ordering::SeqCst));

            // Resize while hidden succeeds and persists.
            assert!(gui_set_size::<TestPlugin>(plugin, 900, 600));
            let (mut w, mut h) = (0u32, 0u32);
            assert!(gui_get_size::<TestPlugin>(plugin, &raw mut w, &raw mut h));
            assert_eq!((w, h), (900, 600));

            // Show restores visibility via `set_visible(true)` with preserved state + new size.
            assert!(gui_show::<TestPlugin>(plugin));
            assert_eq!(*vis_log.lock().unwrap(), vec![false, true]);
            assert_eq!(close_count.load(Ordering::SeqCst), 0);
            assert!(state_preserved.load(Ordering::SeqCst));

            // Destroy closes once and clears `parent_view`; second destroy is idempotent.
            gui_destroy::<TestPlugin>(plugin);
            assert_eq!(close_count.load(Ordering::SeqCst), 1);
            assert_eq!(data.gui.enter().editor_timer.parent_view(), 0);
            gui_destroy::<TestPlugin>(plugin);
            assert_eq!(close_count.load(Ordering::SeqCst), 1);

            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn clap_gui_set_parent_clears_stale_parent_view_on_failed_reparent() {
        struct SimpleEditor {
            open: bool,
        }

        impl Editor for SimpleEditor {
            fn size(&self) -> (u32, u32) {
                (600, 400)
            }

            fn open(&mut self, _parent: RawWindowHandle, _ctx: moose_core::editor::PluginContext) {
                self.open = true;
            }

            fn is_open(&self) -> bool {
                self.open
            }

            fn close(&mut self) {
                self.open = false;
            }
        }

        let host = clap_host {
            clap_version: clap_sys::version::CLAP_VERSION,
            host_data: ptr::null_mut(),
            name: c"test".as_ptr(),
            vendor: c"test".as_ptr(),
            url: c"https://example.invalid".as_ptr(),
            version: c"1.0".as_ptr(),
            get_extension: None,
            request_restart: None,
            request_process: None,
            request_callback: None,
        };

        let descriptor = DescriptorHolder::new(&TestPlugin::info());
        // SAFETY: `descriptor` and `host` outlive `plugin`, which is destroyed once at the end.
        unsafe {
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(!plugin.is_null());
            assert!(clap_plugin_init::<TestPlugin>(plugin));
            let data = try_data_from_plugin::<TestPlugin>(plugin).unwrap();
            data.gui.enter().editor = Some(Box::new(SimpleEditor { open: false }));

            #[cfg(target_os = "linux")]
            let api = CLAP_WINDOW_API_X11.as_ptr();
            #[cfg(target_os = "windows")]
            let api = CLAP_WINDOW_API_WIN32.as_ptr();

            assert!(gui_create::<TestPlugin>(plugin, api, false));

            // Initial parenting succeeds and records `parent_view`.
            let mut parent_token: u8 = 0;
            let parent_ptr = (&raw mut parent_token).cast::<c_void>();
            let mut win: clap_window = std::mem::zeroed();
            win.api = api;
            #[cfg(target_os = "linux")]
            {
                win.specific.ptr = parent_ptr;
            }
            #[cfg(target_os = "windows")]
            {
                win.specific.win32 = parent_ptr;
            }
            assert!(gui_set_parent::<TestPlugin>(plugin, &raw const win));
            assert_eq!(
                data.gui.enter().editor_timer.parent_view(),
                parent_ptr as usize
            );

            // Failed re-parenting with a null platform handle must clear stale `parent_view`.
            let mut null_win: clap_window = std::mem::zeroed();
            null_win.api = api;
            assert!(!gui_set_parent::<TestPlugin>(plugin, &raw const null_win));
            assert_eq!(
                data.gui.enter().editor_timer.parent_view(),
                0,
                "failed re-parenting must clear stale parent_view"
            );

            // Re-parent cleanly, drop `gui.editor`, and verify early `editor.is_none()` return also clears `parent_view`.
            assert!(gui_set_parent::<TestPlugin>(plugin, &raw const win));
            assert_eq!(
                data.gui.enter().editor_timer.parent_view(),
                parent_ptr as usize
            );
            data.gui.enter().editor = None;
            assert!(!gui_set_parent::<TestPlugin>(plugin, &raw const win));
            assert_eq!(
                data.gui.enter().editor_timer.parent_view(),
                0,
                "early return on missing editor must clear stale parent_view"
            );

            gui_destroy::<TestPlugin>(plugin);
            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }

    #[test]
    fn clap_gui_set_size_below_min_size_latches_corrective_resize_without_loop() {
        use clap_sys::ext::gui::{CLAP_EXT_GUI, clap_host_gui};
        use clap_sys::version::CLAP_VERSION;
        use std::sync::atomic::AtomicUsize;

        struct MinBoundedEditor {
            size: (u32, u32),
            open: bool,
        }

        impl Editor for MinBoundedEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }

            fn can_resize(&self) -> bool {
                true
            }

            fn min_size(&self) -> (u32, u32) {
                (400, 300)
            }

            fn max_size(&self) -> (u32, u32) {
                (1600, 1200)
            }

            fn set_size(&mut self, width: u32, height: u32) -> bool {
                self.size = (width, height);
                true
            }

            fn open(&mut self, _parent: RawWindowHandle, _ctx: moose_core::editor::PluginContext) {
                self.open = true;
            }

            fn is_open(&self) -> bool {
                self.open
            }

            fn close(&mut self) {
                self.open = false;
            }
        }

        struct HostState {
            plugin: Mutex<*const clap_plugin>,
            requests: Mutex<Vec<(u32, u32)>>,
            call_count: AtomicUsize,
            echo_below_min: AtomicBool,
            host_gui: clap_host_gui,
        }

        unsafe extern "C" fn host_request_resize(
            host: *const clap_host,
            width: u32,
            height: u32,
        ) -> bool {
            // SAFETY: `host_data` points to `HostState` live for the test.
            let state = unsafe { &*(*host).host_data.cast::<HostState>() };
            let n = state.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            state.requests.lock().unwrap().push((width, height));
            // Guard against unbounded recursion if the latch is missing.
            if n >= 8 {
                return false;
            }
            if state.echo_below_min.load(Ordering::Acquire) {
                let plugin = *state.plugin.lock().unwrap();
                // Host refuses to grow and echoes back the below-min size synchronously.
                // SAFETY: `plugin` is live for the test.
                let _ = unsafe { gui_set_size::<TestPlugin>(plugin, 200, 150) };
            }
            true
        }

        unsafe extern "C" fn host_get_extension(
            host: *const clap_host,
            ext_id: *const c_char,
        ) -> *const c_void {
            // SAFETY: `ext_id` is a valid NUL-terminated C string.
            let id = unsafe { CStr::from_ptr(ext_id) };
            if id == CLAP_EXT_GUI {
                // SAFETY: `host_data` points to `HostState`.
                let state = unsafe { &*(*host).host_data.cast::<HostState>() };
                return (&raw const state.host_gui).cast();
            }
            ptr::null()
        }

        let state = HostState {
            plugin: Mutex::new(ptr::null()),
            requests: Mutex::new(Vec::new()),
            call_count: AtomicUsize::new(0),
            echo_below_min: AtomicBool::new(true),
            host_gui: clap_host_gui {
                resize_hints_changed: None,
                request_resize: Some(host_request_resize),
                request_show: None,
                request_hide: None,
                closed: None,
            },
        };

        // SAFETY: `host`, `state`, and `descriptor` outlive `plugin`.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.host_data = (&raw const state).cast_mut().cast();
            host.get_extension = Some(host_get_extension);

            let descriptor = DescriptorHolder::new(&TestPlugin::info());
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(!plugin.is_null());
            *state.plugin.lock().unwrap() = plugin;
            assert!(clap_plugin_init::<TestPlugin>(plugin));

            let data = data_from_plugin::<TestPlugin>(plugin);
            {
                let mut gui = data.gui.enter();
                gui.editor = Some(Box::new(MinBoundedEditor {
                    size: (600, 450),
                    open: true,
                }));
                gui.gui_created = true;
                gui.mode = GuiMode::Embedded;
            }
            data.scale.set_can_resize(true);

            // 1. Synchronous below-min echo inside `request_resize` must trigger
            //    at most one corrective push-back, never an infinite ping-pong loop.
            assert!(gui_set_size::<TestPlugin>(plugin, 200, 150));
            assert_eq!(
                *state.requests.lock().unwrap(),
                vec![(400, 300)],
                "below-min synchronous echo must latch after one corrective request_resize"
            );
            assert_eq!(data.gui.enter().editor.as_ref().unwrap().size(), (400, 300));

            // 2. Repeated below-min sizes during the same excursion remain latched.
            state.echo_below_min.store(false, Ordering::Release);
            assert!(gui_set_size::<TestPlugin>(plugin, 204, 153));
            assert!(gui_set_size::<TestPlugin>(plugin, 180, 130));
            assert_eq!(
                state.call_count.load(Ordering::SeqCst),
                1,
                "repeated below-min sizes in the same excursion must not re-fire request_resize"
            );
            assert_eq!(data.gui.enter().editor.as_ref().unwrap().size(), (400, 300));

            // 3. An in-bounds size clears the latch cleanly without pushing back.
            assert!(gui_set_size::<TestPlugin>(plugin, 500, 400));
            assert_eq!(state.call_count.load(Ordering::SeqCst), 1);
            assert_eq!(data.gui.enter().editor.as_ref().unwrap().size(), (500, 400));

            // 4. A fresh below-min excursion sends exactly one corrective push-back again.
            assert!(gui_set_size::<TestPlugin>(plugin, 250, 200));
            assert!(gui_set_size::<TestPlugin>(plugin, 250, 200));
            assert_eq!(
                *state.requests.lock().unwrap(),
                vec![(400, 300), (400, 300)]
            );

            gui_destroy::<TestPlugin>(plugin);
            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }

    #[test]
    fn clap_gui_set_size_preserves_aspect_ratio_drag_and_rounding_convergence() {
        use clap_sys::ext::gui::{CLAP_EXT_GUI, clap_host_gui};
        use clap_sys::version::CLAP_VERSION;

        struct AspectEditor {
            size: (u32, u32),
            min: (u32, u32),
            max: (u32, u32),
            aspect: (u32, u32),
            open: bool,
        }

        impl Editor for AspectEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }

            fn can_resize(&self) -> bool {
                true
            }

            fn min_size(&self) -> (u32, u32) {
                self.min
            }

            fn max_size(&self) -> (u32, u32) {
                self.max
            }

            fn aspect_ratio(&self) -> Option<(u32, u32)> {
                Some(self.aspect)
            }

            fn set_size(&mut self, width: u32, height: u32) -> bool {
                self.size = (width, height);
                true
            }

            fn open(&mut self, _parent: RawWindowHandle, _ctx: moose_core::editor::PluginContext) {
                self.open = true;
            }

            fn is_open(&self) -> bool {
                self.open
            }

            fn close(&mut self) {
                self.open = false;
            }
        }

        struct HostState {
            plugin: Mutex<*const clap_plugin>,
            requests: Mutex<Vec<(u32, u32)>>,
            sync_echo: AtomicBool,
            host_gui: clap_host_gui,
        }

        unsafe extern "C" fn host_request_resize(
            host: *const clap_host,
            width: u32,
            height: u32,
        ) -> bool {
            // SAFETY: `host_data` points to `HostState` live for the test.
            let state = unsafe { &*(*host).host_data.cast::<HostState>() };
            state.requests.lock().unwrap().push((width, height));
            if state.sync_echo.load(Ordering::Acquire) {
                let plugin = *state.plugin.lock().unwrap();
                // SAFETY: `plugin` is live for the test.
                let _ = unsafe { gui_set_size::<TestPlugin>(plugin, width, height) };
            }
            true
        }

        unsafe extern "C" fn host_get_extension(
            host: *const clap_host,
            ext_id: *const c_char,
        ) -> *const c_void {
            // SAFETY: `ext_id` is a valid NUL-terminated C string.
            let id = unsafe { CStr::from_ptr(ext_id) };
            if id == CLAP_EXT_GUI {
                // SAFETY: `host_data` points to `HostState`.
                let state = unsafe { &*(*host).host_data.cast::<HostState>() };
                return (&raw const state.host_gui).cast();
            }
            ptr::null()
        }

        let state = HostState {
            plugin: Mutex::new(ptr::null()),
            requests: Mutex::new(Vec::new()),
            sync_echo: AtomicBool::new(false),
            host_gui: clap_host_gui {
                resize_hints_changed: None,
                request_resize: Some(host_request_resize),
                request_show: None,
                request_hide: None,
                closed: None,
            },
        };

        // SAFETY: `host`, `state`, and `descriptor` outlive `plugin`.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.host_data = (&raw const state).cast_mut().cast();
            host.get_extension = Some(host_get_extension);

            let descriptor = DescriptorHolder::new(&TestPlugin::info());
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(!plugin.is_null());
            *state.plugin.lock().unwrap() = plugin;
            assert!(clap_plugin_init::<TestPlugin>(plugin));

            let data = data_from_plugin::<TestPlugin>(plugin);
            // 1. Continuous 2:1 off-ratio drag above min_size: every drag step must
            //    continue pushing back the fitted 2:1 size (not latched after step 1).
            {
                let mut gui = data.gui.enter();
                gui.editor = Some(Box::new(AspectEditor {
                    size: (616, 308),
                    min: (400, 200),
                    max: (2000, 1000),
                    aspect: (2, 1),
                    open: true,
                }));
                gui.gui_created = true;
                gui.mode = GuiMode::Embedded;
            }
            data.scale.set_can_resize(true);
            assert!(gui_set_size::<TestPlugin>(plugin, 900, 308));
            assert!(gui_set_size::<TestPlugin>(plugin, 950, 308));
            assert!(gui_set_size::<TestPlugin>(plugin, 1000, 308));
            assert_eq!(
                *state.requests.lock().unwrap(),
                vec![(616, 308), (616, 308), (616, 308)],
                "every off-ratio drag step above min_size must still correct onto 2:1"
            );

            // 2. Non-fixed-point 4:3 rounding (`800x400 -> 533x400 -> 533x399`):
            //    the host's echoed `533x400` must still push back `533x399` and settle
            //    cleanly without leaving a 1 px strip.
            state.requests.lock().unwrap().clear();
            state.sync_echo.store(true, Ordering::Release);
            {
                let mut gui = data.gui.enter();
                gui.editor = Some(Box::new(AspectEditor {
                    size: (800, 600),
                    min: (300, 200),
                    max: (1600, 1200),
                    aspect: (4, 3),
                    open: true,
                }));
            }
            assert!(gui_set_size::<TestPlugin>(plugin, 800, 400));
            assert_eq!(
                *state.requests.lock().unwrap(),
                vec![(533, 400), (533, 399)],
                "4:3 rounding echo 533x400 must converge to fixed-point 533x399"
            );
            assert_eq!(data.gui.enter().editor.as_ref().unwrap().size(), (533, 399));

            gui_destroy::<TestPlugin>(plugin);
            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }
}
