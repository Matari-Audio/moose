//! Cross-platform `clap.timer-support` extension and OS fallback timers for
//! host-thread embedded editors.
//!
//! On macOS and Windows, `moose-morf` embeds child views directly on the host
//! main thread (`Embedded` mode) so `AppKit` stays on the main thread and Win32
//! avoids cross-thread `CreateWindowExW`/`DestroyWindow` deadlocks. Embedded
//! editors are pumped by `Editor::on_timer()`:
//!
//! 1. On Windows, prefer `moose_core::win32_pacer::Win32EditorPacer` (DWM
//!    `VBlank` pacer at native monitor refresh rate with automatic `10 ms`
//!    `SetTimer` fallback) over host `clap_host_timer_support::register_timer`,
//!    because Windows DAWs typically back `register_timer` with Win32
//!    `SetTimer` quantized to `31.25 ms` (~32 FPS).
//! 2. On macOS, prefer `moose_core::macos_pacer::MacOsEditorPacer` (3-tier
//!    `CADisplayLink` / `CVDisplayLink` / `10 ms` `CFRunLoopTimer` pacer at
//!    native 60/120 Hz display refresh rate) over fixed host timers, falling
//!    back to `clap_host_timer_support::register_timer` only if the OS pacer
//!    fails to initialize.
//! 3. On Linux, use the CLAP host's `clap_host_timer_support::register_timer`
//!    (`10 ms`).

use clap_sys::ext::timer_support::{
    CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support,
};
use clap_sys::host::clap_host;
use clap_sys::id::clap_id;
use clap_sys::plugin::clap_plugin;
use moose_core::export::PluginExport;

use crate::{run_latched_main_callback, try_data_from_plugin};

/// Host-thread timer interval (`10 ms` = Win32 `USER_TIMER_MINIMUM`) for
/// embedded editors when using host timers or OS timer fallbacks.
///
/// Kept strictly below `16 ms` so Win32 `SetTimer` (default `15.625 ms` system
/// tick) never quantizes up to 2 ticks (`31.25 ms` ≈ 32 FPS).
pub(crate) const EDITOR_TIMER_MS: u32 = moose_core::win32_pacer::FALLBACK_TIMER_MS;

/// Build the per-instance `clap_plugin_timer_support` extension table.
pub(crate) fn make_extension<P: PluginExport>() -> clap_plugin_timer_support {
    clap_plugin_timer_support {
        on_timer: Some(on_timer::<P>),
    }
}

/// Active timer state for an embedded editor session on the host main thread.
#[derive(Default)]
pub(crate) struct EditorTimer {
    host_id: Option<clap_id>,
    /// Native parent view handle recorded at `gui_set_parent` and cleared at
    /// `gui_destroy` so macOS editors can attach `CADisplayLink` to the hosting
    /// `NSView` / window.
    parent_view: usize,
    #[cfg(target_os = "windows")]
    fallback: Option<windows::Win32EditorTimer>,
    #[cfg(target_os = "macos")]
    fallback: Option<macos::MacOsEditorTimer>,
}

impl EditorTimer {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            host_id: None,
            parent_view: 0,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            fallback: None,
        }
    }

    pub(crate) fn set_parent_view(&mut self, parent_view: usize) {
        self.parent_view = parent_view;
    }

    #[cfg(all(test, not(target_os = "macos")))]
    #[must_use]
    pub(crate) const fn parent_view(&self) -> usize {
        self.parent_view
    }

    #[must_use]
    pub(crate) fn matches_host_id(&self, id: clap_id) -> bool {
        self.host_id == Some(id)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn host_timer_id(&self) -> Option<clap_id> {
        self.host_id
    }

    /// Start pumping the embedded editor.
    ///
    /// On Windows and macOS, prefers the native monitor-refresh-rate `VSync`
    /// pacer ([`moose_core::win32_pacer::Win32EditorPacer`] /
    /// [`moose_core::macos_pacer::MacOsEditorPacer`]) and falls back to
    /// `clap_host_timer_support::register_timer` only if the OS pacer fails to
    /// initialize. On Linux, registers `clap_host_timer_support::register_timer`.
    ///
    /// # Safety
    /// `host` must be null or a live `clap_host` on the main thread, and
    /// `plugin` must be the live `clap_plugin` for `P` (kept alive until
    /// [`Self::stop`] returns).
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    pub(crate) unsafe fn start<P: PluginExport>(
        &mut self,
        host: *const clap_host,
        plugin: *const clap_plugin,
    ) -> bool {
        // SAFETY: `host` is live on the main thread per caller contract.
        unsafe { self.stop(host) };
        #[cfg(target_os = "windows")]
        {
            // SAFETY: `plugin` stays alive until `Self::stop` drops the pacer window.
            self.fallback = unsafe { windows::Win32EditorTimer::new(plugin, tick_editor::<P>) };
            if self.fallback.is_some() {
                return true;
            }
            // SAFETY: `host` is live on the main thread per caller contract.
            unsafe { self.start_host_timer(host) }
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `plugin` and any nonzero `parent_view` stay alive until
            // `Self::stop` drops the macOS pacer on the main thread.
            self.fallback =
                unsafe { macos::MacOsEditorTimer::new(plugin, tick_editor::<P>, self.parent_view) };
            if self.fallback.is_some() {
                return true;
            }
            // SAFETY: `host` is live on the main thread per caller contract.
            unsafe { self.start_host_timer(host) }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = plugin;
            // SAFETY: `host` is live on the main thread per caller contract.
            unsafe { self.start_host_timer(host) }
        }
    }

    /// Register a host timer via `clap_host_timer_support::register_timer`.
    ///
    /// # Safety
    /// `host` must be null or a live `clap_host` on the main thread.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    unsafe fn start_host_timer(&mut self, host: *const clap_host) -> bool {
        // SAFETY: `host` is null-checked inside `host_timer_ext`.
        if let Some(register) = unsafe { host_timer_ext(host) }.and_then(|ext| ext.register_timer) {
            let mut id: clap_id = 0;
            // SAFETY: `host` is live on the main thread and `id` is a valid writable local.
            if unsafe { register(host, EDITOR_TIMER_MS, &raw mut id) } {
                self.host_id = Some(id);
                return true;
            }
        }
        false
    }

    /// Stop any registered host timer or OS fallback timer. Safe to call
    /// multiple times and during panic-latched teardown.
    ///
    /// # Safety
    /// `host` must be null or a live `clap_host` on the main thread.
    pub(crate) unsafe fn stop(&mut self, host: *const clap_host) {
        if let Some(id) = self.host_id.take() {
            // SAFETY: `host` is null-checked inside `host_timer_ext`; `id` was registered above.
            let unregister = unsafe { host_timer_ext(host) }.and_then(|ext| ext.unregister_timer);
            if let Some(unregister) = unregister {
                // SAFETY: `host` is live on the main thread and `id` is our active host timer.
                unsafe { unregister(host, id) };
            }
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            self.fallback = None;
        }
    }
}

/// Look up `clap_host_timer_support` on `host`.
///
/// # Safety
/// `host` must be null or a live `clap_host`.
unsafe fn host_timer_ext(host: *const clap_host) -> Option<&'static clap_host_timer_support> {
    // SAFETY: `host.as_ref()` null-checks `host`; `get_extension` returns null or a static host
    // extension table that outlives the plugin instance.
    unsafe {
        let get = host.as_ref()?.get_extension?;
        get(host, CLAP_EXT_TIMER_SUPPORT.as_ptr())
            .cast::<clap_host_timer_support>()
            .as_ref()
    }
}

/// Pump `Editor::on_timer` for `plugin` (shared by OS fallback timers).
#[cfg(any(target_os = "windows", target_os = "macos"))]
unsafe extern "C" fn tick_editor<P: PluginExport>(plugin: *const clap_plugin) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "editor_os_timer", (), || {
        let Some(mut gui) = data.gui.try_enter() else {
            return;
        };
        if let Some(editor) = gui.editor.as_mut() {
            editor.on_timer();
        }
    });
}

/// `clap_plugin_timer_support.on_timer`. [main-thread]
pub(crate) unsafe extern "C" fn on_timer<P: PluginExport>(plugin: *const clap_plugin, id: clap_id) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "timer_on_timer", (), || {
        // Busy means another GUI callback is on the stack; the next tick catches up.
        let Some(mut gui) = data.gui.try_enter() else {
            return;
        };
        #[cfg(all(target_os = "linux", feature = "clap-draft"))]
        if gui.nested.timer == Some(id) {
            let wants_write = if let Some(editor) = gui.editor.as_mut() {
                editor.on_timer();
                editor.wants_write()
            } else {
                false
            };
            // SAFETY: `data.host` is live on the host main thread.
            unsafe {
                crate::wayland_nested::sync_write_interest(
                    data.host.as_ptr(),
                    &mut gui.nested,
                    wants_write,
                );
            }
            return;
        }
        if gui.editor_timer.matches_host_id(id)
            && let Some(editor) = gui.editor.as_mut()
        {
            editor.on_timer();
        }
    });
}

#[cfg(target_os = "macos")]
mod macos {
    use clap_sys::plugin::clap_plugin;
    use moose_core::macos_pacer::MacOsEditorPacer;

    pub(super) struct MacOsEditorTimer(#[allow(dead_code)] MacOsEditorPacer);

    impl MacOsEditorTimer {
        /// # Safety
        /// `plugin` and any nonzero `parent_view` (`NSView*`) must remain live
        /// until this timer is dropped on the main thread.
        pub(super) unsafe fn new(
            plugin: *const clap_plugin,
            tick: unsafe extern "C" fn(*const clap_plugin),
            parent_view: usize,
        ) -> Option<Self> {
            if plugin.is_null() {
                return None;
            }
            let on_tick = move || {
                // SAFETY: `MacOsEditorPacer` runs `on_tick` strictly on the main thread while
                // alive; `EditorTimer::stop` drops this timer before `plugin` is destroyed.
                unsafe { tick(plugin) };
            };
            let view = (parent_view != 0).then_some(parent_view as *mut std::ffi::c_void);
            // SAFETY: Called on the host main thread; `view` is either `None` or the live
            // hosting `NSView` supplied by `gui_set_parent` until `gui_destroy`.
            let pacer = unsafe { MacOsEditorPacer::start(view, on_tick) }?;
            Some(Self(pacer))
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use clap_sys::plugin::clap_plugin;
    use moose_core::win32_pacer::Win32EditorPacer;

    pub(super) struct Win32EditorTimer(#[allow(dead_code)] Win32EditorPacer);

    impl Win32EditorTimer {
        /// # Safety
        /// `plugin` must remain live until this timer is dropped on the main thread.
        pub(super) unsafe fn new(
            plugin: *const clap_plugin,
            tick: unsafe extern "C" fn(*const clap_plugin),
        ) -> Option<Self> {
            if plugin.is_null() {
                return None;
            }
            let pacer = Win32EditorPacer::start(move || {
                // SAFETY: `Win32EditorPacer` runs `on_tick` strictly on the owning UI thread
                // while alive; `EditorTimer::stop` drops this timer before `plugin` is destroyed.
                unsafe { tick(plugin) };
            })?;
            Some(Self(pacer))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use clap_sys::ext::timer_support::{
        CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support,
    };
    use clap_sys::host::clap_host;
    use clap_sys::id::clap_id;

    use super::{EDITOR_TIMER_MS, EditorTimer};
    use crate::gui::{clap_plugin_get_extension, gui_destroy};
    use crate::host_value_fixture::TestPlugin;
    use crate::plugin::{clap_plugin_destroy, clap_plugin_init};
    use crate::{CLAP_VERSION, DescriptorHolder, create_plugin_instance, data_from_plugin};
    use moose_core::PluginRuntime;
    use moose_core::editor::{Editor, PluginContext, RawWindowHandle};

    const HOST_TIMER_ID: clap_id = 42;

    struct TimerTestHost {
        registered_period: AtomicU32,
        registers: AtomicUsize,
        unregisters: AtomicUsize,
        unregistered_id: AtomicU32,
    }

    unsafe extern "C" fn host_register_timer(
        host: *const clap_host,
        period_ms: u32,
        timer_id: *mut clap_id,
    ) -> bool {
        // SAFETY: `host` points to the test `clap_host` whose `host_data` is `TimerTestHost`.
        let state = unsafe { &*(*host).host_data.cast::<TimerTestHost>() };
        state.registered_period.store(period_ms, Ordering::SeqCst);
        state.registers.fetch_add(1, Ordering::SeqCst);
        // SAFETY: Caller supplies a valid writable out slot for `timer_id`.
        unsafe { *timer_id = HOST_TIMER_ID };
        true
    }

    unsafe extern "C" fn host_unregister_timer(host: *const clap_host, timer_id: clap_id) -> bool {
        // SAFETY: `host` points to the test `clap_host` whose `host_data` is `TimerTestHost`.
        let state = unsafe { &*(*host).host_data.cast::<TimerTestHost>() };
        state.unregisters.fetch_add(1, Ordering::SeqCst);
        state.unregistered_id.store(timer_id, Ordering::SeqCst);
        true
    }

    static HOST_TIMER_EXT: clap_host_timer_support = clap_host_timer_support {
        register_timer: Some(host_register_timer),
        unregister_timer: Some(host_unregister_timer),
    };

    unsafe extern "C" fn host_get_extension(
        _host: *const clap_host,
        ext_id: *const c_char,
    ) -> *const c_void {
        if ext_id.is_null() {
            return ptr::null();
        }
        // SAFETY: `ext_id` is a NUL-terminated C string per CLAP.
        let id = unsafe { CStr::from_ptr(ext_id) };
        if id == CLAP_EXT_TIMER_SUPPORT {
            return ptr::from_ref(&HOST_TIMER_EXT).cast();
        }
        ptr::null()
    }

    struct CountingEditor {
        open: bool,
        ticks: Arc<AtomicUsize>,
    }

    impl Editor for CountingEditor {
        fn size(&self) -> (u32, u32) {
            (400, 300)
        }
        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
            self.open = true;
        }
        fn close(&mut self) {
            self.open = false;
        }
        fn is_open(&self) -> bool {
            self.open
        }
        fn on_timer(&mut self) {
            self.ticks.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn clap_timer_support_registers_pumps_matching_id_and_unregisters_on_gui_destroy() {
        let host_state = Box::new(TimerTestHost {
            registered_period: AtomicU32::new(0),
            registers: AtomicUsize::new(0),
            unregisters: AtomicUsize::new(0),
            unregistered_id: AtomicU32::new(0),
        });
        let ticks = Arc::new(AtomicUsize::new(0));

        // SAFETY: All ABI structs and `host_state` outlive the owned plugin instance.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.host_data = ptr::from_ref(host_state.as_ref()).cast_mut().cast();
            host.get_extension = Some(host_get_extension);

            let descriptor = DescriptorHolder::new(&TestPlugin::info());
            let plugin = create_plugin_instance::<TestPlugin>(
                &raw const descriptor.descriptor,
                &raw const host,
            );
            assert!(clap_plugin_init::<TestPlugin>(plugin));

            let timer_ext =
                clap_plugin_get_extension::<TestPlugin>(plugin, CLAP_EXT_TIMER_SUPPORT.as_ptr())
                    .cast::<clap_plugin_timer_support>();
            assert!(
                !timer_ext.is_null(),
                "CLAP_EXT_TIMER_SUPPORT must be exposed unconditionally"
            );
            let on_timer_fn = (*timer_ext).on_timer.expect("on_timer fn");

            // Install our counting editor and start the embedded editor timer.
            {
                let data = data_from_plugin::<TestPlugin>(plugin);
                let mut gui = data.gui.enter();
                gui.gui_created = true;
                gui.editor = Some(Box::new(CountingEditor {
                    open: true,
                    ticks: Arc::clone(&ticks),
                }));
                #[cfg(any(target_os = "windows", target_os = "macos"))]
                assert!(gui.editor_timer.start_host_timer(&raw const host));
                #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                assert!(
                    gui.editor_timer
                        .start::<TestPlugin>(&raw const host, plugin)
                );
                assert_eq!(gui.editor_timer.host_timer_id(), Some(HOST_TIMER_ID));
            }
            assert_eq!(host_state.registers.load(Ordering::SeqCst), 1);
            assert_eq!(
                host_state.registered_period.load(Ordering::SeqCst),
                EDITOR_TIMER_MS
            );
            assert_eq!(EDITOR_TIMER_MS, 10);

            // Matching timer ID pumps `Editor::on_timer`; mismatched ID is ignored.
            on_timer_fn(plugin, HOST_TIMER_ID);
            on_timer_fn(plugin, HOST_TIMER_ID + 1);
            on_timer_fn(plugin, HOST_TIMER_ID);
            assert_eq!(ticks.load(Ordering::SeqCst), 2);

            // `gui_destroy` must unregister the host timer before closing the editor.
            gui_destroy::<TestPlugin>(plugin);
            assert_eq!(host_state.unregisters.load(Ordering::SeqCst), 1);
            assert_eq!(
                host_state.unregistered_id.load(Ordering::SeqCst),
                HOST_TIMER_ID
            );

            // Stale timer ticks after `gui_destroy` are harmless no-ops.
            on_timer_fn(plugin, HOST_TIMER_ID);
            assert_eq!(ticks.load(Ordering::SeqCst), 2);

            // An unstarted timer stops safely with a null host.
            let mut empty = EditorTimer::new();
            empty.stop(ptr::null());

            clap_plugin_destroy::<TestPlugin>(plugin);
        }
    }
}
