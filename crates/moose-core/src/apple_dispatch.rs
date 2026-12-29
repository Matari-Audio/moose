//! Main-queue libdispatch sources shared by the Apple wrappers and editor pacer.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

type Handler = unsafe extern "C" fn(*mut c_void);

#[repr(C)]
pub(crate) struct Opaque([u8; 0]);

unsafe extern "C" {
    pub(crate) static _dispatch_main_q: Opaque;
    static _dispatch_source_type_data_or: Opaque;
    static _dispatch_source_type_timer: Opaque;
    fn dispatch_source_create(
        kind: *const Opaque,
        handle: usize,
        mask: usize,
        queue: *const Opaque,
    ) -> *mut c_void;
    fn dispatch_set_context(source: *mut c_void, context: *mut c_void);
    fn dispatch_source_set_event_handler_f(source: *mut c_void, handler: Handler);
    fn dispatch_source_set_cancel_handler_f(source: *mut c_void, handler: Handler);
    fn dispatch_source_set_timer(source: *mut c_void, start: u64, interval: u64, leeway: u64);
    fn dispatch_resume(source: *mut c_void);
    fn dispatch_source_merge_data(source: *mut c_void, value: usize);
    fn dispatch_source_cancel(source: *mut c_void);
    #[cfg(target_os = "macos")]
    fn dispatch_retain(source: *mut c_void);
    fn dispatch_release(source: *mut c_void);
    pub(crate) fn dispatch_async_f(queue: *const Opaque, context: *mut c_void, work: Handler);
    fn pthread_main_np() -> c_int;
}

unsafe fn main_source(kind: *const Opaque) -> Option<NonNull<c_void>> {
    // SAFETY: Both globals are process-lifetime libdispatch objects.
    NonNull::new(unsafe { dispatch_source_create(kind, 0, 0, &raw const _dispatch_main_q) })
}

#[must_use]
pub fn on_main_thread() -> bool {
    // SAFETY: Only reads current thread state.
    unsafe { pthread_main_np() != 0 }
}

/// Non-owning identity for registrations whose lifetime is guarded externally.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WakeRef(NonNull<c_void>);

// SAFETY: libdispatch allows concurrent merges from any thread. Users of a
// detached registration must separately guarantee the source is still live.
unsafe impl Send for WakeRef {}
// SAFETY: Sharing only permits thread-safe merges under the same lifetime rule.
unsafe impl Sync for WakeRef {}

impl WakeRef {
    /// # Safety
    /// The owning wake or an explicit retain must stay live through this call.
    #[inline]
    pub unsafe fn signal(self) {
        // SAFETY: Caller keeps this DATA_OR source alive.
        unsafe { dispatch_source_merge_data(self.0.as_ptr(), 1) };
    }

    #[cfg(target_os = "macos")]
    pub(crate) unsafe fn release(self) {
        // SAFETY: Caller balances one retain from MainQueueWake::retain.
        unsafe { dispatch_release(self.0.as_ptr()) };
    }
}

pub struct MainQueueWake {
    source: WakeRef,
    active: AtomicBool,
}

impl MainQueueWake {
    #[must_use]
    pub fn suspended() -> Option<Self> {
        // SAFETY: libdispatch exports the DATA_OR source type as an immutable global.
        let source = unsafe { main_source(&raw const _dispatch_source_type_data_or) }?;
        Some(Self {
            source: WakeRef(source),
            active: AtomicBool::new(false),
        })
    }

    /// # Safety
    /// Call once on a suspended source. Both callbacks must remain callable
    /// on the main queue with this context until cancellation completes.
    /// The cancel handler runs once after all event handlers return.
    pub unsafe fn activate(&self, context: *mut c_void, event: Handler, cancel: Handler) {
        let raw = self.source.0.as_ptr();
        // SAFETY: The caller supplies matching callbacks before the sole resume.
        unsafe {
            dispatch_set_context(raw, context);
            dispatch_source_set_event_handler_f(raw, event);
            dispatch_source_set_cancel_handler_f(raw, cancel);
            dispatch_resume(raw);
        }
        self.active.store(true, Ordering::Release);
    }

    pub fn registration(&self) -> WakeRef {
        self.source
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    #[inline]
    pub fn signal(&self) {
        // SAFETY: Borrowing the owner keeps the source live during the merge.
        unsafe { self.source.signal() };
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn retain(&self) -> WakeRef {
        // SAFETY: The owner is live. CoreVideo balances this extra reference after stop.
        unsafe { dispatch_retain(self.source.0.as_ptr()) };
        self.source
    }
}

impl Drop for MainQueueWake {
    fn drop(&mut self) {
        let raw = self.source.0.as_ptr();
        // SAFETY: Cancel before releasing our reference. A never-activated
        // source must be resumed after cancellation to balance suspension.
        unsafe {
            dispatch_source_cancel(raw);
            if !self.is_active() {
                dispatch_resume(raw);
            }
            dispatch_release(raw);
        }
    }
}

pub struct MainQueueTimer(NonNull<c_void>);

// SAFETY: Timer updates, cancellation and release may run on any thread.
unsafe impl Send for MainQueueTimer {}

impl MainQueueTimer {
    pub fn idle(tick: extern "C" fn(*mut c_void)) -> Option<Self> {
        // SAFETY: Both globals are process-lifetime objects. Configure a
        // context-free callback and DISPATCH_TIME_FOREVER before resuming.
        unsafe {
            let timer = Self(main_source(&raw const _dispatch_source_type_timer)?);
            let raw = timer.0.as_ptr();
            dispatch_source_set_event_handler_f(raw, tick);
            timer.set(u64::MAX, 0, 0);
            dispatch_resume(raw);
            Some(timer)
        }
    }

    pub fn set(&self, start: u64, interval: u64, leeway: u64) {
        // SAFETY: The borrowed timer remains live throughout the update.
        unsafe { dispatch_source_set_timer(self.0.as_ptr(), start, interval, leeway) };
    }
}

impl Drop for MainQueueTimer {
    fn drop(&mut self) {
        // SAFETY: This is the sole owner of a resumed timer.
        unsafe {
            dispatch_source_cancel(self.0.as_ptr());
            dispatch_release(self.0.as_ptr());
        }
    }
}
