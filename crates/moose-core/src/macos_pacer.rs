//! macOS / Apple embedded-editor frame pacer: 3-tier native `VSync` pacing.
//!
//! Drives embedded editors on the host main thread at native display refresh
//! rates (60 / 120 Hz `ProMotion`) without fixed-interval host timer drift:
//!
//! 1. **Tier 1 (macOS 14+ Sonoma — native 60/120 Hz `ProMotion`):** When a live
//!    `NSView` is attached to both a hosting `NSWindow` and `NSScreen` and
//!    responds to `displayLinkWithTarget:selector:`, creates a `CADisplayLink`
//!    added to `NSRunLoopCommonModes` targeting a lightweight per-module
//!    Objective-C trampoline (never retaining the `NSView`). Detached views
//!    (`window == nil` or `window.screen == nil`) skip Tier 1 immediately, and
//!    a one-shot [`CA_LIVENESS_TIMEOUT_MS`] watchdog falls back seamlessly to
//!    Tier 2 / Tier 3 if a host window (e.g. `AUHostingServiceXPC` `ViewBridge`)
//!    delivers zero ticks. Records `CADisplayLink` via
//!    [`crate::diagnostics::record_pacer_mode`].
//! 2. **Tier 2 (macOS 12–13 or viewless callers):** Creates a `CVDisplayLink`
//!    (`CVDisplayLinkCreateWithActiveCGDisplays`), binds it to the hosting
//!    `NSView`'s display via `CVDisplayLinkSetCurrentCGDisplay` (updating as
//!    the window enters a window or moves across displays), and coalesces its
//!    `CoreVideo` callback via an atomic flag into a main-queue `libdispatch`
//!    `DISPATCH_SOURCE_TYPE_DATA_OR` source. A one-shot
//!    [`CA_LIVENESS_TIMEOUT_MS`] watchdog falls back seamlessly to Tier 3 if
//!    zero main-thread ticks arrive (including after a Tier 1 -> Tier 2
//!    fallback). Records `CVDisplayLink`.
//! 3. **Tier 3 (headless / CI / virtual display / iOS fallback):** Installs a
//!    `10 ms` `CFRunLoopTimer` on `CFRunLoopGetMain()` in
//!    `kCFRunLoopCommonModes`. Records `CFRunLoopTimer10ms`.
//!
//! Dropping `MacOsEditorPacer` from any thread immediately sets the atomic
//! stop flag and tears down the active backend while ensuring the `!Send`
//! `on_tick` closure is always dropped strictly on the main thread.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(any(target_os = "macos", test))]
use std::sync::{Mutex, PoisonError};

/// Fallback `CFRunLoopTimer` interval (`10 ms`) used when neither
/// `CADisplayLink` nor `CVDisplayLink` is available (e.g., headless CI or
/// virtual displays).
pub const FALLBACK_TIMER_MS: u32 = 10;

/// One-shot liveness deadline (`250 ms`) after starting Tier 1
/// (`CADisplayLink`) or Tier 2 (`CVDisplayLink`), including after a
/// Tier 1 -> Tier 2 fallback.
///
/// On macOS 14/15 `AUHostingServiceXPC` `ViewBridge` `NSServiceWindow` hosts,
/// either `-[NSView displayLinkWithTarget:selector:]` or `CVDisplayLinkStart`
/// can succeed yet never deliver a tick. If zero main-thread ticks arrive
/// before this deadline while the pacer is still active, the watchdog tears
/// down the stalled display link and falls back to the next lower tier.
pub const CA_LIVENESS_TIMEOUT_MS: u32 = 250;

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

    #[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
    #[must_use]
    const fn to_u8(self) -> u8 {
        match self {
            Self::CaDisplayLink => 0,
            Self::CvDisplayLink => 1,
            Self::CfRunLoopTimer => 2,
        }
    }

    #[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
    #[must_use]
    const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::CaDisplayLink,
            1 => Self::CvDisplayLink,
            _ => Self::CfRunLoopTimer,
        }
    }
}

/// Window/screen attachment snapshot for an `NSView` evaluated before selecting
/// Tier 1 (`CADisplayLink`).
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewDisplayAttachment {
    has_window: bool,
    has_screen: bool,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
impl ViewDisplayAttachment {
    /// Returns `true` only when the view is attached to both an `NSWindow` and
    /// an `NSScreen`. Detached views (such as `AUv2` `uiViewForAudioUnit:` or
    /// off-screen VST3/CLAP host attach) must skip Tier 1 `CADisplayLink` and
    /// fall through to Tier 2 (`CVDisplayLink`) / Tier 3 (`CFRunLoopTimer`).
    #[must_use]
    const fn allows_ca_display_link(self) -> bool {
        self.has_window && self.has_screen
    }
}

/// Outcome of the display-link (`CADisplayLink` / `CVDisplayLink`) liveness
/// watchdog check.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkLiveness {
    /// The pacer was stopped before the watchdog fired — take no action.
    Stopped,
    /// The active display link delivered at least one main-thread tick — keep it.
    KeepLink,
    /// Zero main-thread ticks arrived by the deadline — tear down the active
    /// display link and fall back to the next lower tier.
    FallbackToLowerTier,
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

/// Shared stop + `VSync` coalescing + display-link liveness state between
/// background display-link callbacks (`CVDisplayLink`) and main-thread tick
/// delivery.
#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
struct PacerSignal {
    stop: AtomicBool,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    vblank_pending: AtomicBool,
    #[cfg(any(target_os = "macos", test))]
    tick_seen: AtomicBool,
    active_tier: AtomicU8,
}

#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
impl PacerSignal {
    #[must_use]
    const fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            vblank_pending: AtomicBool::new(false),
            #[cfg(any(target_os = "macos", test))]
            tick_seen: AtomicBool::new(false),
            active_tier: AtomicU8::new(PacerTier::CfRunLoopTimer.to_u8()),
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    #[must_use]
    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn set_active_tier(&self, tier: PacerTier) {
        self.active_tier.store(tier.to_u8(), Ordering::Release);
    }

    #[must_use]
    fn active_tier(&self) -> PacerTier {
        PacerTier::from_u8(self.active_tier.load(Ordering::Acquire))
    }

    /// Marks that at least one main-thread display-link tick has been delivered
    /// since startup, using a read-only fast path to avoid per-frame RMW.
    #[cfg(any(target_os = "macos", test))]
    fn record_display_tick(&self) {
        if !self.tick_seen.load(Ordering::Relaxed) {
            self.tick_seen.store(true, Ordering::Release);
        }
    }

    /// Evaluates whether the active display link proved live by the watchdog
    /// deadline or must fall back to a lower tier.
    #[cfg(any(target_os = "macos", test))]
    #[must_use]
    fn link_liveness(&self) -> LinkLiveness {
        if self.is_stopped() {
            LinkLiveness::Stopped
        } else if self.tick_seen.load(Ordering::Acquire) {
            LinkLiveness::KeepLink
        } else {
            LinkLiveness::FallbackToLowerTier
        }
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

/// Interval (in `CVDisplayLink` main-thread ticks) between periodic display-ID
/// re-checks for a macOS 12–13 `NSView` that is already bound to a display.
#[cfg(target_os = "macos")]
const CV_DISPLAY_RECHECK_TICKS: u32 = 30;

/// Synchronizes the `CGDirectDisplayID` bound to a macOS 12–13 `CVDisplayLink`
/// (`0` = `kCGNullDirectDisplay` / unbound).
///
/// Serializes `CVDisplayLinkSetCurrentCGDisplay` against teardown (`detach`)
/// and deduplicates redundant display switches. Factored over `H` so all state
/// transitions are deterministically unit-tested on every OS.
#[cfg(any(target_os = "macos", test))]
struct CvDisplayTarget<H> {
    state: Mutex<CvDisplayTargetState<H>>,
}

#[cfg(any(target_os = "macos", test))]
struct CvDisplayTargetState<H> {
    handle: Option<H>,
    current_display_id: u32,
}

#[cfg(any(target_os = "macos", test))]
impl<H> CvDisplayTarget<H> {
    const fn new(handle: H) -> Self {
        Self {
            state: Mutex::new(CvDisplayTargetState {
                handle: Some(handle),
                current_display_id: 0,
            }),
        }
    }

    fn current_display_id(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .current_display_id
    }

    /// Binds `display_id` via `bind_fn` iff the handle is live, `display_id`
    /// is non-zero, and it differs from the currently bound display. Commits
    /// `display_id` only when `bind_fn` succeeds.
    fn sync_display<F>(&self, display_id: u32, bind_fn: F) -> bool
    where
        F: FnOnce(&H, u32) -> bool,
    {
        if display_id == 0 {
            return false;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref handle) = state.handle else {
            return false;
        };
        if state.current_display_id == display_id {
            return false;
        }
        if bind_fn(handle, display_id) {
            state.current_display_id = display_id;
            true
        } else {
            false
        }
    }

    /// Detaches the underlying handle before `CVDisplayLinkStop` /
    /// `CVDisplayLinkRelease` so neither the main-queue tick nor any concurrent
    /// caller can touch the link after teardown begins.
    fn detach(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handle = None;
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

/// Tear down a display link that delivered no ticks. Try Core Video
/// after a stalled `AppKit` link, then the run-loop timer. A stalled
/// Core Video link skips directly to the timer.
#[cfg(any(target_os = "macos", test))]
fn resolve_link_liveness<T, FTearDown, F2, F3>(
    signal: &PacerSignal,
    teardown_link: FTearDown,
    start_core_video: F2,
    start_run_loop: F3,
) -> Option<(PacerTier, T)>
where
    FTearDown: FnOnce(),
    F2: FnOnce() -> Option<T>,
    F3: FnOnce() -> Option<T>,
{
    match signal.link_liveness() {
        LinkLiveness::Stopped | LinkLiveness::KeepLink => None,
        LinkLiveness::FallbackToLowerTier => {
            teardown_link();
            if signal.is_stopped() {
                return None;
            }
            let replacement = select_tier(
                false,
                || None,
                || match signal.active_tier() {
                    PacerTier::CaDisplayLink => start_core_video(),
                    _ => None,
                },
                start_run_loop,
            );
            if let Some((new_tier, _)) = &replacement {
                signal.set_active_tier(*new_tier);
            }
            replacement
        }
    }
}

/// Diagnostics session captured when a pacer starts so asynchronous main-thread
/// ticks and display-link fallback switches attribute to the originating
/// plugin instance instead of falling back to `PROCESS_ACTIVE_SESSION`.
#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
#[derive(Clone, Default)]
struct BoundPacerSession {
    session: Option<crate::diagnostics::SessionHandle>,
}

#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
impl BoundPacerSession {
    fn new(session: Option<crate::diagnostics::SessionHandle>) -> Self {
        Self { session }
    }

    fn record_tier(&self, tier: PacerTier) {
        let label = tier.diagnostics_label();
        if let Some(session) = &self.session {
            session.record_pacer_mode(label);
        } else {
            crate::diagnostics::record_pacer_mode(label);
        }
    }

    fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        if let Some(session) = &self.session {
            crate::diagnostics::with_active_session(session, f)
        } else {
            f()
        }
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    #[cfg(target_os = "macos")]
    use std::cell::Cell;
    use std::cell::RefCell;
    #[cfg(target_os = "macos")]
    use std::ffi::c_char;
    use std::ffi::{c_int, c_void};
    use std::rc::Rc;
    use std::sync::Arc;
    #[cfg(target_os = "macos")]
    use std::sync::OnceLock;

    use super::{BoundPacerSession, FALLBACK_TIMER_MS, PacerSignal, PacerTier, select_tier};
    #[cfg(target_os = "macos")]
    use super::{
        CA_LIVENESS_TIMEOUT_MS, CV_DISPLAY_RECHECK_TICKS, CvDisplayTarget, Ordering,
        ViewDisplayAttachment, resolve_link_liveness,
    };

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
        fn objc_initWeak(location: *mut *mut c_void, val: *mut c_void) -> *mut c_void;
        fn objc_loadWeakRetained(location: *mut *mut c_void) -> *mut c_void;
        fn objc_destroyWeak(location: *mut *mut c_void);
        fn objc_release(obj: *mut c_void);
    }

    #[cfg(target_os = "macos")]
    type CvReturn = i32;
    #[cfg(target_os = "macos")]
    type CgDirectDisplayId = u32;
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
        fn CVDisplayLinkSetCurrentCGDisplay(
            display_link: *mut c_void,
            display_id: CgDirectDisplayId,
        ) -> CvReturn;
        fn CVDisplayLinkSetOutputCallback(
            display_link: *mut c_void,
            callback: CvDisplayLinkOutputCallback,
            user_info: *mut c_void,
        ) -> CvReturn;
        fn CVDisplayLinkStart(display_link: *mut c_void) -> CvReturn;
        fn CVDisplayLinkStop(display_link: *mut c_void) -> CvReturn;
        fn CVDisplayLinkRelease(display_link: *mut c_void);
    }

    #[cfg(target_os = "macos")]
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

    #[cfg(target_os = "macos")]
    unsafe fn msg_send_ptr1(
        recv: *mut c_void,
        sel: *mut c_void,
        arg: *const c_void,
    ) -> *mut c_void {
        // SAFETY: `objc_msgSend` transmuted to matching 1-arg pointer-returning signature.
        let send = unsafe {
            std::mem::transmute::<
                *const (),
                unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> *mut c_void,
            >(objc_msgSend as *const ())
        };
        // SAFETY: Caller guarantees `recv` and `sel` match a 1-arg pointer-returning selector.
        unsafe { send(recv, sel, arg) }
    }

    #[cfg(target_os = "macos")]
    unsafe fn msg_send_u32_0(recv: *mut c_void, sel: *mut c_void) -> u32 {
        // SAFETY: `objc_msgSend` transmuted to matching 0-arg `unsigned int` signature.
        let send = unsafe {
            std::mem::transmute::<*const (), unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32>(
                objc_msgSend as *const (),
            )
        };
        // SAFETY: Caller guarantees `recv` and `sel` match an `unsigned int`-returning selector.
        unsafe { send(recv, sel) }
    }

    #[cfg(target_os = "macos")]
    struct RawCvDisplayLink(*mut c_void);

    // SAFETY: `CVDisplayLinkRef` is a thread-safe CoreVideo handle synchronized by
    // `CvDisplayTarget`'s mutex and detached before `CVDisplayLinkRelease`.
    #[cfg(target_os = "macos")]
    unsafe impl Send for RawCvDisplayLink {}

    #[cfg(target_os = "macos")]
    fn bind_cv_display_link(link: &RawCvDisplayLink, display_id: CgDirectDisplayId) -> bool {
        // SAFETY: `CvDisplayTarget::sync_display` holds its mutex and verifies the handle
        // has not been detached before `CVDisplayLinkRelease`.
        unsafe { CVDisplayLinkSetCurrentCGDisplay(link.0, display_id) == K_CV_RETURN_SUCCESS }
    }

    /// Zeroing weak Objective-C reference to a hosting `NSView`, avoiding any
    /// retain cycle while guaranteeing `load_retained` never dereferences a
    /// deallocated view.
    #[cfg(target_os = "macos")]
    struct WeakObjcRef {
        slot: *mut *mut c_void,
    }

    #[cfg(target_os = "macos")]
    struct RetainedObjcRef(*mut c_void);

    #[cfg(target_os = "macos")]
    impl RetainedObjcRef {
        fn as_ptr(&self) -> *mut c_void {
            self.0
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for RetainedObjcRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` holds a `+1` reference from `objc_loadWeakRetained`.
                unsafe { objc_release(self.0) };
            }
        }
    }

    #[cfg(target_os = "macos")]
    impl WeakObjcRef {
        /// # Safety
        /// `obj` must be a live Objective-C object pointer on the current thread.
        unsafe fn new(obj: *mut c_void) -> Self {
            let slot = Box::into_raw(Box::new(std::ptr::null_mut()));
            // SAFETY: `slot` is a pinned heap word never moved until `Drop`; `obj` is live.
            unsafe {
                let _ = objc_initWeak(slot, obj);
            }
            Self { slot }
        }

        fn load_retained(&self) -> Option<RetainedObjcRef> {
            // SAFETY: `self.slot` was registered with `objc_initWeak` and stays valid until `Drop`.
            let ptr = unsafe { objc_loadWeakRetained(self.slot) };
            (!ptr.is_null()).then_some(RetainedObjcRef(ptr))
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for WeakObjcRef {
        fn drop(&mut self) {
            // SAFETY: `self.slot` was allocated via `Box::into_raw` and registered with `objc_initWeak`.
            unsafe {
                objc_destroyWeak(self.slot);
                drop(Box::from_raw(self.slot));
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn ns_screen_number_key() -> *mut c_void {
        static KEY: OnceLock<usize> = OnceLock::new();
        *KEY.get_or_init(|| {
            // SAFETY: Allocates an immortal `+1` `NSString` for `"NSScreenNumber"` without
            // relying on an autorelease pool.
            unsafe {
                let cls = objc_getClass(c"NSString".as_ptr());
                if cls.is_null() {
                    return 0;
                }
                let alloc = msg_send_ptr0(cls, sel_registerName(c"alloc".as_ptr()));
                if alloc.is_null() {
                    return 0;
                }
                let key = msg_send_ptr1(
                    alloc,
                    sel_registerName(c"initWithUTF8String:".as_ptr()),
                    c"NSScreenNumber".as_ptr().cast(),
                );
                key as usize
            }
        }) as *mut c_void
    }

    /// Probes whether `ns_view` is currently attached to a hosting `NSWindow`
    /// and `NSScreen` on the main thread.
    ///
    /// # Safety
    /// When non-null, `ns_view` must point to a live Objective-C `NSView`.
    #[cfg(target_os = "macos")]
    unsafe fn view_display_attachment(ns_view: *mut c_void) -> ViewDisplayAttachment {
        if !on_main_thread() || ns_view.is_null() {
            return ViewDisplayAttachment {
                has_window: false,
                has_screen: false,
            };
        }
        // SAFETY: Called on the main thread with a live `NSView`; each selector returns `nil` or a live ObjC pointer.
        unsafe {
            let window = msg_send_ptr0(ns_view, sel_registerName(c"window".as_ptr()));
            if window.is_null() {
                return ViewDisplayAttachment {
                    has_window: false,
                    has_screen: false,
                };
            }
            let screen = msg_send_ptr0(window, sel_registerName(c"screen".as_ptr()));
            ViewDisplayAttachment {
                has_window: true,
                has_screen: !screen.is_null(),
            }
        }
    }

    /// Queries the `CGDirectDisplayID` of the screen currently hosting `ns_view`,
    /// or `None` if not on the main thread, detached from a window, or unavailable.
    ///
    /// # Safety
    /// When non-null, `ns_view` must point to a live Objective-C `NSView`.
    #[cfg(target_os = "macos")]
    unsafe fn display_id_for_ns_view(ns_view: *mut c_void) -> Option<CgDirectDisplayId> {
        if !on_main_thread() || ns_view.is_null() {
            return None;
        }
        let key = ns_screen_number_key();
        if key.is_null() {
            return None;
        }
        // SAFETY: Called on the main thread with a live `NSView`; each step checks for `nil`.
        unsafe {
            let window = msg_send_ptr0(ns_view, sel_registerName(c"window".as_ptr()));
            if window.is_null() {
                return None;
            }
            let screen = msg_send_ptr0(window, sel_registerName(c"screen".as_ptr()));
            if screen.is_null() {
                return None;
            }
            let desc = msg_send_ptr0(screen, sel_registerName(c"deviceDescription".as_ptr()));
            if desc.is_null() {
                return None;
            }
            let num = msg_send_ptr1(desc, sel_registerName(c"objectForKey:".as_ptr()), key);
            if num.is_null() {
                return None;
            }
            let id = msg_send_u32_0(num, sel_registerName(c"unsignedIntValue".as_ptr()));
            (id != 0).then_some(id)
        }
    }

    #[cfg(target_os = "macos")]
    struct CvViewDisplaySync {
        weak_view: WeakObjcRef,
        binding: Arc<CvDisplayTarget<RawCvDisplayLink>>,
        ticks_until_recheck: u32,
    }

    #[cfg(target_os = "macos")]
    impl CvViewDisplaySync {
        fn maybe_rebind_on_main_thread(&mut self) {
            let unbound = self.binding.current_display_id() == 0;
            if !unbound {
                if self.ticks_until_recheck > 0 {
                    self.ticks_until_recheck -= 1;
                    return;
                }
                self.ticks_until_recheck = CV_DISPLAY_RECHECK_TICKS;
            }
            let Some(view) = self.weak_view.load_retained() else {
                return;
            };
            // SAFETY: Main thread (`gcd_tick_handler`) and `view` holds a live `+1` retain.
            if let Some(id) = unsafe { display_id_for_ns_view(view.as_ptr()) } {
                let _ = self.binding.sync_display(id, bind_cv_display_link);
                self.ticks_until_recheck = CV_DISPLAY_RECHECK_TICKS;
            }
        }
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
        diagnostics: BoundPacerSession,
        #[cfg(target_os = "macos")]
        cv_view_sync: RefCell<Option<CvViewDisplaySync>>,
    }

    impl MainThreadCtx {
        fn invoke_tick(&self) {
            self.diagnostics.run(|| (self.on_tick)());
        }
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
            class_getInstanceVariable, ivar_getOffset, msg_send_ptr0, objc_allocateClassPair,
            objc_disposeClassPair, objc_getClass, objc_msgSend, objc_registerClassPair,
            on_main_thread, retain_main_ctx, sel_registerName, view_display_attachment,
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
                ctx.signal.record_display_tick();
                ctx.invoke_tick();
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
                        crate::tasks::pin_module_for_shared_workers();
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
                    crate::tasks::pin_module_for_shared_workers();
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

        /// Attempts to start a macOS 14+ `CADisplayLink` attached to `ns_view`.
        ///
        /// Rejects detached views (`[ns_view window] == nil` or
        /// `[[ns_view window] screen] == nil`) so callers fall through cleanly
        /// to Tier 2 (`CVDisplayLink`) / Tier 3 (`CFRunLoopTimer`).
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
            if !unsafe { view_display_attachment(ns_view) }.allows_ca_display_link() {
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
            ctx.signal.run_main_tick(|| {
                // A queued Core Video event cannot prove a new AppKit link live.
                if ctx.signal.active_tier() != PacerTier::CvDisplayLink {
                    return;
                }
                ctx.signal.record_display_tick();
                if let Ok(mut guard) = ctx.cv_view_sync.try_borrow_mut()
                    && let Some(sync) = guard.as_mut()
                {
                    sync.maybe_rebind_on_main_thread();
                }
                ctx.invoke_tick();
            });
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
    unsafe fn try_start_cv_display_link(
        ns_view: Option<*mut c_void>,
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
        let binding = Arc::new(CvDisplayTarget::new(RawCvDisplayLink(link)));
        if let Some(view) = ns_view {
            // SAFETY: Caller guarantees `view` is a live `NSView` on the main thread.
            if let Some(display_id) = unsafe { display_id_for_ns_view(view) } {
                let _ = binding.sync_display(display_id, bind_cv_display_link);
            }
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
            binding.detach();
            // SAFETY: Releases the display link created above on failure.
            unsafe { CVDisplayLinkRelease(link) };
            return None;
        }

        if let Some(view) = ns_view {
            // SAFETY: `view` is a live `NSView` for the duration of `start`; `WeakObjcRef`
            // takes a zeroing weak reference without retaining `view`. Installed before
            // `dispatch_resume`/`CVDisplayLinkStart` so the very first tick observes it.
            let weak_view = unsafe { WeakObjcRef::new(view) };
            *ctx.cv_view_sync.borrow_mut() = Some(CvViewDisplaySync {
                weak_view,
                binding: Arc::clone(&binding),
                ticks_until_recheck: CV_DISPLAY_RECHECK_TICKS,
            });
        }

        // Pin this dylib before registering GCD / CoreVideo callbacks pointing
        // into our text segment so `dlclose` cannot unmap live callbacks.
        crate::tasks::pin_module_for_shared_workers();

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
            binding.detach();
            *ctx.cv_view_sync.borrow_mut() = None;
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
            binding,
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
            ctx.invoke_tick();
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
            binding: Arc<CvDisplayTarget<RawCvDisplayLink>>,
        },
        CfRunLoopTimer {
            timer: *mut c_void,
        },
    }

    /// Tears down a [`PacerInner`] backend strictly on the main thread.
    ///
    /// # Safety
    /// Must run on the host main thread; `inner` must hold live OS handles
    /// created by `MacOsEditorPacer`.
    unsafe fn teardown_inner_on_main_thread(inner: PacerInner) {
        match inner {
            #[cfg(target_os = "macos")]
            PacerInner::CaDisplayLink {
                display_link,
                target,
                ivar_offset,
            } => {
                // SAFETY: Main thread; invalidates & releases `CADisplayLink` and
                // frees the main-thread `Rc<MainThreadCtx>`.
                unsafe {
                    ca_tier::teardown_on_main_thread(display_link, target, ivar_offset);
                }
            }
            #[cfg(target_os = "macos")]
            PacerInner::CvDisplayLink {
                display_link,
                source,
                cb_ctx,
                binding,
            } => {
                binding.detach();
                // SAFETY: `binding.detach()` ensures no main-queue tick can touch
                // `display_link` again, and `CVDisplayLinkStop` synchronizes with the
                // CoreVideo callback thread (which only does lock-free atomic CAS +
                // `dispatch_source_merge_data`), so after it returns `cb_ctx` cannot
                // be accessed again. Cancelling `source` runs `gcd_cancel_handler` on
                // `_dispatch_main_q` to drop `Rc<MainThreadCtx>`.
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
                // SAFETY: Main thread; `CFRunLoopTimerInvalidate` synchronously triggers
                // `cf_timer_release` (dropping `Rc<MainThreadCtx>`), and `CFRelease`
                // balances `CFRunLoopTimerCreate`.
                unsafe {
                    CFRunLoopTimerInvalidate(timer);
                    CFRelease(timer);
                }
            }
        }
    }

    /// Main-thread-only controller owning the active pacing backend plus the
    /// optional Tier 1 / Tier 2 one-shot liveness watchdog so runtime fallback
    /// and cross-thread `Drop` share one race-free ownership boundary.
    struct MainThreadController {
        ctx: Rc<MainThreadCtx>,
        active: RefCell<Option<PacerInner>>,
        #[cfg(target_os = "macos")]
        watchdog_timer: Cell<*mut c_void>,
        #[cfg(target_os = "macos")]
        cv_fallback_view: RefCell<Option<WeakObjcRef>>,
    }

    #[cfg(target_os = "macos")]
    unsafe fn retain_controller(
        ptr: *const MainThreadController,
    ) -> Option<Rc<MainThreadController>> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `ptr` owns a live strong count on the main thread.
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }

    #[cfg(target_os = "macos")]
    fn clear_watchdog_timer(controller: &MainThreadController) {
        let wd = controller.watchdog_timer.replace(std::ptr::null_mut());
        if !wd.is_null() {
            // SAFETY: Main thread; invalidating the timer before releasing balances
            // `CFRunLoopTimerCreate` and prevents any pending callout from firing.
            unsafe {
                CFRunLoopTimerInvalidate(wd);
                CFRelease(wd);
            }
        }
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" fn liveness_watchdog_release(info: *const c_void) {
        if info.is_null() {
            return;
        }
        // SAFETY: CoreFoundation invokes `release` once when finalizing the watchdog timer
        // on the main thread, balancing `Rc::into_raw` in `arm_liveness_watchdog`.
        drop(unsafe { Rc::from_raw(info.cast::<MainThreadController>()) });
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" fn liveness_watchdog_callout(_timer: *mut c_void, info: *mut c_void) {
        // SAFETY: Runs on `CFRunLoopGetMain()` (main thread) while the timer holds a
        // strong `Rc<MainThreadController>` ref until `liveness_watchdog_release`.
        let Some(controller) = (unsafe { retain_controller(info.cast::<MainThreadController>()) })
        else {
            return;
        };
        // Reclaim our owned `+1` timer reference now so `Drop` never double-releases it.
        // CoreFoundation holds its own callout-scoped retain until this callback returns.
        clear_watchdog_timer(&controller);

        if controller.active.borrow().is_none() {
            *controller.cv_fallback_view.borrow_mut() = None;
            return;
        }

        let replacement = resolve_link_liveness(
            &controller.ctx.signal,
            || {
                if let Ok(mut sync) = controller.ctx.cv_view_sync.try_borrow_mut() {
                    *sync = None;
                }
                if let Some(old_inner) = controller.active.borrow_mut().take() {
                    // SAFETY: Main thread; tears down the stalled display-link backend.
                    unsafe { teardown_inner_on_main_thread(old_inner) };
                }
            },
            || {
                let weak_view = controller.cv_fallback_view.borrow_mut().take()?;
                let retained_view = weak_view.load_retained();
                let view_ptr = retained_view.as_ref().map(RetainedObjcRef::as_ptr);
                // SAFETY: Main thread; `view_ptr` (if `Some`) stays live via `retained_view`.
                unsafe {
                    try_start_cv_display_link(view_ptr, &controller.ctx.signal, &controller.ctx)
                }
            },
            || try_start_cf_timer(&controller.ctx),
        );
        // Clear any remaining weak view reference once the one-shot watchdog completes.
        *controller.cv_fallback_view.borrow_mut() = None;

        if let Some((new_tier, new_inner)) = replacement {
            if controller.ctx.signal.is_stopped() {
                if let Ok(mut sync) = controller.ctx.cv_view_sync.try_borrow_mut() {
                    *sync = None;
                }
                // SAFETY: Off-thread `Drop` raced while constructing the fallback backend;
                // tear down immediately on the main thread.
                unsafe { teardown_inner_on_main_thread(new_inner) };
            } else {
                *controller.active.borrow_mut() = Some(new_inner);
                controller.ctx.diagnostics.record_tier(new_tier);
                if new_tier == PacerTier::CvDisplayLink {
                    arm_liveness_watchdog(&controller);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn arm_liveness_watchdog(controller: &Rc<MainThreadController>) {
        clear_watchdog_timer(controller);
        let info = Rc::into_raw(Rc::clone(controller))
            .cast_mut()
            .cast::<c_void>();
        let mut timer_ctx = CfRunLoopTimerContext {
            version: 0,
            info,
            retain: None,
            release: Some(liveness_watchdog_release),
            copy_description: None,
        };
        let timeout_secs = f64::from(CA_LIVENESS_TIMEOUT_MS) / 1000.0;
        // SAFETY: Main thread; creates a one-shot (`interval = 0.0`) `CFRunLoopTimer` on
        // `CFRunLoopGetMain()` in `kCFRunLoopCommonModes`, reclaiming `info` on any failure.
        unsafe {
            let fire_date = CFAbsoluteTimeGetCurrent() + timeout_secs;
            let timer = CFRunLoopTimerCreate(
                std::ptr::null(),
                fire_date,
                0.0,
                0,
                0,
                liveness_watchdog_callout,
                &raw mut timer_ctx,
            );
            if timer.is_null() {
                drop(Rc::from_raw(info.cast::<MainThreadController>()));
                return;
            }
            let main_rl = CFRunLoopGetMain();
            if main_rl.is_null() {
                CFRunLoopTimerInvalidate(timer);
                CFRelease(timer);
                return;
            }
            controller.watchdog_timer.set(timer);
            CFRunLoopAddTimer(main_rl, timer, kCFRunLoopCommonModes);
        }
    }

    unsafe fn teardown_controller_on_main_thread(raw: *const MainThreadController) {
        if raw.is_null() {
            return;
        }
        // SAFETY: Runs strictly on the main thread; consumes the `+1` `Rc` owned by
        // `MacOsEditorPacer`.
        let controller = unsafe { Rc::from_raw(raw) };
        #[cfg(target_os = "macos")]
        {
            clear_watchdog_timer(&controller);
            *controller.cv_fallback_view.borrow_mut() = None;
            if let Ok(mut sync) = controller.ctx.cv_view_sync.try_borrow_mut() {
                *sync = None;
            }
        }
        if let Some(inner) = controller.active.borrow_mut().take() {
            // SAFETY: Main thread; tears down whichever backend is currently active.
            unsafe { teardown_inner_on_main_thread(inner) };
        }
        drop(controller);
    }

    unsafe extern "C" fn teardown_controller_trampoline(raw: *mut c_void) {
        // SAFETY: Dispatched to `_dispatch_main_q` from off-thread `MacOsEditorPacer::drop`;
        // `raw` is the `+1` `Rc<MainThreadController>` pointer owned by `MacOsEditorPacer`.
        unsafe { teardown_controller_on_main_thread(raw.cast::<MainThreadController>()) };
    }

    /// 3-tier macOS/Apple embedded-editor `VSync` pacer delivering ticks on the
    /// host main thread.
    pub struct MacOsEditorPacer {
        controller: *const MainThreadController,
        #[cfg(target_os = "macos")]
        awaiting_screen: bool,
        signal: Arc<PacerSignal>,
    }

    // SAFETY: `signal` is atomic, and `controller` is never dereferenced off the main thread;
    // `Drop` sets the atomic stop flag immediately and bounces `Rc<MainThreadController>`
    // teardown to `_dispatch_main_q` when invoked off-thread.
    unsafe impl Send for MacOsEditorPacer {}
    // SAFETY: No `&self` method dereferences `controller` or mutates OS handles.
    unsafe impl Sync for MacOsEditorPacer {}

    impl MacOsEditorPacer {
        /// Starts pacing `on_tick` on the host main thread using the best
        /// available Apple `VSync` tier (`CADisplayLink` -> `CVDisplayLink` ->
        /// `10 ms` `CFRunLoopTimer`), capturing the caller's active diagnostics
        /// session (if any) so ticks and tier fallbacks attribute to it.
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
            // SAFETY: Forwards the caller's main-thread and `ns_view` invariants.
            unsafe {
                Self::start_with_session(ns_view, crate::diagnostics::current_session(), on_tick)
            }
        }

        /// Starts pacing `on_tick` on the host main thread with an explicitly
        /// bound diagnostics [`SessionHandle`](crate::diagnostics::SessionHandle).
        ///
        /// # Safety
        /// Must be called on the host main thread. When `ns_view` is
        /// `Some(ptr)` and non-null, `ptr` must point to a live Objective-C
        /// `NSView` for the duration of this call.
        #[must_use]
        pub unsafe fn start_with_session<F>(
            ns_view: Option<*mut c_void>,
            session: Option<crate::diagnostics::SessionHandle>,
            on_tick: F,
        ) -> Option<Self>
        where
            F: Fn() + 'static,
        {
            let view = ns_view.filter(|p| !p.is_null());
            let signal = Arc::new(PacerSignal::new());
            let diagnostics = BoundPacerSession::new(session);
            let ctx = Rc::new(MainThreadCtx {
                on_tick: Box::new(on_tick),
                signal: Arc::clone(&signal),
                diagnostics,
                #[cfg(target_os = "macos")]
                cv_view_sync: RefCell::new(None),
            });

            #[cfg(target_os = "macos")]
            let ca_eligible = view.is_some_and(|v| {
                // SAFETY: Caller guarantees `v` is a live `NSView` on the main thread.
                unsafe { view_display_attachment(v) }.allows_ca_display_link()
            });
            #[cfg(not(target_os = "macos"))]
            let ca_eligible = false;

            let (tier, inner) = select_tier(
                ca_eligible,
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
                        // SAFETY: Caller guarantees any `Some(v)` is a live `NSView` on the main thread.
                        unsafe { try_start_cv_display_link(view, &signal, &ctx) }
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        None
                    }
                },
                || try_start_cf_timer(&ctx),
            )?;

            signal.set_active_tier(tier);
            ctx.diagnostics.record_tier(tier);

            let controller = Rc::new(MainThreadController {
                ctx,
                active: RefCell::new(Some(inner)),
                #[cfg(target_os = "macos")]
                watchdog_timer: Cell::new(std::ptr::null_mut()),
                #[cfg(target_os = "macos")]
                cv_fallback_view: RefCell::new(None),
            });

            #[cfg(target_os = "macos")]
            if matches!(tier, PacerTier::CaDisplayLink | PacerTier::CvDisplayLink) {
                if tier == PacerTier::CaDisplayLink
                    && let Some(v) = view
                {
                    // SAFETY: `v` is a live `NSView` on the main thread for the duration of `start`.
                    *controller.cv_fallback_view.borrow_mut() =
                        Some(unsafe { WeakObjcRef::new(v) });
                }
                arm_liveness_watchdog(&controller);
            }

            Some(Self {
                controller: Rc::into_raw(controller),
                #[cfg(target_os = "macos")]
                awaiting_screen: view.is_some() && !ca_eligible,
                signal,
            })
        }

        /// Give a view opened offscreen one chance to use its native display link.
        /// Leave the running fallback alone if the OS cannot provide one.
        ///
        /// # Safety
        /// Call on the main thread with the live original `NSView`.
        #[cfg(target_os = "macos")]
        pub unsafe fn screen_attached(&mut self, view: *mut c_void) {
            if !self.awaiting_screen
                // SAFETY: Caller provides the live original view on the main thread.
                || !unsafe { view_display_attachment(view) }.allows_ca_display_link()
            {
                return;
            }
            self.awaiting_screen = false;
            // SAFETY: The pacer owns a strong reference until drop on the main queue.
            let Some(controller) = (unsafe { retain_controller(self.controller) }) else {
                return;
            };
            // SAFETY: The original view and controller are live on the main thread.
            let Some(link) = (unsafe { ca_tier::try_start(view, &controller.ctx) }) else {
                return;
            };
            clear_watchdog_timer(&controller);
            let old = controller.active.replace(Some(link));
            // If Core Video already stalled or failed to start, go straight
            // back to the run-loop timer should AppKit also fail to tick.
            if self.tier() == PacerTier::CvDisplayLink {
                // SAFETY: The original view is live. Fallback only holds it weakly.
                controller
                    .cv_fallback_view
                    .replace(Some(unsafe { WeakObjcRef::new(view) }));
            }
            self.signal.set_active_tier(PacerTier::CaDisplayLink);
            controller.ctx.cv_view_sync.replace(None);
            if let Some(old) = old {
                // SAFETY: Detached from the controller on the main thread.
                unsafe { teardown_inner_on_main_thread(old) };
            }
            // A cancelled GCD source may have coalesced a tick without delivering it.
            self.signal.vblank_pending.store(false, Ordering::Release);
            self.signal.tick_seen.store(false, Ordering::Release);
            controller
                .ctx
                .diagnostics
                .record_tier(PacerTier::CaDisplayLink);
            arm_liveness_watchdog(&controller);
        }

        /// Returns the currently active [`PacerTier`] (reflecting any automatic
        /// Tier 1 or Tier 2 liveness fallback).
        #[must_use]
        pub fn tier(&self) -> PacerTier {
            self.signal.active_tier()
        }
    }

    impl Drop for MacOsEditorPacer {
        fn drop(&mut self) {
            self.signal.request_stop();
            if on_main_thread() {
                // SAFETY: Main thread; invalidates any pending watchdog timer, tears down
                // the active pacing backend, and drops `Rc<MainThreadController>`.
                unsafe { teardown_controller_on_main_thread(self.controller) };
            } else {
                // SAFETY: `self.signal.request_stop()` above suppresses ticks and watchdog
                // fallback immediately; bouncing `self.controller` to `_dispatch_main_q`
                // guarantees ObjC/CF invalidation and `!Send` `Rc` drops run on the main thread.
                unsafe {
                    dispatch_async_f(
                        &raw const _dispatch_main_q,
                        self.controller.cast_mut().cast(),
                        teardown_controller_trampoline,
                    );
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

    #[test]
    fn cv_display_target_binds_dedups_rebinds_and_respects_detach() {
        let target = CvDisplayTarget::new(42u32);
        let mut applied = Vec::new();

        // Zero (`kCGNullDirectDisplay`) is ignored and leaves target unbound.
        assert!(!target.sync_display(0, |_, id| {
            applied.push(id);
            true
        }));
        assert_eq!(target.current_display_id(), 0);
        assert_eq!(applied, [] as [u32; 0]);

        // Failed bind does not commit the display ID.
        assert!(!target.sync_display(101, |&handle, id| {
            assert_eq!(handle, 42);
            applied.push(id);
            false
        }));
        assert_eq!(target.current_display_id(), 0);

        // Initial successful bind commits and deduplicates repeated same-display calls.
        assert!(target.sync_display(101, |_, id| {
            applied.push(id);
            true
        }));
        assert_eq!(target.current_display_id(), 101);
        assert!(!target.sync_display(101, |_, id| {
            applied.push(id);
            true
        }));

        // Moving to a different display rebinds cleanly.
        assert!(target.sync_display(202, |_, id| {
            applied.push(id);
            true
        }));
        assert_eq!(target.current_display_id(), 202);

        // After detach (teardown), further display binds are no-ops.
        target.detach();
        assert!(!target.sync_display(303, |_, id| {
            applied.push(id);
            true
        }));
        assert_eq!(applied, vec![101, 101, 202]);
    }

    #[test]
    fn detached_window_or_screen_rejects_tier1_ca_display_link() {
        let cases = [
            (
                "window == nil",
                ViewDisplayAttachment {
                    has_window: false,
                    has_screen: false,
                },
                false,
            ),
            (
                "window == nil with stray screen",
                ViewDisplayAttachment {
                    has_window: false,
                    has_screen: true,
                },
                false,
            ),
            (
                "window != nil, screen == nil",
                ViewDisplayAttachment {
                    has_window: true,
                    has_screen: false,
                },
                false,
            ),
            (
                "window != nil, screen != nil",
                ViewDisplayAttachment {
                    has_window: true,
                    has_screen: true,
                },
                true,
            ),
        ];

        for (label, attachment, expect_ca) in cases {
            assert_eq!(
                attachment.allows_ca_display_link(),
                expect_ca,
                "attachment eligibility mismatch for {label}"
            );
            let mut ca_tried = false;
            let res = select_tier(
                attachment.allows_ca_display_link(),
                || {
                    ca_tried = true;
                    Some("ca")
                },
                || Some("cv"),
                || Some("cf"),
            );
            if expect_ca {
                assert!(ca_tried, "{label} should attempt Tier 1");
                assert_eq!(res, Some((PacerTier::CaDisplayLink, "ca")), "{label}");
            } else {
                assert!(!ca_tried, "{label} must skip Tier 1 CADisplayLink");
                assert_eq!(res, Some((PacerTier::CvDisplayLink, "cv")), "{label}");
            }
        }
    }

    #[test]
    fn ca_liveness_falls_back_on_zero_ticks_and_stays_when_ticks_arrive() {
        const { assert!(CA_LIVENESS_TIMEOUT_MS >= 200 && CA_LIVENESS_TIMEOUT_MS <= 250) };

        // 1. Zero ticks at deadline while active -> tear down Tier 1 and fall back to Tier 2.
        let stalled = PacerSignal::new();
        stalled.set_active_tier(PacerTier::CaDisplayLink);
        assert_eq!(stalled.link_liveness(), LinkLiveness::FallbackToLowerTier);
        let mut torn_down = false;
        let fallback =
            resolve_link_liveness(&stalled, || torn_down = true, || Some("cv"), || Some("cf"));
        assert!(torn_down, "stalled CADisplayLink must be torn down");
        assert_eq!(fallback, Some((PacerTier::CvDisplayLink, "cv")));
        assert_eq!(stalled.active_tier(), PacerTier::CvDisplayLink);

        // 2. Zero ticks at deadline when CVDisplayLink also fails -> Tier 3 CFRunLoopTimer.
        let stalled_headless = PacerSignal::new();
        stalled_headless.set_active_tier(PacerTier::CaDisplayLink);
        let fallback_cf =
            resolve_link_liveness(&stalled_headless, || {}, || None::<&str>, || Some("cf"));
        assert_eq!(fallback_cf, Some((PacerTier::CfRunLoopTimer, "cf")));
        assert_eq!(stalled_headless.active_tier(), PacerTier::CfRunLoopTimer);

        // 3. Ticks > 0 before deadline -> stay on Tier 1 without tearing down or switching.
        let live = PacerSignal::new();
        live.set_active_tier(PacerTier::CaDisplayLink);
        live.record_display_tick();
        assert_eq!(live.link_liveness(), LinkLiveness::KeepLink);
        let mut live_torn_down = false;
        let mut core_video_ran = false;
        let mut run_loop_ran = false;
        let res = resolve_link_liveness(
            &live,
            || live_torn_down = true,
            || {
                core_video_ran = true;
                Some("cv")
            },
            || {
                run_loop_ran = true;
                Some("cf")
            },
        );
        assert!(res.is_none());
        assert!(!live_torn_down, "live CADisplayLink must not be torn down");
        assert!(
            !core_video_ran && !run_loop_ran,
            "live CADisplayLink must not start fallback"
        );
        assert_eq!(live.active_tier(), PacerTier::CaDisplayLink);

        // 4. Stopped before deadline (even with 0 ticks) -> no-op.
        let stopped = PacerSignal::new();
        stopped.set_active_tier(PacerTier::CaDisplayLink);
        stopped.request_stop();
        assert_eq!(stopped.link_liveness(), LinkLiveness::Stopped);
        let mut stopped_torn_down = false;
        let mut stopped_fallback = false;
        let res = resolve_link_liveness(
            &stopped,
            || stopped_torn_down = true,
            || {
                stopped_fallback = true;
                Some("cv")
            },
            || Some("cf"),
        );
        assert!(res.is_none());
        assert!(!stopped_torn_down);
        assert!(!stopped_fallback);
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
    fn bound_pacer_session_attributes_tier_switch_and_callback_to_originating_instance() {
        use crate::diagnostics::{Milestone, SessionGuard, SessionInfo};
        use crate::info::HostFormat;

        let base =
            std::env::temp_dir().join(format!("moose-pacer-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp diagnostics dir");

        let make_info = |name: &str| SessionInfo {
            plugin_id: format!("com.moose.test.{name}"),
            plugin_name: name.to_owned(),
            plugin_version: "1.0.0".to_owned(),
            git_sha: String::new(),
            format: HostFormat::Au,
            host_name: "TestHost".to_owned(),
        };

        let session_a = SessionGuard::begin_in(&base, make_info("inst-a"));
        let bound_a = BoundPacerSession::new(Some(session_a.handle()));

        // Creating session B replaces `PROCESS_ACTIVE_SESSION` so A is no longer the fallback.
        let session_b = SessionGuard::begin_in(&base, make_info("inst-b"));
        assert_ne!(
            crate::diagnostics::current_session().map(|s| s.snapshot().plugin_id),
            Some("com.moose.test.inst-a".to_owned())
        );

        bound_a.record_tier(PacerTier::CvDisplayLink);
        bound_a.run(|| {
            crate::diagnostics::record_milestone(Milestone::FirstFramePresentOk, "pacer-a");
            let _: () =
                crate::wrapper::run_extern_callback_with::<(), ()>("au", "pacer_tick", (), || {
                    panic!("pacer-a caught boom")
                });
        });

        let snap_a = session_a.handle().snapshot();
        let snap_b = session_b.handle().snapshot();
        assert_eq!(snap_a.pacer_mode, "CVDisplayLink");
        assert_eq!(
            snap_a.last_milestone,
            Milestone::FirstFramePresentOk.as_str()
        );
        assert!(
            snap_a.breadcrumbs.iter().any(|b| b.detail == "pacer-a"),
            "session A must record its own tick milestone breadcrumb"
        );
        assert_ne!(
            snap_b.pacer_mode, "CVDisplayLink",
            "session B must not receive A's pacer tier switch"
        );
        assert!(
            !snap_b.breadcrumbs.iter().any(|b| b.detail == "pacer-a"),
            "session B must not receive A's tick milestone breadcrumb"
        );

        drop(session_b);
        drop(session_a);

        let reports_a =
            crate::diagnostics::take_pending_crash_reports_in(&base, "com.moose.test.inst-a");
        let reports_b =
            crate::diagnostics::take_pending_crash_reports_in(&base, "com.moose.test.inst-b");
        assert!(
            reports_a.iter().any(|r| {
                r.report
                    .panic
                    .as_ref()
                    .is_some_and(|p| p.message.contains("pacer-a caught boom"))
            }),
            "session A must receive its own caught panic report"
        );
        assert!(
            !reports_b.iter().any(|r| {
                r.report
                    .panic
                    .as_ref()
                    .is_some_and(|p| p.message.contains("pacer-a caught boom"))
            }),
            "session B must not receive session A's caught panic report"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
