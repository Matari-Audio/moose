//! moose's `Editor` over the window in [`crate::window`].
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use moose_core::editor::{Editor, PluginContext, RawWindowHandle};
use moose_params::Params;
use morf::Ui;
use morf::input::Input;
use morf::scene::{El, Size};

use crate::Bridge;
use crate::platform::{HostScale, ParentWindow};
use crate::window::{self, Requests, Shared, View, lock};

type SharedFontEntry = ((usize, usize), morf::prelude::Font);

/// Parse a static font face once per process and return a cheap handle
/// sharing the underlying bytes, [`morf::prelude::Font::id`], and shaper
/// tables across every editor instance.
///
/// Pass any `include_bytes!` slice (such as `moose_font::JETBRAINS_MONO`).
/// Returns `None` if `bytes` is not a valid TrueType/OpenType face.
#[must_use]
pub fn shared_font(bytes: &'static [u8]) -> Option<morf::prelude::Font> {
    static CACHE: LazyLock<Mutex<Vec<SharedFontEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));
    let key = (bytes.as_ptr() as usize, bytes.len());
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, font)) = cache.iter().find(|(k, _)| *k == key) {
        return Some(font.clone());
    }
    let font = morf::prelude::Font::from_static(bytes).ok()?;
    cache.push((key, font.clone()));
    Some(font)
}

#[cfg(target_os = "linux")]
mod embedded;

type Build<P> = Box<dyn FnMut(&mut Ui, &mut Bridge<P>) -> El + Send>;
type Changed = Box<dyn FnMut() -> bool + Send>;
type FileDrop =
    Box<dyn FnMut(&Ui, morf::prelude::Point, &[std::path::PathBuf], bool) -> bool + Send>;
type Cancel = Box<dyn FnMut(&Ui) + Send>;
type Log = Box<dyn FnMut(&str) + Send>;

/// The model half: the app's build closure and the parameters it binds.
pub(crate) struct Session<P: Params> {
    pub(crate) bridge: Bridge<P>,
    build: Build<P>,
    /// [`MorfEditor::changed`]: model state outside the bridge.
    changed: Option<Changed>,
    file_drop: Option<FileDrop>,
    cancel: Option<Cancel>,
    log: Option<Log>,
    closed: Option<Box<dyn FnMut() + Send>>,
    user_zoom: Option<Box<dyn Fn(Size) -> f64 + Send>>,
    /// The size `build` was designed at, fitted to the window; `None` is
    /// [`MorfEditor::fixed_zoom`].
    design: Option<Size>,
    /// Coalescing flag shared with the host editor waker so rapid bursts of
    /// automation/modulation/indication updates poke `Requests::redraw` once
    /// per frame.
    wake_pending: Arc<AtomicBool>,
    /// Last computed zoom factor, shared with [`Bridge`] for logical context
    /// menu coordinates.
    last_zoom: std::sync::atomic::AtomicU64,
}

impl<P: Params> View for Session<P> {
    fn log(&mut self, line: &str) {
        if let Some(log) = &mut self.log {
            log(line);
        } else {
            eprintln!("{line}");
        }
    }
    fn drop_files(
        &mut self,
        ui: &Ui,
        at: morf::prelude::Point,
        paths: &[std::path::PathBuf],
        dropped: bool,
    ) -> bool {
        self.file_drop
            .as_mut()
            .is_some_and(|f| f(ui, at, paths, dropped))
    }
    fn cancel(&mut self, ui: &Ui) {
        if let Some(f) = &mut self.cancel {
            f(ui);
        }
    }
    fn build(&mut self, ui: &mut Ui, input: &Input) -> El {
        // SeqCst pairs with `install_host_waker`'s SeqCst swap so ARM64 cannot
        // reorder subsequent state reads ahead of clearing `wake_pending`.
        self.wake_pending.swap(false, Ordering::SeqCst);
        let zoom = f64::from_bits(self.last_zoom.load(Ordering::Relaxed));
        self.bridge.set_zoom(zoom);
        self.bridge.pointer = input.pointer;
        let root = (self.build)(ui, &mut self.bridge);
        self.bridge.finish_frame(ui, input);
        root
    }
    fn changed(&mut self) -> bool {
        self.wake_pending.swap(false, Ordering::SeqCst);
        // Both run every tick: the bridge snapshots values as it compares.
        self.bridge.changed() | self.changed.as_mut().is_some_and(|f| f())
    }
    fn zoom(&self, window: Size) -> f64 {
        let fit = self.design.map_or(1.0, |d| {
            if d.width.is_finite()
                && d.width > 0.0
                && d.height.is_finite()
                && d.height > 0.0
                && window.width.is_finite()
                && window.width > 0.0
                && window.height.is_finite()
                && window.height > 0.0
            {
                (window.width / d.width).min(window.height / d.height)
            } else {
                1.0
            }
        });
        let user = self.user_zoom.as_ref().map_or(1.0, |f| f(window));
        let product = fit
            * if user.is_finite() && user > 0.0 {
                user
            } else {
                1.0
            };
        let zoom = if product.is_finite() && product > 0.0 {
            product
        } else {
            1.0
        };
        self.last_zoom.store(zoom.to_bits(), Ordering::Relaxed);
        zoom
    }
    fn request_resize(&mut self, width: u32, height: u32) -> bool {
        self.bridge.request_resize(width, height)
    }
    fn rescaled(&mut self, scale: f64, (width, height): (u32, u32)) {
        if let Some(context) = self.bridge.context() {
            context.window_rescaled(scale);
            // A host that refuses keeps the old pixels; the view still lays
            // out at the new scale, so there's nothing to undo.
            let _ = context.request_resize(width, height);
        }
    }
}

/// A MORF editor for any moose plugin: `build` makes the tree every frame
/// from the retained `Ui` and a [`Bridge`] to the plugin's parameters.
/// State the editor keeps between frames lives in the closure's captures;
/// it and the `Ui` survive a close and reopen.
///
/// The editor redraws when the bridge sees a moose parameter or meter move.
/// Model state outside those -- meters, status, anything in the plugin's own
/// atomics -- must report through [`MorfEditor::changed`], or it only repaints
/// when the mouse moves; `.changed(|| true)` rebuilds every tick.
///
/// A resized window scales the whole tree to fit the `size` it was designed
/// at (`min` of the two axes' ratios, so 1.0 at that size); the spare axis
/// gets the extra room. [`MorfEditor::fixed_zoom`] keeps it at 1.0 instead,
/// so the tree lays out into the new size unscaled.
///
/// ```ignore
/// fn editor(params: Arc<GainParams>) -> Box<dyn Editor> {
///     let ui = Ui::default().font(font);
///     MorfEditor::new(params, ui, (320, 200), |ui, bridge| {
///         bridge.bind(ui, P::Gain, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0))
///     })
///     .resizable((240, 160))
///     // The audio thread sets `dirty` when a meter moves.
///     .changed(move || dirty.swap(false, Ordering::Relaxed))
///     .into_editor()
/// }
/// ```
///
/// # Panics and build profile
///
/// The editor's window callbacks catch panics so a UI bug stays in the UI.
/// That only works when the plugin cdylib unwinds: build it with the
/// workspace's `plugin` profile (`cargo build --profile plugin`), never plain
/// `--release`, whose `panic = "abort"` makes every UI panic abort the DAW.
/// Thread-safe, coalesced wakeup handle for a [`MorfEditor`] window.
///
/// Calling [`EditorWaker::wake`] nudges the currently open window to redraw via
/// [`Requests::redraw`] at most once per frame (coalesced via an atomic flag),
/// and is a cheap no-op while the editor window is closed.
#[derive(Clone, Debug)]
pub struct EditorWaker {
    requests: Arc<Mutex<std::sync::Weak<Requests>>>,
    pending: Arc<AtomicBool>,
}

impl EditorWaker {
    /// Request an immediate redraw of the editor window if one is open and no
    /// wake is already pending.
    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            let requests = self
                .requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .upgrade();
            if let Some(requests) = requests {
                requests.redraw();
            } else {
                self.pending.store(false, Ordering::Release);
            }
        }
    }
}

struct LazyInit<P: Params> {
    make_ui: Box<dyn FnOnce() -> Ui + Send>,
    session: Session<P>,
}

enum SharedState<P: Params> {
    Lazy(Option<Box<LazyInit<P>>>),
    Ready(Arc<Mutex<Shared<Session<P>>>>),
}

pub struct MorfEditor<P: Params> {
    state: SharedState<P>,
    requests: Arc<Requests>,
    active_requests: Arc<Mutex<std::sync::Weak<Requests>>>,
    wake_pending: Arc<AtomicBool>,
    host_wake_epoch: Arc<AtomicU64>,
    keys: Option<window::KeyHook>,
    win32_parent: Option<Box<dyn FnMut(Option<isize>) + Send>>,
    pointer: Option<window::PointerHook>,
    wheel: window::WheelPolicy,
    poll: Option<std::time::Duration>,
    #[cfg(target_os = "linux")]
    x11_hook: Option<window::X11WindowHook>,
    #[cfg(target_os = "linux")]
    x11_requests: Arc<Mutex<std::sync::Weak<Requests>>>,
    params: Arc<P>,
    size: (u32, u32),
    min: Option<(u32, u32)>,
    pub(crate) scale: HostScale,
    window: Option<Handle>,
    #[cfg(target_os = "linux")]
    floating: Option<window::wayland::FloatingWindow>,
    #[cfg(target_os = "linux")]
    embedded: Option<embedded::Embedded>,
}

/// Whole logical points, as the host's window API takes them.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a window is a few thousand points, never negative"
)]
fn points(s: Size) -> (u32, u32) {
    let to_u32 = |v: f64| {
        if v.is_finite() {
            v.round().clamp(0.0, f64::from(u32::MAX)) as u32
        } else {
            0
        }
    };
    (to_u32(s.width), to_u32(s.height))
}

#[cfg(target_os = "linux")]
struct Handle(window::baseview::ThreadedWindow);

#[cfg(not(target_os = "linux"))]
struct Handle(window::baseview::Window);

// SAFETY: `baseview::Window` wraps a native window pointer and is not
// auto-`Send`. moose calls `open`, `set_size`, `window_scale` and `close`
// from one GUI thread, never concurrently, so the window never leaves the
// thread that made it; `Send` is only what `Box<dyn Editor>` asks for.
#[cfg(not(target_os = "linux"))]
#[expect(unsafe_code, reason = "vouches Send for the baseview window alone")]
unsafe impl Send for Handle {}

impl<P: Params> MorfEditor<P> {
    fn from_state(
        params: Arc<P>,
        size: Size,
        wake_pending: Arc<AtomicBool>,
        state: SharedState<P>,
    ) -> Self {
        let requests: Arc<Requests> = Arc::default();
        let active_requests = Arc::new(Mutex::new(Arc::downgrade(&requests)));
        Self {
            state,
            requests,
            active_requests,
            wake_pending,
            host_wake_epoch: Arc::new(AtomicU64::new(0)),
            keys: None,
            win32_parent: None,
            pointer: None,
            wheel: window::WheelPolicy::default(),
            poll: None,
            #[cfg(target_os = "linux")]
            x11_hook: None,
            #[cfg(target_os = "linux")]
            x11_requests: Arc::default(),
            params,
            size: points(size),
            min: None,
            scale: HostScale::default(),
            window: None,
            #[cfg(target_os = "linux")]
            floating: None,
            #[cfg(target_os = "linux")]
            embedded: None,
        }
    }

    fn make_session(
        params: &Arc<P>,
        size: Size,
        wake_pending: &Arc<AtomicBool>,
        build: Build<P>,
    ) -> Session<P> {
        Session {
            bridge: Bridge::new(Arc::clone(params)),
            build,
            changed: None,
            file_drop: None,
            cancel: None,
            log: None,
            closed: None,
            user_zoom: None,
            design: Some(size),
            wake_pending: Arc::clone(wake_pending),
            last_zoom: std::sync::atomic::AtomicU64::new(1.0f64.to_bits()),
        }
    }

    /// A fixed-size editor, `size` logical points.
    pub fn new(
        params: Arc<P>,
        ui: Ui,
        size: impl Into<Size>,
        build: impl FnMut(&mut Ui, &mut Bridge<P>) -> El + Send + 'static,
    ) -> Self {
        let size = size.into();
        let wake_pending = Arc::new(AtomicBool::new(false));
        let session = Self::make_session(&params, size, &wake_pending, Box::new(build));
        let state = SharedState::Ready(Arc::new(Mutex::new(Shared { ui, view: session })));
        Self::from_state(params, size, wake_pending, state)
    }

    /// Like [`Self::new`], but defers constructing the retained [`Ui`] until
    /// the first [`Editor::open`] (or [`Editor::screenshot`]).
    ///
    /// Headless or never-opened plugin instances pay zero `Ui` allocation cost.
    /// Builder hooks (`.resizable`, `.changed`, `.on_close`, etc.) configure
    /// the editor without invoking `make_ui`.
    pub fn new_lazy(
        params: Arc<P>,
        size: impl Into<Size>,
        make_ui: impl FnOnce() -> Ui + Send + 'static,
        build: impl FnMut(&mut Ui, &mut Bridge<P>) -> El + Send + 'static,
    ) -> Self {
        let size = size.into();
        let wake_pending = Arc::new(AtomicBool::new(false));
        let session = Self::make_session(&params, size, &wake_pending, Box::new(build));
        let state = SharedState::Lazy(Some(Box::new(LazyInit {
            make_ui: Box::new(make_ui),
            session,
        })));
        Self::from_state(params, size, wake_pending, state)
    }

    /// Whether the retained [`Ui`] has been constructed yet. Always `true` for
    /// [`Self::new`]; `false` for [`Self::new_lazy`] until the first
    /// [`Editor::open`] or [`Editor::screenshot`].
    #[must_use]
    pub fn is_ui_initialized(&self) -> bool {
        matches!(self.state, SharedState::Ready(_))
    }

    fn ensure_shared(&mut self) -> Arc<Mutex<Shared<Session<P>>>> {
        match &mut self.state {
            SharedState::Ready(shared) => Arc::clone(shared),
            SharedState::Lazy(slot) => {
                let init = slot
                    .take()
                    .expect("lazy MorfEditor state is populated until materialized");
                let ui = (init.make_ui)();
                let shared = Arc::new(Mutex::new(Shared {
                    ui,
                    view: init.session,
                }));
                self.state = SharedState::Ready(Arc::clone(&shared));
                shared
            }
        }
    }

    fn ready_shared(&self) -> Option<&Arc<Mutex<Shared<Session<P>>>>> {
        match &self.state {
            SharedState::Ready(shared) => Some(shared),
            SharedState::Lazy(_) => None,
        }
    }

    fn with_session_mut<R>(&mut self, f: impl FnOnce(&mut Session<P>) -> R) -> R {
        match &mut self.state {
            SharedState::Lazy(slot) => f(&mut slot
                .as_mut()
                .expect("lazy MorfEditor state is populated until materialized")
                .session),
            SharedState::Ready(shared) => f(&mut lock(shared).view),
        }
    }

    /// Let the host resize the window, down to `min` logical points.
    #[must_use]
    pub fn resizable(mut self, min: impl Into<Size>) -> Self {
        self.min = Some(points(min.into()));
        self
    }

    /// Poll `f` every display tick alongside the parameters: `true` means
    /// the model moved (a meter, a status) and the tree rebuilds.
    #[must_use]
    pub fn changed(mut self, f: impl FnMut() -> bool + Send + 'static) -> Self {
        self.with_session_mut(|s| s.changed = Some(Box::new(f)));
        self
    }

    /// Receive window and renderer diagnostics.
    #[must_use]
    pub fn on_log(mut self, f: impl FnMut(&str) + Send + 'static) -> Self {
        self.with_session_mut(|s| s.log = Some(Box::new(f)));
        self
    }

    /// Accept file drags and handle their release at a position in scene units.
    #[must_use]
    pub fn on_files(
        mut self,
        f: impl FnMut(&Ui, morf::prelude::Point, &[std::path::PathBuf], bool) -> bool + Send + 'static,
    ) -> Self {
        self.with_session_mut(|s| s.file_drop = Some(Box::new(f)));
        self
    }

    /// Release app-owned gestures when the native host cancels input.
    #[must_use]
    pub fn on_cancel(mut self, f: impl FnMut(&Ui) + Send + 'static) -> Self {
        self.with_session_mut(|s| s.cancel = Some(Box::new(f)));
        self
    }

    /// Inspect key events before MORF routes them; return true to consume one.
    #[must_use]
    pub fn on_key(
        mut self,
        f: impl FnMut(&Ui, &window::KeyEvent) -> bool + Send + 'static,
    ) -> Self {
        let hook: window::KeyHook = Arc::new(Mutex::new(f));
        self.requests.on_key(Arc::clone(&hook));
        self.keys = Some(hook);
        self
    }

    /// Hide the pointer while the retained UI requests it during a gesture.
    #[must_use]
    pub fn hide_pointer(mut self, f: impl FnMut(&Ui) -> bool + Send + 'static) -> Self {
        self.pointer = Some(Arc::new(Mutex::new(f)));
        self
    }

    /// Observe X11 window creation and cancellation on the native thread.
    /// The callback must not borrow the model or wait for its worker.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn on_x11_window(mut self, f: impl FnMut(Option<u32>) + Send + 'static) -> Self {
        self.x11_hook = Some(Arc::new(Mutex::new(f)));
        self
    }

    /// Configure notch conversion for baseview windows.
    #[must_use]
    pub fn wheel_policy(mut self, policy: window::WheelPolicy) -> Self {
        self.wheel = policy;
        self
    }

    /// Poll [`MorfEditor::changed`] at least this often while the window is
    /// open, for model state that moves without waking the editor. A poll
    /// that finds nothing changed builds and draws nothing, unlike a
    /// repaint deadline (`Ui::repaint_in`), which rebuilds the tree each time.
    #[must_use]
    pub fn poll(mut self, interval: std::time::Duration) -> Self {
        self.poll = Some(interval);
        self
    }

    /// Finish app-owned persistence on close and drop.
    #[must_use]
    pub fn on_close(mut self, f: impl FnMut() + Send + 'static) -> Self {
        self.with_session_mut(|s| s.closed = Some(Box::new(f)));
        self
    }

    /// Multiply fit zoom by an app-controlled factor based on logical window size.
    #[must_use]
    pub fn user_zoom(mut self, f: impl Fn(Size) -> f64 + Send + 'static) -> Self {
        self.with_session_mut(|s| s.user_zoom = Some(Box::new(f)));
        self
    }

    /// Observe the host's Win32 owner while the editor is open.
    /// Native dialogs can borrow it through [`ParentWindow::win32`].
    #[must_use]
    pub fn on_win32_parent(mut self, hook: impl FnMut(Option<isize>) + Send + 'static) -> Self {
        self.win32_parent = Some(Box::new(hook));
        self
    }

    fn publish_win32_parent(&mut self, parent: Option<RawWindowHandle>) {
        let owner = match parent {
            Some(RawWindowHandle::Win32(pointer)) if !pointer.is_null() => Some(pointer as isize),
            Some(_) => return,
            None => None,
        };
        if let Some(hook) = &mut self.win32_parent {
            hook(owner);
        }
    }

    fn reset_requests(&mut self) {
        self.requests = Arc::default();
        *self
            .active_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&self.requests);
        if let Some(keys) = &self.keys {
            self.requests.on_key(Arc::clone(keys));
        }
        if let Some(pointer) = &self.pointer {
            self.requests.on_pointer(Arc::clone(pointer));
        }
        self.requests.set_wheel_policy(self.wheel);
        self.requests.set_poll_interval(self.poll);
        self.wake_pending.store(false, Ordering::Release);
        #[cfg(target_os = "linux")]
        if let Some(hook) = &self.x11_hook {
            let hook = Arc::clone(hook);
            let requests = Arc::downgrade(&self.requests);
            *self
                .x11_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = requests.clone();
            let current = Arc::clone(&self.x11_requests);
            self.requests.on_x11_window(Arc::new(Mutex::new(move |id| {
                let mut callback = hook
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if std::sync::Weak::ptr_eq(
                    &requests,
                    &current
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    callback(id);
                }
            })));
        }
    }

    /// Keep the zoom at 1.0 when the window resizes: the tree lays out into
    /// the new size instead of scaling to fit its design size.
    #[must_use]
    pub fn fixed_zoom(mut self) -> Self {
        self.with_session_mut(|s| s.design = None);
        self
    }

    /// Returns a thread-safe coalesced wakeup handle for this editor.
    ///
    /// Background workers can call [`EditorWaker::wake`] after publishing new
    /// UI state to trigger an immediate redraw without waiting for [`Self::poll`].
    #[must_use]
    pub fn waker(&self) -> EditorWaker {
        EditorWaker {
            requests: Arc::clone(&self.active_requests),
            pending: Arc::clone(&self.wake_pending),
        }
    }

    /// Install a coalesced 0 Hz wakeup callback on the attached host context
    /// so host automation, modulation, and `param-indication` updates nudge
    /// [`Requests::redraw`] without polling.
    fn install_host_waker(&mut self, context: &PluginContext) {
        let wake_epoch = Arc::clone(&self.host_wake_epoch);
        let waker = self.waker();
        if let Some(shared) = self.ready_shared() {
            lock(shared)
                .view
                .bridge
                .set_host_wake_epoch(Some(Arc::clone(&wake_epoch)));
        }
        context.set_editor_waker(Some(Arc::new(move || {
            wake_epoch.fetch_add(1, Ordering::Release);
            waker.wake();
        })));
    }

    fn has_window(&self) -> bool {
        #[cfg(target_os = "linux")]
        let native = self.floating.is_some() || self.embedded.is_some();
        #[cfg(not(target_os = "linux"))]
        let native = false;
        self.window.is_some() || native
    }

    /// Physical size and scale of a native Wayland window, floating or embedded.
    #[cfg(target_os = "linux")]
    fn native_wayland_size(&self) -> Option<((u32, u32), f64)> {
        if let Some(window) = &self.floating {
            return Some(window.size());
        }
        self.embedded.as_ref()?.with(|window| window.size())
    }

    /// `open` with a host's Wayland surface: a subsurface the host's loop pumps.
    #[cfg(target_os = "linux")]
    fn embed(&mut self, display: *mut std::ffi::c_void, surface: *mut std::ffi::c_void) {
        let shared = self.ensure_shared();
        let (Some(display), Some(surface)) = (
            std::ptr::NonNull::new(display),
            std::ptr::NonNull::new(surface),
        ) else {
            lock(&shared)
                .view
                .log("Wayland: the host gave a null display or surface");
            return;
        };
        lock(&shared)
            .view
            .bridge
            .set_native_requests(Arc::downgrade(&self.requests));
        // SAFETY: `RawWindowHandle::WaylandSurface`'s contract: both stay live
        // on this, the host's UI thread, until `close`, which drops the window.
        #[expect(unsafe_code, reason = "the host vouches for its Wayland objects")]
        let opened = unsafe {
            window::wayland::embed(
                display,
                surface,
                self.size,
                shared,
                Arc::clone(&self.requests),
            )
        };
        self.adopt_embedded(opened);
    }

    /// `open` in a host's nested compositor: our own connection, placed by token.
    #[cfg(target_os = "linux")]
    fn embed_nested(&mut self, socket: i32, token: *const std::ffi::c_char) {
        use std::os::fd::FromRawFd;
        let shared = self.ensure_shared();
        // SAFETY: `RawWindowHandle::WaylandNested`'s contract: `open` owns
        // `socket` (closed on every path below), and `token` is a C string
        // that is live for this call.
        #[expect(unsafe_code, reason = "the host hands over a raw fd and C string")]
        let (socket, token) = unsafe {
            (
                (socket >= 0).then(|| std::os::fd::OwnedFd::from_raw_fd(socket)),
                (!token.is_null()).then(|| std::ffi::CStr::from_ptr(token).to_string_lossy()),
            )
        };
        let (Some(socket), Some(token)) = (socket, token) else {
            lock(&shared)
                .view
                .log("Wayland: the host gave no socket or token");
            return;
        };
        lock(&shared)
            .view
            .bridge
            .set_native_requests(Arc::downgrade(&self.requests));
        let opened = window::wayland::embed_nested(
            socket,
            &token,
            self.size,
            shared,
            Arc::clone(&self.requests),
        );
        self.adopt_embedded(opened);
    }

    #[cfg(target_os = "linux")]
    fn adopt_embedded(&mut self, opened: Result<window::wayland::EmbeddedWindow, String>) {
        match opened {
            Ok(window) => self.embedded = Some(embedded::Embedded::adopt(window)),
            Err(error) => self.with_session_mut(|s| s.log(&format!("Wayland: {error}"))),
        }
    }

    #[cfg(target_os = "linux")]
    fn pump_embedded(&mut self) {
        embedded::reap_retired();
        let Some(result) = self
            .embedded
            .as_ref()
            .and_then(|e| e.with(window::wayland::EmbeddedWindow::dispatch))
        else {
            return;
        };
        if let Err(error) = result {
            // A Wayland error is fatal to the window; the next timer would only repeat it.
            self.embedded = None;
            self.with_session_mut(|s| s.log(&format!("Wayland: {error}")));
        }
    }

    fn clear_waker(&self) {
        *self
            .active_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::sync::Weak::new();
        self.wake_pending.store(false, Ordering::Release);
    }

    fn close_window(&mut self) {
        self.clear_waker();
        #[cfg(target_os = "linux")]
        {
            if self.floating.is_some() || self.embedded.is_some() {
                let (w, h) = self.size();
                if w > 0 && h > 0 {
                    self.size = (w, h);
                }
            }
            drop(self.floating.take());
            drop(self.embedded.take());
            embedded::reap_retired();
        }
        if self.window.is_some() && self.min.is_some() {
            let (w, h) = self.size();
            if w > 0 && h > 0 {
                self.size = (w, h);
            }
        }
        if let Some(Handle(window)) = self.window.take() {
            #[cfg(target_os = "linux")]
            {
                window.close_bounded(std::time::Duration::from_millis(250));
            }
            #[cfg(not(target_os = "linux"))]
            window.close();
        }
    }
}

impl<P: Params> Editor for MorfEditor<P> {
    fn size(&self) -> (u32, u32) {
        #[cfg(target_os = "linux")]
        if let Some(((w, h), scale)) = self.native_wayland_size()
            && scale.is_finite()
            && scale > 0.0
            && w > 0
            && h > 0
        {
            let logical = points(Size::new(f64::from(w) / scale, f64::from(h) / scale));
            if logical.0 > 0 && logical.1 > 0 {
                return logical;
            }
        }
        // The open window, not the last `set_size`: on X11 the window follows
        // its parent without the host calling `set_size`, and a stale answer
        // here makes the host snap the editor back to the old size.
        match self
            .window
            .as_ref()
            .filter(|w| self.min.is_some() && w.0.is_open())
        {
            Some(open) => {
                let l = open.0.size().logical;
                let logical = points(Size::new(l.width, l.height));
                if logical.0 > 0 && logical.1 > 0 {
                    logical
                } else {
                    self.size
                }
            }
            None => self.size,
        }
    }

    fn can_resize(&self) -> bool {
        self.min.is_some()
    }

    fn min_size(&self) -> (u32, u32) {
        self.min.unwrap_or(self.size)
    }

    fn open(&mut self, parent: RawWindowHandle, context: PluginContext) {
        if self.has_window() {
            self.close();
        }
        // A request made while closed was for the last window.
        self.reset_requests();
        let shared = self.ensure_shared();
        lock(&shared)
            .view
            .bridge
            .attach(context.with_params(Arc::clone(&self.params)));
        self.publish_win32_parent(Some(parent));
        #[cfg(target_os = "linux")]
        if let RawWindowHandle::WaylandSurface { display, surface } = parent {
            self.embed(display, surface);
            if self.has_window() {
                self.install_host_waker(&context);
            } else {
                self.close();
            }
            return;
        }
        #[cfg(target_os = "linux")]
        if let RawWindowHandle::WaylandNested { socket, token } = parent {
            self.embed_nested(socket, token);
            if self.has_window() {
                self.install_host_waker(&context);
            } else {
                self.close();
            }
            return;
        }
        #[cfg(target_os = "linux")]
        let opened = if matches!(parent, RawWindowHandle::X11(0)) {
            window::open_floating_threaded(
                "MORF",
                self.size,
                self.scale.policy(),
                shared,
                Arc::clone(&self.requests),
            )
        } else {
            window::open_threaded(
                &ParentWindow(parent),
                "MORF",
                self.size,
                self.scale.policy(),
                shared,
                Arc::clone(&self.requests),
            )
        };
        #[cfg(not(target_os = "linux"))]
        let opened = window::open(
            &ParentWindow(parent),
            "MORF",
            self.size,
            self.scale.policy(),
            shared,
            Arc::clone(&self.requests),
        );
        self.window = opened.map(Handle);
        if self.has_window() {
            self.install_host_waker(&context);
        } else {
            self.close();
        }
    }

    fn is_open(&self) -> bool {
        self.has_window()
    }

    #[cfg(target_os = "linux")]
    fn supports_floating_x11(&self) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn open_floating_x11(
        &mut self,
        context: PluginContext,
        title: &str,
        closed: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        self.close();
        self.reset_requests();
        let shared = self.ensure_shared();
        lock(&shared)
            .view
            .bridge
            .attach(context.with_params(Arc::clone(&self.params)));
        self.requests.on_close(closed);
        self.window = window::open_floating_threaded(
            title,
            self.size,
            self.scale.policy(),
            shared,
            Arc::clone(&self.requests),
        )
        .map(Handle);
        if self.window.is_some() {
            self.install_host_waker(&context);
            true
        } else {
            self.close();
            false
        }
    }

    #[cfg(target_os = "linux")]
    fn supports_floating_wayland(&self) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn open_floating_wayland(
        &mut self,
        context: PluginContext,
        title: &str,
        closed: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        self.close();
        self.reset_requests();
        let shared = self.ensure_shared();
        lock(&shared)
            .view
            .bridge
            .attach(context.with_params(Arc::clone(&self.params)));
        // A floating window has no host window behind it: unused keys go
        // to the host's listener (the standalone's shortcuts and MIDI keys).
        let unhandled = context.clone();
        self.requests
            .on_unhandled_key(Arc::new(move |key| unhandled.unhandled_key(key)));
        lock(&shared)
            .view
            .bridge
            .set_native_requests(Arc::downgrade(&self.requests));
        match window::wayland::open(
            title,
            self.size,
            self.min_size(),
            shared,
            Arc::clone(&self.requests),
            closed,
        ) {
            Ok(window) => {
                self.floating = Some(window);
                self.install_host_waker(&context);
                true
            }
            Err(error) => {
                self.with_session_mut(|s| s.log(&format!("Wayland: {error}")));
                self.close();
                false
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn supports_wayland_embedding(&self) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn event_fd(&self) -> Option<std::os::fd::RawFd> {
        self.embedded.as_ref().map(embedded::Embedded::fd)
    }

    #[cfg(target_os = "linux")]
    fn on_fd(&mut self) {
        self.pump_embedded();
    }

    #[cfg(target_os = "linux")]
    fn on_timer(&mut self) {
        self.pump_embedded();
    }

    #[cfg(target_os = "linux")]
    fn set_floating_title(&mut self, title: &str) {
        if let Some(window) = &self.floating {
            window.title(title);
        }
    }

    fn close(&mut self) {
        // Disarm cross-thread wakers before touching shared state or running
        // `on_close` so a background thread cannot poke the closing window
        // during teardown.
        self.clear_waker();
        self.publish_win32_parent(None);
        match &mut self.state {
            SharedState::Lazy(slot) => {
                if let Some(init) = slot.as_mut() {
                    init.session.bridge.close();
                    if let Some(f) = &mut init.session.closed {
                        f();
                    }
                }
            }
            SharedState::Ready(shared) => {
                // Released before the window closes: on macOS and Windows
                // baseview tears the handler down on this thread, inside
                // `close`, and its last event would wait on this lock.
                let mut s = lock(shared);
                s.view.bridge.close();
                // The bridge ended the host's gestures; these are the same edges.
                s.ui.close();
                s.ui.clear_weld_cache();
                s.ui.release_thread_memos();
                let s = &mut *s;
                s.view.cancel(&s.ui);
                if let Some(f) = &mut s.view.closed {
                    f();
                }
            }
        }
        self.close_window();
    }

    fn set_size(&mut self, width: u32, height: u32) -> bool {
        match self.min {
            Some((w, h)) if width > 0 && height > 0 && width >= w && height >= h => {
                self.size = (width, height);
                self.requests.resize(width, height);
                true
            }
            _ => false,
        }
    }

    fn set_scale_factor(&mut self, factor: f64) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        self.scale.set(factor);
        if let Some(scale) = self.scale.policy() {
            self.requests.scale(scale);
        }
    }

    fn window_scale(&self) -> Option<f64> {
        #[cfg(target_os = "linux")]
        if let Some((_, scale)) = self.native_wayland_size() {
            return (scale.is_finite() && scale > 0.0).then_some(scale);
        }
        let open = self.window.as_ref().filter(|w| w.0.is_open())?;
        (!cfg!(target_os = "macos"))
            .then(|| open.0.size().scale_factor)
            .filter(|s| s.is_finite() && *s > 0.0)
    }

    fn state_changed(&mut self) {
        // A preset replaced what a gesture in flight was editing: end it,
        // and stop the drag so it cannot keep writing the old value.
        match &mut self.state {
            SharedState::Lazy(slot) => {
                if let Some(init) = slot.as_mut() {
                    init.session.bridge.end_all();
                }
            }
            SharedState::Ready(shared) => {
                let mut s = lock(shared);
                s.ui.cancel();
                s.view.bridge.end_all();
                self.requests.redraw();
            }
        }
    }

    fn param_at(&self, x: i32, y: i32) -> Option<u32> {
        let shared = self.ready_shared()?;
        let (width, height) = self.size();
        let s = lock(shared);
        let zoom = s.view.zoom(Size::new(f64::from(width), f64::from(height)));
        let zoom = if zoom.is_finite() && zoom > 0.0 {
            zoom
        } else {
            1.0
        };
        let point = morf::prelude::Point::new(f64::from(x) / zoom, f64::from(y) / zoom);
        let scene = s.ui.scene()?;
        // Walk topmost z-order first so overlapping controls resolve to the
        // visible widget; ascend `parent` for composite sub-surfaces.
        for surface in scene.surfaces().rev() {
            if surface.disabled {
                continue;
            }
            if let Some(clip) = surface.clip
                && (point.x < clip.x0
                    || point.x > clip.x1
                    || point.y < clip.y0
                    || point.y > clip.y1)
            {
                continue;
            }
            let local = surface.local(point);
            if local.x < 0.0
                || local.y < 0.0
                || local.x > surface.frame.size.width
                || local.y > surface.frame.size.height
            {
                continue;
            }
            let mut key = Some(surface.key.as_str());
            while let Some(k) = key {
                if let Some(param) = s.view.bridge.param_for_widget(k) {
                    return Some(param);
                }
                key = scene.surface(k).and_then(|n| n.parent.as_deref());
            }
        }
        None
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "screenshot dimensions are bounded positive pixel counts"
    )]
    fn screenshot(&mut self, _params: Arc<dyn Params>) -> Option<(Vec<u8>, u32, u32)> {
        let scale = moose_core::screenshot::override_scale()
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0);
        let (lw, lh) = self.size;
        if lw == 0 || lh == 0 {
            return None;
        }
        let pixel_w = f64::from(lw) * scale;
        let pixel_h = f64::from(lh) * scale;
        if !pixel_w.is_finite() || !pixel_h.is_finite() {
            return None;
        }
        let pw = pixel_w.round().clamp(1.0, f64::from(u32::MAX)) as u32;
        let ph = pixel_h.round().clamp(1.0, f64::from(u32::MAX)) as u32;
        let window = Size::new(f64::from(lw), f64::from(lh));
        let shared = self.ensure_shared();
        let mut s = lock(&shared);
        let zoom = s.view.zoom(window);
        let zoom = if zoom.is_finite() && zoom > 0.0 {
            zoom
        } else {
            1.0
        };
        let logical = Size::new(window.width / zoom, window.height / zoom);
        let s = &mut *s;
        let root = s.view.build(&mut s.ui, &Input::default());
        let frame =
            s.ui.frame(root, Some(logical), Input::default(), 0.0)
                .ok()?;
        let mut renderer = morf::vello::software::Renderer::new((pw, ph)).ok()?;
        let transform = morf::vello::kurbo::Affine::scale(scale * zoom);
        renderer.render(frame.scene, transform).ok()?;
        Some((renderer.rgba8(), pw, ph))
    }
}

impl<P: Params> Drop for MorfEditor<P> {
    fn drop(&mut self) {
        self.clear_waker();
        self.publish_win32_parent(None);
        // The host may have torn its side down already: no callbacks here.
        match &mut self.state {
            SharedState::Lazy(slot) => {
                if let Some(init) = slot.as_mut() {
                    init.session.bridge.detach();
                    if let Some(f) = &mut init.session.closed {
                        f();
                    }
                }
            }
            SharedState::Ready(shared) => {
                let mut s = lock(shared);
                s.view.bridge.detach();
                s.ui.close();
                s.ui.clear_weld_cache();
                s.ui.release_thread_memos();
                if let Some(f) = &mut s.view.closed {
                    f();
                }
            }
        }
        self.close_window();
    }
}

#[cfg(test)]
mod tests;
