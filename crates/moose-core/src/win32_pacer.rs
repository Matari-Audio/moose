//! Windows embedded-editor frame pacer: DWM `VBlank` first, `10 ms` `SetTimer` fallback.
//!
//! On Windows, Win32 `SetTimer` quantizes to the system timer interrupt
//! (`15.625 ms` / 64 Hz by default). Requesting `16 ms` rounds up to 2 ticks
//! (`31.25 ms` ≈ 32 FPS), capping plugin UIs at half frame rate.
//!
//! [`Win32EditorPacer`] drives embedded editors on the host UI thread at the
//! exact monitor refresh rate (60 / 120 / 144 / 165 / 240 Hz) with 0% idle CPU:
//!
//! 1. Dynamically loads `dwmapi.dll!DwmFlush` from System32 (`LOAD_LIBRARY_SEARCH_SYSTEM32`).
//! 2. Pins the plugin module via [`crate::tasks::pin_module_for_shared_workers`]
//!    and runs one lightweight background thread that kernel-sleeps on `DwmFlush()`.
//! 3. On each `VBlank`, coalesces via an atomic flag and posts `WM_APP_VBLANK` to
//!    a plugin-owned `HWND_MESSAGE` window on the host UI thread, which invokes
//!    the editor tick callback.
//! 4. Automatically falls back to `SetTimer(hwnd, id, 10, None)` (`USER_TIMER_MINIMUM`)
//!    and exits the background thread if `dwmapi.dll`/`DwmFlush` is unavailable,
//!    returns `HRESULT < 0` (`DWM_E_COMPOSITIONDISABLED` on RDP/headless/CI/Win7),
//!    or returns in `< 1 ms` 4 consecutive times (Wine/dummy stub) so it never
//!    busy-spins.
//! 5. Dropping [`Win32EditorPacer`] sets the stop flag and destroys the message
//!    window without blocking the host UI thread on `JoinHandle::join`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Win32 `USER_TIMER_MINIMUM` (`10 ms`) used for fallback timers.
///
/// Strictly below Windows' default `15.625 ms` (64 Hz) timer tick so `SetTimer`
/// fires every tick (~64 Hz on default tick, 100 Hz when the host sets
/// `timeBeginPeriod(1)`) instead of quantizing `16 ms` up to 2 ticks
/// (`31.25 ms` ≈ 32 FPS).
pub const FALLBACK_TIMER_MS: u32 = 10;

/// Minimum elapsed time expected from a real `DwmFlush()` `VBlank` wait.
///
/// Even 500 Hz monitors have a `2 ms` `VBlank` period; returning faster than
/// `1 ms` repeatedly indicates a dummy/stub implementation (e.g., Wine).
const MIN_VBLANK_INTERVAL: Duration = Duration::from_millis(1);

/// Number of consecutive sub-millisecond `DwmFlush()` returns that trigger the
/// `SetTimer` fallback to prevent busy-spinning.
const FAST_RETURN_LIMIT: u32 = 4;

/// Shared stop + coalescing state between the UI message window and the `VBlank`
/// background thread.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
struct PacerSignal {
    stop: AtomicBool,
    vblank_pending: AtomicBool,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl PacerSignal {
    const fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            vblank_pending: AtomicBool::new(false),
        }
    }
}

/// Maximum retries for `post_fallback` if `PostMessageW` transiently fails while the window is live.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const FALLBACK_POST_RETRIES: u32 = 5;

/// Platform-agnostic `VBlank` pacing loop, factored out so all fallback and
/// coalescing paths are deterministically unit-tested on every OS.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn run_vblank_loop<F, V, B, W>(
    signal: &PacerSignal,
    mut flush: F,
    mut post_vblank: V,
    mut post_fallback: B,
    mut is_window: W,
) where
    F: FnMut() -> (i32, Duration),
    V: FnMut() -> bool,
    B: FnMut() -> bool,
    W: FnMut() -> bool,
{
    let trigger_fallback = |post_fallback: &mut B, is_window: &mut W| {
        for attempt in 0..FALLBACK_POST_RETRIES {
            if signal.stop.load(Ordering::Acquire) || post_fallback() || !is_window() {
                return;
            }
            if attempt + 1 < FALLBACK_POST_RETRIES {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let mut fast_returns = 0u32;
    while !signal.stop.load(Ordering::Acquire) {
        let (hr, elapsed) = flush();
        if signal.stop.load(Ordering::Acquire) {
            break;
        }
        if hr < 0 {
            trigger_fallback(&mut post_fallback, &mut is_window);
            break;
        }
        if elapsed < MIN_VBLANK_INTERVAL {
            fast_returns = fast_returns.saturating_add(1);
            if fast_returns >= FAST_RETURN_LIMIT {
                trigger_fallback(&mut post_fallback, &mut is_window);
                break;
            }
        } else {
            fast_returns = 0;
        }
        if signal
            .vblank_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && !post_vblank()
        {
            signal.vblank_pending.store(false, Ordering::Release);
            if !is_window() {
                break;
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    use std::time::Instant;

    use super::{FALLBACK_TIMER_MS, PacerSignal, run_vblank_loop};

    const WM_CLOSE: u32 = 0x0010;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_TIMER: u32 = 0x0113;
    const WM_APP_VBLANK: u32 = 0x8001;
    const WM_APP_FALLBACK_TIMER: u32 = 0x8002;
    const FALLBACK_TIMER_ID: usize = 1;
    const GWLP_USERDATA: i32 = -21;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const DROP_CLOSE_TIMEOUT_MS: u32 = 250;
    const HWND_MESSAGE: *mut c_void = -3isize as *mut c_void;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    type WndProc = unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize;
    type DwmFlushFn = unsafe extern "system" fn() -> i32;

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
        fn LoadLibraryExW(lib_file_name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, proc_name: *const c_char) -> *const c_void;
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
        fn IsWindow(hwnd: *mut c_void) -> i32;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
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

    static CLASS_NAME: [u16; 23] = [
        b'M' as u16,
        b'o' as u16,
        b'o' as u16,
        b's' as u16,
        b'e' as u16,
        b'W' as u16,
        b'i' as u16,
        b'n' as u16,
        b'3' as u16,
        b'2' as u16,
        b'E' as u16,
        b'd' as u16,
        b'i' as u16,
        b't' as u16,
        b'o' as u16,
        b'r' as u16,
        b'P' as u16,
        b'a' as u16,
        b'c' as u16,
        b'e' as u16,
        b'r' as u16,
        b'W' as u16,
        0,
    ];

    static DWMAPI_DLL: [u16; 11] = [
        b'd' as u16,
        b'w' as u16,
        b'm' as u16,
        b'a' as u16,
        b'p' as u16,
        b'i' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];

    static CLASS_USERS: Mutex<usize> = Mutex::new(0);
    static DWM_FLUSH: OnceLock<Option<DwmFlushFn>> = OnceLock::new();

    fn load_dwm_flush() -> Option<DwmFlushFn> {
        *DWM_FLUSH.get_or_init(|| {
            // SAFETY: `DWMAPI_DLL` is a static NUL-terminated UTF-16 string and
            // `LOAD_LIBRARY_SEARCH_SYSTEM32` restricts resolution to System32.
            // The system DLL handle is intentionally kept mapped for process
            // lifetime so the cached function pointer stays valid.
            let module = unsafe {
                LoadLibraryExW(
                    DWMAPI_DLL.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                return None;
            }
            // SAFETY: `module` is a live handle to `dwmapi.dll` and `"DwmFlush"`
            // is a NUL-terminated C string.
            let proc = unsafe { GetProcAddress(module, c"DwmFlush".as_ptr()) };
            if proc.is_null() {
                // SAFETY: `module` was returned by `LoadLibraryExW` above and
                // no pointer into it is retained.
                unsafe { FreeLibrary(module) };
                return None;
            }
            // SAFETY: `DwmFlush` has exact Win32 ABI `extern "system" fn() -> HRESULT (i32)`.
            Some(unsafe { std::mem::transmute::<*const c_void, DwmFlushFn>(proc) })
        })
    }

    struct Win32PacerCtx {
        on_tick: Box<dyn Fn()>,
        signal: Arc<PacerSignal>,
        fallback_armed: AtomicBool,
    }

    /// Clones a strong `Rc<Win32PacerCtx>` from `GWLP_USERDATA` on the owning UI thread so
    /// re-entrant `DestroyWindow` -> `WM_NCDESTROY` during `(ctx.on_tick)()` (e.g. nested modal
    /// `DoDragDrop` or synchronous close) cannot free `Win32PacerCtx` while `on_tick` is live.
    unsafe fn retain_pacer_ctx(hwnd: *mut c_void) -> Option<std::rc::Rc<Win32PacerCtx>> {
        // SAFETY: `GWLP_USERDATA` holds `Rc::into_raw` on this owning UI thread until `WM_NCDESTROY`.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Win32PacerCtx;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` owns a live strong count in `GWLP_USERDATA` on this thread; incrementing
        // before wrapping yields an independent `Rc` guard.
        unsafe {
            std::rc::Rc::increment_strong_count(ptr);
            Some(std::rc::Rc::from_raw(ptr))
        }
    }

    unsafe extern "system" fn pacer_wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_APP_VBLANK => {
                // SAFETY: Called on the owning UI thread where `GWLP_USERDATA` is managed.
                if let Some(ctx) = unsafe { retain_pacer_ctx(hwnd) } {
                    ctx.signal.vblank_pending.store(false, Ordering::Release);
                    if !ctx.signal.stop.load(Ordering::Acquire) {
                        (ctx.on_tick)();
                    }
                }
                0
            }
            WM_APP_FALLBACK_TIMER => {
                // SAFETY: Called on the owning UI thread where `GWLP_USERDATA` is managed.
                if let Some(ctx) = unsafe { retain_pacer_ctx(hwnd) }
                    && !ctx.signal.stop.load(Ordering::Acquire)
                    && !ctx.fallback_armed.swap(true, Ordering::AcqRel)
                {
                    // SAFETY: `hwnd` is live on this owning thread; arm `USER_TIMER_MINIMUM`.
                    unsafe { SetTimer(hwnd, FALLBACK_TIMER_ID, FALLBACK_TIMER_MS, None) };
                    crate::diagnostics::record_pacer_mode("SetTimer10ms");
                    (ctx.on_tick)();
                }
                0
            }
            WM_TIMER if wparam == FALLBACK_TIMER_ID => {
                // SAFETY: Called on the owning UI thread where `GWLP_USERDATA` is managed.
                if let Some(ctx) = unsafe { retain_pacer_ctx(hwnd) }
                    && !ctx.signal.stop.load(Ordering::Acquire)
                {
                    (ctx.on_tick)();
                }
                0
            }
            WM_CLOSE => {
                // SAFETY: Runs on the owning thread; stops any fallback timer and destroys `hwnd`.
                unsafe {
                    KillTimer(hwnd, FALLBACK_TIMER_ID);
                    DestroyWindow(hwnd) as isize
                }
            }
            WM_NCDESTROY => {
                // SAFETY: Final message on the owning thread; swap user data to 0 first.
                let ptr =
                    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *const Win32PacerCtx;
                if !ptr.is_null() {
                    // SAFETY: Allocated via `Rc::into_raw` in `Win32EditorPacer::start`; this
                    // drops the window's strong reference while any active `retain_pacer_ctx`
                    // guard on the stack remains valid until `on_tick` returns.
                    drop(unsafe { std::rc::Rc::from_raw(ptr) });
                }
                // SAFETY: Standard default teardown.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            // SAFETY: Standard fallback for unhandled window messages.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn retain_module() -> *mut c_void {
        let mut module = std::ptr::null_mut();
        // SAFETY: `pacer_wnd_proc` is a code address inside this module; increments module refcount.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                pacer_wnd_proc as *const c_void,
                &raw mut module,
            )
        };
        if ok != 0 {
            module
        } else {
            std::ptr::null_mut()
        }
    }

    fn acquire_class(hinst: *mut c_void) -> bool {
        let mut users = CLASS_USERS.lock().unwrap_or_else(PoisonError::into_inner);
        if *users == 0 {
            let wc = WndClassExW {
                cb_size: u32::try_from(std::mem::size_of::<WndClassExW>()).unwrap_or(0),
                style: 0,
                lpfn_wnd_proc: Some(pacer_wnd_proc),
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
            // SAFETY: `wc` is initialized and `CLASS_NAME` is static NUL-terminated UTF-16.
            let atom = unsafe { RegisterClassExW(&raw const wc) };
            if atom == 0 {
                return false;
            }
        }
        *users += 1;
        true
    }

    fn release_class_and_module(hinst: *mut c_void) {
        let mut users = CLASS_USERS.lock().unwrap_or_else(PoisonError::into_inner);
        if *users > 0 {
            *users -= 1;
            // SAFETY: Last window using `CLASS_NAME` has been destroyed.
            if *users == 0 && unsafe { UnregisterClassW(CLASS_NAME.as_ptr(), hinst) } == 0 {
                *users = 1;
                return;
            }
        }
        drop(users);
        // SAFETY: Balances `retain_module`.
        unsafe { FreeLibrary(hinst) };
    }

    /// Monitor-refresh-rate DWM `VBlank` pacer (with automatic `10 ms` `SetTimer`
    /// fallback) delivering ticks on the host UI thread.
    pub struct Win32EditorPacer {
        hwnd: *mut c_void,
        module: *mut c_void,
        thread: std::thread::ThreadId,
        signal: Arc<PacerSignal>,
    }

    // SAFETY: `signal` is atomic; `DestroyWindow` runs on the owning thread directly or via
    // thread-safe `SendMessageTimeoutW(..., WM_CLOSE, ...)`. `Win32PacerCtx` (including `on_tick`)
    // is created, invoked, and dropped strictly on the owning UI thread.
    unsafe impl Send for Win32EditorPacer {}
    // SAFETY: No `&self` method mutates the window handle.
    unsafe impl Sync for Win32EditorPacer {}

    impl Win32EditorPacer {
        /// Start pacing `on_tick` on the calling (host UI) thread.
        ///
        /// Uses `dwmapi.dll!DwmFlush()` on a pinned background thread when
        /// available, automatically falling back to a `10 ms` Win32 `SetTimer`
        /// if DWM is unavailable, returns an error, or stub-spins.
        #[must_use]
        pub fn start<F>(on_tick: F) -> Option<Self>
        where
            F: Fn() + 'static,
        {
            let hinst = retain_module();
            if hinst.is_null() {
                return None;
            }
            if !acquire_class(hinst) {
                // SAFETY: Releases module refcount on class registration failure.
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

            let signal = Arc::new(PacerSignal::new());
            let ctx = std::rc::Rc::into_raw(std::rc::Rc::new(Win32PacerCtx {
                on_tick: Box::new(on_tick),
                signal: Arc::clone(&signal),
                fallback_armed: AtomicBool::new(false),
            }));
            // SAFETY: `hwnd` was just created on this thread; `WM_NCDESTROY` reclaims `ctx`.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize) };

            let started_vblank = if let Some(flush) = load_dwm_flush() {
                crate::tasks::pin_module_for_shared_workers();
                let hwnd_raw = hwnd as usize;
                let bg_signal = Arc::clone(&signal);
                std::thread::Builder::new()
                    .name("moose-vblank".into())
                    .spawn(move || {
                        run_vblank_loop(
                            &bg_signal,
                            || {
                                let start = Instant::now();
                                // SAFETY: `flush` is the system `dwmapi.dll!DwmFlush` entry point.
                                let hr = unsafe { flush() };
                                (hr, start.elapsed())
                            },
                            || {
                                // SAFETY: `PostMessageW` is thread-safe and returns 0 if `hwnd`
                                // was destroyed.
                                unsafe {
                                    PostMessageW(hwnd_raw as *mut c_void, WM_APP_VBLANK, 0, 0) != 0
                                }
                            },
                            || {
                                // SAFETY: `PostMessageW` is thread-safe and returns 0 if `hwnd`
                                // was destroyed or the queue is transiently full.
                                unsafe {
                                    PostMessageW(
                                        hwnd_raw as *mut c_void,
                                        WM_APP_FALLBACK_TIMER,
                                        0,
                                        0,
                                    ) != 0
                                }
                            },
                            || {
                                // SAFETY: `IsWindow` is thread-safe for validity checks.
                                unsafe { IsWindow(hwnd_raw as *mut c_void) != 0 }
                            },
                        );
                    })
                    .is_ok()
            } else {
                false
            };

            if started_vblank {
                crate::diagnostics::record_pacer_mode("DwmVBlank");
            } else {
                // SAFETY: `hwnd` is live on this owning UI thread; arm `USER_TIMER_MINIMUM` fallback.
                if unsafe { SetTimer(hwnd, FALLBACK_TIMER_ID, FALLBACK_TIMER_MS, None) } == 0 {
                    // SAFETY: Destroying `hwnd` on its owning thread reclaims `ctx` in `WM_NCDESTROY`.
                    unsafe { DestroyWindow(hwnd) };
                    release_class_and_module(hinst);
                    return None;
                }
                // SAFETY: `ctx` is still live because `hwnd` has not been destroyed.
                unsafe { (*ctx).fallback_armed.store(true, Ordering::Release) };
                crate::diagnostics::record_pacer_mode("SetTimer10ms");
            }

            Some(Self {
                hwnd,
                module: hinst,
                thread: std::thread::current().id(),
                signal,
            })
        }
    }

    impl Drop for Win32EditorPacer {
        fn drop(&mut self) {
            self.signal.stop.store(true, Ordering::Release);
            let on_owner = std::thread::current().id() == self.thread;
            let destroyed = if on_owner {
                // SAFETY: Owning UI thread may kill any fallback timer and destroy `hwnd` directly.
                unsafe {
                    KillTimer(self.hwnd, FALLBACK_TIMER_ID);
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
            // Only release the module reference on the owning UI thread where the host guarantees
            // the plugin DLL stays mapped; off-thread drops leak the ref to avoid self-FreeLibrary.
            if destroyed && on_owner {
                release_class_and_module(self.module);
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::Win32EditorPacer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_timer_interval_avoids_win32_32fps_quantization_cliff() {
        const { assert!(FALLBACK_TIMER_MS == 10) };
        const { assert!(FALLBACK_TIMER_MS < 16) };
    }

    #[test]
    fn vblank_loop_paces_coalesces_and_stops_cleanly() {
        let signal = PacerSignal::new();
        let mut flush_calls = 0u32;
        let mut vblanks = 0u32;
        let mut fallbacks = 0u32;

        run_vblank_loop(
            &signal,
            || {
                flush_calls += 1;
                if flush_calls == 2 {
                    // Simulate UI thread still busy from VBlank #1: vblank_pending stays true.
                    assert!(signal.vblank_pending.load(Ordering::Acquire));
                } else if flush_calls == 3 {
                    // UI thread drained VBlank #1 before VBlank #3 arrives.
                    signal.vblank_pending.store(false, Ordering::Release);
                } else if flush_calls == 4 {
                    signal.stop.store(true, Ordering::Release);
                }
                (0, Duration::from_millis(8))
            },
            || {
                vblanks += 1;
                true
            },
            || {
                fallbacks += 1;
                true
            },
            || true,
        );

        assert_eq!(flush_calls, 4);
        assert_eq!(vblanks, 2, "busy UI VBlank #2 must coalesce");
        assert_eq!(fallbacks, 0);
    }

    #[test]
    fn vblank_loop_falls_back_immediately_on_dwm_error_hresult() {
        let signal = PacerSignal::new();
        let mut flush_calls = 0u32;
        let mut vblanks = 0u32;
        let mut fallbacks = 0u32;

        // DWM_E_COMPOSITIONDISABLED = 0x80263001 (negative i32)
        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_vblank_loop(
            &signal,
            || {
                flush_calls += 1;
                (dwm_disabled, Duration::from_micros(50))
            },
            || {
                vblanks += 1;
                true
            },
            || {
                fallbacks += 1;
                true
            },
            || true,
        );

        assert_eq!(flush_calls, 1);
        assert_eq!(vblanks, 0);
        assert_eq!(fallbacks, 1);
    }

    #[test]
    fn vblank_loop_retries_transient_fallback_post_failure() {
        let signal = PacerSignal::new();
        let mut attempts = 0u32;

        let dwm_disabled = i32::from_ne_bytes(0x8026_3001u32.to_ne_bytes());
        run_vblank_loop(
            &signal,
            || (dwm_disabled, Duration::from_micros(50)),
            || true,
            || {
                attempts += 1;
                attempts >= 2
            },
            || true,
        );

        assert_eq!(
            attempts, 2,
            "transient fallback PostMessageW failure must retry"
        );
    }

    #[test]
    fn vblank_loop_falls_back_after_four_consecutive_sub_ms_returns() {
        let signal = PacerSignal::new();
        let mut flush_calls = 0u32;
        let mut fallbacks = 0u32;

        run_vblank_loop(
            &signal,
            || {
                flush_calls += 1;
                (0, Duration::from_micros(100))
            },
            || true,
            || {
                fallbacks += 1;
                true
            },
            || true,
        );

        assert_eq!(flush_calls, FAST_RETURN_LIMIT);
        assert_eq!(fallbacks, 1);
    }

    #[test]
    fn vblank_loop_resets_fast_return_streak_on_normal_vblank() {
        let signal = PacerSignal::new();
        let mut flush_calls = 0u32;
        let mut fallbacks = 0u32;

        // 3 fast returns, 1 normal VBlank (resets streak), 3 fast returns, then stop: no fallback.
        run_vblank_loop(
            &signal,
            || {
                flush_calls += 1;
                match flush_calls {
                    1..=3 | 5..=7 => (0, Duration::from_micros(200)),
                    4 => (0, Duration::from_millis(6)),
                    _ => {
                        signal.stop.store(true, Ordering::Release);
                        (0, Duration::from_millis(6))
                    }
                }
            },
            || true,
            || {
                fallbacks += 1;
                true
            },
            || true,
        );

        assert_eq!(fallbacks, 0);
        assert_eq!(flush_calls, 8);
    }

    #[test]
    fn vblank_loop_exits_when_window_destroyed_during_post() {
        let signal = PacerSignal::new();
        let mut flush_calls = 0u32;
        let mut fallbacks = 0u32;

        run_vblank_loop(
            &signal,
            || {
                flush_calls += 1;
                (0, Duration::from_millis(8))
            },
            || false,
            || {
                fallbacks += 1;
                true
            },
            || false,
        );

        assert_eq!(flush_calls, 1);
        assert_eq!(fallbacks, 0);
        assert!(!signal.vblank_pending.load(Ordering::Acquire));
    }
}
