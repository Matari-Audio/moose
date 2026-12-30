use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use moose_params::Params;
use moose_params::sample::Float;

use crate::events::TransportInfo;
use crate::main_thread::{HostNotice, MenuTarget, ParamIndication, ParamIndicationState};
use crate::tasks::{AnyTaskSpawner, TaskSpawner};

/// A lock-free editor factory bound to a plugin's param store.
///
/// `PluginExport::editor_builder` returns one of these at instance
/// creation; format wrappers cache it outside the plugin lock and call
/// it when the host opens the GUI. For a static build the closure builds
/// the editor from the concrete logic type; for a `--shell` build it
/// rebuilds from the currently loaded dylib, so GUI edits hot-reload
/// (picked up on the next editor close+open). `Send + Sync` so wrappers
/// can stash it in their instance struct and call it from the GUI thread.
pub type EditorBuilder<P> = Box<dyn Fn(Arc<P>) -> Option<Box<dyn Editor>> + Send + Sync>;

/// Raw platform window handle for GUI parenting.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum RawWindowHandle {
    AppKit(*mut std::ffi::c_void), // macOS NSView*
    UiKit(*mut std::ffi::c_void),  // iOS / iPadOS UIView*
    Win32(*mut std::ffi::c_void),  // HWND
    X11(u64),                      // X11 Window ID
    /// A host's Wayland surface (VST3 `WaylandSurfaceID`): the editor maps a
    /// subsurface of `surface` on the host's connection. Both pointers stay
    /// valid on the host UI thread from `open` until `close` returns. Only
    /// editors whose [`Editor::supports_wayland_embedding`] is true get one.
    WaylandSurface {
        /// The host's `wl_display*`.
        display: *mut std::ffi::c_void,
        /// The parent `wl_surface*`, a proxy on `display`.
        surface: *mut std::ffi::c_void,
    },
    /// A slot in a host's nested Wayland compositor (CLAP
    /// `wayland-surface-embedding-v1`, a draft): the editor connects on
    /// `socket` and embeds its own surface with `token`. Only editors whose
    /// [`Editor::supports_wayland_embedding`] is true get one.
    WaylandNested {
        /// A socket connected to the host's compositor. `open` takes
        /// ownership: the editor closes it, whether or not it opens.
        socket: i32,
        /// The embedding token, NUL-terminated, valid during `open`.
        token: *const std::ffi::c_char,
    },
}

/// Virtual key code delivered by a host via an editor key callback
/// (e.g. VST3 `IPlugView::onKeyDown` / `onKeyUp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HostVirtualKey {
    Backspace,
    Tab,
    Clear,
    Return,
    Pause,
    Escape,
    Space,
    End,
    Home,
    Left,
    Up,
    Right,
    Down,
    PageUp,
    PageDown,
    Enter,
    Insert,
    Delete,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
}

/// Modifier flags carried by a [`HostKeyEvent`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent keyboard modifier flags match VST3 KeyModifier bits"
)]
pub struct HostKeyModifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub command: bool,
}

/// Keyboard press or release forwarded by the host directly to the editor view
/// (for example VST3 `IPlugView::onKeyDown` / `onKeyUp` when a DAW wrapper
/// intercepts keys before the embedded child window).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostKeyEvent {
    /// Printable/Unicode character associated with the key, if any.
    pub character: Option<char>,
    /// Named virtual key code, if any.
    pub virtual_key: Option<HostVirtualKey>,
    /// Active modifier keys.
    pub modifiers: HostKeyModifiers,
    /// `true` on key-down, `false` on key-up.
    pub pressed: bool,
}

/// Lifecycle and input notifications delivered by a host view to an [`Editor`].
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum HostViewEvent {
    /// Vertical wheel distance intercepted by the host before the embedded
    /// child window (positive toward the top of the view, e.g. VST3
    /// `IPlugView::onWheel`).
    ///
    /// Because `onWheel` carries no pointer coordinates, editors should return
    /// `true` from [`Editor::on_host_view_event`] only when the pointer is
    /// actively over a scrollable target that consumed the delta; returning
    /// `false` lets the host handle scrolling and avoids double delivery with
    /// native window scroll messages.
    Wheel(f32),
    /// Host view focus changed (`true` gained focus, `false` lost focus).
    Focus(bool),
    /// Host view visibility changed (`true` visible, `false` hidden while
    /// preserving editor state).
    Visibility(bool),
    /// Host reported a display / content scale factor update.
    ScaleFactor(f64),
    /// Host parent attachment changed (`true` attached, `false` detached).
    ParentAttached(bool),
}

/// Explicit, independent editor lifecycle state machine tracking `created`,
/// `attached`, `visible`, and `destroyed` transitions alongside a monotonic
/// callback-invalidation generation token.
///
/// - Hiding (`set_visible(false)`) clears only `visible` while preserving
///   `created`, `attached`, editor state, and resize eligibility.
/// - Destroying (`mark_destroyed()`) clears `created`, `attached`, and
///   `visible`, marks `destroyed`, and advances the generation token so any
///   in-flight deferred callback is invalidated. Calling `mark_destroyed()`
///   again is an idempotent no-op returning `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "models the four independent host view lifecycle flags"
)]
pub struct EditorLifecycle {
    created: bool,
    attached: bool,
    visible: bool,
    destroyed: bool,
    generation: u64,
}

impl EditorLifecycle {
    /// Create a fresh, not-yet-created lifecycle tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            created: false,
            attached: false,
            visible: false,
            destroyed: false,
            generation: 0,
        }
    }

    /// Whether the editor instance has been created and not yet destroyed.
    #[must_use]
    pub const fn is_created(&self) -> bool {
        self.created
    }

    /// Whether the editor is currently attached to a host parent view.
    #[must_use]
    pub const fn is_attached(&self) -> bool {
        self.attached
    }

    /// Whether the editor is currently visible.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    /// Whether the editor has been destroyed.
    #[must_use]
    pub const fn is_destroyed(&self) -> bool {
        self.destroyed
    }

    /// Current monotonic lifecycle generation token.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether a callback captured with `generation` is still valid.
    #[must_use]
    pub const fn is_callback_valid(&self, generation: u64) -> bool {
        self.created && !self.destroyed && generation != 0 && self.generation == generation
    }

    /// Whether host-driven resize requests may be applied (allowed while
    /// created, including when hidden, and rejected once destroyed).
    #[must_use]
    pub const fn can_resize(&self) -> bool {
        self.created && !self.destroyed
    }

    fn bump_generation(&mut self) -> u64 {
        let next = self.generation.wrapping_add(1);
        self.generation = if next == 0 { 1 } else { next };
        self.generation
    }

    /// Mark the editor as created, returning the new lifecycle generation token.
    ///
    /// If already created and not destroyed, preserves current state and returns
    /// the active generation token.
    pub fn mark_created(&mut self) -> u64 {
        if self.created && !self.destroyed {
            return self.generation;
        }
        self.created = true;
        self.attached = false;
        self.visible = false;
        self.destroyed = false;
        self.bump_generation()
    }

    /// Mark the editor as attached to a host parent view.
    ///
    /// Returns `false` if the editor is not created or has been destroyed.
    pub fn mark_attached(&mut self) -> bool {
        if !self.created || self.destroyed {
            return false;
        }
        self.attached = true;
        true
    }

    /// Mark the editor as detached from its host parent view without destroying
    /// the created editor itself. Invalidates pending attachment callbacks.
    pub fn mark_detached(&mut self) -> bool {
        if !self.attached {
            return false;
        }
        self.attached = false;
        self.visible = false;
        self.bump_generation();
        true
    }

    /// Update visibility independently of `created` and `attached` so hiding
    /// preserves editor state and allows resizes while hidden.
    ///
    /// Returns `false` if the editor is not created or has been destroyed.
    pub fn set_visible(&mut self, visible: bool) -> bool {
        if !self.created || self.destroyed {
            return false;
        }
        self.visible = visible;
        true
    }

    /// Destroy the editor lifecycle and invalidate all pending callbacks.
    ///
    /// Returns `true` exactly once when transitioning a live created editor to
    /// destroyed; subsequent calls are idempotent no-ops returning `false`.
    pub fn mark_destroyed(&mut self) -> bool {
        let was_live = self.created && !self.destroyed;
        self.created = false;
        self.attached = false;
        self.visible = false;
        self.destroyed = true;
        if was_live {
            self.bump_generation();
        }
        was_live
    }
}

/// Plugin GUI editor.
pub trait Editor: Send {
    /// Whether this editor provides a UI, independent of its size or open state.
    fn has_ui(&self) -> bool {
        true
    }

    /// Initial window size in logical points.
    ///
    /// On a 2x Retina display, `(400, 300)` produces an 800x600 pixel window.
    /// On a 1x display, it produces a 400x300 pixel window.
    fn size(&self) -> (u32, u32);

    /// Create the GUI as a child of the host-provided parent window.
    fn open(&mut self, parent: RawWindowHandle, context: PluginContext);

    /// Whether the last [`open`](Editor::open) (or floating open) produced a
    /// window that is still open. Wrappers read it right after `open` and
    /// report a failure to the host (CLAP `set_parent` `false`, VST3
    /// `attached` `kResultFalse`, AU view `nil`). Defaults to `true` for
    /// editors that cannot tell.
    fn is_open(&self) -> bool {
        true
    }

    /// Whether this editor supports a floating X11 window.
    fn supports_floating_x11(&self) -> bool {
        false
    }

    /// Open a floating X11 window and signal native close through `closed`.
    fn open_floating_x11(
        &mut self,
        _context: PluginContext,
        _title: &str,
        _closed: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        false
    }

    /// Whether this editor implements Linux CLAP floating Wayland windows.
    /// Embedded Wayland surfaces are not part of the CLAP GUI contract.
    fn supports_floating_wayland(&self) -> bool {
        false
    }

    /// Open a floating Wayland toplevel. Called by CLAP show, after create.
    /// `closed` signals a compositor close; it must never call host GUI APIs
    /// directly. The wrapper marshals it to the main thread.
    fn open_floating_wayland(
        &mut self,
        _context: PluginContext,
        _title: &str,
        _closed: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        false
    }

    /// Update the native floating title, when supported.
    fn set_floating_title(&mut self, _title: &str) {}

    /// Whether `open` accepts [`RawWindowHandle::WaylandSurface`] and
    /// [`RawWindowHandle::WaylandNested`]. Such an
    /// editor runs no thread of its own: the host drives it through
    /// [`Self::event_fd`], [`Self::on_fd`] and [`Self::on_timer`].
    fn supports_wayland_embedding(&self) -> bool {
        false
    }

    /// While an embedded Wayland editor is open: the fd the host watches on its
    /// UI thread (VST3 `IRunLoop::registerEventHandler`, CLAP
    /// `posix-fd-support`). Readable means call
    /// [`Self::on_fd`]. The fd stays the same until `close`.
    #[cfg(unix)]
    fn event_fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    /// [`Self::event_fd`] became readable. Host UI thread.
    fn on_fd(&mut self) {}

    /// Whether [`Self::event_fd`] has buffered outgoing Wayland requests
    /// awaiting writability (`EAGAIN` flush -> `CLAP_POSIX_FD_WRITE`).
    /// Host UI thread.
    fn wants_write(&self) -> bool {
        false
    }

    /// Synchronize or desynchronize an embedded Wayland subsurface around a
    /// host-driven resize (VST3 3.8 `onSize`: `set_sync` before committing the
    /// resized buffer, `set_desync` after). Host UI thread.
    fn set_wayland_sync(&mut self, _sync: bool) {}

    /// Bind a floating Wayland window as transient to a host-exported
    /// `xdg-foreign-v2` handle (`clap.gui-xdg-foreign-v2/1`). Return `true`
    /// when accepted. Host UI thread.
    fn set_wayland_transient(&mut self, _handle: &str) -> bool {
        false
    }

    /// Apply a Wayland `xdg-activation-v1` focus token from the host
    /// (`clap.gui-xdg-activation-v1/1`). Return `true` when accepted. Host UI
    /// thread.
    fn set_wayland_activation_token(&mut self, _token: &str) -> bool {
        false
    }

    /// The host UI timer or `VBlank` pacer (VST3 `IRunLoop::registerTimer`, CLAP
    /// `timer-support`, Windows DWM `VBlank` pacer, macOS `CFRunLoopTimer`), while
    /// an embedded editor is open. Host UI thread.
    fn on_timer(&mut self) {}

    /// Handle a keyboard press or release forwarded directly by the host (for
    /// example VST3 `IPlugView::onKeyDown` / `onKeyUp` when a DAW wrapper
    /// intercepts keys before the embedded child window).
    ///
    /// Return `true` if the editor consumed the key so the host should not also
    /// handle it; return `false` to let the host keep the key. Host UI thread.
    fn on_host_key(&mut self, _event: HostKeyEvent) -> bool {
        false
    }

    /// Handle a host view lifecycle or input notification (such as wheel,
    /// focus, visibility, DPI scale, or parent attachment).
    ///
    /// Return `true` if the editor consumed the event (for example,
    /// [`HostViewEvent::Wheel`] when the pointer is actively over a scrollable
    /// target); return `false` by default so the host retains unhandled input.
    /// Host UI thread.
    fn on_host_view_event(&mut self, _event: HostViewEvent) -> bool {
        false
    }

    /// Change native view visibility without destroying editor state.
    ///
    /// Hiding (`visible == false`) must preserve editor state and allow
    /// subsequent resizes and `set_visible(true)` calls without tearing down
    /// the editor. Returns `true` if the editor natively applied the visibility
    /// change, or `false` by default (clean no-op for downstream editors).
    /// Host UI thread.
    fn set_visible(&mut self, _visible: bool) -> bool {
        false
    }

    /// Hint that a floating editor window should remain transient above the
    /// given host parent window (e.g. CLAP `gui.set_transient`).
    ///
    /// Returns `true` if the editor accepted the transient parent handle, or
    /// `false` by default. Host UI thread.
    fn set_transient(&mut self, _parent: RawWindowHandle) -> bool {
        false
    }

    /// Destroy the GUI.
    fn close(&mut self);

    /// Called ~60fps on the host's UI thread for repaint/animation.
    fn idle(&mut self) {}

    /// Host requests a resize. Return true to accept.
    fn set_size(&mut self, _width: u32, _height: u32) -> bool {
        false
    }

    /// A pixel-based host has committed an exact client rectangle. Integer
    /// logical points alone cannot represent every extent at fractional DPI.
    /// Existing editors can continue to implement only [`Self::set_size`].
    fn set_view_size(&mut self, logical: (u32, u32), _pixels: (u32, u32)) -> bool {
        self.set_size(logical.0, logical.1)
    }

    /// Whether the plugin supports resizing.
    fn can_resize(&self) -> bool {
        false
    }

    /// Whether the editor permits the standalone window to be
    /// maximized (the WM maximize button / double-click-titlebar
    /// maximize / macOS zoom-and-fullscreen / Windows maximize box).
    ///
    /// Standalone-only: in CLAP / VST3 / AU the host owns the window
    /// frame, so this is ignored there (same as `size_increment`'s
    /// WM-snap note). Subordinate to [`Self::can_resize`] - a
    /// non-resizable editor can never be maximized regardless of this
    /// value, since the standalone pins min == max, which already
    /// blocks it.
    ///
    /// Defaults to `false`: the standalone host removes the maximize
    /// affordance from resizable editors, so the window stays within
    /// the edge-drag bounds the WM already enforces and can't jump past
    /// the editor's [`Self::max_size`] into an unpainted margin around
    /// the clamped surface. Override to `true` for editors that render
    /// correctly at arbitrary size (typically an unbounded `max_size`)
    /// and want the maximize affordance.
    fn can_maximize(&self) -> bool {
        false
    }

    /// Minimum size the editor can render at, in logical points.
    /// Defaults to `(1, 1)`. Wrappers consult this for CLAP's
    /// `gui_get_resize_hints` and VST3's `checkSizeConstraint`.
    /// Ignored when `can_resize()` returns `false`.
    fn min_size(&self) -> (u32, u32) {
        (1, 1)
    }

    /// Maximum size the editor can render at, in logical points.
    /// Defaults to `(u32::MAX, u32::MAX)`. Same wrapper consumers
    /// as `min_size`.
    fn max_size(&self) -> (u32, u32) {
        (u32::MAX, u32::MAX)
    }

    /// Logical-point granularity for interactive resize, or `None`
    /// for free (pixel-precise) resizing. The standalone X11 host
    /// maps this onto WM resize increments (`PResizeInc`) so the
    /// window manager snaps edge-drags to whole cells - the same
    /// mechanism terminal emulators use to snap to character cells.
    /// The snap counts from [`Self::min_size`], which is already
    /// cell-aligned, so every allowed size lands on a boundary.
    /// Ignored when `can_resize()` returns `false`.
    fn size_increment(&self) -> Option<(u32, u32)> {
        None
    }

    /// Aspect-ratio constraint as `(numerator, denominator)`, or
    /// `None` for free resizing. CLAP, VST3, AU v3, standalone, and
    /// LV2 honour this; VST2 / AAX silently ignore. Integer pair
    /// (not `f64`) avoids the Cubase-9 aspect-rounding quirk JUCE
    /// special-cases.
    fn aspect_ratio(&self) -> Option<(u32, u32)> {
        None
    }

    /// Hint that the renderer prefers power-of-two surface sizes
    /// (some GPU-backed editors). Maps onto CLAP's
    /// `clap_gui_resize_hints.preserve_aspect_ratio` /
    /// `aspect_ratio_width` siblings; ignored on formats without
    /// an equivalent.
    fn prefers_pow2(&self) -> bool {
        false
    }

    /// Host notifies the editor of a new content scale factor.
    ///
    /// DPI/scale is a host→plugin concept: on VST3 Windows the host
    /// delivers it via `IPlugViewContentScaleSupport`; on CLAP via
    /// `clap_plugin_gui::set_scale`; on macOS/Cocoa `AppKit` handles
    /// Retina backing automatically and hosts typically never call
    /// this at all. Editors that need to size off-screen buffers in
    /// physical pixels should react here, not by exposing a pull-style
    /// `scale_factor()` method that format wrappers were tempted to
    /// multiply `size()` by (which caused double-scaling on macOS VST3).
    fn set_scale_factor(&mut self, _factor: f64) {}

    /// The scale the open editor window renders at, where hosts size the
    /// plugin view in physical pixels (Windows, Linux).
    ///
    /// Wrappers use it to convert between the host's physical pixels and
    /// [`size`](Editor::size) only while the host has not announced a
    /// content scale, so the reported size matches the child window the
    /// editor actually created (e.g. at the monitor DPI or `Xft.dpi`).
    /// Must be `None` on macOS (logical `AppKit` coordinates), when closed,
    /// or when unknown.
    fn window_scale(&self) -> Option<f64> {
        None
    }

    /// No-op, kept for source compatibility. Editors follow the host's
    /// content scale when it sends one and the OS scale otherwise, so the
    /// standalone no longer needs to opt in.
    fn set_uses_system_scale(&mut self, _yes: bool) {}

    /// Plugin state was restored (preset recall, undo, session load).
    ///
    /// Called after `load_state()` while the editor is open. Re-read any
    /// cached state from the plugin. Parameter values are already updated
    /// and will be picked up on the next render - this is only needed for
    /// custom state stored outside the parameter system.
    fn state_changed(&mut self) {}

    /// Parameter ID under logical editor coordinates `(x, y)` (top-left
    /// origin), for host "learn by mouse position" (VST3 `IParameterFinder`).
    /// Returns `None` when no parameter control is at `(x, y)` or the editor
    /// does not expose hit-testing.
    fn param_at(&self, _x: i32, _y: i32) -> Option<u32> {
        None
    }

    /// Render a headless screenshot of the editor at its natural size.
    ///
    /// `params` is a type-erased default-state instance the caller
    /// constructs from the plugin's `Params` type. Backends use it to
    /// build a synthetic `PluginContext` / render context so the
    /// screenshot reflects parameter defaults without needing a live
    /// host.
    ///
    /// Returns `(rgba_pixels, physical_width, physical_height)` - RGBA8
    /// row-major, ready to feed into `moose_test::assert_screenshot_pixels`.
    /// Default impl returns `None`; backends that support headless
    /// capture (built-in widgets, egui, iced, slint) override.
    ///
    /// Used by `moose_test::assert_screenshot::<Plugin>(...)` for one-line
    /// snapshot regression tests. Editors backed by frameworks that
    /// don't expose a headless render path (e.g. raw-window-handle
    /// users wiring their own Metal/OpenGL) keep the default `None`.
    fn screenshot(&mut self, params: Arc<dyn moose_params::Params>) -> Option<(Vec<u8>, u32, u32)> {
        let _ = params;
        None
    }

    /// Top-level standalone window backend for `moose-standalone`.
    ///
    /// Keeps `moose` free of any windowing framework dependency: editor
    /// backends (such as `moose-morf` via `morf-os`) return their native
    /// top-level window host here, and `moose-standalone` drives it without
    /// coupling to MORF.
    fn standalone_window_host(&self) -> Option<Box<dyn StandaloneWindowHost>> {
        None
    }
}

/// Interactive resize constraints for a standalone top-level window, in logical points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StandaloneResizeLimits {
    /// Minimum client size in logical points (`None` = unconstrained).
    pub min_size: Option<(u32, u32)>,
    /// Maximum client size in logical points (`None` = unconstrained).
    pub max_size: Option<(u32, u32)>,
    /// Resize step increment in logical points (`None` = 1 pt).
    pub size_increment: Option<(u32, u32)>,
    /// Locked client aspect ratio `(width, height)` (`None` = unconstrained).
    pub aspect_ratio: Option<(u32, u32)>,
}

/// Configuration for opening a standalone top-level application window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandaloneWindowOptions {
    /// Window title.
    pub title: String,
    /// Initial client size in logical points.
    pub size: (u32, u32),
    /// Whether the user can interactively resize the window.
    pub resizable: bool,
    /// Whether a resizable window exposes maximize / zoom controls.
    pub maximizable: bool,
    /// Initial resize limits in logical points.
    pub limits: StandaloneResizeLimits,
}

/// Physical US-ANSI key codes used by standalone shortcuts and QWERTY-to-MIDI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StandaloneKeyCode {
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Semicolon,
    Space,
    Other,
}

/// Keyboard event forwarded from the standalone outer window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StandaloneKeyEvent {
    /// Layout-independent physical key code.
    pub code: StandaloneKeyCode,
    /// `true` on key press, `false` on key release.
    pub pressed: bool,
    /// `true` when generated by OS keyboard auto-repeat.
    pub repeat: bool,
    /// Active modifier keys.
    pub modifiers: HostKeyModifiers,
}

/// Events delivered by a [`StandaloneWindowHost`] to its [`StandaloneWindowHandler`].
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum StandaloneWindowEvent {
    /// The outer window's physical client size or backing scale changed.
    Resized {
        physical_width: u32,
        physical_height: u32,
        scale_factor: f64,
    },
    /// The window's display backing scale factor changed.
    ScaleChanged(f64),
    /// A keyboard press or release reached the outer window.
    Key(StandaloneKeyEvent),
    /// The outer window gained (`true`) or lost (`false`) keyboard focus.
    FocusChanged(bool),
    /// The user or OS requested closing the window.
    CloseRequested,
}

/// Handle to the open standalone outer window during handler callbacks.
pub trait StandaloneWindowContext {
    /// Native OS handle of the outer window, used to parent the plugin [`Editor`]
    /// and attach native menus.
    fn raw_window_handle(&self) -> RawWindowHandle;

    /// Current backing DPI scale factor (`1.0`, `2.0`, etc.).
    fn scale_factor(&self) -> f64;

    /// Current outer client size in logical points.
    fn content_logical_size(&self) -> (u32, u32);

    /// Resize the outer window's client area to `(width, height)` logical points.
    fn resize_logical(&mut self, width: u32, height: u32);

    /// Update interactive resize constraints in logical points.
    fn set_resize_limits(&mut self, limits: StandaloneResizeLimits);

    /// Center an embedded child editor inside the outer window when the outer
    /// frame exceeds `child_logical_size`.
    fn center_child(&mut self, child_logical_size: (u32, u32)) {
        let _ = child_logical_size;
    }
}

/// Event and frame handler for an open standalone outer window.
pub trait StandaloneWindowHandler: 'static {
    /// Periodic tick driven by the standalone window loop.
    fn on_frame(&mut self, window: &mut dyn StandaloneWindowContext);

    /// Handle an OS window or keyboard event; return `true` if consumed.
    fn on_event(
        &mut self,
        window: &mut dyn StandaloneWindowContext,
        event: StandaloneWindowEvent,
    ) -> bool;
}

/// Attaches menus and the child [`Editor`] on the window thread.
pub type StandaloneWindowBuild =
    Box<dyn FnOnce(&mut dyn StandaloneWindowContext) -> Box<dyn StandaloneWindowHandler>>;

/// Top-level windowing backend used by `moose-standalone` without depending on MORF.
pub trait StandaloneWindowHost: Send + Sync {
    /// Open a top-level standalone window, run `build` on the window thread to
    /// attach menus and the child [`Editor`], and pump events until the window closes.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message if the native window cannot be created
    /// or its event loop fails.
    fn open_and_run(
        &self,
        options: StandaloneWindowOptions,
        build: StandaloneWindowBuild,
    ) -> Result<(), String>;
}

static DEFAULT_STANDALONE_WINDOW_HOST: std::sync::OnceLock<fn() -> Box<dyn StandaloneWindowHost>> =
    std::sync::OnceLock::new();

/// Register a process-wide fallback [`StandaloneWindowHost`] factory.
///
/// Editor backends such as `moose-morf` call this on construction so wrapper
/// editors that do not override [`Editor::standalone_window_host`] still open
/// under `moose-standalone` automatically.
pub fn register_standalone_window_host(factory: fn() -> Box<dyn StandaloneWindowHost>) {
    let _ = DEFAULT_STANDALONE_WINDOW_HOST.set(factory);
}

/// Returns the registered process-wide fallback [`StandaloneWindowHost`], if any.
#[must_use]
pub fn default_standalone_window_host() -> Option<Box<dyn StandaloneWindowHost>> {
    DEFAULT_STANDALONE_WINDOW_HOST.get().map(|f| f())
}

/// Bind an editor to the exact managed-task generation that built it.
///
/// Hot-reload shells construct the editor and clone the current fixed task
/// bundle while holding one loader lock, then return this wrapper. Every
/// format may still attach its cached task handle to [`PluginContext`], but
/// [`Editor::open`] replaces it here with the generation-matched bundle.
/// An editor from an older dylib can therefore never enqueue a changed task
/// type into the current dylib's lane after a reload.
#[must_use]
pub fn bind_editor_tasks(
    editor: Box<dyn Editor>,
    tasks: Option<AnyTaskSpawner>,
) -> Box<dyn Editor> {
    Box::new(TaskBoundEditor { editor, tasks })
}

struct TaskBoundEditor {
    editor: Box<dyn Editor>,
    tasks: Option<AnyTaskSpawner>,
}

impl Editor for TaskBoundEditor {
    fn has_ui(&self) -> bool {
        self.editor.has_ui()
    }

    fn size(&self) -> (u32, u32) {
        self.editor.size()
    }

    fn open(&mut self, parent: RawWindowHandle, context: PluginContext) {
        self.editor
            .open(parent, context.with_tasks(self.tasks.clone()));
    }

    fn is_open(&self) -> bool {
        self.editor.is_open()
    }

    fn supports_floating_x11(&self) -> bool {
        self.editor.supports_floating_x11()
    }
    fn open_floating_x11(
        &mut self,
        context: PluginContext,
        title: &str,
        closed: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        self.editor
            .open_floating_x11(context.with_tasks(self.tasks.clone()), title, closed)
    }
    fn supports_floating_wayland(&self) -> bool {
        self.editor.supports_floating_wayland()
    }
    fn open_floating_wayland(
        &mut self,
        context: PluginContext,
        title: &str,
        closed: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        self.editor
            .open_floating_wayland(context.with_tasks(self.tasks.clone()), title, closed)
    }
    fn set_floating_title(&mut self, title: &str) {
        self.editor.set_floating_title(title);
    }
    fn supports_wayland_embedding(&self) -> bool {
        self.editor.supports_wayland_embedding()
    }
    #[cfg(unix)]
    fn event_fd(&self) -> Option<std::os::fd::RawFd> {
        self.editor.event_fd()
    }
    fn on_fd(&mut self) {
        self.editor.on_fd();
    }
    fn wants_write(&self) -> bool {
        self.editor.wants_write()
    }
    fn set_wayland_sync(&mut self, sync: bool) {
        self.editor.set_wayland_sync(sync);
    }
    fn set_wayland_transient(&mut self, handle: &str) -> bool {
        self.editor.set_wayland_transient(handle)
    }
    fn set_wayland_activation_token(&mut self, token: &str) -> bool {
        self.editor.set_wayland_activation_token(token)
    }
    fn on_timer(&mut self) {
        self.editor.on_timer();
    }

    fn close(&mut self) {
        self.editor.close();
    }

    fn idle(&mut self) {
        self.editor.idle();
    }

    fn set_size(&mut self, width: u32, height: u32) -> bool {
        self.editor.set_size(width, height)
    }

    fn set_view_size(&mut self, logical: (u32, u32), pixels: (u32, u32)) -> bool {
        self.editor.set_view_size(logical, pixels)
    }

    fn can_resize(&self) -> bool {
        self.editor.can_resize()
    }

    fn can_maximize(&self) -> bool {
        self.editor.can_maximize()
    }

    fn min_size(&self) -> (u32, u32) {
        self.editor.min_size()
    }

    fn max_size(&self) -> (u32, u32) {
        self.editor.max_size()
    }

    fn size_increment(&self) -> Option<(u32, u32)> {
        self.editor.size_increment()
    }

    fn aspect_ratio(&self) -> Option<(u32, u32)> {
        self.editor.aspect_ratio()
    }

    fn prefers_pow2(&self) -> bool {
        self.editor.prefers_pow2()
    }

    fn set_scale_factor(&mut self, factor: f64) {
        self.editor.set_scale_factor(factor);
    }

    fn window_scale(&self) -> Option<f64> {
        self.editor.window_scale()
    }

    fn set_uses_system_scale(&mut self, yes: bool) {
        self.editor.set_uses_system_scale(yes);
    }

    fn state_changed(&mut self) {
        self.editor.state_changed();
    }

    fn on_host_key(&mut self, event: HostKeyEvent) -> bool {
        self.editor.on_host_key(event)
    }

    fn on_host_view_event(&mut self, event: HostViewEvent) -> bool {
        self.editor.on_host_view_event(event)
    }

    fn set_visible(&mut self, visible: bool) -> bool {
        self.editor.set_visible(visible)
    }

    fn set_transient(&mut self, parent: RawWindowHandle) -> bool {
        self.editor.set_transient(parent)
    }

    fn param_at(&self, x: i32, y: i32) -> Option<u32> {
        self.editor.param_at(x, y)
    }

    fn screenshot(&mut self, params: Arc<dyn Params>) -> Option<(Vec<u8>, u32, u32)> {
        self.editor.screenshot(params)
    }

    fn standalone_window_host(&self) -> Option<Box<dyn StandaloneWindowHost>> {
        self.editor.standalone_window_host()
    }
}

/// Fluent terminal for `editor()` impls: box any concrete editor into
/// the `Box<dyn Editor>` the trait returns, dropping the `Box::new(…)`
/// wrapper.
///
/// ```ignore
/// fn editor(params: Arc<MyParams>) -> Box<dyn Editor> {
///     MorfEditor::new(params, ui, (W, H), build).into_editor()
/// }
/// ```
///
/// Implemented for every [`Editor`] via a blanket impl and re-exported
/// from every `moose::prelude*`, so it's in scope without an extra
/// import.
pub trait IntoEditor {
    /// Box this editor into a `Box<dyn Editor>`.
    fn into_editor(self) -> Box<dyn Editor>;
}

impl<E: Editor + 'static> IntoEditor for E {
    fn into_editor(self) -> Box<dyn Editor> {
        Box::new(self)
    }
}

/// No-op editor for headless plugins that provide no custom GUI.
///
/// Reports a `(0, 0)` size and `is_open() == false`, so hosts fall back to
/// their generic parameter view and standalone runs headless.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoEditor;

impl Editor for NoEditor {
    fn has_ui(&self) -> bool {
        false
    }

    fn size(&self) -> (u32, u32) {
        (0, 0)
    }

    fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}

    fn is_open(&self) -> bool {
        false
    }

    fn close(&mut self) {}
}

/// Bridge between the editor and the host / plugin. Format wrappers
/// (CLAP / VST3 / VST2 / AU / AAX / LV2) implement this trait - or
/// build a [`ClosureBridge`] from per-method closures - and pass an
/// `Arc<dyn EditorBridge>` to the editor through [`PluginContext`].
///
/// Editors call into the bridge for everything they can't do
/// directly: starting / ending an automation gesture, reading or
/// writing parameters in normalized or plain form, requesting a
/// window resize, exchanging custom state, sampling the host's
/// transport. Implementations carry whatever per-format pointers
/// the work needs (`clap_host*`, `AEffect*`, an `Arc<P>` for the
/// param store, etc.).
///
/// `Send + Sync` is required so editors can clone the
/// `Arc<dyn EditorBridge>` and hand it to UI worker threads or
/// background animation timers without forcing every implementor to
/// rederive thread-safety bounds.
pub trait EditorBridge: Send + Sync {
    /// Start an automation gesture for `id`. Hosts that show "touched"
    /// state in the automation lane use this to render the
    /// in-progress edit.
    fn begin_edit(&self, id: u32);
    /// Set parameter `id` to `normalized` (clamped to `0.0..=1.0`).
    /// Format wrappers usually plumb this through both the plugin's
    /// own param store and the host's automation channel.
    fn set_param(&self, id: u32, normalized: f64);
    /// End the automation gesture started by [`Self::begin_edit`].
    fn end_edit(&self, id: u32);
    /// Ask the host to resize the editor window to `(w, h)` logical
    /// points. `true` means the request was made, or queued for the host's
    /// UI thread when this is not it (VST3); `false` that the host refused
    /// it or has no window to resize. Either way the size is only settled
    /// when the host calls the editor's `set_size`.
    fn request_resize(&self, w: u32, h: u32) -> bool;
    /// Read the parameter's current normalized value from the plugin
    /// (host→GUI sync path).
    fn get_param(&self, id: u32) -> f64;
    /// Read the parameter's current plain (denormalized) value.
    fn get_param_plain(&self, id: u32) -> f64;
    /// Format the parameter's current value as a display string,
    /// applying the plugin's `format_value` impl + unit suffix.
    fn format_param(&self, id: u32) -> String;
    /// Format into a caller-provided buffer instead of returning a
    /// fresh `String`. The default impl calls
    /// [`Self::format_param`] and copies, so the *bridge-internal*
    /// allocation still happens; the win for the caller is that the
    /// `out` buffer's capacity is reused across calls (e.g.
    /// `ParamCache::sync` polls one label per changed param per
    /// frame and would otherwise drop+reallocate the cached
    /// `String` slot every time). Bridges that produce the formatted
    /// string from raw value bytes can override to drop the
    /// internal allocation too.
    fn format_param_into(&self, id: u32, out: &mut String) {
        out.clear();
        out.push_str(&self.format_param(id));
    }
    /// Read a meter value (0.0–1.0) by meter ID. Returns 0.0 if the
    /// meter ID isn't registered.
    fn get_meter(&self, id: u32) -> f32;
    /// Read the plugin's custom state (everything outside the
    /// parameter system). Returns an empty `Vec` when the plugin has
    /// no custom state.
    fn get_state(&self) -> Vec<u8>;
    /// Write custom state back to the plugin (calls `load_state()`).
    fn set_state(&self, data: Vec<u8>);
    /// Most-recently-reported host transport state, or `None` if the
    /// host does not expose transport to plugin editors or the plugin
    /// has not yet received a process block.
    ///
    /// Format wrappers populate a shared [`TransportSlot`](crate::TransportSlot)
    /// from their process callback; this method reads from it.
    fn transport(&self) -> Option<TransportInfo>;
}

/// Adapter that implements [`EditorBridge`] over per-method closures.
///
/// Format wrappers that prefer to compose state inline via closures
/// construct one of these and wrap it in an `Arc<dyn EditorBridge>`.
/// Wrappers that already have a typed host-pointer struct should
/// `impl EditorBridge` for that struct directly and skip this
/// adapter; one less layer of indirection per call.
pub struct ClosureBridge {
    pub begin_edit: Box<dyn Fn(u32) + Send + Sync>,
    pub set_param: Box<dyn Fn(u32, f64) + Send + Sync>,
    pub end_edit: Box<dyn Fn(u32) + Send + Sync>,
    pub request_resize: Box<dyn Fn(u32, u32) -> bool + Send + Sync>,
    pub get_param: Box<dyn Fn(u32) -> f64 + Send + Sync>,
    pub get_param_plain: Box<dyn Fn(u32) -> f64 + Send + Sync>,
    pub format_param: Box<dyn Fn(u32) -> String + Send + Sync>,
    pub get_meter: Box<dyn Fn(u32) -> f32 + Send + Sync>,
    pub get_state: Box<dyn Fn() -> Vec<u8> + Send + Sync>,
    pub set_state: Box<dyn Fn(Vec<u8>) + Send + Sync>,
    pub transport: Box<dyn Fn() -> Option<TransportInfo> + Send + Sync>,
}

impl EditorBridge for ClosureBridge {
    fn begin_edit(&self, id: u32) {
        (self.begin_edit)(id);
    }
    fn set_param(&self, id: u32, normalized: f64) {
        (self.set_param)(id, normalized);
    }
    fn end_edit(&self, id: u32) {
        (self.end_edit)(id);
    }
    fn request_resize(&self, w: u32, h: u32) -> bool {
        (self.request_resize)(w, h)
    }
    fn get_param(&self, id: u32) -> f64 {
        (self.get_param)(id)
    }
    fn get_param_plain(&self, id: u32) -> f64 {
        (self.get_param_plain)(id)
    }
    fn format_param(&self, id: u32) -> String {
        (self.format_param)(id)
    }
    fn get_meter(&self, id: u32) -> f32 {
        (self.get_meter)(id)
    }
    fn get_state(&self) -> Vec<u8> {
        (self.get_state)()
    }
    fn set_state(&self, data: Vec<u8>) {
        (self.set_state)(data);
    }
    fn transport(&self) -> Option<TransportInfo> {
        (self.transport)()
    }
}

/// Which editor notifications the format already makes safe from any thread.
/// Reads and `set_state` are plugin-local operations; these flags describe only
/// automation gestures and host window resize requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EditorNotificationDelivery {
    /// The editor must marshal gestures and resize requests to its opening thread.
    #[default]
    HostThread,
    /// Gestures already use the format's thread-safe queue (CLAP). Resize still
    /// requires the host thread. Do not put another queue in front of gestures.
    QueuedEdits,
    /// Both gestures and resize are thread-safe (standalone).
    QueuedAll,
}

/// Live host modulation state for one parameter (plain units).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ParamModulation {
    /// Monophonic modulation offset (`CLAP_EVENT_PARAM_MOD` with `note_id == -1`).
    pub mono: f64,
    /// Polyphonic modulation envelope `(min, max)` observed across active notes
    /// when the host has sent per-note `CLAP_EVENT_PARAM_MOD` (`note_id >= 0`).
    pub poly_range: Option<(f64, f64)>,
}

struct PolyModSlot {
    id: u32,
    /// Packed `(min: f32, max: f32)` in a single atomic word:
    /// high 32 bits = `min.to_bits()`, low 32 bits = `max.to_bits()`.
    /// [`Self::EMPTY`] (`u64::MAX`, a quiet-NaN pair) denotes an inactive slot
    /// so `(0.0, 0.0)` stays distinct from inactive, and a reader sees both
    /// bounds from one load (no torn reads, no reader retry).
    packed: AtomicU64,
}

impl PolyModSlot {
    const EMPTY: u64 = u64::MAX;

    fn new(id: u32) -> Self {
        Self {
            id,
            packed: AtomicU64::new(Self::EMPTY),
        }
    }

    #[inline]
    fn pack(min: f32, max: f32) -> u64 {
        ((u64::from(min.to_bits())) << 32) | u64::from(max.to_bits())
    }

    #[inline]
    fn unpack(bits: u64) -> Option<(f32, f32)> {
        if bits == Self::EMPTY {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let min = f32::from_bits((bits >> 32) as u32);
        #[allow(clippy::cast_possible_truncation)]
        let max = f32::from_bits(bits as u32);
        if !min.is_finite() || !max.is_finite() {
            return None;
        }
        Some((min.min(max), min.max(max)))
    }

    #[inline]
    fn record(&self, amount: f64) -> bool {
        if !amount.is_finite() {
            return false;
        }
        // A finite offset beyond the f32 range saturates to `±f32::MAX`
        // so it still reports active modulation.
        #[allow(clippy::cast_possible_truncation)]
        let value = (amount as f32).clamp(f32::MIN, f32::MAX);
        let mut cur = self.packed.load(Ordering::Acquire);
        loop {
            let (min, max) = match Self::unpack(cur) {
                Some((lo, hi)) => (lo.min(value), hi.max(value)),
                None => (value, value),
            };
            let next = Self::pack(min, max);
            match self
                .packed
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    fn clear(&self) {
        self.packed.store(Self::EMPTY, Ordering::Release);
    }

    #[inline]
    fn read(&self) -> Option<(f64, f64)> {
        Self::unpack(self.packed.load(Ordering::Acquire))
            .map(|(min, max)| (f64::from(min), f64::from(max)))
    }
}

/// Per-instance reactive UI feedback shared between a format wrapper and its
/// open editor:
///
/// - Main-thread host [`ParamIndicationState`] table (`clap.param-indication/4`)
///   with a monotonic revision counter.
/// - Pre-allocated, lock-free single-`AtomicU64` per-parameter polyphonic
///   modulation range slots (updated on the audio thread with zero
///   allocations or locks; recording is a lock-free `compare_exchange_weak`
///   retry loop, which can retry spuriously, and reading is a single load).
/// - A coalesced editor wakeup callback invoked on the host main thread when
///   indications, automation, or modulation change.
pub struct EditorFeedback {
    indications: RwLock<HashMap<u32, ParamIndicationState>>,
    indication_rev: AtomicU64,
    poly_slots: Box<[PolyModSlot]>,
    any_poly_active: AtomicBool,
    has_waker: AtomicBool,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl std::fmt::Debug for EditorFeedback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditorFeedback")
            .field(
                "indication_rev",
                &self.indication_rev.load(Ordering::Relaxed),
            )
            .field("poly_slot_count", &self.poly_slots.len())
            .finish_non_exhaustive()
    }
}

impl EditorFeedback {
    /// Allocate feedback storage for the given parameter IDs. Pre-allocates the
    /// sorted poly-modulation slot array once off the audio thread so audio
    /// updates never allocate or lock.
    #[must_use]
    pub fn new(param_ids: impl IntoIterator<Item = u32>) -> Self {
        let mut ids: Vec<u32> = param_ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        let poly_slots = ids
            .into_iter()
            .map(PolyModSlot::new)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            indications: RwLock::new(HashMap::new()),
            indication_rev: AtomicU64::new(0),
            poly_slots,
            any_poly_active: AtomicBool::new(false),
            has_waker: AtomicBool::new(false),
            waker: Mutex::new(None),
        }
    }

    /// Main thread: apply a host [`ParamIndication`] update and wake the open
    /// editor when the indication changed.
    pub fn set_indication(&self, id: u32, indication: &ParamIndication) -> bool {
        let changed = {
            let mut map = self
                .indications
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.entry(id).or_default().apply(indication)
        };
        if changed {
            self.indication_rev.fetch_add(1, Ordering::Release);
            self.wake_editor();
        }
        changed
    }

    /// Read the current combined [`ParamIndicationState`] for `id`.
    #[must_use]
    pub fn indication(&self, id: u32) -> ParamIndicationState {
        self.indications
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    /// Monotonic revision bumped on every indication change.
    #[must_use]
    pub fn indication_revision(&self) -> u64 {
        self.indication_rev.load(Ordering::Acquire)
    }

    /// Audio thread (RT-safe: zero allocations, zero locks): reset active
    /// polyphonic modulation slots before recording a new block's events so
    /// each slot reflects active live modulation instead of latching session
    /// extremes forever.
    #[inline]
    pub fn begin_poly_mod_block(&self) {
        let _ = self.clear_poly_mod();
    }

    /// Audio thread (RT-safe: zero allocations, zero locks): record a
    /// polyphonic `CLAP_EVENT_PARAM_MOD` offset for `id`. NaN and infinite
    /// offsets are ignored; finite offsets beyond the `f32` range saturate to
    /// `±f32::MAX`. Uses a lock-free CAS retry loop (see [`EditorFeedback`]).
    #[inline]
    pub fn record_poly_mod(&self, id: u32, amount: f64) {
        if let Ok(idx) = self.poly_slots.binary_search_by_key(&id, |s| s.id)
            && self.poly_slots[idx].record(amount)
        {
            self.any_poly_active.store(true, Ordering::Release);
        }
    }

    /// Audio/main thread (RT-safe: zero allocations, zero locks): clear all
    /// polyphonic modulation summaries (e.g. on reset/deactivate/stop/silence).
    /// Returns `true` when any slot was active and cleared.
    #[inline]
    pub fn clear_poly_mod(&self) -> bool {
        if !self.any_poly_active.load(Ordering::Acquire) {
            return false;
        }
        if !self.any_poly_active.swap(false, Ordering::AcqRel) {
            return false;
        }
        for slot in &self.poly_slots {
            slot.clear();
        }
        true
    }

    /// Read the current polyphonic modulation range `(min, max)` for `id`.
    #[must_use]
    pub fn poly_range(&self, id: u32) -> Option<(f64, f64)> {
        // Fast path: no voice modulates anything (the common case), so skip
        // the binary search and the slot read entirely.
        if !self.any_poly_active.load(Ordering::Acquire) {
            return None;
        }
        self.poly_slots
            .binary_search_by_key(&id, |s| s.id)
            .ok()
            .and_then(|idx| self.poly_slots[idx].read())
    }

    /// Build the combined [`ParamModulation`] snapshot for `id` using `mono`
    /// from the parameter store plus the tracked polyphonic range.
    #[must_use]
    pub fn modulation(&self, id: u32, mono: f64) -> ParamModulation {
        ParamModulation {
            mono,
            poly_range: self.poly_range(id),
        }
    }

    /// Audio-thread safe (single atomic load) check for whether an open editor
    /// has registered a wakeup callback. Format wrappers check this before
    /// signalling `HostSignal::EDITOR_WAKE` so headless/closed-editor
    /// automation never wakes the host main thread unnecessarily.
    #[inline]
    #[must_use]
    pub fn has_waker(&self) -> bool {
        self.has_waker.load(Ordering::Acquire)
    }

    /// Install or clear the editor's 0 Hz render-loop wakeup callback.
    pub fn set_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        let mut slot = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.has_waker.store(waker.is_some(), Ordering::Release);
        *slot = waker;
    }

    /// Main thread: invoke the registered editor waker (if an editor is open).
    /// Releases the internal lock before calling the callback.
    pub fn wake_editor(&self) {
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(wake) = waker {
            wake();
        }
    }
}

/// Everything an editor asks of its host, implemented once per format
/// wrapper and handed to the editor inside its [`PluginContext`].
///
/// The [`EditorBridge`] supertrait carries the parameter gestures, reads,
/// custom state and resize request. The methods here are the host
/// notifications a format may or may not have; each defaults to "this
/// format has no such call". Every method may be called from any thread the
/// editor runs on: a wrapper whose host API is main-thread-only queues the
/// call on its [`HostQueue`](crate::host_queue::HostQueue) and makes it in
/// its main-thread callback.
pub trait HostContext: EditorBridge {
    /// Which of the bridge's notifications are already safe off the host's
    /// UI thread. Metadata only.
    fn delivery(&self) -> EditorNotificationDelivery {
        EditorNotificationDelivery::HostThread
    }

    /// The project changed outside the parameters (CLAP
    /// `state.mark_dirty`, VST3 `IComponentHandler2::setDirty`).
    fn mark_dirty(&self) {}

    /// Open or close a group of edits the host treats as one undo step
    /// (VST3 `IComponentHandler2::startGroupEdit` / `finishGroupEdit`,
    /// CLAP `clap.undo/4`).
    fn group_edits(&self, _edge: EditGroup) {}

    /// Open a named group of edits (the host's undo-history label, e.g.
    /// "Load preset"). Formats without labels ignore the name; the default
    /// forwards to [`Self::group_edits`].
    fn begin_group_named(&self, _label: &str) {
        self.group_edits(EditGroup::Begin);
    }

    /// Close a group opened by [`Self::begin_group_named`], naming the
    /// action. The default forwards to [`Self::group_edits`].
    fn end_group_named(&self, _label: &str) {
        self.group_edits(EditGroup::End);
    }

    /// Inform the host which parameter control is currently hovered by the
    /// pointer (`None` when no control is hovered; CLAP `clap.param-hovered/1`).
    fn param_hovered(&self, _id: Option<u32>) {}

    /// Ask the host to perform an undo step (CLAP `clap.undo/4`).
    fn request_undo(&self) {}

    /// Ask the host to perform a redo step (CLAP `clap.undo/4`).
    fn request_redo(&self) {}

    /// Ask the host to deactivate and reactivate the plugin, for a change
    /// the processor can only pick up in `activate` (CLAP
    /// `host.request_restart`, VST3 `restartComponent`).
    fn request_restart(&self) {}

    /// Show the host's context menu for `target` at `(x, y)`, logical
    /// points from the editor's top-left corner (CLAP `context-menu.popup`,
    /// VST3 `IComponentHandler3::createContextMenu`). The plugin's own items
    /// come from [`MainThreadHooks::menu_items`](crate::main_thread::MainThreadHooks::menu_items).
    /// `true` when the request was made or queued; `false` when the format
    /// or host has no host menu, and the editor should show its own.
    fn context_menu(&self, _target: MenuTarget, _x: i32, _y: i32) -> bool {
        false
    }

    /// The plugin's note names, voice info or ports changed.
    fn notify(&self, _notice: HostNotice) {}

    /// The editor's window moved to another OS scale. See
    /// [`PluginContext::window_rescaled`].
    fn window_rescaled(&self, _scale: f64) {}

    /// A key the editor's own top-level window didn't use; `true` when the
    /// host took it. See [`PluginContext::unhandled_key`].
    #[cfg(feature = "keyboard")]
    fn unhandled_key(&self, _key: &keyboard_types::KeyboardEvent) -> bool {
        false
    }

    /// Forward an unhandled Wayland XKB key event to the host
    /// (`clap.gui-xkb-key-forwarding/1`). Any thread.
    fn forward_xkb_key(
        &self,
        _keycode: u32,
        _keysym: u32,
        _modifiers: u32,
        _pressed: bool,
    ) -> bool {
        false
    }

    /// Current host indication state (automation state/colour and controller
    /// mapping) for parameter `id` (`clap.param-indication/4`).
    fn param_indication(&self, _id: u32) -> ParamIndicationState {
        ParamIndicationState::default()
    }

    /// Monotonic revision counter bumped whenever any parameter's
    /// [`ParamIndicationState`] changes.
    fn param_indication_revision(&self) -> u64 {
        0
    }

    /// Current live modulation offsets (mono + optional poly range, in plain
    /// units) for parameter `id` (`CLAP_EVENT_PARAM_MOD`).
    fn param_modulation(&self, _id: u32) -> ParamModulation {
        ParamModulation::default()
    }

    /// Register or clear a main-thread wakeup callback that nudges the open
    /// editor's 0 Hz render loop when host automation, modulation, or
    /// indications change.
    fn set_editor_waker(&self, _waker: Option<Arc<dyn Fn() + Send + Sync>>) {}
}

/// A [`ClosureBridge`] is a host with no optional notifications.
impl HostContext for ClosureBridge {}

/// A bare [`EditorBridge`] seen as a [`HostContext`] with no optional
/// notifications.
struct BridgeHost(Arc<dyn EditorBridge>);

impl EditorBridge for BridgeHost {
    fn begin_edit(&self, id: u32) {
        self.0.begin_edit(id);
    }
    fn set_param(&self, id: u32, normalized: f64) {
        self.0.set_param(id, normalized);
    }
    fn end_edit(&self, id: u32) {
        self.0.end_edit(id);
    }
    fn request_resize(&self, w: u32, h: u32) -> bool {
        self.0.request_resize(w, h)
    }
    fn get_param(&self, id: u32) -> f64 {
        self.0.get_param(id)
    }
    fn get_param_plain(&self, id: u32) -> f64 {
        self.0.get_param_plain(id)
    }
    fn format_param(&self, id: u32) -> String {
        self.0.format_param(id)
    }
    fn format_param_into(&self, id: u32, out: &mut String) {
        self.0.format_param_into(id, out);
    }
    fn get_meter(&self, id: u32) -> f32 {
        self.0.get_meter(id)
    }
    fn get_state(&self) -> Vec<u8> {
        self.0.get_state()
    }
    fn set_state(&self, data: Vec<u8>) {
        self.0.set_state(data);
    }
    fn transport(&self) -> Option<TransportInfo> {
        self.0.transport()
    }
}

impl HostContext for BridgeHost {}

/// Context passed to [`Editor::open`]: the wrapper's [`HostContext`], the
/// background-task lanes and the typed parameter store.
///
/// Plugin authors `Deref` to `&P` and read fields directly:
/// `state.gain.read()`. The default `P = dyn Params` keeps the
/// trait-object boundary (`Editor::open(ctx: PluginContext)`) one-typed;
/// editor crates that want typed access (moose-egui, moose-slint,
/// moose-iced) carry their own `<P>` and reconstitute `PluginContext<P>`
/// internally via [`PluginContext::with_params`] using the `Arc<P>` they
/// stored at editor construction.
///
/// `Clone` is a few refcount bumps. Editors that need to hand the context
/// to UI worker threads or animation timers clone freely.
pub struct PluginContext<P: ?Sized = dyn Params> {
    host: Arc<dyn HostContext>,
    /// The bridge gestures, reads and state go through: the host itself
    /// unless an editor-side adapter replaced it ([`Self::with_bridge`]).
    bridge: Arc<dyn EditorBridge>,
    delivery: EditorNotificationDelivery,
    /// Background-task spawner bundle (one lane per declared task type),
    /// stamped by the format wrapper from `PluginExport::task_spawner`
    /// when the plugin wired `tasks:`. Lets the editor schedule work via
    /// [`Self::tasks`]. `None` for a plugin with no background tasks.
    tasks: Option<AnyTaskSpawner>,
    params: Arc<P>,
}

/// One edge of a group of parameter edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditGroup {
    Begin,
    End,
}

impl<P: ?Sized> Clone for PluginContext<P> {
    fn clone(&self) -> Self {
        Self {
            host: Arc::clone(&self.host),
            bridge: Arc::clone(&self.bridge),
            delivery: self.delivery,
            tasks: self.tasks.clone(),
            params: Arc::clone(&self.params),
        }
    }
}

impl<P: ?Sized> PluginContext<P> {
    /// Build a context from the wrapper's [`HostContext`] and the plugin's
    /// typed param store. Add background-task scheduling with
    /// [`Self::with_tasks`].
    pub fn from_host(host: Arc<dyn HostContext>, params: Arc<P>) -> Self {
        let delivery = host.delivery();
        Self {
            bridge: Arc::clone(&host) as Arc<dyn EditorBridge>,
            host,
            delivery,
            tasks: None,
            params,
        }
    }

    /// Build a context from a bare [`EditorBridge`]: a host with none of
    /// the optional notifications. Tests and editor harnesses use this;
    /// format wrappers implement [`HostContext`] and call
    /// [`Self::from_host`].
    pub fn new(bridge: Arc<dyn EditorBridge>, params: Arc<P>) -> Self {
        Self::from_host(Arc::new(BridgeHost(bridge)), params)
    }

    /// Tell the host the project changed in a way it cannot see through
    /// parameters (custom state edited in the editor), so it offers to save.
    /// Parameter edits need no call: the host tracks those itself. A no-op
    /// on formats without the API (AU, standalone). Any thread.
    pub fn mark_dirty(&self) {
        self.host.mark_dirty();
    }

    /// The open window moved to another OS scale (Windows monitor DPI, X11
    /// `Xft.dpi`) and kept its logical size. Call it before asking the host
    /// for that size with [`Self::request_resize`], which then converts at
    /// the new scale. Not for host-set scales. Any thread.
    pub fn window_rescaled(&self, scale: f64) {
        self.host.window_rescaled(scale);
    }

    /// Offer the host a key the editor's top-level window didn't use;
    /// true when the host took it. Embedded editors never call it: their
    /// host's window gets unused keys by itself. Any thread.
    #[cfg(feature = "keyboard")]
    #[must_use]
    pub fn unhandled_key(&self, key: &keyboard_types::KeyboardEvent) -> bool {
        self.host.unhandled_key(key)
    }

    /// Forward an unhandled XKB key event from an embedded/nested Wayland
    /// editor to the host (`clap.gui-xkb-key-forwarding/1`). Returns `true`
    /// when queued for host delivery. Any thread.
    #[must_use]
    pub fn forward_xkb_key(
        &self,
        keycode: u32,
        keysym: u32,
        modifiers: u32,
        pressed: bool,
    ) -> bool {
        self.host
            .forward_xkb_key(keycode, keysym, modifiers, pressed)
    }

    /// Start a group of edits the host treats as one (one undo step), such
    /// as a preset morph that moves several parameters. Close it with
    /// [`Self::end_group`]; the gestures inside still need
    /// `begin_edit` / `end_edit`. A no-op on formats without the API. Any
    /// thread.
    pub fn begin_group(&self) {
        self.host.group_edits(EditGroup::Begin);
    }

    /// Close the group started by [`Self::begin_group`].
    pub fn end_group(&self) {
        self.host.group_edits(EditGroup::End);
    }

    /// [`Self::begin_group`] with an action label for the host's undo history.
    pub fn begin_group_named(&self, label: &str) {
        self.host.begin_group_named(label);
    }

    /// [`Self::end_group`] with an action label for the host's undo history.
    pub fn end_group_named(&self, label: &str) {
        self.host.end_group_named(label);
    }

    /// Report the parameter control currently under the pointer (`None` when
    /// none is hovered). Forwarded to CLAP `clap.param-hovered/1` when enabled.
    /// Any thread.
    pub fn param_hovered(&self, id: Option<u32>) {
        self.host.param_hovered(id);
    }

    /// Ask the host to undo the last step (CLAP `clap.undo/4`). Any thread.
    pub fn request_undo(&self) {
        self.host.request_undo();
    }

    /// Ask the host to redo the last undone step (CLAP `clap.undo/4`). Any thread.
    pub fn request_redo(&self) {
        self.host.request_redo();
    }

    /// Ask the host to deactivate and reactivate the plugin, for a change
    /// the processor only picks up in `activate` (an oversampling switch
    /// that changes latency). A no-op where the format has no such call.
    /// Any thread.
    pub fn request_restart(&self) {
        self.host.request_restart();
    }

    /// Show the host's context menu for `target` (a parameter's automation
    /// and MIDI-learn entries, plus the plugin's own
    /// [`MainThreadHooks::menu_items`](crate::main_thread::MainThreadHooks::menu_items))
    /// at `(x, y)`, logical points from the editor's top-left corner.
    /// `false` when the host has no such menu; show the editor's own then.
    /// Any thread.
    #[must_use]
    pub fn context_menu(&self, target: MenuTarget, x: i32, y: i32) -> bool {
        self.host.context_menu(target, x, y)
    }

    /// Tell the host `notice` changed (CLAP `note_name.changed`,
    /// `voice_info.changed`). A no-op on formats without the API. Any
    /// thread except the audio thread.
    pub fn notify_host(&self, notice: HostNotice) {
        self.host.notify(notice);
    }

    /// Current host indication state (automation state/colour and mapped
    /// controller metadata) for parameter `id`.
    #[must_use]
    pub fn param_indication(&self, id: impl Into<u32>) -> ParamIndicationState {
        self.host.param_indication(id.into())
    }

    /// Monotonic revision counter for host parameter indications.
    #[must_use]
    pub fn param_indication_revision(&self) -> u64 {
        self.host.param_indication_revision()
    }

    /// Live modulation offsets (mono + optional poly range, plain units) for
    /// parameter `id`.
    #[must_use]
    pub fn param_modulation(&self, id: impl Into<u32>) -> ParamModulation {
        self.host.param_modulation(id.into())
    }

    /// Register (`Some`) or clear (`None`) a wakeup callback that wakes the
    /// editor's 0 Hz render loop when host automation, modulation, or
    /// parameter indications change.
    pub fn set_editor_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.host.set_editor_waker(waker);
    }

    /// Which notifications the format already queues safely.
    #[must_use]
    pub fn notification_delivery(&self) -> EditorNotificationDelivery {
        self.delivery
    }

    /// Override the notification delivery reported by
    /// [`Self::notification_delivery`] (for test harnesses built with
    /// [`Self::new`] or [`Self::from_closures`]).
    #[must_use]
    pub fn with_notification_delivery(mut self, delivery: EditorNotificationDelivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// Install an editor-side bridge adapter without losing task lanes, the
    /// typed parameter store, or the host's notifications.
    #[must_use]
    pub fn with_bridge(mut self, bridge: Arc<dyn EditorBridge>) -> Self {
        self.bridge = bridge;
        self
    }

    /// Attach the background-task spawner (from
    /// `PluginExport::task_spawner`). Format wrappers call this when
    /// building the editor context.
    #[must_use]
    pub fn with_tasks(mut self, tasks: Option<AnyTaskSpawner>) -> Self {
        self.tasks = tasks;
        self
    }

    /// The background-task spawner for task type `T`, or `None` if the
    /// plugin declared no `tasks:` lane of that type. Scheduling with it is
    /// wait-free, so it is safe from the GUI thread.
    #[must_use]
    pub fn tasks<T: Send + 'static>(&self) -> Option<TaskSpawner<T>> {
        self.tasks.as_ref().and_then(AnyTaskSpawner::downcast::<T>)
    }

    /// Access the underlying bridge handle. Editors that want to clone
    /// the bridge into a worker thread without cloning the surrounding
    /// `PluginContext` use this.
    #[must_use]
    pub fn bridge(&self) -> &Arc<dyn EditorBridge> {
        &self.bridge
    }

    /// The wrapper's host handle, for editors that pass it to a worker.
    #[must_use]
    pub fn host(&self) -> &Arc<dyn HostContext> {
        &self.host
    }

    /// Access the typed param store as an `Arc`. Use this when you
    /// need to capture the params in a `'static` closure (e.g. an iced
    /// `Subscription` or a worker thread).
    #[must_use]
    pub fn params(&self) -> &Arc<P> {
        &self.params
    }

    /// Replace the param-store generic parameter while reusing the
    /// same host and bridge. Used by editor crates that receive the
    /// dyn-erased `PluginContext` from [`Editor::open`] and want the typed
    /// `PluginContext<P>` for their UI closure.
    pub fn with_params<Q: ?Sized>(&self, params: Arc<Q>) -> PluginContext<Q> {
        PluginContext {
            host: Arc::clone(&self.host),
            bridge: Arc::clone(&self.bridge),
            delivery: self.delivery,
            tasks: self.tasks.clone(),
            params,
        }
    }

    pub fn begin_edit(&self, id: impl Into<u32>) {
        self.bridge.begin_edit(id.into());
    }
    pub fn set_param(&self, id: impl Into<u32>, normalized: f64) {
        self.bridge.set_param(id.into(), normalized);
    }
    pub fn end_edit(&self, id: impl Into<u32>) {
        self.bridge.end_edit(id.into());
    }
    /// Begin + set + end in one call. Use for click-to-toggle widgets
    /// and similar single-shot edits where the gesture and the value
    /// arrive together.
    pub fn automate(&self, id: impl Into<u32>, normalized: f64) {
        let id = id.into();
        self.bridge.begin_edit(id);
        self.bridge.set_param(id, normalized);
        self.bridge.end_edit(id);
    }
    /// Ask the host to resize the editor to `(w, h)` logical points.
    /// `true` means the request was made, or queued for the host's UI thread
    /// when called from another thread (VST3); the size is settled only when
    /// the host calls [`Editor::set_size`].
    ///
    /// **Re-entrancy:** call this from your editor's own event / render loop,
    /// not synchronously from inside an [`Editor`] method the host drives
    /// (`open`, `set_size`, `size`, `state_changed`, `close`). Several
    /// wrappers hold an internal editor lock across those calls, and on some
    /// formats `request_resize` reaches back into it - directly (AU) or via a
    /// host that answers `resizeView` synchronously (VST3). Such a re-entrant
    /// call is deferred (applied on a later frame) rather than applied inline,
    /// so a "correct my aspect ratio from within `set_size`" pattern won't
    /// take effect immediately; do that shaping by returning the adjusted size
    /// or requesting from the next frame instead.
    #[must_use]
    pub fn request_resize(&self, w: u32, h: u32) -> bool {
        self.bridge.request_resize(w, h)
    }
    pub fn format_param(&self, id: impl Into<u32>) -> String {
        self.bridge.format_param(id.into())
    }
    /// Format into a caller-owned buffer. See
    /// [`EditorBridge::format_param_into`] for the allocation
    /// trade-off - the caller's buffer is reused, but bridges that
    /// don't override the default impl still allocate internally.
    pub fn format_param_into(&self, id: impl Into<u32>, out: &mut String) {
        self.bridge.format_param_into(id.into(), out);
    }
    pub fn get_meter(&self, id: impl Into<u32>) -> f32 {
        self.bridge.get_meter(id.into())
    }
    #[must_use]
    pub fn get_state(&self) -> Vec<u8> {
        self.bridge.get_state()
    }
    /// Hand custom state to the plugin (its `load_state`) and mark the
    /// project dirty, since the host cannot see this change otherwise.
    pub fn set_state(&self, data: Vec<u8>) {
        self.bridge.set_state(data);
        self.mark_dirty();
    }
    #[must_use]
    pub fn transport(&self) -> Option<TransportInfo> {
        self.bridge.transport()
    }
}

impl PluginContext<dyn Params> {
    /// Build a dyn-erased context from a [`ClosureBridge`]: a host with no
    /// optional notifications. Tests and editor harnesses use this.
    pub fn from_closures(bridge: ClosureBridge, params: Arc<dyn Params>) -> Self {
        Self::from_host(Arc::new(bridge), params)
    }
}

impl<P: Params + 'static> PluginContext<P> {
    /// Drop the typed `<P>` and return the dyn-erased context that
    /// crosses the `Editor::open` trait-object boundary.
    #[must_use]
    pub fn dyn_erase(self) -> PluginContext<dyn Params> {
        PluginContext {
            host: self.host,
            bridge: self.bridge,
            delivery: self.delivery,
            tasks: self.tasks,
            params: self.params as Arc<dyn Params>,
        }
    }
}

/// Plugin authors read parameter fields directly via `Deref`:
/// `state.gain.read()`, `state.bypass.value()`. The `state`
/// here is `&PluginContext<MyParams>` and `Deref::Target = MyParams`.
impl<P: ?Sized> Deref for PluginContext<P> {
    type Target = P;
    fn deref(&self) -> &P {
        &self.params
    }
}

/// Build a [`PluginContext`] backed only by `params`. All write
/// closures are no-ops; reads delegate to the params `Arc`; the
/// transport reports the deterministic
/// [`crate::events::TransportInfo::for_screenshot`] state so
/// screenshot tests stay reproducible across CI runs.
///
/// Used by editor backends inside their `Editor::screenshot()` impl,
/// and re-exported from `moose-test` for plugin authors that want to
/// drive snapshot tests directly.
pub fn for_test_params(params: Arc<dyn Params>) -> PluginContext<dyn Params> {
    let p_get = Arc::clone(&params);
    let p_plain = Arc::clone(&params);
    let p_fmt = Arc::clone(&params);
    let transport = TransportInfo::for_screenshot();
    PluginContext::from_closures(
        ClosureBridge {
            begin_edit: Box::new(|_| {}),
            set_param: Box::new(|_, _| {}),
            end_edit: Box::new(|_| {}),
            request_resize: Box::new(|_, _| false),
            get_param: Box::new(move |id| p_get.get_normalized(id).unwrap_or(0.5)),
            get_param_plain: Box::new(move |id| p_plain.get_plain(id).unwrap_or(0.0)),
            format_param: Box::new(move |id| {
                let plain = p_fmt.get_plain(id).unwrap_or(0.0);
                p_fmt
                    .format_value(id, plain)
                    .unwrap_or_else(|| format!("{plain:.2}"))
            }),
            get_meter: Box::new(|_| 0.0),
            get_state: Box::new(Vec::new),
            set_state: Box::new(|_| {}),
            transport: Box::new(move || Some(transport)),
        },
        params,
    )
}

// ---------------------------------------------------------------------------
// Precision-routed parameter reads
//
// The editor-bridge surface is sample-agnostic (`f64` on the wire, the
// lossless lowest-common-denominator that round-trips any host
// automation precision). These two extension traits route the call
// site to the user's chosen precision - same pattern as
// `FloatParamReadF32` / `FloatParamReadF64` for the audio-thread
// param reads. Brought into scope via `pub use ... as _;` in each
// prelude:
//   - `prelude` / `prelude32`        → `PluginContextReadF32`
//   - `prelude64` / `prelude64m`     → `PluginContextReadF64`
//
// Single-prelude code dispatches unambiguously. Importing both
// preludes in the same file collides on `get_param` - the right
// error if the file hasn't committed to a precision.
// ---------------------------------------------------------------------------

/// `f32`-precision parameter reads on `PluginContext`. Brought into
/// scope by `moose::prelude` / `moose::prelude32` / `moose::prelude64m`
/// (the `f32`-buffer preludes). GUI binding crates (slint, egui,
/// iced) take `f32` natively, so this is the common case.
pub trait PluginContextReadF32 {
    /// Normalized `[0, 1]` value of the parameter, narrowed to `f32`.
    fn get_param(&self, id: impl Into<u32>) -> f32;
    /// Plain (denormalized) value of the parameter, narrowed to `f32`.
    fn get_param_plain(&self, id: impl Into<u32>) -> f32;
}

/// `f64`-precision parameter reads on `PluginContext`. Brought into
/// scope by `moose::prelude64`. Same surface as
/// [`PluginContextReadF32`] but returns the bridge's `f64` value
/// directly without narrowing.
pub trait PluginContextReadF64 {
    /// Normalized `[0, 1]` value of the parameter.
    fn get_param(&self, id: impl Into<u32>) -> f64;
    /// Plain (denormalized) value of the parameter.
    fn get_param_plain(&self, id: impl Into<u32>) -> f64;
}

impl<P: ?Sized> PluginContextReadF32 for PluginContext<P> {
    fn get_param(&self, id: impl Into<u32>) -> f32 {
        self.bridge.get_param(id.into()).to_f32()
    }
    fn get_param_plain(&self, id: impl Into<u32>) -> f32 {
        self.bridge.get_param_plain(id.into()).to_f32()
    }
}

impl<P: ?Sized> PluginContextReadF64 for PluginContext<P> {
    fn get_param(&self, id: impl Into<u32>) -> f64 {
        self.bridge.get_param(id.into())
    }
    fn get_param_plain(&self, id: impl Into<u32>) -> f64 {
        self.bridge.get_param_plain(id.into())
    }
}

/// Constrain a host-requested logical size to an editor's
/// [`Editor::min_size`] / [`Editor::max_size`] / [`Editor::aspect_ratio`].
/// Shared by every format wrapper so they enforce identical constraints.
///
/// With an aspect ratio set, fit the *largest on-ratio rectangle that fits
/// inside* the requested box: derive height from width and keep it if it
/// fits, otherwise the width is the limiting axis and height drives it. The
/// result is `<=` the request on both axes, so the editor surface never
/// exceeds the host window and can never clip - whatever odd size a host
/// hands us (some skip an aspect pre-flight and pass raw drag dimensions),
/// the worst case is an on-ratio letterbox inside the window. The rule is a
/// pure function of `(w, h)` - no "which edge moved" guess - so a drag can't
/// make the chosen axis flip and judder. `u64` arithmetic for the
/// multiplication so a hypothetical `(u32::MAX, 1)` aspect doesn't overflow
/// before the clamp lands.
#[must_use]
pub fn fit_logical_size(w: u32, h: u32, editor: &dyn Editor) -> (u32, u32) {
    fit_size(
        w,
        h,
        editor.min_size(),
        editor.max_size(),
        editor.aspect_ratio(),
    )
}

/// Same fit as [`fit_logical_size`] but over raw constraints rather than
/// an `&dyn Editor`. Lets call sites that have already captured the
/// bounds (e.g. an Objective-C resize callback that can't carry a trait
/// object) reuse the identical rule.
#[must_use]
pub fn fit_size(
    w: u32,
    h: u32,
    min: (u32, u32),
    max: (u32, u32),
    aspect: Option<(u32, u32)>,
) -> (u32, u32) {
    let (min_w, min_h) = min;
    let (max_w, max_h) = max;
    let mut w = w.clamp(min_w.max(1), max_w);
    let mut h = h.clamp(min_h.max(1), max_h);
    if let Some((num64, denom64)) = ratio64(aspect) {
        // The on-ratio height for this width. Unclamped so the comparison
        // sees the true ratio, not a bound-pinned value.
        let h_from_w = u64::from(w) * denom64 / num64;
        if h_from_w <= u64::from(h) {
            // Width is the limiting axis: shrink height onto the ratio.
            h = derive_height(w, min_h, max_h, num64, denom64).0;
        } else {
            // Height is the limiting axis: shrink width onto the ratio.
            w = derive_width(h, min_w, max_w, num64, denom64).0;
        }
    }
    (w, h)
}

/// Clamp a host-committed size to the editor's `[min, max]` bounds only,
/// leaving the aspect ratio untouched so the editor fills the host window
/// exactly. The commit-time counterpart to [`fit_logical_size`]: on-ratio
/// shaping already happened during the host's drag negotiation (a preflight
/// such as VST3 `checkSizeConstraint`), so re-fitting onto the ratio here
/// would only floor the editor a pixel under the window and leave an
/// unpainted letterbox line. The `max` clamp keeps the surface inside the
/// window; the `min` clamp upholds the editor's "can't render smaller than
/// this" floor even when a host hands over a too-small box.
#[must_use]
pub fn clamp_logical_size(w: u32, h: u32, editor: &dyn Editor) -> (u32, u32) {
    let (min_w, min_h) = editor.min_size();
    let (max_w, max_h) = editor.max_size();
    (w.clamp(min_w.max(1), max_w), h.clamp(min_h.max(1), max_h))
}

/// A usable `(num, denom)` ratio as `u64`, or `None` when no aspect is set
/// or either term is zero. `u64` so the on-ratio multiplications below can't
/// overflow before the clamp lands (a hypothetical `(u32::MAX, 1)` aspect).
fn ratio64(aspect: Option<(u32, u32)>) -> Option<(u64, u64)> {
    match aspect {
        Some((num, denom)) if num > 0 && denom > 0 => Some((u64::from(num), u64::from(denom))),
        _ => None,
    }
}

/// On-ratio height for `w`, clamped into `[min_h, max_h]`. The flag reports
/// whether the clamp moved the value (i.e. a bound was hit), so the caller
/// knows whether the source axis needs re-deriving to stay on-ratio.
#[allow(clippy::cast_possible_truncation)]
fn derive_height(w: u32, min_h: u32, max_h: u32, num64: u64, denom64: u64) -> (u32, bool) {
    let on_ratio = (u64::from(w) * denom64 / num64).clamp(1, u64::from(u32::MAX)) as u32;
    let clamped = on_ratio.clamp(min_h.max(1), max_h);
    (clamped, clamped != on_ratio)
}

/// On-ratio width for `h`, clamped into `[min_w, max_w]`. Flag as in
/// [`derive_height`].
#[allow(clippy::cast_possible_truncation)]
fn derive_width(h: u32, min_w: u32, max_w: u32, num64: u64, denom64: u64) -> (u32, bool) {
    let on_ratio = (u64::from(h) * num64 / denom64).clamp(1, u64::from(u32::MAX)) as u32;
    let clamped = on_ratio.clamp(min_w.max(1), max_w);
    (clamped, clamped != on_ratio)
}

/// Minimum supported editor DPI scale factor.
pub const MIN_EDITOR_SCALE: f64 = 0.25;
/// Maximum supported editor DPI scale factor.
pub const MAX_EDITOR_SCALE: f64 = 8.0;

/// Convert logical editor points to physical host pixels using `scale`,
/// clamping valid positive finite scales into `0.25..=8.0`.
/// Non-finite or non-positive scales fall back to `1.0`.
#[must_use]
pub fn logical_to_phys(lw: u32, lh: u32, scale: f64) -> (u32, u32) {
    scale_size(lw, lh, scale, |axis, factor| axis * factor)
}

/// Convert physical host pixels to logical editor points using `scale`,
/// clamping valid positive finite scales into `0.25..=8.0`.
/// Non-finite or non-positive scales fall back to `1.0`.
#[must_use]
pub fn phys_to_logical(pw: u32, ph: u32, scale: f64) -> (u32, u32) {
    scale_size(pw, ph, scale, |axis, factor| axis / factor)
}

fn scale_size(w: u32, h: u32, scale: f64, convert: impl Fn(f64, f64) -> f64) -> (u32, u32) {
    if !scale.is_finite() || scale <= 0.0 || (scale - 1.0).abs() < f64::EPSILON {
        return (w, h);
    }
    let scale = scale.clamp(MIN_EDITOR_SCALE, MAX_EDITOR_SCALE);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let axis = |n: u32| match n {
        0 => 0,
        _ => (convert(f64::from(n), scale).round() as u32).max(1),
    };
    (axis(w), axis(h))
}

/// Fit a resizable editor during host negotiation, using one scale snapshot
/// for both conversions. A later host commit may have different constraints.
#[must_use]
pub fn fit_physical_size(w: u32, h: u32, scale: f64, editor: &dyn Editor) -> (u32, u32) {
    let (w, h) = phys_to_logical(w, h, scale);
    let (w, h) = fit_logical_size(w, h, editor);
    logical_to_phys(w, h, scale)
}

/// A host may commit a raw drag rectangle or one already fitted in preflight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeConstraint {
    FitAspect,
    ClampBounds,
}

impl ResizeConstraint {
    /// Apply constraints to a plugin-requested size. Fixed editors can still
    /// request distinct preset sizes even though they disallow host drags.
    #[must_use]
    pub fn target(self, editor: &dyn Editor, (w, h): (u32, u32)) -> (u32, u32) {
        if !editor.can_resize() {
            return (w, h);
        }
        match self {
            Self::FitAspect => fit_logical_size(w, h, editor),
            Self::ClampBounds => clamp_logical_size(w, h, editor),
        }
    }
}

/// Atomic host-vs-window scale precedence (`host` > `window` > `1.0`).
#[derive(Debug, Default)]
pub struct ScaleOrder {
    /// f64 bits, `0` = the host sent none.
    host: AtomicU64,
    /// f64 bits, `0` = no open window or unknown.
    window: AtomicU64,
}

impl ScaleOrder {
    /// The scale to convert host pixels and editor points with.
    #[must_use]
    pub fn effective(&self) -> f64 {
        self.host().or_else(|| self.window()).unwrap_or(1.0)
    }

    /// The host's content scale, if it sent one.
    #[must_use]
    pub fn host(&self) -> Option<f64> {
        from_bits(self.host.load(Ordering::Acquire))
    }

    /// The open window's own scale, if known.
    #[must_use]
    pub fn window(&self) -> Option<f64> {
        from_bits(self.window.load(Ordering::Acquire))
    }

    /// Record the host's content scale (clamped to `0.25..=8.0`).
    /// Non-finite or non-positive values clear it.
    pub fn set_host(&self, scale: f64) {
        self.host.store(to_bits(scale), Ordering::Release);
    }

    /// Forget the host's scale (a floating or nested window takes its
    /// scale from the window system).
    pub fn clear_host(&self) {
        self.host.store(0, Ordering::Release);
    }

    /// Record the window's own scale (clamped to `0.25..=8.0`).
    /// Non-finite or non-positive values clear it.
    pub fn set_window(&self, scale: f64) {
        self.window.store(to_bits(scale), Ordering::Release);
    }

    /// Refresh the window scale from `editor`.
    pub fn note_window(&self, editor: &dyn Editor) {
        self.set_window(editor.window_scale().unwrap_or(0.0));
    }
}

/// Centralized lock-free viewport & DPI scale coordinator shared across format
/// wrappers (CLAP, VST3, AU, AAX).
///
/// Owns:
/// - host vs. window scale precedence (`order`: `host` > `window` > `1.0`),
/// - `last_applied_host_scale` so host DPI reported while the GUI cell is
///   contended is replayed once free,
/// - `view_rect_scale_on(is_macos)` (`1.0` on macOS, `effective()` elsewhere),
/// - atomic `can_resize` cache (lock-free re-entry fallback),
/// - atomic `last_phys_size`, `in_flight_request_phys`, and `pending_resize`
///   (physical `(w << 32) | h`),
/// - monotonic `set_size_seq` incremented on every host `set_size` callback,
/// - lock-free `ui_thread_token` recording the host main/UI thread.
#[derive(Debug, Default)]
pub struct EditorViewportCoordinator {
    /// Host content scale versus the open editor's window scale, in the one
    /// moose precedence (`host` > `window` > `1.0`).
    pub order: ScaleOrder,
    /// Last host content scale actually applied to the editor via
    /// `set_scale_factor` (`0` = none applied yet).
    last_applied_host_scale: AtomicU64,
    /// Cached `editor.can_resize()` answered lock-free on re-entry.
    can_resize: AtomicBool,
    /// Last known non-zero physical/view-rect editor size `(w << 32) | h`
    /// (`0` = unknown).
    last_phys_size: AtomicU64,
    /// Physical/view-rect size `(w << 32) | h` currently in flight inside a
    /// plugin-initiated host `request_resize` (`0` = none).
    in_flight_request_phys: AtomicU64,
    /// Deferred physical/view-rect resize stashed while the GUI cell is busy.
    pending_resize: PendingSize,
    /// Monotonic counter incremented at the top of host `set_size` callbacks
    /// before `try_enter`, so callers can detect synchronous host `set_size`
    /// responses vs. silent-`true` `request_resize` hosts.
    set_size_seq: AtomicU64,
    /// Lock-free token of the host main/UI thread (`0` = unrecorded).
    ui_thread_token: AtomicU64,
}

/// RAII guard clearing an in-flight physical resize request on scope exit
/// unless superseded by a newer concurrent request.
pub struct InFlightRequestGuard<'a> {
    slot: &'a AtomicU64,
    packed: u64,
}

impl Drop for InFlightRequestGuard<'_> {
    fn drop(&mut self) {
        if self.packed != 0 {
            let _ = self
                .slot
                .compare_exchange(self.packed, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
    }
}

/// Backwards-compatible alias for [`EditorViewportCoordinator`].
pub type EditorScale = EditorViewportCoordinator;

impl EditorViewportCoordinator {
    /// The scale to convert host pixels and editor points with on platforms
    /// where host views use physical pixels (`host` > `window` > `1.0`).
    #[must_use]
    pub fn effective(&self) -> f64 {
        self.order.effective()
    }

    /// The host's content scale, if it sent one.
    #[must_use]
    pub fn host(&self) -> Option<f64> {
        self.order.host()
    }

    /// The open window's own scale, if known.
    #[must_use]
    pub fn window(&self) -> Option<f64> {
        self.order.window()
    }

    /// Record the host's content scale (clamped to `0.25..=8.0`).
    /// Non-finite or non-positive values clear it.
    pub fn set_host(&self, scale: f64) {
        self.order.set_host(scale);
    }

    /// Forget the host's scale (a floating or nested window takes its
    /// scale from the window system).
    pub fn clear_host(&self) {
        self.order.clear_host();
    }

    /// Record the window's own scale (clamped to `0.25..=8.0`).
    /// Non-finite or non-positive values clear it.
    pub fn set_window(&self, scale: f64) {
        self.order.set_window(scale);
    }

    /// Refresh the window scale from `editor`.
    pub fn note_window(&self, editor: &dyn Editor) {
        self.order.note_window(editor);
    }

    /// Refresh the window scale from `editor` and return `Some(dpi)` if
    /// `window` just transitioned from `None` to `Some(dpi)` with `dpi != 1.0`
    /// while `host` scale is still `None`.
    ///
    /// Wrappers use this right after `editor.open()` on non-macOS platforms to
    /// ask the host to resize its frame to match the newly-discovered monitor
    /// DPI instead of clipping at `1.0x`.
    #[must_use]
    pub fn note_window_first_dpi(&self, editor: &dyn Editor) -> Option<f64> {
        let prev = self.order.window();
        self.order.note_window(editor);
        let next = self.order.window()?;
        if prev.is_none() && self.order.host().is_none() && (next - 1.0).abs() > f64::EPSILON {
            Some(next)
        } else {
            None
        }
    }

    /// Record delivery only after the editor hook returns successfully.
    pub fn apply_scale(&self, editor: &mut dyn Editor, scale: f64) {
        editor.set_scale_factor(scale);
        self.set_applied_host_scale(scale);
    }

    /// A freshly created or attached editor needs the host scale even when
    /// the previous editor or its pre-open configuration already received it.
    pub fn replay_host_scale(&self, editor: &mut dyn Editor) {
        if let Some(scale) = self.host() {
            self.apply_scale(editor, scale);
        }
    }

    /// Deliver a scale deferred by reentry. A query-only host callback may
    /// instead schedule a wake without consuming it. Return the old scale
    /// for rollback if a frame refuses a size the editor needs.
    pub fn sync_host_scale(&self, editor: &mut dyn Editor) -> Option<f64> {
        let scale = self.host()?;
        let applied = self.applied_host_scale();
        if applied == Some(scale) {
            return None;
        }
        let previous = applied.or_else(|| self.window()).unwrap_or(1.0);
        self.apply_scale(editor, scale);
        Some(previous)
    }

    /// Keep a host's exact pixels as long as they still describe the editor.
    /// At 150%, both 601 px and 602 px correspond to 401 logical points.
    pub fn cache_editor_size(&self, editor: &dyn Editor, scale: f64) -> (u32, u32) {
        let logical = editor.size();
        if let Some((w, h)) = self.last_phys_size()
            && phys_to_logical(w, h, scale) == logical
        {
            return (w, h);
        }
        let size = logical_to_phys(logical.0, logical.1, scale);
        self.store_last_phys_size(size.0, size.1);
        size
    }

    /// Apply one approved host rectangle. Keep the exact extent only when
    /// the editor could actually accept it. `AppKit` handles its own backing scale.
    pub fn commit_resize(
        &self,
        editor: &mut dyn Editor,
        (w, h): (u32, u32),
        scale: f64,
        constraint: ResizeConstraint,
    ) -> bool {
        let requested = phys_to_logical(w, h, scale);
        let target = constraint.target(editor, requested);
        let accepted = if !cfg!(target_os = "macos") && target == requested {
            editor.set_view_size(target, (w, h))
        } else {
            editor.set_size(target.0, target.1)
        };
        if accepted {
            if editor.size() == requested {
                self.store_last_phys_size(w, h);
            } else {
                self.cache_editor_size(editor, scale);
            }
        }
        accepted
    }

    /// Return the previous grant to restore if the host declined a DPI change.
    /// A synchronous callback or detach supersedes the decision. Call this
    /// outside the editor borrow so the host can immediately commit a size.
    pub fn negotiate_scale(
        &self,
        proposed: (u32, u32),
        request: impl FnOnce(u32, u32) -> bool,
    ) -> Option<(u32, u32)> {
        let seq = self.set_size_seq();
        let scale = self.host();
        let previous = self.last_phys_size();
        if proposed.0 == 0
            || proposed.1 == 0
            || request(proposed.0, proposed.1)
            || self.set_size_seq() != seq
            || self.host() != scale
        {
            return None;
        }
        previous
    }

    /// Keep the new DPI if the last grant can accommodate the editor.
    /// Otherwise restore the previous presentation scale, including for
    /// fixed editors. Return whether the requested DPI could be applied.
    pub fn restore_grant(&self, editor: &mut dyn Editor, grant: (u32, u32), previous: f64) -> bool {
        let scale = self.view_rect_scale();
        let logical = phys_to_logical(grant.0, grant.1, scale);
        if editor.can_resize()
            && clamp_logical_size(logical.0, logical.1, editor) == logical
            && self.commit_resize(editor, grant, scale, ResizeConstraint::ClampBounds)
        {
            return true;
        }
        self.set_host(previous);
        self.apply_scale(editor, previous);
        self.commit_resize(editor, grant, previous, ResizeConstraint::ClampBounds);
        false
    }

    /// Finish embedding, returning a proposal only for newly discovered
    /// monitor DPI. Restore odd pixels granted before the window existed.
    pub fn attach(
        &self,
        editor: &mut dyn Editor,
        constraint: ResizeConstraint,
    ) -> Option<(u32, u32)> {
        self.set_can_resize(editor.can_resize());
        self.replay_host_scale(editor);
        let first_dpi = self.note_window_first_dpi(editor);
        if let Some(size) = self.take_pending_resize() {
            self.commit_resize(editor, size, self.view_rect_scale(), constraint);
        } else if !cfg!(target_os = "macos") && first_dpi.is_some() {
            let (w, h) = editor.size();
            return Some(self.logical_to_phys(w, h));
        } else {
            self.replay_grant(editor, self.view_rect_scale(), constraint);
        }
        None
    }

    /// A grant made before opening has no native surface to resize yet.
    /// Replay it only if logical dimensions alone would lose pixels.
    pub fn replay_grant(
        &self,
        editor: &mut dyn Editor,
        scale: f64,
        constraint: ResizeConstraint,
    ) -> (u32, u32) {
        let grant = self.cache_editor_size(editor, scale);
        let (w, h) = editor.size();
        if grant != logical_to_phys(w, h, scale) {
            self.commit_resize(editor, grant, scale, constraint);
        }
        grant
    }

    /// Release the native parent. A replacement view may already have
    /// provided its own size, so keep the editor's pending and last sizes.
    pub fn replace_parent(&self) {
        self.bump_set_size_seq();
        self.clear_in_flight_request();
        self.set_window(0.0);
        self.clear_applied_host_scale();
    }

    /// A full close also discards geometry. The instance keeps its host DPI.
    pub fn detach(&self) {
        self.replace_parent();
        self.clear_pending_resize();
        self.last_phys_size.store(0, Ordering::Release);
        self.set_can_resize(false);
    }

    /// Supersede both a deferred size and a possible silent acceptance.
    /// Return the outgoing proposal so a fixed editor can recognize its echo.
    pub fn acknowledge_resize(&self) -> Option<(u32, u32)> {
        self.bump_set_size_seq();
        self.clear_pending_resize();
        unpack_size(self.in_flight_request_phys.swap(0, Ordering::AcqRel))
    }

    /// Only queue sizes authorized for delivery. A fixed editor can accept
    /// its own preset request, but not an unrelated host drag during reentry.
    pub fn defer_host_resize(&self, size: (u32, u32), proposal: Option<(u32, u32)>) -> bool {
        if !self.can_resize() && proposal != Some(size) {
            return self.last_phys_size() == Some(size);
        }
        self.stash_pending_resize(size.0, size.1);
        true
    }

    /// The last host content scale actually applied to the editor.
    #[must_use]
    pub fn applied_host_scale(&self) -> Option<f64> {
        from_bits(self.last_applied_host_scale.load(Ordering::Acquire))
    }

    /// Record the host content scale that was applied to the editor.
    pub fn set_applied_host_scale(&self, scale: f64) {
        self.last_applied_host_scale
            .store(to_bits(scale), Ordering::Release);
    }

    /// Clear the recorded applied host scale (e.g. when switching to floating
    /// mode or tearing down).
    pub fn clear_applied_host_scale(&self) {
        self.last_applied_host_scale.store(0, Ordering::Release);
    }

    /// Whether a reported host scale has not yet been applied to the editor.
    #[must_use]
    pub fn has_pending_host_scale(&self) -> bool {
        self.host() != self.applied_host_scale()
    }

    /// Scale factor between host view-rect coordinates and editor logical
    /// points: always `1.0` on macOS (AppKit/Cocoa view rects are in logical
    /// points even on Retina displays), and [`Self::effective`] elsewhere.
    #[must_use]
    pub fn view_rect_scale(&self) -> f64 {
        self.view_rect_scale_on(cfg!(target_os = "macos"))
    }

    /// [`Self::view_rect_scale`] for an explicit platform flag, so the macOS
    /// `1.0` rule is unit-testable on every OS.
    #[must_use]
    pub fn view_rect_scale_on(&self, is_macos: bool) -> f64 {
        if is_macos { 1.0 } else { self.effective() }
    }

    /// Convert logical editor dimensions to host view-rect dimensions for the
    /// current platform.
    #[must_use]
    pub fn logical_to_phys(&self, lw: u32, lh: u32) -> (u32, u32) {
        logical_to_phys(lw, lh, self.view_rect_scale())
    }

    /// [`Self::logical_to_phys`] for an explicit `is_macos` view flag.
    #[must_use]
    pub fn logical_to_phys_on(&self, lw: u32, lh: u32, is_macos: bool) -> (u32, u32) {
        logical_to_phys(lw, lh, self.view_rect_scale_on(is_macos))
    }

    /// Convert host view-rect dimensions to logical editor dimensions for the
    /// current platform.
    #[must_use]
    pub fn phys_to_logical(&self, pw: u32, ph: u32) -> (u32, u32) {
        phys_to_logical(pw, ph, self.view_rect_scale())
    }

    /// [`Self::phys_to_logical`] for an explicit `is_macos` view flag.
    #[must_use]
    pub fn phys_to_logical_on(&self, pw: u32, ph: u32, is_macos: bool) -> (u32, u32) {
        phys_to_logical(pw, ph, self.view_rect_scale_on(is_macos))
    }

    /// Convert an editor-logical point to host view-rect coordinates (e.g.
    /// context menu popups).
    #[must_use]
    pub fn logical_to_view_point(&self, x: i32, y: i32, is_macos: bool) -> (i32, i32) {
        let scale = self.view_rect_scale_on(is_macos);
        #[allow(clippy::cast_possible_truncation)]
        let to_view = |v: i32| (f64::from(v) * scale).round() as i32;
        (to_view(x), to_view(y))
    }

    /// Convert a host view-rect point to editor-logical coordinates (e.g.
    /// VST3 `IParameterFinder::findParameter`).
    #[must_use]
    pub fn view_point_to_logical(&self, x: i32, y: i32, is_macos: bool) -> (i32, i32) {
        let scale = self.view_rect_scale_on(is_macos);
        if (scale - 1.0).abs() < f64::EPSILON {
            return (x, y);
        }
        #[allow(clippy::cast_possible_truncation)]
        let to_logical = |v: i32| (f64::from(v) / scale).round() as i32;
        (to_logical(x), to_logical(y))
    }

    /// Lock-free cached `editor.can_resize()` value for re-entrant callbacks.
    #[must_use]
    pub fn can_resize(&self) -> bool {
        self.can_resize.load(Ordering::Acquire)
    }

    /// Update the lock-free `can_resize` cache.
    pub fn set_can_resize(&self, can: bool) {
        self.can_resize.store(can, Ordering::Release);
    }

    /// Most recently cached non-zero physical/view-rect editor size.
    #[must_use]
    pub fn last_phys_size(&self) -> Option<(u32, u32)> {
        unpack_size(self.last_phys_size.load(Ordering::Acquire))
    }

    /// Cache a non-zero physical/view-rect editor size.
    pub fn store_last_phys_size(&self, w: u32, h: u32) {
        if w > 0 && h > 0 {
            self.last_phys_size
                .store(pack_size(w, h), Ordering::Release);
        }
    }

    /// Physical/view-rect size currently in flight inside a plugin-initiated
    /// host `request_resize` call, if any.
    #[must_use]
    pub fn in_flight_request_phys(&self) -> Option<(u32, u32)> {
        unpack_size(self.in_flight_request_phys.load(Ordering::Acquire))
    }

    /// Mark `(pw, ph)` as the in-flight physical/view-rect size for the
    /// duration of a host `request_resize` call so synchronous host `get_size`
    /// queries while the GUI cell is busy see `(pw, ph)` before any
    /// `pending_resize` is stashed.
    #[must_use]
    pub fn begin_in_flight_request(&self, pw: u32, ph: u32) -> InFlightRequestGuard<'_> {
        let packed = if pw > 0 && ph > 0 {
            let p = pack_size(pw, ph);
            self.in_flight_request_phys.store(p, Ordering::Release);
            p
        } else {
            0
        };
        InFlightRequestGuard {
            slot: &self.in_flight_request_phys,
            packed,
        }
    }

    /// Clear any in-flight physical resize request (e.g. once the host has
    /// synchronously answered via `set_size` / `onSize`).
    pub fn clear_in_flight_request(&self) {
        self.in_flight_request_phys.store(0, Ordering::Release);
    }

    /// Stash a deferred physical/view-rect resize while the GUI cell is busy.
    pub fn stash_pending_resize(&self, w: u32, h: u32) {
        self.pending_resize.stash(w, h);
    }

    /// Inspect any stashed physical/view-rect resize without clearing it.
    #[must_use]
    pub fn peek_pending_resize(&self) -> Option<(u32, u32)> {
        self.pending_resize.peek()
    }

    /// Take and clear any stashed physical/view-rect resize.
    #[must_use]
    pub fn take_pending_resize(&self) -> Option<(u32, u32)> {
        self.pending_resize.take()
    }

    /// Discard any stashed pending resize (e.g. after a direct resize
    /// succeeds).
    pub fn clear_pending_resize(&self) {
        self.pending_resize.clear();
    }

    /// Best known physical/view-rect size while the GUI cell is contended:
    /// pending resize if present, else in-flight host resize request, else
    /// last cached physical size.
    #[must_use]
    pub fn busy_phys_size(&self) -> Option<(u32, u32)> {
        self.peek_pending_resize()
            .or_else(|| self.in_flight_request_phys())
            .or_else(|| self.last_phys_size())
    }

    /// Current monotonic host `set_size` sequence counter.
    #[must_use]
    pub fn set_size_seq(&self) -> u64 {
        self.set_size_seq.load(Ordering::Acquire)
    }

    /// Increment and return the monotonic host `set_size` sequence counter.
    /// Call at the top of host `set_size` callbacks before `try_enter`.
    pub fn bump_set_size_seq(&self) -> u64 {
        self.set_size_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// Record the calling thread as the host main/UI thread.
    pub fn record_ui_thread(&self) {
        self.ui_thread_token
            .store(current_viewport_thread_token(), Ordering::Release);
    }

    /// Whether the calling thread matches the last recorded main/UI thread.
    #[must_use]
    pub fn is_ui_thread(&self) -> bool {
        let recorded = self.ui_thread_token.load(Ordering::Acquire);
        recorded != 0 && recorded == current_viewport_thread_token()
    }
}

fn current_viewport_thread_token() -> u64 {
    thread_local! {
        static TOKEN: u64 = {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            NEXT.fetch_add(1, Ordering::Relaxed)
        };
    }
    TOKEN.with(|&t| t)
}

/// One deferred `(width, height)` handed between threads; the newest wins.
/// A size with a zero side is never stored.
#[derive(Debug, Default)]
pub struct PendingSize(AtomicU64);

impl PendingSize {
    pub fn stash(&self, w: u32, h: u32) {
        if w > 0 && h > 0 {
            self.0.store(pack_size(w, h), Ordering::Release);
        }
    }

    /// Put back a size [`Self::take`] returned, unless a newer one arrived.
    pub fn restore(&self, (w, h): (u32, u32)) {
        if w > 0 && h > 0 {
            let _ =
                self.0
                    .compare_exchange(0, pack_size(w, h), Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn peek(&self) -> Option<(u32, u32)> {
        unpack_size(self.0.load(Ordering::Acquire))
    }

    #[must_use]
    pub fn take(&self) -> Option<(u32, u32)> {
        unpack_size(self.0.swap(0, Ordering::AcqRel))
    }

    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
}

fn pack_size(w: u32, h: u32) -> u64 {
    (u64::from(w) << 32) | u64::from(h)
}

fn unpack_size(packed: u64) -> Option<(u32, u32)> {
    #[allow(clippy::cast_possible_truncation)]
    let (w, h) = ((packed >> 32) as u32, packed as u32);
    (w > 0 && h > 0).then_some((w, h))
}

fn to_bits(scale: f64) -> u64 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(MIN_EDITOR_SCALE, MAX_EDITOR_SCALE).to_bits()
    } else {
        0
    }
}

fn from_bits(bits: u64) -> Option<f64> {
    (bits != 0).then(|| f64::from_bits(bits))
}

#[cfg(test)]
mod editor_scale_tests {
    use super::{
        Editor, EditorScale, EditorViewportCoordinator, PluginContext, RawWindowHandle,
        logical_to_phys, pack_size, phys_to_logical, unpack_size,
    };

    struct ScaleEditor(Option<f64>);

    impl Editor for ScaleEditor {
        fn size(&self) -> (u32, u32) {
            (400, 300)
        }
        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}
        fn close(&mut self) {}
        fn window_scale(&self) -> Option<f64> {
            self.0
        }
    }

    /// Every (host, window) combination against the rule written out:
    /// host if sent, else window if known, else 1.
    #[test]
    fn host_beats_window_beats_one() {
        let cases = [
            (None, None, 1.0),
            (None, Some(1.5), 1.5),
            (Some(2.0), None, 2.0),
            (Some(2.0), Some(1.5), 2.0),
            (Some(1.25), Some(3.0), 1.25),
            (Some(f64::NAN), Some(1.5), 1.5),
            (Some(0.0), Some(-1.0), 1.0),
        ];
        for (host, window, want) in cases {
            let s = EditorScale::default();
            if let Some(h) = host {
                s.set_host(h);
            }
            if let Some(w) = window {
                s.set_window(w);
            }
            assert_eq!(s.effective(), want, "host {host:?} window {window:?}");
        }
    }

    #[test]
    fn clearing_the_host_falls_back_to_the_window() {
        let s = EditorScale::default();
        s.set_host(2.0);
        s.set_window(1.5);
        s.clear_host();
        assert_eq!(s.host(), None);
        assert_eq!(s.effective(), 1.5);
    }

    #[test]
    fn view_rect_scale_macos_guard_always_returns_one() {
        let vp = EditorViewportCoordinator::default();
        vp.set_window(2.0);
        assert_eq!(vp.view_rect_scale_on(true), 1.0);
        assert_eq!(vp.view_rect_scale_on(false), 2.0);
        assert_eq!(vp.logical_to_view_point(100, 50, true), (100, 50));
        assert_eq!(vp.logical_to_view_point(100, 50, false), (200, 100));
        assert_eq!(vp.view_point_to_logical(200, 100, true), (200, 100));
        assert_eq!(vp.view_point_to_logical(200, 100, false), (100, 50));

        vp.set_host(1.5);
        assert_eq!(vp.view_rect_scale_on(true), 1.0);
        assert_eq!(vp.view_rect_scale_on(false), 1.5);
    }

    #[test]
    fn scale_clamping_and_pixel_conversions() {
        let vp = EditorViewportCoordinator::default();
        vp.set_host(0.05);
        assert_eq!(vp.host(), Some(0.25));
        vp.set_host(32.0);
        assert_eq!(vp.host(), Some(8.0));

        assert_eq!(logical_to_phys(400, 300, 1.5), (600, 450));
        assert_eq!(phys_to_logical(600, 450, 1.5), (400, 300));
        assert_eq!(logical_to_phys(400, 300, 16.0), (3200, 2400));
        assert_eq!(logical_to_phys(400, 300, 0.1), (100, 75));
        assert_eq!(logical_to_phys(400, 300, f64::NAN), (400, 300));
        assert_eq!(phys_to_logical(400, 300, -2.0), (400, 300));
        assert_eq!(logical_to_phys(0, 0, 2.0), (0, 0));
    }

    #[test]
    fn pending_resize_stash_clear_drain_and_busy_fallback() {
        let vp = EditorViewportCoordinator::default();
        assert_eq!(vp.busy_phys_size(), None);
        vp.store_last_phys_size(800, 600);
        assert_eq!(vp.busy_phys_size(), Some((800, 600)));

        // In-flight request overrides last_phys_size while busy, until a host
        // pending_resize supersedes it or the guard drops.
        {
            let _guard = vp.begin_in_flight_request(960, 720);
            assert_eq!(vp.in_flight_request_phys(), Some((960, 720)));
            assert_eq!(vp.busy_phys_size(), Some((960, 720)));

            vp.stash_pending_resize(900, 675);
            assert_eq!(vp.busy_phys_size(), Some((900, 675)));
            vp.clear_pending_resize();
            assert_eq!(vp.busy_phys_size(), Some((960, 720)));
        }
        assert_eq!(vp.in_flight_request_phys(), None);
        assert_eq!(vp.busy_phys_size(), Some((800, 600)));

        vp.stash_pending_resize(1000, 750);
        assert_eq!(vp.peek_pending_resize(), Some((1000, 750)));
        assert_eq!(vp.busy_phys_size(), Some((1000, 750)));

        vp.clear_pending_resize();
        assert_eq!(vp.peek_pending_resize(), None);
        assert_eq!(vp.busy_phys_size(), Some((800, 600)));

        vp.stash_pending_resize(1200, 900);
        assert_eq!(vp.take_pending_resize(), Some((1200, 900)));
        assert_eq!(vp.take_pending_resize(), None);
    }

    #[test]
    fn pending_resize_pack_unpack_round_trip_and_extremes() {
        assert_eq!(unpack_size(0), None);
        assert_eq!(unpack_size(pack_size(0, 10)), None);
        assert_eq!(unpack_size(pack_size(10, 0)), None);
        for &(w, h) in &[
            (1, 1),
            (1, u32::MAX),
            (u32::MAX, 1),
            (u32::MAX, u32::MAX),
            (1920, 1080),
            (0xDEAD_BEEF, 0xCAFE_BABE),
        ] {
            let packed = pack_size(w, h);
            assert_ne!(packed, 0);
            assert_eq!(unpack_size(packed), Some((w, h)));
        }
    }

    #[test]
    fn pending_resize_latest_write_wins_and_zero_dimension_guard() {
        let pending = super::PendingSize::default();
        assert_eq!(pending.peek(), None);
        assert_eq!(pending.take(), None);

        // Zero width or zero height is ignored on an empty slot.
        for &(w, h) in &[(0, 0), (0, 600), (800, 0)] {
            pending.stash(w, h);
            assert_eq!(pending.peek(), None);
        }

        // Latest non-zero resize overwrites previous pending resize.
        pending.stash(800, 600);
        pending.stash(1024, 768);
        pending.stash(1280, 720);
        assert_eq!(pending.peek(), Some((1280, 720)));

        // Zero width or zero height does not clobber an existing pending resize.
        for &(w, h) in &[(0, 0), (0, 900), (900, 0)] {
            pending.stash(w, h);
            assert_eq!(pending.peek(), Some((1280, 720)));
        }

        // take clears pending and returns the value once.
        assert_eq!(pending.take(), Some((1280, 720)));
        assert_eq!(pending.peek(), None);
        assert_eq!(pending.take(), None);
    }

    #[test]
    fn set_size_seq_and_ui_thread_tracking() {
        let vp = EditorViewportCoordinator::default();
        assert_eq!(vp.set_size_seq(), 0);
        assert_eq!(vp.bump_set_size_seq(), 1);
        assert_eq!(vp.set_size_seq(), 1);
        assert_eq!(vp.bump_set_size_seq(), 2);
        assert_eq!(vp.set_size_seq(), 2);

        assert!(!vp.is_ui_thread());
        vp.record_ui_thread();
        assert!(vp.is_ui_thread());
        let vp_ref = std::sync::Arc::new(vp);
        let vp_worker = std::sync::Arc::clone(&vp_ref);
        let worker_is_ui = std::thread::spawn(move || vp_worker.is_ui_thread())
            .join()
            .expect("worker join");
        assert!(!worker_is_ui);
        assert!(vp_ref.is_ui_thread());
    }

    #[test]
    fn atomic_can_resize_and_applied_host_scale() {
        let vp = EditorViewportCoordinator::default();
        assert!(!vp.can_resize());
        vp.set_can_resize(true);
        assert!(vp.can_resize());
        vp.set_can_resize(false);
        assert!(!vp.can_resize());

        assert!(!vp.has_pending_host_scale());
        vp.set_host(1.5);
        assert!(vp.has_pending_host_scale());
        vp.set_applied_host_scale(1.5);
        assert!(!vp.has_pending_host_scale());
        assert_eq!(vp.applied_host_scale(), Some(1.5));
        vp.clear_applied_host_scale();
        assert!(vp.has_pending_host_scale());
    }

    #[test]
    fn note_window_first_dpi_detects_initial_non_unit_transition() {
        let vp = EditorViewportCoordinator::default();
        assert_eq!(vp.note_window_first_dpi(&ScaleEditor(None)), None);
        assert_eq!(vp.note_window_first_dpi(&ScaleEditor(Some(1.5))), Some(1.5));
        // Second call is already Some(1.5) -> Some(1.5), not None -> Some(dpi).
        assert_eq!(vp.note_window_first_dpi(&ScaleEditor(Some(1.5))), None);

        // When host_scale is already set, initial window DPI must not trigger.
        let vp_hosted = EditorViewportCoordinator::default();
        vp_hosted.set_host(2.0);
        assert_eq!(
            vp_hosted.note_window_first_dpi(&ScaleEditor(Some(1.5))),
            None
        );

        // 1.0x window DPI must not trigger.
        let vp_unit = EditorViewportCoordinator::default();
        assert_eq!(vp_unit.note_window_first_dpi(&ScaleEditor(Some(1.0))), None);
    }
}

#[cfg(test)]
mod fit_tests {
    use super::{Editor, PluginContext, RawWindowHandle, fit_logical_size};

    /// Minimal editor stub: only the bounds/aspect hooks
    /// `fit_logical_size` reads carry meaning; the rest are unused.
    struct StubEditor {
        min: (u32, u32),
        max: (u32, u32),
        aspect: Option<(u32, u32)>,
    }

    impl Editor for StubEditor {
        fn size(&self) -> (u32, u32) {
            self.min
        }
        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}
        fn close(&mut self) {}
        fn min_size(&self) -> (u32, u32) {
            self.min
        }
        fn max_size(&self) -> (u32, u32) {
            self.max
        }
        fn aspect_ratio(&self) -> Option<(u32, u32)> {
            self.aspect
        }
    }

    fn stub(aspect: Option<(u32, u32)>) -> StubEditor {
        StubEditor {
            min: (320, 240),
            max: (u32::MAX, u32::MAX),
            aspect,
        }
    }

    #[test]
    fn no_aspect_clamps_each_axis_to_bounds() {
        let e = stub(None);
        assert_eq!(fit_logical_size(800, 600, &e), (800, 600));
        assert_eq!(fit_logical_size(100, 100, &e), (320, 240));
    }

    #[test]
    fn tall_box_is_width_bound() {
        // A box taller than 4:3 fits the full width; height shrinks onto
        // the ratio so the result never overflows the box.
        let e = stub(Some((4, 3)));
        assert_eq!(fit_logical_size(640, 800, &e), (640, 480));
    }

    #[test]
    fn wide_box_is_height_bound() {
        // A box wider than 4:3 fits the full height; width shrinks instead.
        let e = stub(Some((4, 3)));
        assert_eq!(fit_logical_size(800, 480, &e), (640, 480));
    }

    #[test]
    fn on_ratio_box_is_unchanged() {
        let e = stub(Some((4, 3)));
        assert_eq!(fit_logical_size(800, 600, &e), (800, 600));
    }

    #[test]
    fn fit_never_exceeds_the_requested_box() {
        // The no-clip invariant: for any box at or above `min_size`, the
        // aspect fit stays inside it on both axes, so the editor surface
        // can never overflow the host window. `min` is on the 16:9 ratio so
        // the fit also stays exactly on-ratio right down to the corner.
        let e = StubEditor {
            min: (320, 180),
            max: (u32::MAX, u32::MAX),
            aspect: Some((16, 9)),
        };
        for &(w, h) in &[
            (640, 800),
            (800, 480),
            (1000, 1000),
            (321, 900),
            (1920, 300),
        ] {
            let (rw, rh) = fit_logical_size(w, h, &e);
            assert!(rw <= w && rh <= h, "{rw}x{rh} exceeds box {w}x{h}");
            assert!((i64::from(rw) * 9 - i64::from(rh) * 16).abs() <= 16);
            assert!(rw >= 320 && rh >= 180);
        }
    }
}

#[cfg(test)]
mod host_context_tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn bridge(set_calls: Arc<AtomicUsize>) -> ClosureBridge {
        ClosureBridge {
            begin_edit: Box::new(|_| {}),
            set_param: Box::new(move |_, _| {
                set_calls.fetch_add(1, Ordering::Relaxed);
            }),
            end_edit: Box::new(|_| {}),
            request_resize: Box::new(|_, _| true),
            get_param: Box::new(|_| 0.0),
            get_param_plain: Box::new(|_| 0.0),
            format_param: Box::new(|_| String::new()),
            get_meter: Box::new(|_| 0.0),
            get_state: Box::new(Vec::new),
            set_state: Box::new(|_| {}),
            transport: Box::new(|| None),
        }
    }

    /// A host that records every optional notification.
    struct Recorder {
        bridge: ClosureBridge,
        log: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn new() -> Self {
            Self {
                bridge: bridge(Arc::new(AtomicUsize::new(0))),
                log: Mutex::new(Vec::new()),
            }
        }
        fn push(&self, entry: String) {
            self.log.lock().expect("log lock").push(entry);
        }
    }

    impl EditorBridge for Recorder {
        fn begin_edit(&self, id: u32) {
            self.push(format!("begin {id}"));
        }
        fn set_param(&self, id: u32, normalized: f64) {
            self.push(format!("set {id} {normalized}"));
        }
        fn end_edit(&self, id: u32) {
            self.push(format!("end {id}"));
        }
        fn request_resize(&self, w: u32, h: u32) -> bool {
            self.bridge.request_resize(w, h)
        }
        fn get_param(&self, id: u32) -> f64 {
            self.bridge.get_param(id)
        }
        fn get_param_plain(&self, id: u32) -> f64 {
            self.bridge.get_param_plain(id)
        }
        fn format_param(&self, id: u32) -> String {
            self.bridge.format_param(id)
        }
        fn get_meter(&self, id: u32) -> f32 {
            self.bridge.get_meter(id)
        }
        fn get_state(&self) -> Vec<u8> {
            self.bridge.get_state()
        }
        fn set_state(&self, data: Vec<u8>) {
            self.push(format!("state {data:?}"));
        }
        fn transport(&self) -> Option<TransportInfo> {
            None
        }
    }

    impl HostContext for Recorder {
        fn delivery(&self) -> EditorNotificationDelivery {
            EditorNotificationDelivery::QueuedEdits
        }
        fn mark_dirty(&self) {
            self.push("dirty".into());
        }
        fn group_edits(&self, edge: EditGroup) {
            self.push(format!("group {edge:?}"));
        }
        fn request_restart(&self) {
            self.push("restart".into());
        }
        fn context_menu(&self, target: MenuTarget, x: i32, y: i32) -> bool {
            self.push(format!("menu {target:?} {x} {y}"));
            true
        }
        fn notify(&self, notice: HostNotice) {
            self.push(format!("notify {notice:?}"));
        }
        fn window_rescaled(&self, scale: f64) {
            self.push(format!("scale {scale}"));
        }
    }

    #[test]
    fn every_editor_call_reaches_the_one_host() {
        let host = Arc::new(Recorder::new());
        let context =
            PluginContext::from_host(Arc::clone(&host) as Arc<dyn HostContext>, Arc::new(()))
                .with_params(Arc::new(()));
        context.begin_group();
        context.automate(3_u32, 0.5);
        context.end_group();
        context.set_state(vec![9]);
        context.request_restart();
        assert!(context.context_menu(MenuTarget::Param(3), 10, 20));
        context.notify_host(HostNotice::VOICE_INFO);
        context.window_rescaled(2.0);
        assert_eq!(
            context.notification_delivery(),
            EditorNotificationDelivery::QueuedEdits
        );
        let log = host.log.lock().expect("log lock").clone();
        assert_eq!(
            log,
            [
                "group Begin",
                "begin 3",
                "set 3 0.5",
                "end 3",
                "group End",
                "state [9]",
                "dirty",
                "restart",
                "menu Param(3) 10 20",
                "notify HostNotice(VOICE_INFO)",
                "scale 2",
            ]
        );
    }

    #[test]
    fn a_bridge_adapter_keeps_the_hosts_notifications_params_and_tasks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let host = Arc::new(Recorder::new());
        let tasks = TaskSpawner::<u8>::new(|_| {});
        let params = Arc::new(());
        let context =
            PluginContext::from_host(host.clone() as Arc<dyn HostContext>, Arc::clone(&params))
                .with_tasks(Some(AnyTaskSpawner::new(&tasks)));
        let adapted = context
            .clone()
            .with_params(Arc::clone(&params))
            .with_bridge(Arc::new(bridge(Arc::clone(&calls))));
        assert_eq!(
            adapted.notification_delivery(),
            EditorNotificationDelivery::QueuedEdits
        );
        assert!(Arc::ptr_eq(adapted.params(), &params));
        assert!(adapted.tasks::<u8>().is_some());
        adapted.set_param(1_u32, 0.5);
        adapted.mark_dirty();
        assert_eq!(calls.load(Ordering::Relaxed), 1, "edits go to the adapter");
        assert_eq!(*host.log.lock().expect("log lock"), ["dirty"]);
    }

    #[test]
    fn a_bare_bridge_has_no_optional_notifications() {
        let context = PluginContext::new(
            Arc::new(bridge(Arc::new(AtomicUsize::new(0)))) as Arc<dyn EditorBridge>,
            Arc::new(()),
        );
        context.mark_dirty();
        context.request_restart();
        assert!(!context.context_menu(MenuTarget::Global, 0, 0));
        assert_eq!(
            context.notification_delivery(),
            EditorNotificationDelivery::HostThread
        );
    }

    #[test]
    fn poly_mod_finite_offset_beyond_f32_range_stays_active() {
        let fb = EditorFeedback::new([7]);
        fb.record_poly_mod(7, 1e40);
        assert_eq!(
            fb.poly_range(7),
            Some((f64::from(f32::MAX), f64::from(f32::MAX)))
        );
        fb.record_poly_mod(7, -1e40);
        assert_eq!(
            fb.poly_range(7),
            Some((f64::from(f32::MIN), f64::from(f32::MAX)))
        );
        fb.begin_poly_mod_block();
        fb.record_poly_mod(7, f64::INFINITY);
        fb.record_poly_mod(7, f64::NAN);
        assert_eq!(fb.poly_range(7), None);
    }

    #[test]
    fn poly_mod_tracks_live_blocks_clears_and_is_atomic_u64_consistent() {
        let feedback = Arc::new(EditorFeedback::new([0, 1]));
        assert_eq!(feedback.poly_range(0), None);
        assert!(!feedback.clear_poly_mod());

        // Zero modulation offset is distinguishable from inactive (`EMPTY`).
        feedback.begin_poly_mod_block();
        feedback.record_poly_mod(0, 0.0);
        assert_eq!(feedback.poly_range(0), Some((0.0, 0.0)));

        // Non-finite values are ignored and cannot corrupt the packed sentinel.
        feedback.record_poly_mod(0, f64::NAN);
        feedback.record_poly_mod(0, f64::INFINITY);
        assert_eq!(feedback.poly_range(0), Some((0.0, 0.0)));

        // Block 1: wide range (-1.0, 3.0).
        feedback.begin_poly_mod_block();
        feedback.record_poly_mod(0, -1.0);
        feedback.record_poly_mod(0, 3.0);
        assert_eq!(feedback.poly_range(0), Some((-1.0, 3.0)));

        // Block 2: narrower live range shrinks instead of latching extremes.
        feedback.begin_poly_mod_block();
        feedback.record_poly_mod(0, 0.25);
        feedback.record_poly_mod(0, 0.5);
        assert_eq!(feedback.poly_range(0), Some((0.25, 0.5)));

        // Clear returns true once, then false when already clear.
        assert!(feedback.clear_poly_mod());
        assert_eq!(feedback.poly_range(0), None);
        assert!(!feedback.clear_poly_mod());

        // Concurrent writer/reader stress test: single-AtomicU64 reader must
        // never observe torn `lo > hi` or uninitialized `(0.0, 0.0)`.
        let done = Arc::new(AtomicBool::new(false));
        let writer_fb = Arc::clone(&feedback);
        let writer_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            for i in 0..5_000u32 {
                writer_fb.begin_poly_mod_block();
                writer_fb.record_poly_mod(0, -2.5);
                writer_fb.record_poly_mod(0, 4.0);
                if i % 3 == 0 {
                    let _ = writer_fb.clear_poly_mod();
                }
            }
            writer_done.store(true, Ordering::Release);
        });

        while !done.load(Ordering::Acquire) {
            if let Some((lo, hi)) = feedback.poly_range(0) {
                assert!(lo <= hi, "torn poly_range: lo={lo} > hi={hi}");
                assert!(
                    lo != 0.0 || hi != 0.0,
                    "observed uninitialized (0.0, 0.0) before min/max store"
                );
            }
        }
        writer.join().unwrap();
    }

    #[test]
    fn editor_lifecycle_create_attach_hide_resize_show_destroy_and_double_close() {
        struct StatefulEditor {
            open: bool,
            visible: bool,
            size: (u32, u32),
            scroll_offset: i32,
            close_count: u32,
            events: Vec<HostViewEvent>,
            transient_hits: u32,
        }

        impl Editor for StatefulEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }

            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
                self.open = true;
                self.visible = true;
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
                self.visible = visible;
                true
            }

            fn on_host_view_event(&mut self, event: HostViewEvent) -> bool {
                self.events.push(event);
                matches!(event, HostViewEvent::Focus(_))
            }

            fn set_transient(&mut self, _parent: RawWindowHandle) -> bool {
                self.transient_hits += 1;
                true
            }

            fn close(&mut self) {
                self.open = false;
                self.visible = false;
                self.close_count += 1;
            }
        }

        let mut lifecycle = EditorLifecycle::new();
        assert!(!lifecycle.is_created());
        assert!(!lifecycle.is_attached());
        assert!(!lifecycle.is_visible());
        assert!(!lifecycle.is_destroyed());
        assert!(!lifecycle.can_resize());
        assert!(!lifecycle.mark_attached());
        assert!(!lifecycle.set_visible(true));

        let mut editor = StatefulEditor {
            open: false,
            visible: false,
            size: (800, 600),
            scroll_offset: 42,
            close_count: 0,
            events: Vec::new(),
            transient_hits: 0,
        };

        // 1. Create
        let gen1 = lifecycle.mark_created();
        assert!(lifecycle.is_created());
        assert!(!lifecycle.is_attached());
        assert!(!lifecycle.is_visible());
        assert!(!lifecycle.is_destroyed());
        assert!(lifecycle.is_callback_valid(gen1));
        assert!(lifecycle.can_resize());

        // 2. Attach
        assert!(lifecycle.mark_attached());
        assert!(lifecycle.set_visible(true));
        let context: PluginContext = PluginContext::new(
            Arc::new(bridge(Arc::new(AtomicUsize::new(0)))) as Arc<dyn EditorBridge>,
            Arc::new(moose_params::DynamicParams::<0>::new()) as Arc<dyn Params>,
        );
        editor.open(RawWindowHandle::X11(1), context);
        assert!(lifecycle.is_attached());
        assert!(lifecycle.is_visible());
        assert!(editor.is_open());

        // 3. Hide (preserves state and attachment, does NOT close)
        assert!(lifecycle.set_visible(false));
        assert!(editor.set_visible(false));
        assert!(lifecycle.is_created());
        assert!(lifecycle.is_attached());
        assert!(!lifecycle.is_visible());
        assert!(!lifecycle.is_destroyed());
        assert!(lifecycle.is_callback_valid(gen1));
        assert_eq!(editor.close_count, 0);
        assert_eq!(editor.scroll_offset, 42);

        // 4. Resize while hidden
        assert!(lifecycle.can_resize());
        assert!(editor.set_size(1024, 768));
        assert_eq!(editor.size(), (1024, 768));
        assert_eq!(editor.scroll_offset, 42);

        // 5. Show restores visibility with preserved state + new size
        assert!(lifecycle.set_visible(true));
        assert!(editor.set_visible(true));
        assert!(lifecycle.is_visible());
        assert!(editor.visible);
        assert_eq!(editor.size(), (1024, 768));
        assert_eq!(editor.scroll_offset, 42);

        // Host view events + transient forwarding
        assert!(editor.on_host_view_event(HostViewEvent::Focus(true)));
        assert!(!editor.on_host_view_event(HostViewEvent::Wheel(1.0)));
        assert!(editor.set_transient(RawWindowHandle::X11(99)));
        assert_eq!(editor.transient_hits, 1);
        assert_eq!(
            editor.events,
            vec![HostViewEvent::Focus(true), HostViewEvent::Wheel(1.0)]
        );

        // 6. Destroy invalidates pending callback token and closes once
        assert!(lifecycle.mark_destroyed());
        editor.close();
        assert!(!lifecycle.is_created());
        assert!(!lifecycle.is_attached());
        assert!(!lifecycle.is_visible());
        assert!(lifecycle.is_destroyed());
        assert!(!lifecycle.can_resize());
        assert!(!lifecycle.is_callback_valid(gen1));
        assert!(!lifecycle.mark_attached());
        assert!(!lifecycle.set_visible(true));
        assert_eq!(editor.close_count, 1);

        // 7. Double-close idempotency
        assert!(!lifecycle.mark_destroyed());
        assert_eq!(editor.close_count, 1);

        // Default trait no-ops on NoEditor do not break downstream editors
        let mut headless = NoEditor;
        assert!(!headless.set_visible(false));
        assert!(!headless.on_host_view_event(HostViewEvent::Wheel(1.0)));
        assert!(!headless.set_transient(RawWindowHandle::X11(1)));
    }

    #[test]
    fn pending_size_rejects_zero_sides_and_restore_yields_to_newer_stash() {
        let pending = PendingSize::default();
        assert_eq!(pending.peek(), None);

        // Zero-side sizes are never stored by either stash or restore.
        for bad in [(0, 0), (0, 500), (500, 0)] {
            pending.stash(bad.0, bad.1);
            assert_eq!(pending.peek(), None);
            pending.restore(bad);
            assert_eq!(pending.peek(), None);
            assert_eq!(pending.take(), None);
        }

        // stash -> peek -> take -> restore round-trip.
        pending.stash(800, 600);
        assert_eq!(pending.peek(), Some((800, 600)));
        assert_eq!(pending.take(), Some((800, 600)));
        assert_eq!(pending.peek(), None);
        pending.restore((800, 600));
        assert_eq!(pending.peek(), Some((800, 600)));

        // restore yields to a newer stash that arrived while the taken size was in flight.
        let taken = pending.take().unwrap();
        pending.stash(1024, 768);
        pending.restore(taken);
        assert_eq!(pending.peek(), Some((1024, 768)));

        pending.clear();
        assert_eq!(pending.peek(), None);
    }
}
