//! macOS / Apple embedded-editor frame pacer: 3-tier native `VSync` pacing.
//!
//! Drives embedded editors on the host main thread at native display refresh
//! rates (60 / 120 Hz `ProMotion`) without fixed-interval host timer drift:
//!
//! 1. **Tier 1 (macOS 14+ Sonoma — native 60/120 Hz `ProMotion`):** When a live
//!    `NSView` is supplied and responds to `displayLinkWithTarget:selector:`,
//!    creates a `CADisplayLink` added to `NSRunLoopCommonModes` targeting a
//!    lightweight per-module Objective-C trampoline (never retaining the
//!    `NSView`). Records `CADisplayLink` via [`crate::diagnostics::record_pacer_mode`].
//! 2. **Tier 2 (macOS 12–13 or viewless callers):** Creates a `CVDisplayLink`
//!    (`CVDisplayLinkCreateWithActiveCGDisplays`) whose `CoreVideo` callback
//!    coalesces via an atomic flag into a main-queue `libdispatch`
//!    `DISPATCH_SOURCE_TYPE_DATA_OR` source. Records `CVDisplayLink`.
//! 3. **Tier 3 (headless / CI / virtual display / iOS fallback):** Installs a
//!    `10 ms` `CFRunLoopTimer` on `CFRunLoopGetMain()` in
//!    `kCFRunLoopCommonModes`. Records `CFRunLoopTimer10ms`.
//!
//! Dropping `MacOsEditorPacer` from any thread immediately sets the atomic
//! stop flag and tears down the active backend while ensuring the `!Send`
//! `on_tick` closure is always dropped strictly on the main thread.

use std::sync::atomic::{AtomicBool, Ordering};

/// Fallback `CFRunLoopTimer` interval (`10 ms`) used when neither
/// `CADisplayLink` nor `CVDisplayLink` is available (e.g., headless CI or
/// virtual displays).
pub const FALLBACK_TIMER_MS: u32 = 10;

/// Active pacing tier selected by `MacOsEditorPacer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacerTier {
    /// macOS 14+ `-[NSView displayLinkWithTarget:selector:]` (`CADisplayLink`
    /// on `NSRunLoopCommonModes`).
    CaDisplayLink,
    /// macOS 12–13 `CVDisplayLink` coalesced into a main-queue
    /// `DISPATCH_SOURCE_TYPE_DATA_OR` source.
    CvDisplayLink,
    /// Headless / virtual-display `10 ms` `CFRunLoopTimer` on
    /// `kCFRunLoopCommonModes`.
    CfRunLoopTimer,
}

impl PacerTier {
    /// Stable diagnostics label recorded via
    /// [`crate::diagnostics::record_pacer_mode`].
    #[must_use]
    pub const fn diagnostics_label(self) -> &'static str {
        match self {
            Self::CaDisplayLink => "CADisplayLink",
            Self::CvDisplayLink => "CVDisplayLink",
            Self::CfRunLoopTimer => "CFRunLoopTimer10ms",
        }
    }
}

/// RAII guard that keeps `vblank_pending` set for the entire duration of a
/// main-thread `VSync` tick and clears it on `Drop` (including early return or
/// panic unwind), preventing background `CVDisplayLink` callbacks from arming
/// a back-to-back tick before `on_tick` finishes.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[must_use = "dropping the guard clears vblank_pending immediately"]
struct MainTickGuard<'a> {
    signal: &'a PacerSignal,
}

impl Drop for MainTickGuard<'_> {
    fn drop(&mut self) {
        self.signal.vblank_pending.store(false, Ordering::Release);
    }
}

/// Shared stop + `VSync` coalescing state between background display-link
/// callbacks (`CVDisplayLink`) and main-thread tick delivery.
#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
struct PacerSignal {
    stop: AtomicBool,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    vblank_pending: AtomicBool,
}

#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
impl PacerSignal {
    #[must_use]
    const fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            vblank_pending: AtomicBool::new(false),
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    #[must_use]
    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Marks one `VSync` tick pending for the main queue.
    ///
    /// Returns `true` iff this call transitioned `vblank_pending` from `false`
    /// to `true` while not stopped (so the caller should wake the main queue).
    /// Consecutive `VSync` callbacks while the main thread is still busy
    /// coalesce into a single pending tick.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    #[must_use]
    fn try_arm_vblank(&self) -> bool {
        if self.is_stopped() {
            return false;
        }
        self.vblank_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Begins a main-thread `VSync` tick while keeping `vblank_pending` set
    /// until the returned [`MainTickGuard`] drops after `on_tick` finishes (or
    /// unwinds).
    ///
    /// Returns `None` if stop has been requested, clearing `vblank_pending`
    /// immediately.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    #[must_use]
    fn begin_main_tick(&self) -> Option<MainTickGuard<'_>> {
        if self.is_stopped() {
            self.vblank_pending.store(false, Ordering::Release);
            return None;
        }
        Some(MainTickGuard { signal: self })
    }

    /// Runs `on_tick` under a [`MainTickGuard`] so `vblank_pending` stays
    /// `true` throughout `on_tick` and is always cleared on normal return or
    /// panic unwind.
    ///
    /// Returns `true` iff `on_tick` was invoked.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    fn run_main_tick<F: FnOnce()>(&self, on_tick: F) -> bool {
        let Some(_guard) = self.begin_main_tick() else {
            return false;
        };
        on_tick();
        true
    }
}

/// Platform-agnostic 3-tier fallback selector (`CADisplayLink` ->
/// `CVDisplayLink` -> `CFRunLoopTimer`), factored out so every fallback path is
/// deterministically unit-tested on every OS.
#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
fn select_tier<T, F1, F2, F3>(
    has_view: bool,
    start_ca_link: F1,
    start_core_video: F2,
    start_run_loop: F3,
) -> Option<(PacerTier, T)>
where
    F1: FnOnce() -> Option<T>,
    F2: FnOnce() -> Option<T>,
    F3: FnOnce() -> Option<T>,
{
    if has_view && let Some(inner) = start_ca_link() {
        return Some((PacerTier::CaDisplayLink, inner));
    }
    if let Some(inner) = start_core_video() {
        return Some((PacerTier::CvDisplayLink, inner));
    }
    start_run_loop().map(|inner| (PacerTier::CfRunLoopTimer, inner))
}

#[cfg(target_vendor = "apple")]
mod imp {
    #[cfg(target_os = "macos")]
    use std::ffi::c_char;
    use std::ffi::{c_int, c_void};
    use std::rc::Rc;
    use std::sync::Arc;

    use super::{FALLBACK_TIMER_MS, PacerSignal, PacerTier, select_tier};

    #[repr(C)]
    struct DispatchOpaque([u8; 0]);

    unsafe extern "C" {
        static _dispatch_main_q: DispatchOpaque;
        #[cfg(target_os = "macos")]
        static _dispatch_source_type_data_or: DispatchOpaque;
        #[cfg(target_os = "macos")]
        fn dispatch_source_create(
            kind: *const DispatchOpaque,
            handle: usize,
            mask: usize,
            queue: *const DispatchOpaque,
        ) -> *mut c_void;
        #[cfg(target_os = "macos")]
        fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
        #[cfg(target_os = "macos")]
        fn dispatch_source_set_event_handler_f(
            source: *mut c_void,
            handler: unsafe extern "C" fn(*mut c_void),
        );
        #[cfg(target_os = "macos")]
        fn dispatch_source_set_cancel_handler_f(
            source: *mut c_void,
            handler: unsafe extern "C" fn(*mut c_void),
        );
        #[cfg(target_os = "macos")]
        fn dispatch_resume(object: *mut c_void);
        #[cfg(target_os = "macos")]
        fn dispatch_retain(object: *mut c_void);
        #[cfg(target_os = "macos")]
        fn dispatch_source_merge_data(source: *mut c_void, value: usize);
        #[cfg(target_os = "macos")]
        fn dispatch_source_cancel(source: *mut c_void);
        #[cfg(target_os = "macos")]
        fn dispatch_release(object: *mut c_void);
        fn dispatch_async_f(
            queue: *const DispatchOpaque,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
        fn pthread_main_np() -> c_int;
    }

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

    #[cfg(target_os = "macos")]
    #[link(name = "objc")]
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSRunLoopCommonModes: *const c_void;
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn objc_allocateClassPair(
            superclass: *mut c_void,
            name: *const c_char,
            extra_bytes: usize,
        ) -> *mut c_void;
        fn objc_registerClassPair(cls: *mut c_void);
        fn objc_disposeClassPair(cls: *mut c_void);
        fn class_addIvar(
            cls: *mut c_void,
            name: *const c_char,
            size: usize,
            alignment: u8,
            types: *const c_char,
        ) -> i8;
        fn class_addMethod(
            cls: *mut c_void,
            sel: *mut c_void,
            imp: *const c_void,
            types: *const c_char,
        ) -> i8;
        fn class_getInstanceVariable(cls: *mut c_void, name: *const c_char) -> *mut c_void;
        fn ivar_getOffset(ivar: *mut c_void) -> isize;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    #[cfg(target_os = "macos")]
    type CvReturn = i32;
    #[cfg(target_os = "macos")]
    const K_CV_RETURN_SUCCESS: CvReturn = 0;

    #[cfg(target_os = "macos")]
    type CvDisplayLinkOutputCallback = unsafe extern "C" fn(
        display_link: *mut c_void,
        in_now: *const c_void,
        in_output_time: *const c_void,
        flags_in: u64,
        flags_out: *mut u64,
        display_link_context: *mut c_void,
    ) -> CvReturn;

    #[cfg(target_os = "macos")]
    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVDisplayLinkCreateWithActiveCGDisplays(display_link_out: *mut *mut c_void) -> CvReturn;
        fn CVDisplayLinkSetOutputCallback(
            display_link: *mut c_void,
            callback: CvDisplayLinkOutputCallback,
            user_info: *mut c_void,
        ) -> CvReturn;
        fn CVDisplayLinkStart(display_link: *mut c_void) -> CvReturn;
        fn CVDisplayLinkStop(display_link: *mut c_void) -> CvReturn;
        fn CVDisplayLinkRelease(display_link: *mut c_void);
    }

    fn on_main_thread() -> bool {
        // SAFETY: `pthread_main_np` takes no arguments and only reads current thread state.
        unsafe { pthread_main_np() != 0 }
    }

    /// Main-thread-only callback context stored behind `Rc` (never `Arc`) so
    /// `!Send` editor closures are invoked and dropped strictly on the main
    /// thread, while re-entrant `Drop` during `on_tick` keeps the context alive
    /// until the tick returns.
    struct MainThreadCtx {
        on_tick: Box<dyn Fn()>,
        signal: Arc<PacerSignal>,
    }

    /// Clones a stack-local strong `Rc<MainThreadCtx>` on the main thread.
    ///
    /// # Safety
    /// Must run on the main thread; `ptr` must be null or a live `Rc::into_raw`
    /// pointer with a positive strong count.
    unsafe fn retain_main_ctx(ptr: *const MainThreadCtx) -> Option<Rc<MainThreadCtx>> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `ptr` owns a live strong count on the main thread.
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }

    // -----------------------------------------------------------------------
    // Tier 1: macOS 14+ CADisplayLink via -[NSView displayLinkWithTarget:selector:]
    // -----------------------------------------------------------------------

    #[cfg(target_os = "macos")]
    mod ca_tier {
        use std::ffi::{CStr, c_void};
        use std::rc::Rc;
        use std::sync::OnceLock;

        use super::{
            MainThreadCtx, NSRunLoopCommonModes, PacerInner, class_addIvar, class_addMethod,
            class_getInstanceVariable, ivar_getOffset, objc_allocateClassPair,
            objc_disposeClassPair, objc_getClass, objc_msgSend, objc_registerClassPair,
            on_main_thread, retain_main_ctx, sel_registerName,
        };

        #[derive(Clone, Copy)]
        struct TargetClass {
            cls: *mut c_void,
            ivar_offset: isize,
        }

        // SAFETY: Objective-C `Class` pointers are immortal process-wide runtime metadata.
        unsafe impl Send for TargetClass {}
        // SAFETY: Objective-C `Class` pointers are immutable after `objc_registerClassPair`.
        unsafe impl Sync for TargetClass {}

        static TARGET_CLASS: OnceLock<Option<TargetClass>> = OnceLock::new();
        const CTX_IVAR_NAME: &CStr = c"_moosePacerCtx";

        unsafe fn msg_send_ptr0(recv: *mut c_void, sel: *mut c_void) -> *mut c_void {
            // SAFETY: `objc_msgSend` is the Objective-C message dispatch entry point;
            // transmuting to a matching 0-arg pointer-returning signature is required on Apple ABIs.
            let send = unsafe {
                std::mem::transmute::<
                    *const (),
                    unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
                >(objc_msgSend as *const ())
            };
            // SAFETY: Caller guarantees `recv` and `sel` match a pointer-returning selector.
            unsafe { send(recv, sel) }
        }

        unsafe fn msg_send_void0(recv: *mut c_void, sel: *mut c_void) {
            // SAFETY: `objc_msgSend` transmuted to matching 0-arg void signature.
            let send = unsafe {
                std::mem::transmute::<*const (), unsafe extern "C" fn(*mut c_void, *mut c_void)>(
                    objc_msgSend as *const (),
                )
            };
            // SAFETY: Caller guarantees `recv` and `sel` match a void-returning selector.
            unsafe { send(recv, sel) }
        }

        unsafe fn msg_send_bool1(recv: *mut c_void, sel: *mut c_void, arg: *mut c_void) -> bool {
            // SAFETY: `objc_msgSend` transmuted to matching 1-arg `BOOL` (`i8`) signature.
            let send = unsafe {
                std::mem::transmute::<
                    *const (),
                    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i8,
                >(objc_msgSend as *const ())
            };
            // SAFETY: Caller guarantees `recv` and `sel` match a `BOOL`-returning 1-arg selector.
            unsafe { send(recv, sel, arg) != 0 }
        }

        unsafe fn msg_send_ptr2(
            recv: *mut c_void,
            sel: *mut c_void,
            first: *mut c_void,
            second: *mut c_void,
        ) -> *mut c_void {
            // SAFETY: `objc_msgSend` transmuted to matching 2-arg pointer-returning signature.
            let send = unsafe {
                std::mem::transmute::<
                    *const (),
                    unsafe extern "C" fn(
                        *mut c_void,
                        *mut c_void,
                        *mut c_void,
                        *mut c_void,
                    ) -> *mut c_void,
                >(objc_msgSend as *const ())
            };
            // SAFETY: Caller guarantees `recv` and `sel` match a 2-arg pointer-returning selector.
            unsafe { send(recv, sel, first, second) }
        }

        unsafe fn msg_send_void2(
            recv: *mut c_void,
            sel: *mut c_void,
            first: *mut c_void,
            second: *const c_void,
        ) {
            // SAFETY: `objc_msgSend` transmuted to matching 2-arg void signature.
            let send = unsafe {
                std::mem::transmute::<
                    *const (),
                    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_void),
                >(objc_msgSend as *const ())
            };
            // SAFETY: Caller guarantees `recv` and `sel` match a 2-arg void-returning selector.
            unsafe { send(recv, sel, first, second) }
        }

        #[allow(
            clippy::cast_ptr_alignment,
            reason = "ivar is registered with pointer alignment via class_addIvar on 16-byte aligned NSObject"
        )]
        unsafe fn ctx_ivar_slot(obj: *mut c_void, ivar_offset: isize) -> *mut *const MainThreadCtx {
            // SAFETY: `ivar_offset` was returned by `ivar_getOffset` for `obj`'s class.
            unsafe {
                obj.cast::<u8>()
                    .offset(ivar_offset)
                    .cast::<*const MainThreadCtx>()
            }
        }

        unsafe extern "C" fn on_display_link(
            this: *mut c_void,
            _cmd: *mut c_void,
            _link: *mut c_void,
        ) {
            let Some(tc) = TARGET_CLASS.get().copied().flatten() else {
                return;
            };
            if this.is_null() {
                return;
            }
            // SAFETY: `CADisplayLink` delivers on the main run loop; `this` is an instance of
            // `TargetClass` whose ivar holds either null or an `Rc::into_raw` pointer.
            let ptr = unsafe { *ctx_ivar_slot(this, tc.ivar_offset) };
            // SAFETY: Called on the main thread while `this` owns a live `Rc` count.
            if let Some(ctx) = unsafe { retain_main_ctx(ptr) }
                && !ctx.signal.is_stopped()
            {
                (ctx.on_tick)();
            }
        }

        fn ensure_target_class() -> Option<TargetClass> {
            *TARGET_CLASS.get_or_init(|| {
                let name = format!(
                    "MooseMacOsPacerTarget_{:x}\0",
                    (on_display_link as *const ()).addr()
                );
                let align_log2 =
                    u8::try_from(std::mem::align_of::<*const c_void>().trailing_zeros())
                        .unwrap_or(3);
                // SAFETY: Registers a unique per-module `NSObject` subclass with one pointer ivar
                // and one `onDisplayLink:` method.
                unsafe {
                    let existing = objc_getClass(name.as_ptr().cast());
                    if !existing.is_null() {
                        let ivar = class_getInstanceVariable(existing, CTX_IVAR_NAME.as_ptr());
                        if ivar.is_null() {
                            return None;
                        }
                        return Some(TargetClass {
                            cls: existing,
                            ivar_offset: ivar_getOffset(ivar),
                        });
                    }
                    let superclass = objc_getClass(c"NSObject".as_ptr());
                    if superclass.is_null() {
                        return None;
                    }
                    let cls = objc_allocateClassPair(superclass, name.as_ptr().cast(), 0);
                    if cls.is_null() {
                        return None;
                    }
                    let ivar_ok = class_addIvar(
                        cls,
                        CTX_IVAR_NAME.as_ptr(),
                        std::mem::size_of::<*const c_void>(),
                        align_log2,
                        c"^v".as_ptr(),
                    ) != 0;
                    let sel = sel_registerName(c"onDisplayLink:".as_ptr());
                    let method_ok = class_addMethod(
                        cls,
                        sel,
                        (on_display_link as *const ()).cast::<c_void>(),
                        c"v@:@".as_ptr(),
                    ) != 0;
                    if !ivar_ok || !method_ok {
                        objc_disposeClassPair(cls);
                        return None;
                    }
                    objc_registerClassPair(cls);
                    let ivar = class_getInstanceVariable(cls, CTX_IVAR_NAME.as_ptr());
                    if ivar.is_null() {
                        return None;
                    }
                    Some(TargetClass {
                        cls,
                        ivar_offset: ivar_getOffset(ivar),
                    })
                }
            })
        }

        pub(super) struct CaTeardown {
            pub(super) display_link: *mut c_void,
            pub(super) target: *mut c_void,
            pub(super) ivar_offset: isize,
        }

        pub(super) unsafe fn teardown_on_main_thread(
            display_link: *mut c_void,
            target: *mut c_void,
            ivar_offset: isize,
        ) {
            // SAFETY: Runs strictly on the main thread; invalidates and releases `display_link`
            // first so `onDisplayLink:` cannot fire again, then drops the main-thread `Rc` and
            // releases `target`.
            unsafe {
                let sel_invalidate = sel_registerName(c"invalidate".as_ptr());
                let sel_release = sel_registerName(c"release".as_ptr());
                if !display_link.is_null() {
                    msg_send_void0(display_link, sel_invalidate);
                    msg_send_void0(display_link, sel_release);
                }
                if !target.is_null() {
                    let slot = ctx_ivar_slot(target, ivar_offset);
                    let ptr = std::ptr::replace(slot, std::ptr::null());
                    if !ptr.is_null() {
                        drop(Rc::from_raw(ptr));
                    }
                    msg_send_void0(target, sel_release);
                }
            }
        }

        pub(super) unsafe extern "C" fn teardown_trampoline(raw: *mut c_void) {
            if raw.is_null() {
                return;
            }
            // SAFETY: `raw` was created with `Box::into_raw` in `MacOsEditorPacer::drop` and
            // dispatched to `_dispatch_main_q`.
            let td = unsafe { Box::from_raw(raw.cast::<CaTeardown>()) };
            // SAFETY: Running on `_dispatch_main_q` (main thread).
            unsafe { teardown_on_main_thread(td.display_link, td.target, td.ivar_offset) };
        }

        /// Attempts to start a macOS 14+ `CADisplayLink` attached to `ns_view`.
        ///
        /// # Safety
        /// Must be called on the main thread with a live non-null `NSView` pointer.
        pub(super) unsafe fn try_start(
            ns_view: *mut c_void,
            ctx: &Rc<MainThreadCtx>,
        ) -> Option<PacerInner> {
            if !on_main_thread() || ns_view.is_null() {
                return None;
            }
            // SAFETY: `ns_view` is a live `NSView` on the main thread per caller contract.
            unsafe {
                let sel_responds = sel_registerName(c"respondsToSelector:".as_ptr());
                let sel_display_link =
                    sel_registerName(c"displayLinkWithTarget:selector:".as_ptr());
                if !msg_send_bool1(ns_view, sel_responds, sel_display_link) {
                    return None;
                }
                let tc = ensure_target_class()?;
                let sel_alloc = sel_registerName(c"alloc".as_ptr());
                let sel_init = sel_registerName(c"init".as_ptr());
                let sel_retain = sel_registerName(c"retain".as_ptr());
                let sel_release = sel_registerName(c"release".as_ptr());
                let sel_tick = sel_registerName(c"onDisplayLink:".as_ptr());
                let sel_main_rl = sel_registerName(c"mainRunLoop".as_ptr());
                let sel_add = sel_registerName(c"addToRunLoop:forMode:".as_ptr());

                let ns_run_loop_cls = objc_getClass(c"NSRunLoop".as_ptr());
                if ns_run_loop_cls.is_null() {
                    return None;
                }
                let main_rl = msg_send_ptr0(ns_run_loop_cls, sel_main_rl);
                if main_rl.is_null() {
                    return None;
                }

                let target_alloc = msg_send_ptr0(tc.cls, sel_alloc);
                let target = if target_alloc.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send_ptr0(target_alloc, sel_init)
                };
                if target.is_null() {
                    return None;
                }

                let ctx_raw = Rc::into_raw(Rc::clone(ctx));
                *ctx_ivar_slot(target, tc.ivar_offset) = ctx_raw;

                let display_link = msg_send_ptr2(ns_view, sel_display_link, target, sel_tick);
                if display_link.is_null() {
                    let ptr =
                        std::ptr::replace(ctx_ivar_slot(target, tc.ivar_offset), std::ptr::null());
                    if !ptr.is_null() {
                        drop(Rc::from_raw(ptr));
                    }
                    msg_send_void0(target, sel_release);
                    return None;
                }

                // `displayLinkWithTarget:selector:` returns an autoreleased object; retain it
                // so `MacOsEditorPacer` owns a balanced reference until `Drop`.
                let retained_link = msg_send_ptr0(display_link, sel_retain);
                msg_send_void2(retained_link, sel_add, main_rl, NSRunLoopCommonModes);

                Some(PacerInner::CaDisplayLink {
                    display_link: retained_link,
                    target,
                    ivar_offset: tc.ivar_offset,
                })
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tier 2: macOS 12–13 CVDisplayLink -> main-queue GCD DATA_OR source
    // -----------------------------------------------------------------------

    #[cfg(target_os = "macos")]
    struct CvCallbackCtx {
        signal: Arc<PacerSignal>,
        source: *mut c_void,
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" fn cv_display_link_callback(
        _display_link: *mut c_void,
        _in_now: *const c_void,
        _in_output_time: *const c_void,
        _flags_in: u64,
        _flags_out: *mut u64,
        display_link_context: *mut c_void,
    ) -> CvReturn {
        if display_link_context.is_null() {
            return K_CV_RETURN_SUCCESS;
        }
        // SAFETY: `display_link_context` is the `Box<CvCallbackCtx>` kept alive until
        // `CVDisplayLinkStop` returns in `MacOsEditorPacer::drop`.
        let ctx = unsafe { &*display_link_context.cast::<CvCallbackCtx>() };
        if ctx.signal.try_arm_vblank() {
            // SAFETY: `ctx.source` holds its own `dispatch_retain` owned by `CvCallbackCtx`;
            // `dispatch_source_merge_data` is thread-safe, lock-free, and allocation-free.
            unsafe { dispatch_source_merge_data(ctx.source, 1) };
        }
        K_CV_RETURN_SUCCESS
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" fn gcd_tick_handler(ctx_ptr: *mut c_void) {
        // SAFETY: Dispatched strictly on `_dispatch_main_q` (main thread) while the source
        // holds a strong `Rc<MainThreadCtx>` count (released only in `gcd_cancel_handler`).
        if let Some(ctx) = unsafe { retain_main_ctx(ctx_ptr.cast::<MainThreadCtx>()) } {
            ctx.signal.run_main_tick(|| (ctx.on_tick)());
        }
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" fn gcd_cancel_handler(ctx_ptr: *mut c_void) {
        if ctx_ptr.is_null() {
            return;
        }
        // SAFETY: libdispatch invokes the cancel handler once on `_dispatch_main_q` after
        // `dispatch_source_cancel` and after all in-flight event handlers have returned.
        drop(unsafe { Rc::from_raw(ctx_ptr.cast::<MainThreadCtx>()) });
    }

    #[cfg(target_os = "macos")]
    fn try_start_cv_display_link(
        signal: &Arc<PacerSignal>,
        ctx: &Rc<MainThreadCtx>,
    ) -> Option<PacerInner> {
        let mut link = std::ptr::null_mut();
        // SAFETY: Out-pointer `link` is a valid writable local.
        if unsafe { CVDisplayLinkCreateWithActiveCGDisplays(&raw mut link) } != K_CV_RETURN_SUCCESS
            || link.is_null()
        {
            return None;
        }
        // SAFETY: Creates a coalescing `DATA_OR` source bound to `_dispatch_main_q`.
        let source = unsafe {
            dispatch_source_create(
                &raw const _dispatch_source_type_data_or,
                0,
                0,
                &raw const _dispatch_main_q,
            )
        };
        if source.is_null() {
            // SAFETY: Releases the display link created above on failure.
            unsafe { CVDisplayLinkRelease(link) };
            return None;
        }

        let main_ctx_raw = Rc::into_raw(Rc::clone(ctx)).cast_mut().cast::<c_void>();
        // SAFETY: `source` is valid and newly created; configuring handlers + resuming before
        // publishing `source` ensures `dispatch_release` is always valid.
        unsafe {
            dispatch_set_context(source, main_ctx_raw);
            dispatch_source_set_event_handler_f(source, gcd_tick_handler);
            dispatch_source_set_cancel_handler_f(source, gcd_cancel_handler);
            dispatch_resume(source);
            dispatch_retain(source);
        }

        let cb_ctx = Box::into_raw(Box::new(CvCallbackCtx {
            signal: Arc::clone(signal),
            source,
        }));

        // SAFETY: `link` is live and `cb_ctx` stays valid until `CVDisplayLinkStop` returns.
        let started = unsafe {
            CVDisplayLinkSetOutputCallback(link, cv_display_link_callback, cb_ctx.cast())
                == K_CV_RETURN_SUCCESS
                && CVDisplayLinkStart(link) == K_CV_RETURN_SUCCESS
        };

        if !started {
            // SAFETY: `CVDisplayLinkStart` failed (callback never started), so releasing `link`,
            // reclaiming `cb_ctx`, and cancelling `source` cleans up every resource cleanly.
            unsafe {
                CVDisplayLinkRelease(link);
                let cb = Box::from_raw(cb_ctx);
                dispatch_release(cb.source);
                dispatch_source_cancel(source);
                dispatch_release(source);
            }
            return None;
        }

        Some(PacerInner::CvDisplayLink {
            display_link: link,
            source,
            cb_ctx,
        })
    }

    // -----------------------------------------------------------------------
    // Tier 3: Headless / CI / iOS fallback CFRunLoopTimer (10 ms)
    // -----------------------------------------------------------------------

    unsafe extern "C" fn cf_timer_callout(_timer: *mut c_void, info: *mut c_void) {
        // SAFETY: Runs on `CFRunLoopGetMain()` (main thread); `info` is the `Rc::into_raw`
        // owned by the timer until `cf_timer_release`.
        if let Some(ctx) = unsafe { retain_main_ctx(info.cast::<MainThreadCtx>()) }
            && !ctx.signal.is_stopped()
        {
            (ctx.on_tick)();
        }
    }

    unsafe extern "C" fn cf_timer_release(info: *const c_void) {
        if info.is_null() {
            return;
        }
        // SAFETY: CoreFoundation invokes `release` once when finalizing the timer; `Drop`
        // ensures the final `CFRelease` runs on the main thread.
        drop(unsafe { Rc::from_raw(info.cast::<MainThreadCtx>()) });
    }

    unsafe extern "C" fn cf_release_on_main(timer: *mut c_void) {
        if timer.is_null() {
            return;
        }
        // SAFETY: Runs on `_dispatch_main_q` via off-thread `Drop`; `CFRunLoopTimerInvalidate`
        // synchronously invokes `cf_timer_release` (dropping `!Send` `Rc<MainThreadCtx>`), so both
        // invalidation and the balancing `CFRelease` must execute on the main thread.
        unsafe {
            CFRunLoopTimerInvalidate(timer);
            CFRelease(timer);
        }
    }

    fn try_start_cf_timer(ctx: &Rc<MainThreadCtx>) -> Option<PacerInner> {
        let info = Rc::into_raw(Rc::clone(ctx)).cast_mut().cast::<c_void>();
        let mut timer_ctx = CfRunLoopTimerContext {
            version: 0,
            info,
            retain: None,
            release: Some(cf_timer_release),
            copy_description: None,
        };
        let interval = f64::from(FALLBACK_TIMER_MS) / 1000.0;
        // SAFETY: `timer_ctx` is initialized for this call; on failure `info` is reclaimed
        // immediately before returning `None`.
        unsafe {
            let fire_date = CFAbsoluteTimeGetCurrent() + interval;
            let timer = CFRunLoopTimerCreate(
                std::ptr::null(),
                fire_date,
                interval,
                0,
                0,
                cf_timer_callout,
                &raw mut timer_ctx,
            );
            if timer.is_null() {
                drop(Rc::from_raw(info.cast::<MainThreadCtx>()));
                return None;
            }
            let main_rl = CFRunLoopGetMain();
            if main_rl.is_null() {
                CFRunLoopTimerInvalidate(timer);
                CFRelease(timer);
                return None;
            }
            CFRunLoopAddTimer(main_rl, timer, kCFRunLoopCommonModes);
            Some(PacerInner::CfRunLoopTimer { timer })
        }
    }

    enum PacerInner {
        #[cfg(target_os = "macos")]
        CaDisplayLink {
            display_link: *mut c_void,
            target: *mut c_void,
            ivar_offset: isize,
        },
        #[cfg(target_os = "macos")]
        CvDisplayLink {
            display_link: *mut c_void,
            source: *mut c_void,
            cb_ctx: *mut CvCallbackCtx,
        },
        CfRunLoopTimer {
            timer: *mut c_void,
        },
    }

    /// 3-tier macOS/Apple embedded-editor `VSync` pacer delivering ticks on the
    /// host main thread.
    pub struct MacOsEditorPacer {
        inner: PacerInner,
        tier: PacerTier,
        signal: Arc<PacerSignal>,
    }

    // SAFETY: `signal` is atomic, and `Drop` handles off-thread teardown safely by stopping
    // immediately and bouncing main-thread ObjC / `Rc<MainThreadCtx>` release to `_dispatch_main_q`.
    unsafe impl Send for MacOsEditorPacer {}
    // SAFETY: No `&self` method mutates underlying OS handles.
    unsafe impl Sync for MacOsEditorPacer {}

    impl MacOsEditorPacer {
        /// Starts pacing `on_tick` on the host main thread using the best
        /// available Apple `VSync` tier (`CADisplayLink` -> `CVDisplayLink` ->
        /// `10 ms` `CFRunLoopTimer`).
        ///
        /// # Safety
        /// Must be called on the host main thread. When `ns_view` is
        /// `Some(ptr)` and non-null, `ptr` must point to a live Objective-C
        /// `NSView` for the duration of this call.
        #[must_use]
        pub unsafe fn start<F>(ns_view: Option<*mut c_void>, on_tick: F) -> Option<Self>
        where
            F: Fn() + 'static,
        {
            let view = ns_view.filter(|p| !p.is_null());
            let signal = Arc::new(PacerSignal::new());
            let ctx = Rc::new(MainThreadCtx {
                on_tick: Box::new(on_tick),
                signal: Arc::clone(&signal),
            });

            let (tier, inner) = select_tier(
                view.is_some(),
                || {
                    #[cfg(target_os = "macos")]
                    {
                        // SAFETY: Caller guarantees `view` is a live `NSView` on the main thread.
                        view.and_then(|v| unsafe { ca_tier::try_start(v, &ctx) })
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        None
                    }
                },
                || {
                    #[cfg(target_os = "macos")]
                    {
                        try_start_cv_display_link(&signal, &ctx)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        None
                    }
                },
                || try_start_cf_timer(&ctx),
            )?;

            crate::diagnostics::record_pacer_mode(tier.diagnostics_label());
            Some(Self {
                inner,
                tier,
                signal,
            })
        }

        /// Returns the active [`PacerTier`] selected at startup.
        #[must_use]
        pub const fn tier(&self) -> PacerTier {
            self.tier
        }
    }

    impl Drop for MacOsEditorPacer {
        fn drop(&mut self) {
            self.signal.request_stop();
            match self.inner {
                #[cfg(target_os = "macos")]
                PacerInner::CaDisplayLink {
                    display_link,
                    target,
                    ivar_offset,
                } => {
                    if on_main_thread() {
                        // SAFETY: On the main thread; invalidates & releases `CADisplayLink` and
                        // frees the main-thread `Rc<MainThreadCtx>`.
                        unsafe {
                            ca_tier::teardown_on_main_thread(display_link, target, ivar_offset);
                        }
                    } else {
                        let td = Box::into_raw(Box::new(ca_tier::CaTeardown {
                            display_link,
                            target,
                            ivar_offset,
                        }));
                        // SAFETY: Dispatches `teardown_trampoline` to `_dispatch_main_q` so ObjC
                        // invalidation and `!Send` closure drop run strictly on the main thread.
                        unsafe {
                            dispatch_async_f(
                                &raw const _dispatch_main_q,
                                td.cast(),
                                ca_tier::teardown_trampoline,
                            );
                        }
                    }
                }
                #[cfg(target_os = "macos")]
                PacerInner::CvDisplayLink {
                    display_link,
                    source,
                    cb_ctx,
                } => {
                    // SAFETY: `CVDisplayLinkStop` synchronizes with the CoreVideo callback thread
                    // (which only does lock-free atomic CAS + `dispatch_source_merge_data`), so
                    // after it returns `cb_ctx` cannot be accessed again. Cancelling `source` runs
                    // `gcd_cancel_handler` on `_dispatch_main_q` to drop `Rc<MainThreadCtx>`.
                    unsafe {
                        CVDisplayLinkStop(display_link);
                        CVDisplayLinkRelease(display_link);
                        let cb = Box::from_raw(cb_ctx);
                        dispatch_release(cb.source);
                        dispatch_source_cancel(source);
                        dispatch_release(source);
                    }
                }
                PacerInner::CfRunLoopTimer { timer } => {
                    if on_main_thread() {
                        // SAFETY: Main thread; `CFRunLoopTimerInvalidate` synchronously triggers
                        // `cf_timer_release` (dropping `Rc<MainThreadCtx>`), and `CFRelease`
                        // balances `CFRunLoopTimerCreate`.
                        unsafe {
                            CFRunLoopTimerInvalidate(timer);
                            CFRelease(timer);
                        }
                    } else {
                        // SAFETY: `self.signal.request_stop()` above ensures any queued callout
                        // exits without invoking `on_tick`. Handing `timer` to `_dispatch_main_q`
                        // guarantees `CFRunLoopTimerInvalidate` (which synchronously runs
                        // `cf_timer_release`) and `CFRelease` execute strictly on the main thread.
                        unsafe {
                            dispatch_async_f(
                                &raw const _dispatch_main_q,
                                timer,
                                cf_release_on_main,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_vendor = "apple")]
pub use imp::MacOsEditorPacer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_timer_interval_is_10ms() {
        const { assert!(FALLBACK_TIMER_MS == 10) };
    }

    #[test]
    fn tier_diagnostics_labels_match_contract() {
        assert_eq!(
            PacerTier::CaDisplayLink.diagnostics_label(),
            "CADisplayLink"
        );
        assert_eq!(
            PacerTier::CvDisplayLink.diagnostics_label(),
            "CVDisplayLink"
        );
        assert_eq!(
            PacerTier::CfRunLoopTimer.diagnostics_label(),
            "CFRunLoopTimer10ms"
        );
    }

    #[test]
    fn pacer_signal_coalesces_vblanks_and_honors_stop() {
        let signal = PacerSignal::new();

        // First VBlank arms; consecutive VBlanks while main thread is busy coalesce.
        assert!(signal.try_arm_vblank());
        assert!(!signal.try_arm_vblank(), "busy main thread must coalesce");
        assert!(!signal.try_arm_vblank(), "repeated VBlanks stay coalesced");

        // While the main tick guard is live, `vblank_pending` stays `true` so
        // concurrent CoreVideo callbacks cannot arm a back-to-back tick.
        let guard = signal
            .begin_main_tick()
            .expect("active pacer must acquire main tick guard");
        assert!(
            signal.vblank_pending.load(Ordering::Acquire),
            "vblank_pending must stay true while on_tick is running"
        );
        assert!(
            !signal.try_arm_vblank(),
            "background VSync must coalesce while main tick is in flight"
        );
        drop(guard);
        assert!(
            !signal.vblank_pending.load(Ordering::Acquire),
            "vblank_pending must clear after MainTickGuard drops"
        );

        // Subsequent VBlank arms again once the guard has dropped.
        assert!(signal.try_arm_vblank());

        // Once stop is requested, pending tick is suppressed, pending flag clears,
        // and new VBlanks never arm.
        signal.request_stop();
        assert!(signal.is_stopped());
        assert!(
            signal.begin_main_tick().is_none(),
            "stopped pacer must not run tick"
        );
        assert!(
            !signal.vblank_pending.load(Ordering::Acquire),
            "stopped begin_main_tick must clear stale vblank_pending"
        );
        assert!(
            !signal.try_arm_vblank(),
            "stopped pacer must not arm VBlank"
        );
    }

    #[test]
    fn run_main_tick_holds_vblank_pending_and_clears_even_on_panic() {
        let signal = PacerSignal::new();

        // Normal execution: `vblank_pending` stays true inside `on_tick` and clears after.
        assert!(signal.try_arm_vblank());
        let mut ran = false;
        assert!(signal.run_main_tick(|| {
            ran = true;
            assert!(
                signal.vblank_pending.load(Ordering::Acquire),
                "vblank_pending must remain true during on_tick"
            );
            assert!(
                !signal.try_arm_vblank(),
                "VSync arriving mid-tick must not arm a duplicate tick"
            );
        }));
        assert!(ran);
        assert!(!signal.vblank_pending.load(Ordering::Acquire));

        // Panic unwind: RAII guard must still clear `vblank_pending`.
        assert!(signal.try_arm_vblank());
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = signal.run_main_tick(|| {
                assert!(signal.vblank_pending.load(Ordering::Acquire));
                assert!(!signal.try_arm_vblank());
                panic!("simulated macOS tick panic");
            });
        }));
        assert!(res.is_err(), "panic must propagate to catch_unwind");
        assert!(
            !signal.vblank_pending.load(Ordering::Acquire),
            "vblank_pending must clear even when on_tick panics"
        );
        assert!(
            signal.try_arm_vblank(),
            "subsequent VSync must arm cleanly after panic cleanup"
        );
    }

    #[test]
    fn select_tier_prefers_ca_display_link_when_view_available() {
        let mut core_video_ran = false;
        let mut run_loop_ran = false;
        let res = select_tier(
            true,
            || Some("ca"),
            || {
                core_video_ran = true;
                Some("cv")
            },
            || {
                run_loop_ran = true;
                Some("cf")
            },
        );
        assert_eq!(res, Some((PacerTier::CaDisplayLink, "ca")));
        assert!(!core_video_ran);
        assert!(!run_loop_ran);
    }

    #[test]
    fn select_tier_skips_ca_without_view_and_uses_cv_display_link() {
        let mut ca_link_ran = false;
        let mut run_loop_ran = false;
        let res = select_tier(
            false,
            || {
                ca_link_ran = true;
                Some("ca")
            },
            || Some("cv"),
            || {
                run_loop_ran = true;
                Some("cf")
            },
        );
        assert_eq!(res, Some((PacerTier::CvDisplayLink, "cv")));
        assert!(!ca_link_ran, "CADisplayLink must be skipped without NSView");
        assert!(!run_loop_ran);
    }

    #[test]
    fn select_tier_falls_back_from_ca_to_cv_to_cf_timer() {
        // CA unavailable (macOS 12–13) -> CV succeeds.
        let res = select_tier(true, || None::<&str>, || Some("cv"), || Some("cf"));
        assert_eq!(res, Some((PacerTier::CvDisplayLink, "cv")));

        // CA and CV unavailable (headless CI / virtual display) -> CF fallback.
        let res = select_tier(true, || None::<&str>, || None::<&str>, || Some("cf"));
        assert_eq!(res, Some((PacerTier::CfRunLoopTimer, "cf")));

        // All tiers fail -> None.
        let res = select_tier(true, || None::<&str>, || None::<&str>, || None::<&str>);
        assert_eq!(res, None);
    }
}
