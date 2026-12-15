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
use moose_core::host_queue::HostSignal;
use moose_core::wrapper::{run_extern_callback_latched, run_extern_callback_with};
use std::ffi::{CStr, c_char, c_void};
use std::marker::PhantomData;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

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
        data.can_resize.store(
            gui.editor.as_ref().is_some_and(|e| e.can_resize()),
            Ordering::Release,
        );
        gui.mode = mode;
        data.floating_mode.store(is_floating, Ordering::Release);
        // Floating and nested windows take their scale from the window system.
        if is_floating || nested {
            data.scale.clear_host();
        }
        gui.title = resolved_name(&data.info).into();
        // Each `create` builds a fresh editor, but the host's scale lives
        // on the instance and outlives `destroy`. A host that sets it only
        // once, or calls `set_scale` before `create`, would leave the new
        // editor at 1.0 inside the host-scaled frame `gui_get_size`
        // reports, so replay it. VST3's `cb_gui_open` does the same.
        if let (Some(scale), Some(editor)) = (data.scale.host(), gui.editor.as_mut()) {
            editor.set_scale_factor(scale);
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
            data.floating_visible.store(false, Ordering::Release);
            let _ = data.host_queue.take(HostSignal::FLOATING_CLOSED);
            gui.visible = false;
            gui.gui_created = false;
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
        let Some(mut gui) = data.gui.try_enter() else {
            return false;
        };
        if gui.mode != GuiMode::Embedded {
            return false;
        }
        let changed = data.scale.host() != Some(scale);
        data.scale.set_host(scale);
        let Some(editor) = gui.editor.as_mut() else {
            return true;
        };
        editor.set_scale_factor(scale);
        // An open window's physical size follows the scale; tell the host so
        // its frame matches (it need not re-query `get_size` on its own).
        let (lw, lh) = editor.size();
        let open = editor.is_open() && gui.gui_created;
        drop(gui);
        if changed && open && lw > 0 && lh > 0 {
            // SAFETY: `data.host` is live for the instance's lifetime.
            unsafe { request_host_resize(data.host, scale, lw, lh) };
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
        // Re-entered while an outer GUI callback holds the cell (mid-resize):
        // report the size the plugin just requested through `request_resize`,
        // leaving the host's value when there is none - never re-enter the cell.
        let Some(mut gui) = data.gui.try_enter() else {
            let packed = data.pending_resize.load(Ordering::Relaxed);
            if packed == 0 {
                return false;
            }
            #[allow(clippy::cast_possible_truncation)]
            // SAFETY: `width` and `height` are non-null (checked on entry) and writable.
            unsafe {
                *width = (packed >> 32) as u32;
                *height = packed as u32;
            }
            return true;
        };
        // Apply a resize the plugin requested re-entrantly (stashed by
        // `gui_set_size` because the cell was busy) before reporting.
        let packed = data.pending_resize.swap(0, Ordering::Relaxed);
        if let Some(editor) = gui.editor.as_deref() {
            data.scale.note_window(editor);
        }
        if packed != 0
            && let Some(editor) = gui.editor.as_mut()
        {
            #[allow(clippy::cast_possible_truncation)]
            let (pw, ph) = ((packed >> 32) as u32, packed as u32);
            apply_physical_resize(editor.as_mut(), pw, ph, data.scale.effective());
        }
        if let Some(ref editor) = gui.editor {
            data.scale.note_window(editor.as_ref());
            let (w, h) = editor.size();
            // Like VST3, the CLAP spec describes gui size as pixels, but
            // macOS AppKit handles Retina backing automatically. On macOS
            // we report logical points and let the host / OS scale; on
            // Windows/Linux we multiply by the host-reported scale (default
            // 1.0 if the host never called `gui.set_scale`).
            #[cfg(target_os = "macos")]
            // SAFETY: `width` and `height` are non-null (checked on entry) and writable.
            unsafe {
                *width = w;
                *height = h;
            }
            #[cfg(not(target_os = "macos"))]
            {
                // Round-to-nearest, not truncate - `(w * scale) as u32`
                // would round 199.9 → 199, drifting one pixel on
                // fractional scales. Matches VST3 / AAX / the
                // `to_physical_px` helper used elsewhere. Logical
                // pixel sizes are bounded by `u32::MAX / scale`; in
                // practice no editor exceeds 16384 logical pixels, so
                // the `f64 → u32` truncation/sign casts are safe.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // SAFETY: `width` and `height` are non-null (checked on entry) and writable.
                unsafe {
                    let host_scale = data.scale.effective();
                    *width = (f64::from(w) * host_scale).round() as u32;
                    *height = (f64::from(h) * host_scale).round() as u32;
                }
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
            data.can_resize.store(can, Ordering::Release);
            can
        } else {
            data.can_resize.load(Ordering::Acquire)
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
        if window.is_null() || !gui_is_api_supported::<P>(plugin, (*window).api, false) {
            return false;
        }
        let mut gui = data.gui.enter();
        if !gui.gui_created || gui.mode != GuiMode::Embedded {
            return false;
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        gui.editor_timer.stop(data.host.as_ptr());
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
            return false;
        }
        data.can_resize
            .store(editor.can_resize(), Ordering::Release);
        gui.visible = true;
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
        anchor_child_to_top(parent_ptr);
        true
    }
}

/// Move every direct subview of `parent` so its top edge sits at
/// the parent's top in unflipped Cocoa coordinates (where
/// `origin.y = 0` is the bottom edge). Pinning is via the
/// autoresize mask `NSViewMinYMargin | NSViewMaxXMargin`, which
/// keeps the gap between child-bottom and parent-bottom flexible
/// (so a taller parent grows the empty space below the child, not
/// above it) and the gap between child-right and parent-right
/// flexible (so a wider parent grows the empty space to the right
/// of the child). The child stays at its built size; `AppKit` just
/// repositions it as the parent resizes.
///
/// Mirrors the non-resizable top-anchor behaviour via `objc2::msg_send!`.
///
/// # Safety
///
/// `parent` is null or a live `NSView`, and this runs on the main thread.
#[cfg(target_os = "macos")]
pub(crate) unsafe fn anchor_child_to_top(parent: *mut c_void) {
    use objc2::runtime::AnyObject;
    use objc2::{Encode, Encoding, msg_send};
    // `MinYMargin | MaxXMargin`: bottom margin and right margin
    // elastic, view size + top/left margins fixed. As the parent
    // resizes, AppKit grows the empty space below/right of the
    // child rather than dragging the child along.
    const NSVIEW_MIN_Y_MARGIN: u64 = 8;
    const NSVIEW_MAX_X_MARGIN: u64 = 4;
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
    // on the main thread. Every message sent here (`frame`, `subviews`, `count`, `objectAtIndex:`,
    // `setFrameOrigin:`, `setAutoresizingMask:`) exists on `NSView`/`NSArray` with the declared
    // return types, and the null results are checked.
    unsafe {
        let parent_obj = parent.cast::<AnyObject>();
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
            let new_origin = NsPoint {
                x: child_frame.origin.x,
                y: parent_frame.size.height - child_frame.size.height,
            };
            let _: () = msg_send![child, setFrameOrigin: new_origin];
            let _: () =
                msg_send![child, setAutoresizingMask: NSVIEW_MIN_Y_MARGIN | NSVIEW_MAX_X_MARGIN];
        }
    }
}

pub(crate) unsafe extern "C" fn gui_show<P: PluginExport>(plugin: *const clap_plugin) -> bool {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_latched_main_callback::<P, bool>(data, "gui_show", false, || {
        let Some(mut gui) = data.gui.try_enter() else {
            return false;
        };
        if !gui.gui_created {
            return false;
        }
        if matches!(gui.mode, GuiMode::Embedded | GuiMode::WaylandNested) {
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
        if matches!(gui.mode, GuiMode::FloatingX11 | GuiMode::FloatingWayland) {
            data.floating_visible.store(false, Ordering::Release);
            if let Some(editor) = gui.editor.as_mut() {
                let diag = data.diagnostics.handle();
                moose_core::diagnostics::with_active_session(&diag, || {
                    editor.close();
                });
                data.diagnostics.record_editor_close_ok();
            }
            gui.visible = false;
        } else if gui.mode == GuiMode::Embedded {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            // SAFETY: `data.host` is live on the main thread.
            unsafe {
                gui.editor_timer.stop(data.host.as_ptr());
            }
            gui.visible = false;
        }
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

/// CLAP defines no exported Wayland parent token/connection. A host-owned
/// `wl_surface` cannot be used on our independent display connection. Return false
/// rather than treating a foreign proxy pointer as our own Wayland object.
pub(crate) unsafe extern "C" fn gui_set_transient<P: PluginExport>(
    _plugin: *const clap_plugin,
    _window: *const clap_window,
) -> bool {
    false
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

/// Ask the host to resize its window to a logical size via
/// `clap_host_gui.request_resize`. Returns false when the host
/// doesn't expose the gui extension. Logical-to-physical scaling
/// matches `gui_get_size`.
pub(crate) unsafe fn request_host_resize(
    host: crate::host_handle::HostHandle<crate::host_handle::Any>,
    host_scale: f64,
    lw: u32,
    lh: u32,
) -> bool {
    // SAFETY: The caller passes a `HostHandle` for a live host; `clap_host_gui` comes from that
    // host's `get_extension` and lives as long as it.
    unsafe {
        let Some(host_gui) = host.extension::<clap_host_gui>(CLAP_EXT_GUI) else {
            return false;
        };
        let Some(req) = host_gui.request_resize else {
            return false;
        };
        let (pw, ph) = scale_logical_to_physical(lw, lh, host_scale);
        req(host.as_ptr(), pw, ph)
    }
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
        // A host answering a plugin `request_resize` (`request_host_resize`)
        // synchronously calls `set_size` back here while an outer GUI callback
        // (open / set_scale / a re-entrant set_size) still holds the cell.
        // `try_enter` avoids the same-thread aliasing re-entry: apply when
        // free, else stash for `gui_get_size` to apply on the next size query.
        let Some(mut gui) = data.gui.try_enter() else {
            data.pending_resize.store(
                (u64::from(width) << 32) | u64::from(height),
                Ordering::Relaxed,
            );
            return true;
        };
        let Some(editor) = gui.editor.as_mut() else {
            return false;
        };
        data.scale.note_window(editor.as_ref());
        let host_scale = data.scale.effective();
        if editor.can_resize() {
            // Host passes physical points; moose works in logical.
            // Divide by the host-applied scale before handing to the
            // editor so `set_size` receives the same units `size()`
            // returns. Fit the largest on-ratio box *inside* the request:
            // a pure function of the request (no `current` dependence), so
            // it can't oscillate when a host re-asserts a pinned axis every
            // frame (Reaper caps the editor height at its FX-window content
            // height and reverts any grow past it).
            let req = scale_physical_to_logical(width, height, host_scale);
            let (lw, lh) = fit_logical_size(req.0, req.1, editor.as_ref());
            let accepted = editor.set_size(lw, lh);
            // The fit is `<=` the request, so this only ever asks the host to
            // shrink its window onto the on-ratio size (which hosts honour) -
            // never to grow past a pinned axis. Idempotent, so the host's
            // echoed `set_size` agrees and the exchange settles.
            let adopted = editor.size();
            drop(gui);
            if accepted && adopted != req {
                // SAFETY: `data.host` is live for the instance's lifetime.
                unsafe { request_host_resize(data.host, host_scale, adopted.0, adopted.1) };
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
        let host_scale = data.scale.effective();
        if editor.can_resize() {
            // SAFETY: `width` and `height` are non-null readable/writable in/out pointers.
            let (in_w, in_h) = unsafe { (*width, *height) };
            let req = scale_physical_to_logical(in_w, in_h, host_scale);
            let (lw, lh) = fit_logical_size(req.0, req.1, editor.as_ref());
            // Convert clamped logical back to physical for the host.
            let (pw, ph) = scale_logical_to_physical(lw, lh, host_scale);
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
    if host_scale <= 0.0 || (host_scale - 1.0).abs() < f64::EPSILON {
        return (pw, ph);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lw = (f64::from(pw) / host_scale).round() as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lh = (f64::from(ph) / host_scale).round() as u32;
    (lw.max(1), lh.max(1))
}

/// Apply a host-supplied physical `(w, h)` to a resizable editor: convert to
/// logical points, fit to the editor's on-ratio box, and `set_size`. Shared by
/// `gui_set_size` (the host's committed size) and the deferred-resize drain in
/// `gui_get_size`.
pub(crate) fn apply_physical_resize(editor: &mut dyn Editor, w: u32, h: u32, host_scale: f64) {
    if editor.can_resize() {
        let (lw, lh) = scale_physical_to_logical(w, h, host_scale);
        let (cw, ch) = fit_logical_size(lw, lh, editor);
        editor.set_size(cw, ch);
    }
}

/// Inverse of `scale_physical_to_logical`.
pub(crate) fn scale_logical_to_physical(lw: u32, lh: u32, host_scale: f64) -> (u32, u32) {
    if host_scale <= 0.0 || (host_scale - 1.0).abs() < f64::EPSILON {
        return (lw, lh);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pw = (f64::from(lw) * host_scale).round() as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ph = (f64::from(lh) * host_scale).round() as u32;
    (pw.max(1), ph.max(1))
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
