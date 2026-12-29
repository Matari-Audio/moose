//! `IPlugView` + `IPlugViewContentScaleSupport` + `IParameterFinder`.
//!
//! The view keeps its instance alive (an `Arc<Host>`), like the SDK's
//! `EditorView`, so editor callbacks stay valid after the host drops its
//! component interfaces.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use moose_core::{HostKeyEvent, HostKeyModifiers, HostViewEvent, HostVirtualKey};
use vst3::Steinberg::IPlugViewContentScaleSupport_::ScaleFactor;
use vst3::Steinberg::Vst::{IParameterFinder, IParameterFinderTrait, ParamID};
use vst3::Steinberg::*;
use vst3::{Class, ComPtr, ComWrapper};

use super::component::Host;
use super::{com_guard, com_teardown, retain};

pub(super) struct View {
    host: Arc<Host>,
    /// This view's own interface pointer, for identity and `resizeView`.
    ptr: AtomicPtr<IPlugView>,
    frame: Mutex<Option<ComPtr<IPlugFrame>>>,
    #[cfg(target_os = "linux")]
    wayland: Mutex<WaylandState>,
    #[cfg(target_os = "linux")]
    wayland_attached: AtomicBool,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    editor_timer: Mutex<Option<super::wake::EditorTimer>>,
    /// Whether this view is currently attached (`attached` succeeded and `removed` has not run).
    attached: AtomicBool,
    /// Guards against concurrent or re-entrant native `attached()` calls while `gui_open` runs.
    attaching: AtomicBool,
}

struct ResetAttaching<'a>(&'a AtomicBool);

impl Drop for ResetAttaching<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(target_os = "linux")]
enum WaylandState {
    Detached,
    Attaching,
    Attached(WaylandEmbed),
}

#[cfg(target_os = "linux")]
struct WaylandEmbed {
    hooks: super::wayland::LoopHooks,
    wayland_frame: Option<ComPtr<IWaylandFrame>>,
    connection: super::wayland::Connection,
}

#[cfg(target_os = "linux")]
impl WaylandEmbed {
    #[allow(dead_code, reason = "used by Wayland popup parenting and unit tests")]
    fn parent_surface(&self) -> Option<*mut c_void> {
        super::wayland::parent_xdg_surface(self.wayland_frame.as_ref(), self.connection.display())
    }

    #[allow(dead_code, reason = "used by Wayland popup parenting and unit tests")]
    fn parent_toplevel(&self) -> Option<*mut c_void> {
        super::wayland::parent_xdg_toplevel(self.wayland_frame.as_ref(), self.connection.display())
    }
}

impl Class for View {
    type Interfaces = (IPlugView, IPlugViewContentScaleSupport, IParameterFinder);
}

fn platform_type() -> Option<&'static CStr> {
    let t = if cfg!(target_os = "macos") {
        kPlatformTypeNSView
    } else if cfg!(target_os = "windows") {
        kPlatformTypeHWND
    } else if cfg!(target_os = "linux") {
        kPlatformTypeX11EmbedWindowID
    } else {
        return None;
    };
    // SAFETY: The `kPlatformType*` constants are static NUL-terminated strings from the SDK
    // bindings.
    Some(unsafe { CStr::from_ptr(t) })
}

/// Outcome of validating a host-supplied [`ViewRect`] in `i64` arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewRectExtent {
    /// Positive width and height (up to `i64::from(i32::MAX) - i64::from(i32::MIN) == u32::MAX`).
    Positive(u32, u32),
    /// Non-inverted but zero-area rectangle (`right == left` or `bottom == top`).
    Empty,
    /// Invalid / inverted rectangle (`right < left` or `bottom < top`).
    Inverted,
}

fn view_rect_extent(r: &ViewRect) -> ViewRectExtent {
    let w = i64::from(r.right) - i64::from(r.left);
    let h = i64::from(r.bottom) - i64::from(r.top);
    if w < 0 || h < 0 {
        return ViewRectExtent::Inverted;
    }
    if w == 0 || h == 0 {
        return ViewRectExtent::Empty;
    }
    ViewRectExtent::Positive(
        u32::try_from(w).unwrap_or(u32::MAX),
        u32::try_from(h).unwrap_or(u32::MAX),
    )
}

fn view_rect_from_size(w: u32, h: u32) -> ViewRect {
    ViewRect {
        left: 0,
        top: 0,
        right: i32::try_from(w).unwrap_or(i32::MAX),
        bottom: i32::try_from(h).unwrap_or(i32::MAX),
    }
}

fn apply_constrained_extent(r: &mut ViewRect, w: u32, h: u32) {
    let right = (i64::from(r.left) + i64::from(w)).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    let bottom = (i64::from(r.top) + i64::from(h)).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    r.right = i32::try_from(right).unwrap_or(i32::MAX);
    r.bottom = i32::try_from(bottom).unwrap_or(i32::MAX);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Native,
    #[cfg(target_os = "linux")]
    Wayland,
}

fn platform(kind: FIDString) -> Option<Platform> {
    if kind.is_null() {
        return None;
    }
    // SAFETY: `kind` is non-null (checked above) and, per the VST3 contract, a NUL-terminated
    // `FIDString` live for this call. The borrow does not outlive it.
    let kind = unsafe { CStr::from_ptr(kind) };
    if platform_type().is_some_and(|t| kind == t) {
        return Some(Platform::Native);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: `kPlatformTypeWaylandSurfaceID` is a static NUL-terminated string from the SDK
    // bindings.
    if kind == unsafe { CStr::from_ptr(kPlatformTypeWaylandSurfaceID) } {
        return Some(Platform::Wayland);
    }
    None
}

impl View {
    /// A new view for `host`, or null when the plugin has no editor.
    pub(super) fn create(host: &Arc<Host>) -> *mut IPlugView {
        if !host.backend().gui_has_editor() {
            return std::ptr::null_mut();
        }
        let wrapper = ComWrapper::new(View {
            host: host.clone(),
            ptr: AtomicPtr::new(std::ptr::null_mut()),
            frame: Mutex::new(None),
            #[cfg(target_os = "linux")]
            wayland: Mutex::new(WaylandState::Detached),
            #[cfg(target_os = "linux")]
            wayland_attached: AtomicBool::new(false),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            editor_timer: Mutex::new(None),
            attached: AtomicBool::new(false),
            attaching: AtomicBool::new(false),
        });
        let Some(ptr) = wrapper.to_com_ptr::<IPlugView>() else {
            return std::ptr::null_mut();
        };
        wrapper.ptr.store(ptr.as_ptr(), Ordering::Relaxed);
        // A host can create the replacement before removing the old view.
        // Keep the attached editor's frame and run loop until handoff.
        if !host.has_attached_view() {
            wrapper.make_current();
        }
        ptr.into_raw()
    }

    fn make_current(&self) {
        if self.host.is_current_view(self.id()) {
            return;
        }
        let frame = self
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.host
            .set_current_view(self.ptr.load(Ordering::Relaxed), frame.clone());
        // SAFETY: the local strong reference retains the frame across registration.
        #[cfg(target_os = "linux")]
        unsafe {
            self.host
                .update_run_loop_registration(frame.as_ref().map(|f| f.as_ptr().cast()));
        }
    }

    fn id(&self) -> usize {
        self.ptr.load(Ordering::Relaxed).addr()
    }

    #[cfg(target_os = "linux")]
    fn supports_wayland(&self) -> bool {
        self.host.backend().gui_supports_wayland()
    }

    #[cfg(target_os = "linux")]
    fn attach_wayland(&self, parent: *mut c_void) -> bool {
        use super::wayland::{Connection, LoopHooks, resolve_parent_surface, wayland_frame_of};

        struct AttachGuard<'a> {
            view: &'a View,
            committed: bool,
        }
        impl Drop for AttachGuard<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    self.view.wayland_attached.store(false, Ordering::Release);
                    let mut state = self
                        .view
                        .wayland
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if matches!(*state, WaylandState::Attaching) {
                        *state = WaylandState::Detached;
                    }
                }
            }
        }

        {
            let mut state = self.wayland.lock().unwrap_or_else(PoisonError::into_inner);
            if !matches!(*state, WaylandState::Detached) {
                return false;
            }
            *state = WaylandState::Attaching;
        }
        let mut guard = AttachGuard {
            view: self,
            committed: false,
        };

        if !self.supports_wayland() {
            return false;
        }
        let Some(host_context) = self.host.host_context() else {
            return false;
        };
        let (run_loop, wayland_frame) = {
            let guard = self.frame.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(frame) = guard.as_ref() else {
                return false;
            };
            (
                // SAFETY: `frame` is a retained `IPlugFrame` held by the
                // locked slot, so it is live for this call.
                unsafe { super::wake::linux::run_loop_of(frame.as_ptr().cast()) },
                wayland_frame_of(frame),
            )
        };
        let Some(run_loop) = run_loop else {
            return false;
        };
        if wayland_frame.is_none() && parent.is_null() {
            return false;
        }
        let Some(connection) = Connection::open(&host_context) else {
            return false;
        };
        let Some(surface) =
            resolve_parent_surface(wayland_frame.as_ref(), connection.display(), parent)
        else {
            return false;
        };
        let backend = self.host.backend();
        self.host.attach_view(self.id());
        self.make_current();
        if !self.host.is_attached_view(self.id()) {
            return false;
        }
        self.wayland_attached.store(true, Ordering::Release);
        // SAFETY: `connection` keeps the display open and `surface` is the host's parent surface.
        // Both are stored in `WaylandState::Attached` and torn down in `removed` only after
        // `gui_close`, which `gui_open_wayland` requires.
        if !unsafe { backend.gui_open_wayland(connection.display().cast(), surface) } {
            self.host.detach_view(self.id());
            return false;
        }
        let fd = backend.gui_event_fd();
        let Some(hooks) = LoopHooks::register(run_loop, Arc::downgrade(&self.host), fd) else {
            self.host.detach_view(self.id());
            backend.gui_close();
            return false;
        };
        let mut state = self.wayland.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(*state, WaylandState::Attaching) {
            drop(state);
            drop(hooks);
            if self.host.detach_view(self.id()) || !self.host.has_attached_view() {
                backend.gui_close();
            }
            drop(connection);
            return false;
        }
        *state = WaylandState::Attached(WaylandEmbed {
            hooks,
            wayland_frame,
            connection,
        });
        self.attached.store(true, Ordering::Release);
        guard.committed = true;
        true
    }

    #[cfg(target_os = "linux")]
    fn is_wayland_attached(&self) -> bool {
        self.wayland_attached.load(Ordering::Acquire)
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    unsafe fn start_editor_timer(&self, parent: *mut c_void) {
        let frame = self
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let host = Arc::downgrade(&self.host);
        #[cfg(target_os = "macos")]
        let timer = if self.host.backend().gui_uses_native_view() {
            // SAFETY: The host keeps the native `NSView` alive on the UI thread until `removed()`.
            unsafe { super::wake::EditorTimer::for_view(host.clone(), parent) }
        } else {
            None
        }
        .or_else(|| super::wake::EditorTimer::start(frame.as_ref(), host));
        #[cfg(target_os = "windows")]
        let timer = {
            let _ = parent;
            super::wake::EditorTimer::start(frame.as_ref(), host)
        };
        let old = {
            let mut slot = self
                .editor_timer
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.attached.load(Ordering::Acquire) {
                std::mem::replace(&mut *slot, timer)
            } else {
                drop(slot);
                drop(timer);
                return;
            }
        };
        drop(old);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn sync_editor_timer_with_frame(&self, frame: Option<&ComPtr<IPlugFrame>>) {
        super::wake::EditorTimer::sync_slot_with_frame(
            &self.editor_timer,
            &self.attached,
            frame,
            &self.host,
        );
    }

    fn set_frame(&self, frame: Option<ComPtr<IPlugFrame>>) {
        let mut slot = self.frame.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().map(ComPtr::as_ptr) == frame.as_ref().map(ComPtr::as_ptr) {
            return;
        }
        let previous = std::mem::replace(&mut *slot, frame.clone());
        drop(slot);
        drop(previous);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let frame_for_timer = frame.clone();
        if self.host.is_current_view(self.id()) {
            #[cfg(target_os = "linux")]
            let unknown = frame.as_ref().map(|f| f.as_ptr().cast::<FUnknown>());
            self.host.set_current_frame(self.id(), frame);
            // SAFETY: `unknown` points at the frame just stored by
            // `set_current_frame`, which keeps it retained across this call.
            #[cfg(target_os = "linux")]
            unsafe {
                self.host.update_run_loop_registration(unknown);
            }
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.sync_editor_timer_with_frame(frame_for_timer.as_ref());
    }
}

impl View {
    /// Close the editor and tear down any Wayland embedding. Runs even when
    /// the instance latched, so the plugin never outlives the host's parent
    /// window.
    fn detach(&self) {
        self.attached.store(false, Ordering::Release);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let editor_timer = self
            .editor_timer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        drop(editor_timer);
        #[cfg(target_os = "linux")]
        let (hooks, connection) = {
            self.wayland_attached.store(false, Ordering::Release);
            let prev = std::mem::replace(
                &mut *self.wayland.lock().unwrap_or_else(PoisonError::into_inner),
                WaylandState::Detached,
            );
            match prev {
                WaylandState::Attached(e) => (Some(e.hooks), Some(e.connection)),
                WaylandState::Detached | WaylandState::Attaching => (None, None),
            }
        };
        #[cfg(target_os = "linux")]
        drop(hooks);
        if self.host.detach_view(self.id()) {
            self.host.backend().gui_close();
        }
        #[cfg(target_os = "linux")]
        drop(connection);
    }

    /// Let go of the frame. Latched: no edit drain into the host.
    fn clear_frame(&self) {
        if self.host.com_latch.is_failed() {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            super::wake::EditorTimer::drop_host_run_loop(&self.editor_timer);
            let old = self
                .frame
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            self.host.drop_frame_latched(self.id());
            drop(old);
        } else {
            self.set_frame(None);
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        com_teardown(&self.host.com_latch, "~View", (), || {
            self.detach();
            self.clear_frame();
            self.host.forget_view(self.id());
        });
    }
}

impl IPlugViewTrait for View {
    unsafe fn isPlatformTypeSupported(&self, kind: FIDString) -> tresult {
        com_guard(
            &self.host.com_latch,
            "isPlatformTypeSupported",
            kInternalError,
            || {
                let ok = match platform(kind) {
                    Some(Platform::Native) => true,
                    #[cfg(target_os = "linux")]
                    Some(Platform::Wayland) => self.supports_wayland(),
                    None => false,
                };
                if ok { kResultOk } else { kResultFalse }
            },
        )
    }

    unsafe fn attached(&self, parent: *mut c_void, kind: FIDString) -> tresult {
        com_guard(&self.host.com_latch, "attached", kInternalError, || {
            let Some(platform) = platform(kind) else {
                return kResultFalse;
            };
            if self.attached.load(Ordering::Acquire) {
                return kResultFalse;
            }
            if self
                .attaching
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return kResultFalse;
            }
            let _attaching = ResetAttaching(&self.attaching);
            if self.attached.load(Ordering::Acquire) {
                return kResultFalse;
            }
            match platform {
                Platform::Native => {
                    if parent.is_null() {
                        return kResultFalse;
                    }
                }
                #[cfg(target_os = "linux")]
                Platform::Wayland => {
                    return if self.attach_wayland(parent) {
                        kResultOk
                    } else {
                        kResultFalse
                    };
                }
            }
            self.host.attach_view(self.id());
            self.make_current();
            if !self.host.is_attached_view(self.id()) {
                return kResultFalse;
            }
            // SAFETY: `parent` is non-null and is the host's native window for this platform, which the
            // host keeps alive until `removed`, i.e. for the editor session `gui_open` requires.
            if !unsafe { self.host.backend().gui_open(parent) } {
                self.host.detach_view(self.id());
                return kResultFalse;
            }
            // If `removed()` ran re-entrantly during `gui_open(parent)`, its
            // `gui_close()` could not enter `PluginCell` while `gui_open` still
            // held it. Close the editor now (unless another view has since
            // attached to `self.host`) before returning `kResultFalse` so the
            // editor is not leaked open on a dead parent.
            if !self.host.is_attached_view(self.id()) {
                if !self.host.has_attached_view() {
                    self.host.backend().gui_close();
                }
                return kResultFalse;
            }
            self.attached.store(true, Ordering::Release);
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            // SAFETY: Native attachment succeeded and `parent` stays live until `removed()`.
            unsafe {
                self.start_editor_timer(parent);
            }
            kResultOk
        })
    }

    unsafe fn removed(&self) -> tresult {
        com_teardown(&self.host.com_latch, "removed", kInternalError, || {
            self.detach();
            kResultOk
        })
    }

    unsafe fn onWheel(&self, distance: f32) -> tresult {
        com_guard(&self.host.com_latch, "onWheel", kInternalError, || {
            // `IPlugView::onWheel` carries no pointer coordinates. Only return
            // `kResultTrue` when the editor explicitly reports consuming the
            // wheel over an active scrollable target; returning `kResultFalse`
            // lets the host scroll and prevents double delivery with native
            // window scroll events.
            if distance.is_finite()
                && distance != 0.0
                && self.attached.load(Ordering::Acquire)
                && self.host.is_current_view(self.id())
                && self
                    .host
                    .backend()
                    .gui_view_event(HostViewEvent::Wheel(distance))
            {
                kResultTrue
            } else {
                kResultFalse
            }
        })
    }

    unsafe fn onKeyDown(&self, key: char16, code: int16, modifiers: int16) -> tresult {
        com_guard(&self.host.com_latch, "onKeyDown", kInternalError, || {
            self.dispatch_host_key(key, code, modifiers, true)
        })
    }

    unsafe fn onKeyUp(&self, key: char16, code: int16, modifiers: int16) -> tresult {
        com_guard(&self.host.com_latch, "onKeyUp", kInternalError, || {
            self.dispatch_host_key(key, code, modifiers, false)
        })
    }

    unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
        com_guard(&self.host.com_latch, "getSize", kInternalError, || {
            // SAFETY: The host passes `size` as null or a writable `ViewRect`; `as_mut` maps null to
            // `None`.
            let Some(r) = (unsafe { size.as_mut() }) else {
                return kResultFalse;
            };
            let (w, h) = self.host.backend().gui_get_size();
            *r = view_rect_from_size(w, h);
            kResultOk
        })
    }

    unsafe fn onSize(&self, size: *mut ViewRect) -> tresult {
        com_guard(&self.host.com_latch, "onSize", kInternalError, || {
            // SAFETY: The host passes `size` as null or a readable `ViewRect`; `as_ref` maps null to
            // `None`.
            if let Some(r) = unsafe { size.as_ref() } {
                match view_rect_extent(r) {
                    ViewRectExtent::Inverted => return kInvalidArgument,
                    ViewRectExtent::Empty => {}
                    ViewRectExtent::Positive(w, h) => {
                        let backend = self.host.backend();
                        #[cfg(target_os = "linux")]
                        let wayland = self.is_wayland_attached();
                        #[cfg(not(target_os = "linux"))]
                        let wayland = false;
                        if wayland {
                            backend.gui_wayland_set_sync(true);
                        }
                        backend.gui_set_size(w, h);
                        if wayland {
                            backend.gui_on_fd();
                            backend.gui_wayland_set_sync(false);
                        }
                    }
                }
            }
            kResultOk
        })
    }

    unsafe fn onFocus(&self, state: TBool) -> tresult {
        com_guard(&self.host.com_latch, "onFocus", kInternalError, || {
            if self.attached.load(Ordering::Acquire) && self.host.is_current_view(self.id()) {
                let _ = self
                    .host
                    .backend()
                    .gui_view_event(HostViewEvent::Focus(state != 0));
            }
            kResultOk
        })
    }

    unsafe fn setFrame(&self, frame: *mut IPlugFrame) -> tresult {
        if frame.is_null() {
            // Clearing always runs, latched or not, so the frame reference
            // (and the cycle through it) is let go.
            return com_teardown(&self.host.com_latch, "setFrame", kInternalError, || {
                self.clear_frame();
                kResultOk
            });
        }
        com_guard(&self.host.com_latch, "setFrame", kInternalError, || {
            // SAFETY: The host passes `frame` as a live `IPlugFrame`; `retain` takes our own
            // reference.
            self.set_frame(unsafe { retain(frame) });
            kResultOk
        })
    }

    unsafe fn canResize(&self) -> tresult {
        com_guard(&self.host.com_latch, "canResize", kInternalError, || {
            if self.host.backend().gui_can_resize() {
                kResultOk
            } else {
                kResultFalse
            }
        })
    }

    unsafe fn checkSizeConstraint(&self, rect: *mut ViewRect) -> tresult {
        com_guard(
            &self.host.com_latch,
            "checkSizeConstraint",
            kInternalError,
            || {
                // SAFETY: The host passes `rect` as null or a read-write `ViewRect`; `as_mut` maps null to
                // `None`.
                if let Some(r) = unsafe { rect.as_mut() } {
                    match view_rect_extent(r) {
                        ViewRectExtent::Inverted => return kInvalidArgument,
                        ViewRectExtent::Empty => {}
                        ViewRectExtent::Positive(w, h) => {
                            let (cw, ch) = self.host.backend().gui_check_size_constraint(w, h);
                            apply_constrained_extent(r, cw, ch);
                        }
                    }
                }
                kResultOk
            },
        )
    }
}

impl IPlugViewContentScaleSupportTrait for View {
    unsafe fn setContentScaleFactor(&self, factor: ScaleFactor) -> tresult {
        com_guard(
            &self.host.com_latch,
            "setContentScaleFactor",
            kInternalError,
            || {
                if cfg!(target_os = "macos") {
                    return kResultFalse;
                }
                #[cfg(target_os = "linux")]
                if self.is_wayland_attached() {
                    return kResultFalse;
                }
                let factor = f64::from(factor);
                if !factor.is_finite() || factor <= 0.0 {
                    return kInvalidArgument;
                }
                self.host.backend().gui_set_content_scale(factor);
                kResultOk
            },
        )
    }
}

impl IParameterFinderTrait for View {
    unsafe fn findParameter(
        &self,
        x_pos: int32,
        y_pos: int32,
        result_tag: *mut ParamID,
    ) -> tresult {
        com_guard(
            &self.host.com_latch,
            "findParameter",
            kInternalError,
            || {
                // SAFETY: The host passes `result_tag` as null or a writable `ParamID`; `as_mut` maps null
                // to `None`.
                let Some(out) = (unsafe { result_tag.as_mut() }) else {
                    return kInvalidArgument;
                };
                if let Some(id) = self.host.backend().gui_param_at(x_pos, y_pos) {
                    *out = id;
                    kResultOk
                } else {
                    kResultFalse
                }
            },
        )
    }
}

impl View {
    fn dispatch_host_key(
        &self,
        key: char16,
        code: int16,
        modifiers: int16,
        pressed: bool,
    ) -> tresult {
        if !self.attached.load(Ordering::Acquire) || !self.host.is_current_view(self.id()) {
            return kResultFalse;
        }
        let event = vst3_key_to_host_event(key, code, modifiers, pressed);
        if self.host.backend().gui_on_key(event) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

fn vst3_key_to_host_event(
    key: char16,
    code: int16,
    modifiers: int16,
    pressed: bool,
) -> HostKeyEvent {
    let character = char::from_u32(u32::from(key)).filter(|&c| c != '\0');
    let virtual_key = vst3_virtual_key(code).or(match character {
        Some(' ') => Some(HostVirtualKey::Space),
        Some('\r' | '\n') => Some(HostVirtualKey::Return),
        Some('\t') => Some(HostVirtualKey::Tab),
        Some('\u{0008}') => Some(HostVirtualKey::Backspace),
        Some('\u{001B}') => Some(HostVirtualKey::Escape),
        Some('\u{007F}') => Some(HostVirtualKey::Delete),
        _ => None,
    });
    let mods = i32::from(modifiers);
    let modifiers = HostKeyModifiers {
        shift: (mods & (KeyModifier_::kShiftKey as i32)) != 0,
        alt: (mods & (KeyModifier_::kAlternateKey as i32)) != 0,
        ctrl: (mods & (KeyModifier_::kControlKey as i32)) != 0,
        command: (mods & (KeyModifier_::kCommandKey as i32)) != 0,
    };
    HostKeyEvent {
        character,
        virtual_key,
        modifiers,
        pressed,
    }
}

fn vst3_virtual_key(code: int16) -> Option<HostVirtualKey> {
    if code <= 0 {
        return None;
    }
    #[allow(
        clippy::cast_lossless,
        clippy::cast_sign_loss,
        reason = "Steinberg::VirtualKeyCodes is i32 on MSVC and u32 on Unix; `code > 0` checked above"
    )]
    let code = code as VirtualKeyCodes;
    Some(match code {
        VirtualKeyCodes_::KEY_BACK => HostVirtualKey::Backspace,
        VirtualKeyCodes_::KEY_TAB => HostVirtualKey::Tab,
        VirtualKeyCodes_::KEY_CLEAR => HostVirtualKey::Clear,
        VirtualKeyCodes_::KEY_RETURN => HostVirtualKey::Return,
        VirtualKeyCodes_::KEY_PAUSE => HostVirtualKey::Pause,
        VirtualKeyCodes_::KEY_ESCAPE => HostVirtualKey::Escape,
        VirtualKeyCodes_::KEY_SPACE => HostVirtualKey::Space,
        VirtualKeyCodes_::KEY_END => HostVirtualKey::End,
        VirtualKeyCodes_::KEY_HOME => HostVirtualKey::Home,
        VirtualKeyCodes_::KEY_LEFT => HostVirtualKey::Left,
        VirtualKeyCodes_::KEY_UP => HostVirtualKey::Up,
        VirtualKeyCodes_::KEY_RIGHT => HostVirtualKey::Right,
        VirtualKeyCodes_::KEY_DOWN => HostVirtualKey::Down,
        VirtualKeyCodes_::KEY_PAGEUP => HostVirtualKey::PageUp,
        VirtualKeyCodes_::KEY_PAGEDOWN => HostVirtualKey::PageDown,
        VirtualKeyCodes_::KEY_ENTER => HostVirtualKey::Enter,
        VirtualKeyCodes_::KEY_INSERT => HostVirtualKey::Insert,
        VirtualKeyCodes_::KEY_DELETE => HostVirtualKey::Delete,
        VirtualKeyCodes_::KEY_F1 => HostVirtualKey::F1,
        VirtualKeyCodes_::KEY_F2 => HostVirtualKey::F2,
        VirtualKeyCodes_::KEY_F3 => HostVirtualKey::F3,
        VirtualKeyCodes_::KEY_F4 => HostVirtualKey::F4,
        VirtualKeyCodes_::KEY_F5 => HostVirtualKey::F5,
        VirtualKeyCodes_::KEY_F6 => HostVirtualKey::F6,
        VirtualKeyCodes_::KEY_F7 => HostVirtualKey::F7,
        VirtualKeyCodes_::KEY_F8 => HostVirtualKey::F8,
        VirtualKeyCodes_::KEY_F9 => HostVirtualKey::F9,
        VirtualKeyCodes_::KEY_F10 => HostVirtualKey::F10,
        VirtualKeyCodes_::KEY_F11 => HostVirtualKey::F11,
        VirtualKeyCodes_::KEY_F12 => HostVirtualKey::F12,
        _ => return None,
    })
}

#[cfg(test)]
mod key_tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use vst3::Steinberg::IPlugViewTrait;

    use super::*;
    use crate::backend::{PluginDescriptor, Vst3Backend, Vst3FactoryBackend};
    use crate::com::Registration;

    struct KeyRecordingBackend {
        consume: Arc<AtomicBool>,
        seen: Arc<Mutex<Vec<HostKeyEvent>>>,
    }

    impl Vst3Backend for KeyRecordingBackend {
        fn gui_has_editor(&self) -> bool {
            true
        }

        fn gui_on_key(&self, event: HostKeyEvent) -> bool {
            self.seen.lock().unwrap().push(event);
            self.consume.load(Ordering::SeqCst)
        }
    }

    struct KeyTestFactory {
        consume: Arc<AtomicBool>,
        seen: Arc<Mutex<Vec<HostKeyEvent>>>,
    }

    impl Vst3FactoryBackend for KeyTestFactory {
        fn create(&self, _host: &moose_core::info::HostIdentity) -> Option<Box<dyn Vst3Backend>> {
            Some(Box::new(KeyRecordingBackend {
                consume: Arc::clone(&self.consume),
                seen: Arc::clone(&self.seen),
            }))
        }

        fn layout_bus_channels(&self, _layout: u32, _is_output: bool, _bus: u32) -> u32 {
            0
        }
    }

    #[test]
    fn on_key_down_and_up_forward_to_attached_view_and_map_return_status() {
        let consume = Arc::new(AtomicBool::new(true));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let reg: &'static Registration = Box::leak(Box::new(Registration {
            desc: PluginDescriptor::default(),
            factory: Box::new(KeyTestFactory {
                consume: Arc::clone(&consume),
                seen: Arc::clone(&seen),
            }),
            params: Vec::new(),
        }));
        let host = Host::new(reg, None, None).expect("host");
        let raw_view = View::create(&host);
        assert!(!raw_view.is_null());
        // SAFETY: `View::create` returns a live `ComPtr<IPlugView>` with refcount 1.
        let view = unsafe { ComPtr::from_raw(raw_view).expect("com ptr") };

        // Detached view must decline keys without forwarding.
        assert_eq!(
            // SAFETY: `view` is a live COM object.
            unsafe { view.onKeyDown(u16::from(b' '), VirtualKeyCodes_::KEY_SPACE as i16, 0) },
            kResultFalse
        );
        assert!(seen.lock().unwrap().is_empty());

        // Attach with native platform handle.
        let mut fake_parent: u8 = 0;
        let plat = platform_type().expect("platform");
        assert_eq!(
            // SAFETY: `fake_parent` is non-null and `plat` is a static NUL-terminated FIDString.
            unsafe { view.attached((&raw mut fake_parent).cast(), plat.as_ptr()) },
            kResultOk
        );

        let mods = (KeyModifier_::kShiftKey | KeyModifier_::kControlKey) as i16;
        assert_eq!(
            // SAFETY: `view` is attached and live.
            unsafe { view.onKeyDown(u16::from(b' '), VirtualKeyCodes_::KEY_SPACE as i16, mods) },
            kResultOk
        );
        assert_eq!(
            // SAFETY: `view` is attached and live.
            unsafe { view.onKeyUp(u16::from(b' '), VirtualKeyCodes_::KEY_SPACE as i16, mods) },
            kResultOk
        );

        // Declined keys must return `kResultFalse` so the host keeps them.
        consume.store(false, Ordering::SeqCst);
        assert_eq!(
            // SAFETY: `view` is attached and live.
            unsafe { view.onKeyDown(u16::from(b'a'), 0, KeyModifier_::kAlternateKey as i16) },
            kResultFalse
        );

        assert_eq!(
            // SAFETY: Detach cleanly before dropping view.
            unsafe { view.removed() },
            kResultOk
        );

        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[0],
            HostKeyEvent {
                character: Some(' '),
                virtual_key: Some(HostVirtualKey::Space),
                modifiers: HostKeyModifiers {
                    shift: true,
                    alt: false,
                    ctrl: true,
                    command: false,
                },
                pressed: true,
            }
        );
        assert_eq!(
            events[1],
            HostKeyEvent {
                character: Some(' '),
                virtual_key: Some(HostVirtualKey::Space),
                modifiers: HostKeyModifiers {
                    shift: true,
                    alt: false,
                    ctrl: true,
                    command: false,
                },
                pressed: false,
            }
        );
        assert_eq!(
            events[2],
            HostKeyEvent {
                character: Some('a'),
                virtual_key: None,
                modifiers: HostKeyModifiers {
                    shift: false,
                    alt: true,
                    ctrl: false,
                    command: false,
                },
                pressed: true,
            }
        );
    }

    #[test]
    fn ascii_space_with_zero_vkey_maps_to_virtual_space() {
        let ev = vst3_key_to_host_event(u16::from(b' '), 0, 0, true);
        assert_eq!(ev.character, Some(' '));
        assert_eq!(ev.virtual_key, Some(HostVirtualKey::Space));
    }

    #[test]
    fn on_wheel_consume_vs_passthrough_and_on_focus_forwarding() {
        struct ViewEventBackend {
            events: Arc<Mutex<Vec<HostViewEvent>>>,
            scrollable_hit: Arc<AtomicBool>,
        }

        impl Vst3Backend for ViewEventBackend {
            fn gui_has_editor(&self) -> bool {
                true
            }

            fn gui_view_event(&self, event: HostViewEvent) -> bool {
                self.events.lock().unwrap().push(event);
                match event {
                    HostViewEvent::Wheel(_) => self.scrollable_hit.load(Ordering::SeqCst),
                    HostViewEvent::Focus(_) => true,
                    _ => false,
                }
            }
        }

        struct ViewEventFactory {
            events: Arc<Mutex<Vec<HostViewEvent>>>,
            scrollable_hit: Arc<AtomicBool>,
        }

        impl Vst3FactoryBackend for ViewEventFactory {
            fn create(
                &self,
                _host: &moose_core::info::HostIdentity,
            ) -> Option<Box<dyn Vst3Backend>> {
                Some(Box::new(ViewEventBackend {
                    events: Arc::clone(&self.events),
                    scrollable_hit: Arc::clone(&self.scrollable_hit),
                }))
            }

            fn layout_bus_channels(&self, _layout: u32, _is_output: bool, _bus: u32) -> u32 {
                0
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let scrollable_hit = Arc::new(AtomicBool::new(false));
        let reg: &'static Registration = Box::leak(Box::new(Registration {
            desc: PluginDescriptor::default(),
            factory: Box::new(ViewEventFactory {
                events: Arc::clone(&events),
                scrollable_hit: Arc::clone(&scrollable_hit),
            }),
            params: Vec::new(),
        }));
        let host = Host::new(reg, None, None).expect("host");
        assert!(!host.backend().gui_uses_native_view());

        let view_ptr = View::create(&host);
        assert!(!view_ptr.is_null());
        // SAFETY: `View::create` returned a live owned `IPlugView` pointer.
        let view = unsafe { ComPtr::from_raw(view_ptr).unwrap() };

        // Detached: neither wheel nor focus is dispatched.
        // SAFETY: `view` is live.
        unsafe {
            assert_eq!(view.onWheel(1.0), kResultFalse);
            assert_eq!(view.onFocus(1), kResultOk);
        }
        assert!(events.lock().unwrap().is_empty());

        let mut fake_parent: u8 = 0;
        let plat = platform_type().expect("platform");
        assert_eq!(
            // SAFETY: `fake_parent` is non-null and `plat` is a static NUL-terminated FIDString.
            unsafe { view.attached((&raw mut fake_parent).cast(), plat.as_ptr()) },
            kResultOk
        );

        // SAFETY: `view` is attached and live throughout these calls.
        unsafe {
            // No scrollable target under pointer -> pass through (`kResultFalse`) to DAW.
            assert_eq!(view.onWheel(0.5), kResultFalse);
            // Active pointer over scrollable target -> consume (`kResultTrue`).
            scrollable_hit.store(true, Ordering::SeqCst);
            assert_eq!(view.onWheel(-1.5), kResultTrue);
            // Non-finite and zero wheel values are rejected before reaching the editor.
            assert_eq!(view.onWheel(0.0), kResultFalse);
            assert_eq!(view.onWheel(f32::NAN), kResultFalse);
            assert_eq!(view.onWheel(f32::INFINITY), kResultFalse);
            // Focus gain / loss forwarded cleanly.
            assert_eq!(view.onFocus(1), kResultOk);
            assert_eq!(view.onFocus(0), kResultOk);
            assert_eq!(view.removed(), kResultOk);
        }

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                HostViewEvent::Wheel(0.5),
                HostViewEvent::Wheel(-1.5),
                HostViewEvent::Focus(true),
                HostViewEvent::Focus(false),
            ]
        );
    }

    #[test]
    fn view_rect_math_saturates_extremes_and_rejects_inverted_rects() {
        struct RectBackend {
            reported_size: (u32, u32),
            sized: Arc<Mutex<Vec<(u32, u32)>>>,
            constrained: Arc<Mutex<Vec<(u32, u32)>>>,
        }

        impl Vst3Backend for RectBackend {
            fn gui_has_editor(&self) -> bool {
                true
            }

            fn gui_get_size(&self) -> (u32, u32) {
                self.reported_size
            }

            fn gui_set_size(&self, w: u32, h: u32) {
                self.sized.lock().unwrap().push((w, h));
            }

            fn gui_check_size_constraint(&self, w: u32, h: u32) -> (u32, u32) {
                self.constrained.lock().unwrap().push((w, h));
                (w, h)
            }
        }

        struct RectFactory {
            reported_size: (u32, u32),
            sized: Arc<Mutex<Vec<(u32, u32)>>>,
            constrained: Arc<Mutex<Vec<(u32, u32)>>>,
        }

        impl Vst3FactoryBackend for RectFactory {
            fn create(
                &self,
                _host: &moose_core::info::HostIdentity,
            ) -> Option<Box<dyn Vst3Backend>> {
                Some(Box::new(RectBackend {
                    reported_size: self.reported_size,
                    sized: Arc::clone(&self.sized),
                    constrained: Arc::clone(&self.constrained),
                }))
            }

            fn layout_bus_channels(&self, _layout: u32, _is_output: bool, _bus: u32) -> u32 {
                0
            }
        }

        let sized = Arc::new(Mutex::new(Vec::new()));
        let constrained = Arc::new(Mutex::new(Vec::new()));
        let reg: &'static Registration = Box::leak(Box::new(Registration {
            desc: PluginDescriptor::default(),
            factory: Box::new(RectFactory {
                reported_size: (u32::MAX, u32::MAX),
                sized: Arc::clone(&sized),
                constrained: Arc::clone(&constrained),
            }),
            params: Vec::new(),
        }));
        let host = Host::new(reg, None, None).expect("host");
        let view_ptr = View::create(&host);
        assert!(!view_ptr.is_null());
        // SAFETY: `View::create` returned a live owned `IPlugView` pointer.
        let view = unsafe { ComPtr::from_raw(view_ptr).unwrap() };

        // SAFETY: All `ViewRect` locals are live for the duration of each call.
        unsafe {
            // `getSize` saturates `u32::MAX` to `i32::MAX` instead of wrapping negative.
            let mut got = ViewRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            assert_eq!(view.getSize(&raw mut got), kResultOk);
            assert_eq!(
                (got.left, got.top, got.right, got.bottom),
                (0, 0, i32::MAX, i32::MAX)
            );

            // Extreme `i32::MIN..=i32::MAX` span computes full `u32::MAX` extent without overflow.
            let mut extreme = ViewRect {
                left: i32::MIN,
                top: i32::MIN,
                right: i32::MAX,
                bottom: i32::MAX,
            };
            assert_eq!(view.onSize(&raw mut extreme), kResultOk);
            assert_eq!(view.checkSizeConstraint(&raw mut extreme), kResultOk);
            assert_eq!((extreme.right, extreme.bottom), (i32::MAX, i32::MAX));

            // Output saturation when `left + constrained_width > i32::MAX`.
            let mut high_origin = ViewRect {
                left: i32::MAX - 10,
                top: i32::MAX - 5,
                right: i32::MAX,
                bottom: i32::MAX,
            };
            assert_eq!(view.checkSizeConstraint(&raw mut high_origin), kResultOk);
            assert_eq!(
                (high_origin.right, high_origin.bottom),
                (i32::MAX, i32::MAX)
            );

            // Inverted rects (`right < left` or `bottom < top`) are rejected and left untouched.
            let mut inv_x = ViewRect {
                left: 100,
                top: 10,
                right: 50,
                bottom: 200,
            };
            assert_eq!(view.onSize(&raw mut inv_x), kInvalidArgument);
            assert_eq!(view.checkSizeConstraint(&raw mut inv_x), kInvalidArgument);
            assert_eq!((inv_x.left, inv_x.right), (100, 50));

            let mut inv_y = ViewRect {
                left: 10,
                top: i32::MAX,
                right: 200,
                bottom: i32::MIN,
            };
            assert_eq!(view.onSize(&raw mut inv_y), kInvalidArgument);
            assert_eq!(view.checkSizeConstraint(&raw mut inv_y), kInvalidArgument);
            assert_eq!((inv_y.top, inv_y.bottom), (i32::MAX, i32::MIN));
        }

        assert_eq!(*sized.lock().unwrap(), vec![(u32::MAX, u32::MAX)]);
        assert_eq!(
            *constrained.lock().unwrap(),
            vec![(u32::MAX, u32::MAX), (10, 5)]
        );
    }

    #[test]
    fn native_attached_rejects_double_attach_until_removed() {
        use std::sync::atomic::AtomicUsize;

        struct AttachCountBackend {
            opens: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
        }

        impl Vst3Backend for AttachCountBackend {
            fn gui_has_editor(&self) -> bool {
                true
            }

            unsafe fn gui_open(&self, _parent: *mut c_void) -> bool {
                self.opens.fetch_add(1, Ordering::SeqCst);
                true
            }

            fn gui_close(&self) {
                self.closes.fetch_add(1, Ordering::SeqCst);
            }
        }

        struct AttachCountFactory {
            opens: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
        }

        impl Vst3FactoryBackend for AttachCountFactory {
            fn create(
                &self,
                _host: &moose_core::info::HostIdentity,
            ) -> Option<Box<dyn Vst3Backend>> {
                Some(Box::new(AttachCountBackend {
                    opens: Arc::clone(&self.opens),
                    closes: Arc::clone(&self.closes),
                }))
            }
        }

        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let reg: &'static Registration = Box::leak(Box::new(Registration {
            desc: PluginDescriptor::default(),
            factory: Box::new(AttachCountFactory {
                opens: Arc::clone(&opens),
                closes: Arc::clone(&closes),
            }),
            params: Vec::new(),
        }));
        let host = Host::new(reg, None, None).expect("host");
        let raw_view = View::create(&host);
        assert!(!raw_view.is_null());
        // SAFETY: `View::create` returns a live `ComPtr<IPlugView>` with refcount 1.
        let view = unsafe { ComPtr::from_raw(raw_view).expect("com ptr") };

        let mut fake_parent: u8 = 0;
        let plat = platform_type().expect("platform");
        // SAFETY: `fake_parent` is non-null and `plat` is a static NUL-terminated FIDString.
        unsafe {
            assert_eq!(
                view.attached((&raw mut fake_parent).cast(), plat.as_ptr()),
                kResultOk
            );
            assert_eq!(opens.load(Ordering::SeqCst), 1);

            // Second attach without `removed()` must be rejected without calling `gui_open`.
            assert_eq!(
                view.attached((&raw mut fake_parent).cast(), plat.as_ptr()),
                kResultFalse,
                "double native attached() without removed() must fail"
            );
            assert_eq!(
                opens.load(Ordering::SeqCst),
                1,
                "double native attached() must not double-open the editor"
            );

            // Detaching and re-attaching must still work cleanly.
            assert_eq!(view.removed(), kResultOk);
            assert_eq!(closes.load(Ordering::SeqCst), 1);
            assert_eq!(
                view.attached((&raw mut fake_parent).cast(), plat.as_ptr()),
                kResultOk
            );
            assert_eq!(opens.load(Ordering::SeqCst), 2);
            assert_eq!(view.removed(), kResultOk);
            assert_eq!(closes.load(Ordering::SeqCst), 2);
        }
    }
}

#[cfg(test)]
mod resize_contract_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use moose_core::editor::{Editor, PluginContext, RawWindowHandle};
    use vst3::Steinberg::{IPlugFrameTrait, IPlugViewTrait};

    use super::*;
    use crate::backend::{PluginDescriptor, Vst3Backend, Vst3FactoryBackend};
    use crate::com::Registration;
    use crate::gui::editor_context;
    use crate::host_value_fixture::TestPlugin;
    use crate::instance::Vst3Instance;

    #[derive(Clone, Copy)]
    enum FrameMode {
        SilentOk,
        SilentOkWithGetSize,
        SyncEcho(u32, u32),
        SyncEchoThenGetSize(u32, u32),
        RejectWithGetSize,
    }

    struct MockResizeFrame {
        mode: Mutex<FrameMode>,
        resize_calls: AtomicUsize,
        reentrant_get_size: Mutex<Option<(u32, u32)>>,
    }

    impl Class for MockResizeFrame {
        type Interfaces = (IPlugFrame,);
    }

    impl IPlugFrameTrait for MockResizeFrame {
        unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
            self.resize_calls.fetch_add(1, Ordering::SeqCst);
            let mode = *self.mode.lock().unwrap();
            // SAFETY: `view` is our live `View` and `new_size` is a live `ViewRect`.
            let Some(view_ref) = (unsafe { vst3::ComRef::<IPlugView>::from_raw(view) }) else {
                return kResultFalse;
            };
            let _ = new_size;
            let read_size = || {
                let mut got = ViewRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                // SAFETY: `view_ref` is live and `got` is a local writable rect.
                assert_eq!(unsafe { view_ref.getSize(&raw mut got) }, kResultOk);
                ((got.right - got.left) as u32, (got.bottom - got.top) as u32)
            };
            match mode {
                FrameMode::SilentOk => kResultOk,
                FrameMode::SilentOkWithGetSize => {
                    *self.reentrant_get_size.lock().unwrap() = Some(read_size());
                    kResultOk
                }
                FrameMode::SyncEcho(ew, eh) => {
                    let mut echo = view_rect_from_size(ew, eh);
                    // SAFETY: `view_ref` is live and `echo` is a local rect.
                    assert_eq!(unsafe { view_ref.onSize(&raw mut echo) }, kResultOk);
                    kResultOk
                }
                FrameMode::SyncEchoThenGetSize(ew, eh) => {
                    let mut echo = view_rect_from_size(ew, eh);
                    // SAFETY: `view_ref` is live and `echo` is a local rect.
                    assert_eq!(unsafe { view_ref.onSize(&raw mut echo) }, kResultOk);
                    *self.reentrant_get_size.lock().unwrap() = Some(read_size());
                    kResultOk
                }
                FrameMode::RejectWithGetSize => {
                    *self.reentrant_get_size.lock().unwrap() = Some(read_size());
                    kResultFalse
                }
            }
        }
    }

    struct ProbeEditor {
        size: (u32, u32),
        open: bool,
        set_size_log: Arc<Mutex<Vec<(u32, u32)>>>,
    }

    impl Editor for ProbeEditor {
        fn size(&self) -> (u32, u32) {
            self.size
        }

        fn can_resize(&self) -> bool {
            true
        }

        fn min_size(&self) -> (u32, u32) {
            (200, 150)
        }

        fn max_size(&self) -> (u32, u32) {
            (2000, 1500)
        }

        fn set_size(&mut self, width: u32, height: u32) -> bool {
            self.size = (width, height);
            self.set_size_log.lock().unwrap().push((width, height));
            true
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
    }

    struct SharedBackend(Arc<Vst3Instance<TestPlugin>>);

    impl Vst3Backend for SharedBackend {
        fn bind_host(
            &self,
            host: std::sync::Weak<crate::com::Host>,
            wakes: std::sync::Weak<crate::com::HostWakes>,
        ) {
            Vst3Backend::bind_host(self.0.as_ref(), host, wakes);
        }

        fn gui_has_editor(&self) -> bool {
            self.0.gui_has_editor_impl()
        }

        fn gui_get_size(&self) -> (u32, u32) {
            self.0.gui_get_size_impl()
        }

        unsafe fn gui_open(&self, parent: *mut c_void) -> bool {
            self.0.gui_open_impl(parent)
        }

        fn gui_close(&self) {
            self.0.gui_close_impl();
        }

        fn gui_set_content_scale(&self, scale: f64) {
            self.0.gui_set_content_scale_impl(scale);
        }

        fn gui_can_resize(&self) -> bool {
            self.0.gui_can_resize_impl()
        }

        fn gui_check_size_constraint(&self, w: u32, h: u32) -> (u32, u32) {
            self.0.gui_check_size_constraint_impl(w, h)
        }

        fn gui_set_size(&self, w: u32, h: u32) {
            self.0.gui_set_size_impl(w, h);
        }

        fn gui_viewport(&self) -> Option<&moose_core::editor::EditorViewportCoordinator> {
            Some(&self.0.scale)
        }

        fn gui_adopt_resize_if_unacked(&self, w: u32, h: u32, seq_before: u64) {
            self.0.gui_adopt_resize_if_unacked_impl(w, h, seq_before);
        }

        fn drain_host_queue(&self) {
            self.0.drain_host_queue_impl();
        }

        fn close_host_queue(&self) {
            Vst3Backend::close_host_queue(self.0.as_ref());
        }
    }

    struct SharedFactory(Arc<Vst3Instance<TestPlugin>>);

    impl Vst3FactoryBackend for SharedFactory {
        fn create(&self, _host: &moose_core::info::HostIdentity) -> Option<Box<dyn Vst3Backend>> {
            Some(Box::new(SharedBackend(Arc::clone(&self.0))))
        }
    }

    struct ResizeHarness {
        inst: Arc<Vst3Instance<TestPlugin>>,
        set_size_log: Arc<Mutex<Vec<(u32, u32)>>>,
        view: ComPtr<IPlugView>,
        frame: ComWrapper<MockResizeFrame>,
        _host: Arc<Host>,
    }

    impl ResizeHarness {
        fn new() -> Self {
            let set_size_log = Arc::new(Mutex::new(Vec::new()));
            let inst = Arc::new(
                Vst3Instance::<TestPlugin>::create(crate::lifecycle::vst3_test_host())
                    .expect("create"),
            );
            inst.gui.enter().editor = Some(Box::new(ProbeEditor {
                size: (640, 480),
                open: true,
                set_size_log: Arc::clone(&set_size_log),
            }));
            inst.store_phys_size(640, 480);

            let reg: &'static Registration = Box::leak(Box::new(Registration {
                desc: PluginDescriptor::default(),
                factory: Box::new(SharedFactory(Arc::clone(&inst))),
                params: Vec::new(),
            }));
            let host = Host::new(reg, None, None).expect("host");
            let raw_view = View::create(&host);
            assert!(!raw_view.is_null());
            // SAFETY: `View::create` returns a live `ComPtr<IPlugView>` with refcount 1.
            let view = unsafe { ComPtr::from_raw(raw_view).expect("com ptr") };

            let frame = ComWrapper::new(MockResizeFrame {
                mode: Mutex::new(FrameMode::SilentOk),
                resize_calls: AtomicUsize::new(0),
                reentrant_get_size: Mutex::new(None),
            });
            let frame_ptr = frame.as_com_ref::<IPlugFrame>().unwrap().as_ptr();
            // SAFETY: `frame_ptr` is a live `IPlugFrame` retained by `view`.
            assert_eq!(unsafe { view.setFrame(frame_ptr) }, kResultOk);
            Self {
                inst,
                set_size_log,
                view,
                frame,
                _host: host,
            }
        }
    }

    impl Drop for ResizeHarness {
        fn drop(&mut self) {
            // SAFETY: `self.view` is live; passing null clears the retained frame cleanly.
            let res = unsafe { self.view.setFrame(std::ptr::null_mut()) };
            assert_eq!(res, kResultOk);
        }
    }

    #[test]
    fn resize_view_silent_ok_sync_echo_reentry_and_rejection_contracts() {
        let h = ResizeHarness::new();
        let ctx = editor_context(&h.inst);

        // (a) Silent `kResultOk` adopts (960, 720) and updates editor + last_phys_size.
        assert!(ctx.request_resize(960, 720));
        assert_eq!(
            h.inst.gui.enter().editor.as_ref().unwrap().size(),
            (960, 720)
        );
        assert_eq!(h.inst.scale.last_phys_size(), Some((960, 720)));
        assert_eq!(*h.set_size_log.lock().unwrap(), vec![(960, 720)]);

        // (a2) Silent `kResultOk` while `gui` is contended stashes and drains via wake.
        {
            let _held = h.inst.gui.enter();
            assert!(ctx.request_resize(1040, 780));
            assert_eq!(h.inst.scale.peek_pending_resize(), Some((1040, 780)));
        }
        h.inst.drain_host_queue_impl();
        assert_eq!(
            h.inst.gui.enter().editor.as_ref().unwrap().size(),
            (1040, 780)
        );
        assert_eq!(h.inst.scale.last_phys_size(), Some((1040, 780)));

        // (b) Synchronous `onSize` echo inside `resizeView` does not double-apply
        //     or overwrite a host-clamped size.
        h.set_size_log.lock().unwrap().clear();
        *h.frame.mode.lock().unwrap() = FrameMode::SyncEcho(880, 660);
        assert!(ctx.request_resize(1200, 900));
        assert_eq!(
            *h.set_size_log.lock().unwrap(),
            vec![(880, 660)],
            "synchronous onSize echo must apply once and never be overwritten by requested size"
        );
        assert_eq!(
            h.inst.gui.enter().editor.as_ref().unwrap().size(),
            (880, 660)
        );
        assert_eq!(h.inst.scale.last_phys_size(), Some((880, 660)));

        // (b2) Synchronous same-size `onSize` echo also applies exactly once.
        h.set_size_log.lock().unwrap().clear();
        *h.frame.mode.lock().unwrap() = FrameMode::SyncEcho(1000, 750);
        assert!(ctx.request_resize(1000, 750));
        assert_eq!(*h.set_size_log.lock().unwrap(), vec![(1000, 750)]);

        // (c) The SDK requires the last committed rect before onSize,
        //     both with a free and a contended GUI cell.
        *h.frame.mode.lock().unwrap() = FrameMode::SilentOkWithGetSize;
        *h.frame.reentrant_get_size.lock().unwrap() = None;
        assert!(ctx.request_resize(1120, 840));
        assert_eq!(
            *h.frame.reentrant_get_size.lock().unwrap(),
            Some((1000, 750)),
            "getSize must still report the preceding onSize"
        );
        *h.frame.reentrant_get_size.lock().unwrap() = None;
        {
            let _held = h.inst.gui.enter();
            assert!(ctx.request_resize(1160, 870));
            assert_eq!(
                *h.frame.reentrant_get_size.lock().unwrap(),
                Some((1120, 840)),
                "getSize must report the last adopted rect even during re-entry"
            );
        }
        h.inst.drain_host_queue_impl();
        assert_eq!(h.inst.scale.last_phys_size(), Some((1160, 870)));

        // (c2) If host echoes `onSize` BEFORE calling `getSize` inside `resizeView`,
        //      `getSize` reports the host-committed size rather than stale in-flight request.
        *h.frame.mode.lock().unwrap() = FrameMode::SyncEchoThenGetSize(700, 525);
        *h.frame.reentrant_get_size.lock().unwrap() = None;
        assert!(ctx.request_resize(1300, 975));
        assert_eq!(
            *h.frame.reentrant_get_size.lock().unwrap(),
            Some((700, 525))
        );
        assert_eq!(h.inst.scale.last_phys_size(), Some((700, 525)));

        // (d) Rejection leaves the committed rect unchanged throughout.
        h.set_size_log.lock().unwrap().clear();
        *h.frame.mode.lock().unwrap() = FrameMode::RejectWithGetSize;
        *h.frame.reentrant_get_size.lock().unwrap() = None;
        assert!(!ctx.request_resize(1400, 1050));
        assert_eq!(
            *h.frame.reentrant_get_size.lock().unwrap(),
            Some((700, 525))
        );
        assert!(
            h.set_size_log.lock().unwrap().is_empty(),
            "rejected resizeView must not call editor.set_size"
        );
        assert_eq!(
            h.inst.gui.enter().editor.as_ref().unwrap().size(),
            (700, 525)
        );
        assert_eq!(h.inst.scale.last_phys_size(), Some((700, 525)));
        assert_eq!(h.inst.scale.in_flight_request_phys(), None);
    }

    #[test]
    fn query_callbacks_never_reenter_resize_view() {
        let h = ResizeHarness::new();
        h.frame.resize_calls.store(0, Ordering::SeqCst);
        {
            let _held = h.inst.gui.enter();
            h.inst.gui_set_content_scale_impl(2.0);
        }
        let mut rect = view_rect_from_size(800, 600);
        // SAFETY: `h.view` is live and `rect` is a local writable `ViewRect`.
        unsafe {
            assert_eq!(h.view.getSize(&raw mut rect), kResultOk);
            assert_eq!(h.view.checkSizeConstraint(&raw mut rect), kResultOk);
        }
        assert_eq!(
            h.frame.resize_calls.load(Ordering::SeqCst),
            0,
            "getSize and checkSizeConstraint must never re-enter IPlugFrame::resizeView"
        );
        // Querying `getSize`/`checkSizeConstraint` must not consume the pending
        // host scale: draining the host queue afterward still delivers the
        // deferred resize on non-macOS platforms.
        h.inst.drain_host_queue_impl();
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            h.frame.resize_calls.load(Ordering::SeqCst),
            1,
            "deferred host-scale resize must still fire when host queue drains"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(h.frame.resize_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reentrant_removed_during_gui_open_closes_editor_without_leaking() {
        struct ReentrantRemoveEditor {
            view: Arc<Mutex<Option<usize>>>,
            open: Arc<AtomicBool>,
            close_calls: Arc<AtomicUsize>,
        }

        impl Editor for ReentrantRemoveEditor {
            fn size(&self) -> (u32, u32) {
                (640, 480)
            }

            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
                self.open.store(true, Ordering::SeqCst);
                if let Some(raw) = *self.view.lock().unwrap() {
                    // Simulate a host calling `IPlugView::removed()` re-entrantly
                    // while `gui_open_with` holds the real `PluginCell<Vst3Gui>`.
                    // SAFETY: `raw` points to the live `IPlugView` owned by the test.
                    let view =
                        unsafe { vst3::ComRef::<IPlugView>::from_raw(raw as *mut IPlugView) }
                            .expect("live view");
                    // SAFETY: `view` is live for the duration of `open`.
                    assert_eq!(unsafe { view.removed() }, kResultOk);
                }
            }

            fn close(&mut self) {
                self.open.store(false, Ordering::SeqCst);
                self.close_calls.fetch_add(1, Ordering::SeqCst);
            }

            fn is_open(&self) -> bool {
                self.open.load(Ordering::SeqCst)
            }
        }

        let view_slot = Arc::new(Mutex::new(None));
        let open = Arc::new(AtomicBool::new(false));
        let close_calls = Arc::new(AtomicUsize::new(0));
        let inst = Arc::new(
            Vst3Instance::<TestPlugin>::create(crate::lifecycle::vst3_test_host()).expect("create"),
        );
        inst.gui.enter().editor = Some(Box::new(ReentrantRemoveEditor {
            view: Arc::clone(&view_slot),
            open: Arc::clone(&open),
            close_calls: Arc::clone(&close_calls),
        }));

        let reg: &'static Registration = Box::leak(Box::new(Registration {
            desc: PluginDescriptor::default(),
            factory: Box::new(SharedFactory(Arc::clone(&inst))),
            params: Vec::new(),
        }));
        let host = Host::new(reg, None, None).expect("host");
        let raw_view = View::create(&host);
        assert!(!raw_view.is_null());
        // SAFETY: `View::create` returns a live `ComPtr<IPlugView>` with refcount 1.
        let view = unsafe { ComPtr::from_raw(raw_view).expect("com ptr") };
        *view_slot.lock().unwrap() = Some(view.as_ptr() as usize);

        let mut fake_parent: u8 = 0;
        let plat = platform_type().expect("platform");
        // SAFETY: `fake_parent` is non-null and `plat` is a static NUL-terminated FIDString.
        let res = unsafe { view.attached((&raw mut fake_parent).cast(), plat.as_ptr()) };
        assert_eq!(
            res, kResultFalse,
            "attached() must fail when removed() ran re-entrantly during gui_open"
        );
        assert!(
            !open.load(Ordering::SeqCst),
            "editor must be closed (not leaked open) after re-entrant removed() during gui_open"
        );
        assert_eq!(
            close_calls.load(Ordering::SeqCst),
            1,
            "editor.close() must run exactly once after PluginCell is released"
        );
    }
}
