//! Cross-platform `clap.timer-support` extension and OS fallback timers for
//! host-thread embedded editors.
//!
//! On macOS and Windows, `moose-morf` embeds child views directly on the host
//! main thread (`Embedded` mode) so `AppKit` stays on the main thread and Win32
//! avoids cross-thread `CreateWindowExW`/`DestroyWindow` deadlocks. Embedded
//! editors are pumped by `Editor::on_timer()` at ~60 Hz (`16 ms`):
//!
//! 1. Prefer the CLAP host's `clap_host_timer_support::register_timer` when the
//!    host implements `clap.timer-support`.
//! 2. If a Windows or macOS host omits `clap.timer-support` (or refuses timer
//!    registration), fall back to a plugin-owned OS main-thread timer (Win32
//!    `SetTimer` on an `HWND_MESSAGE` window; macOS `CFRunLoopTimer` in
//!    `kCFRunLoopCommonModes`) so embedded rendering never stalls.

use clap_sys::ext::timer_support::{
    CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support,
};
use clap_sys::host::clap_host;
use clap_sys::id::clap_id;
use clap_sys::plugin::clap_plugin;
use moose_core::export::PluginExport;

use crate::{run_latched_main_callback, try_data_from_plugin};

/// ~60 Hz host-thread pump interval for embedded editors.
pub(crate) const EDITOR_TIMER_MS: u32 = 16;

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
    #[cfg(target_os = "windows")]
    fallback: Option<windows::Win32EditorTimer>,
    #[cfg(target_os = "macos")]
    fallback: Option<macos::CfRunLoopEditorTimer>,
}

impl EditorTimer {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            host_id: None,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            fallback: None,
        }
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

    /// Start pumping the embedded editor at [`EDITOR_TIMER_MS`].
    ///
    /// Tries `clap_host_timer_support::register_timer` first; on Windows and
    /// macOS falls back to an OS main-thread timer when the host omits or
    /// declines `clap.timer-support`.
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
        // SAFETY: `host` is null-checked inside `host_timer_ext`.
        if let Some(register) = unsafe { host_timer_ext(host) }.and_then(|ext| ext.register_timer) {
            let mut id: clap_id = 0;
            // SAFETY: `host` is live on the main thread and `id` is a valid writable local.
            if unsafe { register(host, EDITOR_TIMER_MS, &raw mut id) } {
                self.host_id = Some(id);
                return true;
            }
        }
        #[cfg(target_os = "windows")]
        {
            // SAFETY: `plugin` stays alive until `Self::stop` destroys the timer window.
            self.fallback = unsafe { windows::Win32EditorTimer::new(plugin, tick_editor::<P>) };
            self.fallback.is_some()
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `plugin` stays alive until `Self::stop` invalidates the run-loop timer.
            self.fallback = unsafe { macos::CfRunLoopEditorTimer::new(plugin, tick_editor::<P>) };
            self.fallback.is_some()
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = plugin;
            false
        }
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
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use clap_sys::plugin::clap_plugin;

    #[repr(C)]
    struct CfRunLoopTimerContext {
        version: isize,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        fn CFAbsoluteTimeGetCurrent() -> f64;
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopTimerCreate(
            allocator: *const c_void,
            fire_date: f64,
            interval: f64,
            flags: usize,
            order: isize,
            callout: unsafe extern "C" fn(*mut c_void, *mut c_void),
            context: *mut CfRunLoopTimerContext,
        ) -> *mut c_void;
        fn CFRunLoopAddTimer(rl: *mut c_void, timer: *mut c_void, mode: *const c_void);
        fn CFRunLoopTimerInvalidate(timer: *mut c_void);
        fn CFRelease(cf: *const c_void);
    }

    struct CfTimerCtx {
        plugin: *const clap_plugin,
        tick: unsafe extern "C" fn(*const clap_plugin),
        active: Arc<AtomicBool>,
    }

    unsafe extern "C" fn cf_timer_callout(_timer: *mut c_void, info: *mut c_void) {
        if info.is_null() {
            return;
        }
        // SAFETY: `info` is the `Box<CfTimerCtx>` owned by the timer until `cf_timer_release`.
        let ctx = unsafe { &*info.cast::<CfTimerCtx>() };
        if !ctx.active.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: `active` is cleared before `plugin` is destroyed on the main thread.
        unsafe { (ctx.tick)(ctx.plugin) };
    }

    unsafe extern "C" fn cf_timer_release(info: *const c_void) {
        if info.is_null() {
            return;
        }
        // SAFETY: CoreFoundation invokes `release` once when finalizing the timer.
        drop(unsafe { Box::from_raw(info.cast_mut().cast::<CfTimerCtx>()) });
    }

    pub(super) struct CfRunLoopEditorTimer {
        timer: *mut c_void,
        active: Arc<AtomicBool>,
    }

    // SAFETY: `CFRunLoopTimerInvalidate` and `CFRelease` are thread-safe per CoreFoundation docs.
    unsafe impl Send for CfRunLoopEditorTimer {}
    // SAFETY: No `&self` method mutates the underlying timer handle.
    unsafe impl Sync for CfRunLoopEditorTimer {}

    impl CfRunLoopEditorTimer {
        /// # Safety
        /// `plugin` must remain live until this timer is dropped on the main thread.
        pub(super) unsafe fn new(
            plugin: *const clap_plugin,
            tick: unsafe extern "C" fn(*const clap_plugin),
        ) -> Option<Self> {
            if plugin.is_null() {
                return None;
            }
            let active = Arc::new(AtomicBool::new(true));
            let ctx_ptr = Box::into_raw(Box::new(CfTimerCtx {
                plugin,
                tick,
                active: Arc::clone(&active),
            }))
            .cast::<c_void>();
            let mut cf_ctx = CfRunLoopTimerContext {
                version: 0,
                info: ctx_ptr,
                retain: None,
                release: Some(cf_timer_release),
                copy_description: None,
            };
            let interval = f64::from(super::EDITOR_TIMER_MS) / 1000.0;
            // SAFETY: `cf_ctx` is initialized for this call; on creation failure `ctx_ptr` is
            // reclaimed immediately before returning `None`.
            unsafe {
                let fire_date = CFAbsoluteTimeGetCurrent() + interval;
                let timer = CFRunLoopTimerCreate(
                    std::ptr::null(),
                    fire_date,
                    interval,
                    0,
                    0,
                    cf_timer_callout,
                    &raw mut cf_ctx,
                );
                if timer.is_null() {
                    drop(Box::from_raw(ctx_ptr.cast::<CfTimerCtx>()));
                    return None;
                }
                let main_rl = CFRunLoopGetMain();
                if main_rl.is_null() {
                    CFRunLoopTimerInvalidate(timer);
                    CFRelease(timer);
                    return None;
                }
                CFRunLoopAddTimer(main_rl, timer, kCFRunLoopCommonModes);
                Some(Self { timer, active })
            }
        }
    }

    impl Drop for CfRunLoopEditorTimer {
        fn drop(&mut self) {
            self.active.store(false, Ordering::Release);
            // SAFETY: `self.timer` is the retained timer from `new`; invalidating prevents future
            // ticks and `CFRelease` drops our reference (freeing `CfTimerCtx` via `release`).
            unsafe {
                CFRunLoopTimerInvalidate(self.timer);
                CFRelease(self.timer);
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use clap_sys::plugin::clap_plugin;

    const HWND_MESSAGE: *mut c_void = (-3isize) as *mut c_void;
    const WM_CLOSE: u32 = 0x0010;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_TIMER: u32 = 0x0113;
    const EDITOR_TIMER_ID: usize = 1;
    const GWLP_USERDATA: i32 = -21;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const DROP_CLOSE_TIMEOUT_MS: u32 = 500;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;

    type WndProc = unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<WndProc>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeLibrary(module: *mut c_void) -> i32;
        fn GetModuleHandleExW(
            flags: u32,
            module_name: *const c_void,
            module: *mut *mut c_void,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(wc: *const WndClassExW) -> u16;
        fn UnregisterClassW(name: *const u16, instance: *mut c_void) -> i32;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: *mut c_void,
            menu: *mut c_void,
            instance: *mut c_void,
            param: *mut c_void,
        ) -> *mut c_void;
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn SendMessageTimeoutW(
            hwnd: *mut c_void,
            msg: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowLongPtrW(hwnd: *mut c_void, index: i32, new_long: isize) -> isize;
        fn GetWindowLongPtrW(hwnd: *mut c_void, index: i32) -> isize;
        fn SetTimer(
            hwnd: *mut c_void,
            id_event: usize,
            elapse_ms: u32,
            timer_func: Option<unsafe extern "system" fn(*mut c_void, u32, usize, u32)>,
        ) -> usize;
        fn KillTimer(hwnd: *mut c_void, id_event: usize) -> i32;
    }

    static CLASS_NAME: [u16; 22] = [
        b'M' as u16,
        b'o' as u16,
        b'o' as u16,
        b's' as u16,
        b'e' as u16,
        b'C' as u16,
        b'l' as u16,
        b'a' as u16,
        b'p' as u16,
        b'E' as u16,
        b'd' as u16,
        b'i' as u16,
        b't' as u16,
        b'o' as u16,
        b'r' as u16,
        b'T' as u16,
        b'i' as u16,
        b'm' as u16,
        b'e' as u16,
        b'r' as u16,
        b'W' as u16,
        0,
    ];
    static CLASS_USERS: Mutex<usize> = Mutex::new(0);

    struct Win32TimerCtx {
        plugin: *const clap_plugin,
        tick: unsafe extern "C" fn(*const clap_plugin),
        active: Arc<AtomicBool>,
    }

    unsafe extern "system" fn timer_wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if msg == WM_TIMER && wparam == EDITOR_TIMER_ID {
            // SAFETY: `GWLP_USERDATA` holds `Box<Win32TimerCtx>` until `WM_NCDESTROY` on this
            // owning thread.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Win32TimerCtx;
            if !ptr.is_null() {
                // SAFETY: Non-null and freed only in `WM_NCDESTROY` on this same thread.
                let ctx = unsafe { &*ptr };
                if ctx.active.load(Ordering::Acquire) {
                    // SAFETY: `active` is cleared before `plugin` is destroyed on the main thread.
                    unsafe { (ctx.tick)(ctx.plugin) };
                }
            }
            return 0;
        }
        if msg == WM_CLOSE {
            // SAFETY: Runs on the owning thread; stops the timer and destroys `hwnd`.
            unsafe {
                KillTimer(hwnd, EDITOR_TIMER_ID);
                return DestroyWindow(hwnd) as isize;
            }
        }
        if msg == WM_NCDESTROY {
            // SAFETY: Final message on the owning thread; swap user data to 0 first.
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut Win32TimerCtx;
            if !ptr.is_null() {
                // SAFETY: `ptr` came from `Box::into_raw` in `Win32EditorTimer::new` and is freed
                // once here after every `WM_TIMER` on this thread has completed.
                drop(unsafe { Box::from_raw(ptr) });
            }
        }
        // SAFETY: Forwards unhandled messages to Win32 default handling.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn retain_module() -> *mut c_void {
        let mut hmod = std::ptr::null_mut();
        // SAFETY: `timer_wnd_proc` is a code address in this DLL; increments module refcount.
        unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                timer_wnd_proc as *const c_void,
                &raw mut hmod,
            );
        }
        hmod
    }

    fn acquire_class(hinst: *mut c_void) -> bool {
        let mut users = CLASS_USERS.lock().unwrap_or_else(PoisonError::into_inner);
        if *users == 0 {
            let wc = WndClassExW {
                cb_size: u32::try_from(std::mem::size_of::<WndClassExW>()).unwrap_or(0),
                style: 0,
                lpfn_wnd_proc: Some(timer_wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: std::ptr::null_mut(),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: CLASS_NAME.as_ptr(),
                h_icon_sm: std::ptr::null_mut(),
            };
            // SAFETY: `wc` is a valid `WNDCLASSEXW` referencing static `CLASS_NAME` and `hinst`.
            if unsafe { RegisterClassExW(&raw const wc) } == 0 {
                return false;
            }
        }
        *users += 1;
        true
    }

    fn release_class_and_module(hinst: *mut c_void) {
        let mut users = CLASS_USERS.lock().unwrap_or_else(PoisonError::into_inner);
        *users -= 1;
        // SAFETY: Last window of this class was destroyed; unregisters before `FreeLibrary`.
        if *users == 0 && unsafe { UnregisterClassW(CLASS_NAME.as_ptr(), hinst) } == 0 {
            *users = 1;
            return;
        }
        drop(users);
        // SAFETY: Matches `retain_module` refcount increment.
        unsafe { FreeLibrary(hinst) };
    }

    pub(super) struct Win32EditorTimer {
        hwnd: *mut c_void,
        module: *mut c_void,
        thread: std::thread::ThreadId,
        active: Arc<AtomicBool>,
    }

    // SAFETY: `active` is atomic; teardown destroys `hwnd` on its owning thread directly or via
    // thread-safe `SendMessageTimeoutW(..., WM_CLOSE, ...)`.
    unsafe impl Send for Win32EditorTimer {}
    // SAFETY: No `&self` method mutates the window handle.
    unsafe impl Sync for Win32EditorTimer {}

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
            let hinst = retain_module();
            if hinst.is_null() {
                return None;
            }
            if !acquire_class(hinst) {
                // SAFETY: Releases module refcount on registration failure.
                unsafe { FreeLibrary(hinst) };
                return None;
            }
            // SAFETY: `CLASS_NAME` is registered for `hinst` and NUL-terminated.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    CLASS_NAME.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null_mut(),
                )
            };
            if hwnd.is_null() {
                release_class_and_module(hinst);
                return None;
            }
            let active = Arc::new(AtomicBool::new(true));
            let ctx = Box::into_raw(Box::new(Win32TimerCtx {
                plugin,
                tick,
                active: Arc::clone(&active),
            }));
            // SAFETY: `hwnd` was created on this thread; `WM_NCDESTROY` reclaims `ctx`.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize) };
            // SAFETY: `hwnd` is live on this thread; `SetTimer` arms `EDITOR_TIMER_ID`.
            if unsafe { SetTimer(hwnd, EDITOR_TIMER_ID, super::EDITOR_TIMER_MS, None) } == 0 {
                // SAFETY: `SetTimer` failed; destroying `hwnd` on its owning thread reclaims `ctx`
                // inside `WM_NCDESTROY`.
                unsafe { DestroyWindow(hwnd) };
                release_class_and_module(hinst);
                return None;
            }
            Some(Self {
                hwnd,
                module: hinst,
                thread: std::thread::current().id(),
                active,
            })
        }
    }

    impl Drop for Win32EditorTimer {
        fn drop(&mut self) {
            self.active.store(false, Ordering::Release);
            let destroyed = if std::thread::current().id() == self.thread {
                // SAFETY: Owning thread may kill timer and destroy `hwnd` directly.
                unsafe {
                    KillTimer(self.hwnd, EDITOR_TIMER_ID);
                    DestroyWindow(self.hwnd) != 0
                }
            } else {
                let mut result = 0usize;
                // SAFETY: Thread-safe bounded synchronous dispatch of `WM_CLOSE`.
                unsafe {
                    SendMessageTimeoutW(
                        self.hwnd,
                        WM_CLOSE,
                        0,
                        0,
                        SMTO_ABORTIFHUNG,
                        DROP_CLOSE_TIMEOUT_MS,
                        &raw mut result,
                    ) != 0
                        && result != 0
                }
            };
            if destroyed {
                release_class_and_module(self.module);
            }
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
