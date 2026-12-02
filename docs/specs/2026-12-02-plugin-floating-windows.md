---
status: approved
project: moose
owner: moose-upstream lane (moose side); MORF owner (morf-os, moose-morf)
created: 2026-12-02
updated: 2026-12-02
proof_scope: internal
---

# Plugin-owned floating windows and transparent panes

Status: proposed 2026-12-02. Owners: the moose lane (types, `Editor` contract,
format wrappers, contract tests) and the MORF owner (`morf-os` backends,
`moose-morf` implementation, the view-side API). Both sides implement this file.

## What and why

A plugin editor may open extra top-level windows of its own: settings panes,
detached views, a "pop-out" of the whole editor. A top-level window may also be
see-through: translucent, or frosted (the desktop blurred behind it).

Today a plugin that wants this writes its own windowing, outside the editor
backend. That code is per plugin, per platform, and fails on native Wayland. It
also tends to move the embedded editor into a floating window on its own, which
the user did not ask for.

This spec makes both features framework features, on every platform, including
Wayland. It fixes one contract: how a view asks for a window, what the platform
can grant, who owns the window, when it dies, and who gets focus.

## Rules (both sides)

1. **No hijack.** The editor the host embeds always opens embedded. A plugin
   window opens only from a user action in the current session (see
   `UserIntent`). Restoring "was popped out last time" on open is not a user
   action. Host-requested floating (CLAP `gui.create(.., is_floating = true)`)
   is unchanged and is not a plugin window.
2. **The embedded editor is opaque.** A child of the host's window can never
   show the desktop. Translucent and frosted backdrops apply only to top-level
   windows: plugin windows, a host-requested floating editor, the standalone
   window.
3. **Ask, then use what is granted.** A view requests a backdrop and gets back
   the best one the platform can give, never better than asked. Views must draw
   correctly for every grant (for example, a tinted fill when only `Opaque` is
   granted).
4. **Single owner.** Every plugin window lives on the editor thread, the thread
   that runs the embedded editor's event loop. It is plain `T` there. One wait
   covers all windows' fds. No locks, no second UI thread per window.
5. **Lifetime is bounded by the editor.** A plugin window never outlives
   `Editor::close`. `close` closes every plugin window before it returns.
   Wrappers already call `close` before instance destroy, so no window
   outlives the instance.

## Moose side (`moose-core`, public API)

New module `moose_core::editor::windows`, re-exported from `moose::editor`.
Backend-neutral types only; no window system code.

```rust
/// Proof that a request comes from a user input event. Carries what the
/// platform needs to grant focus to a new window: the Wayland input serial
/// (`xdg_activation_v1`, `xdg_toplevel` focus) and the X11 server timestamp
/// (`_NET_ACTIVE_WINDOW`, `_NET_WM_USER_TIME`). Backends build one only while
/// they dispatch a pointer-press, pointer-release or key-down event, and hand
/// it to that event's handler. Not `Clone`, not `Copy`: one action, one use.
pub struct UserIntent { serial: u32, time_ms: u32 }
impl UserIntent {
    /// For editor backends: the triggering event's serial and timestamp.
    pub fn from_input(serial: u32, time_ms: u32) -> Self;
    pub fn serial(&self) -> u32;
    pub fn time_ms(&self) -> u32;
}

/// See-through level, ordered: `Opaque < Translucent < Frosted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Backdrop { #[default] Opaque, Translucent, Frosted }

/// What the platform under the open editor gives plugin windows. Probed once
/// per editor open; constant while it stays open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct WindowCaps {
    /// Plugin windows can open at all.
    pub windows: bool,
    /// Plugin windows stay above the host's window and follow its minimize.
    pub transient: bool,
    /// The plugin may choose the window position (false on Wayland).
    pub positioning: bool,
    /// Best backdrop a plugin window can get.
    pub backdrop: Backdrop,
}

impl Backdrop {
    /// The granted backdrop: `min(requested, caps.backdrop)`.
    pub fn grant(requested: Backdrop, caps: WindowCaps) -> Backdrop;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowId(core::num::NonZeroU32);

#[derive(Clone, Debug, PartialEq)]
pub enum Placement {
    /// Offset from the editor window's top-left, logical points.
    NearEditor { dx: i32, dy: i32 },
    /// Centred on the editor window.
    Centered,
    /// A position the plugin saved earlier, logical points in the virtual
    /// desktop. The backend clamps it into the current work area.
    At { x: i32, y: i32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowRequest {
    pub title: String,
    /// Logical points. The backend clamps it to `min_size` and to the work
    /// area of the target monitor.
    pub size: (u32, u32),
    pub min_size: (u32, u32),
    pub resizable: bool,
    pub backdrop: Backdrop,
    /// Ignored when `WindowCaps::positioning` is false.
    pub placement: Placement,
    /// Take keyboard focus on open.
    pub focus: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenedWindow { pub id: WindowId, pub backdrop: Backdrop }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRefused {
    /// `WindowCaps::windows` is false here.
    Unsupported,
    /// The editor already has `MAX_PLUGIN_WINDOWS` open.
    Limit,
    /// The platform refused (display gone, out of resources).
    Platform,
}

/// Upper bound of plugin windows per editor.
pub const MAX_PLUGIN_WINDOWS: usize = 8;

/// The editor thread's handle to its plugin windows. Implemented by an editor
/// backend; never `Send` (it lives on the editor thread only).
pub trait PluginWindows {
    fn caps(&self) -> WindowCaps;
    fn open(&mut self, request: WindowRequest, intent: UserIntent)
        -> Result<OpenedWindow, WindowRefused>;
    /// Closes `id`. No-op when it is already closed.
    fn close(&mut self, id: WindowId);
    /// Raises and focuses `id`. Needs a fresh user action.
    fn focus(&mut self, id: WindowId, intent: UserIntent) -> bool;
    fn set_title(&mut self, id: WindowId, title: &str);
    fn is_open(&self, id: WindowId) -> bool;
}
```

Events a backend delivers to the view for each plugin window: `Closed(id)` (the
user or compositor closed it), `Moved(id, x, y)` when positioning is supported,
`Resized(id, w, h)`, `Focus(id, bool)`. The view decides what to persist; moose
does not store window positions.

### `Editor` trait additions

```rust
/// The host showed (`true`) or hid (`false`) the editor without destroying
/// it (CLAP `gui.show` / `gui.hide`, standalone minimize). Plugin windows
/// hide with it and come back with it. Host thread. Default: no-op.
fn host_visibility(&mut self, _visible: bool) {}

/// Plugin windows open right now. Must be 0 after `close` returns.
/// Contract tests read it. Default: 0.
fn plugin_window_count(&self) -> usize { 0 }
```

`set_wayland_transient` and `set_wayland_activation_token` (existing) also
apply to plugin windows: the backend keeps the last host handle and token and
uses them for every plugin window it opens.

### Wrapper duties

| Wrapper | Duty |
|---|---|
| CLAP | `gui.show` / `gui.hide` call `host_visibility` in every mode, embedded included. `gui.destroy` calls `close` (already). |
| VST3 | `removed` calls `close` (already). No visibility callback exists. |
| AU, AAX | View teardown calls `close` (already). |
| Standalone | Minimize and restore call `host_visibility`. The standalone window is the transient parent. |

### Moose tests

- `Backdrop::grant` against a hand-written truth table over every
  (request, caps) pair: never above the request, never above the caps.
- `moose_test::assert_editor_contract` asserts `plugin_window_count() == 0`
  after `close`, and that `host_visibility(false)` then `(true)` keeps the
  count.
- A CLAP test drives `gui.hide`/`gui.show` on an embedded editor and checks
  that `host_visibility` saw `false` then `true`.

## Window system mapping (MORF side, `morf-os` + `moose-morf`)

| Platform | Top-level and parent | Translucent | Frosted | Focus |
|---|---|---|---|---|
| X11 (native, XWayland) | Managed top-level (not override-redirect), `WM_TRANSIENT_FOR` the host's top-level (walk up from the parent XID). `_NET_WM_WINDOW_TYPE_UTILITY`. | 32-bit ARGB visual, only when a compositing manager owns `_NET_WM_CM_S<n>`. | `_KDE_NET_WM_BLUR_BEHIND_REGION` (KWin; picom blurs ARGB windows itself). | `_NET_ACTIVE_WINDOW` with `UserIntent::time_ms`. |
| Wayland, editor floating or standalone | `xdg_toplevel` on the editor's connection, `set_parent` to the editor's toplevel. | ARGB8888 buffer, opaque region unset. | `ext_background_effect_manager_v1`, else `org_kde_kwin_blur_manager`. | `xdg_activation_v1` token from `UserIntent::serial`. |
| Wayland, embedded subsurface (VST3 `WaylandSurfaceID`) | `xdg_toplevel` on the host's connection. Parent: the host's `xdg-foreign` handle when it gave one, else none (`transient = false`). | as above | as above | as above, or the host's activation token |
| Wayland, CLAP nested (draft) | Not supported: `windows = false`. | — | — | — |
| Windows | `WS_POPUP`/`WS_OVERLAPPED` with owner `GetAncestor(parent, GA_ROOT)`. | DirectComposition swap chain with premultiplied alpha. | `DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW` (Windows 11 22H2+); else `Translucent`. | `SetForegroundWindow` inside the input handler. |
| macOS | `NSPanel`, `addChildWindow:ordered:` on the parent view's window. | `opaque = NO`, clear background. | `NSVisualEffectView` behind the content view. | `makeKeyAndOrderFront:`. |
| Headless | Records requests; caps come from the test. | — | — | — |

Notes:
- Wayland does not let a client place a top-level. `positioning = false`, and
  `Placement` is ignored there.
- A missing protocol lowers the caps; it never fails the editor open.
- Plugin windows render at their own monitor's scale (`window_scale`). The
  host's `set_scale` applies only to the embedded editor: plugin windows are
  not in the host's coordinate space.

### MORF deliverables

1. `morf-os`: `NativeWindow::open_top_level(owner, request) -> Result<NativeWindow, WindowError>`
   per backend above, and a caps probe per backend.
2. `moose-morf`: `PluginEditor` owns its plugin windows on the editor thread,
   implements `PluginWindows`, `host_visibility` and `plugin_window_count`, and
   closes all windows in `close`.
3. The view-side API: a view opens a window only from an input handler that
   holds the `UserIntent`. Each window gets its own `View` and the same
   `PluginContext` clone, so params and state are shared without locks.
4. Headless tests: open, close by user, close on `Editor::close`, refuse
   without caps, the grant table, hide/show with the host.

## Ownership and concurrency

| Data | Owner | Access from other threads |
|---|---|---|
| Plugin windows, their views and surfaces | editor thread, plain `T` | none |
| `host_visibility` request | host thread writes | `AtomicBool` plus the editor's `WakeHandle` |
| Wayland transient handle and activation token | host thread writes once per change | sent with the existing editor command path, then plain `T` |
| Params and plugin state | moose param store | unchanged (`PluginContext`) |

## Out of scope

- Window positions and sizes as persisted preferences: the plugin stores them
  (for example in its prefs store) and passes them back as `Placement::At`.
- Menus, tooltips and popovers inside one window: those are MORF layers, not
  plugin windows.

## Verification Matrix

| Check | Tier | Target / OS | Exact command | Pass criterion | Status / Observed Evidence |
|---|---|---|---|---|---|
| `Backdrop::grant` truth table | Compile/ABI | linux-x86_64 | `matari fast moose -p moose-core` | every (request, caps) pair grants `min(request, caps)` | PENDING |
| No plugin window survives `close` | Validator/Runtime | linux-x86_64 | `matari fast moose -p moose-test` | `plugin_window_count() == 0` after `close` in `assert_editor_contract` | PENDING |
| CLAP hide/show reach the editor | Validator/Runtime | linux-x86_64 | `matari fast moose -p moose-clap` | an embedded editor sees `host_visibility(false)` then `(true)` | PENDING |
| Headless plugin windows | Validator/Runtime | linux-x86_64 | `matari fast morf-next -p moose-morf` | open, user close, close on `Editor::close`, refuse without caps | PENDING |
| Frosted pane on each platform | Hardware/OS-CI | X11, Wayland, Windows 11, macOS | manual run of a plugin's settings pane per platform | grant matches the caps table; falls back cleanly | PENDING_OS_CI (no runners for Windows/macOS GUI yet) |

## Unverified Boundaries & Promotion Gate

- Every row is PENDING until the moose and MORF implementation PRs land.
- Compositor support for `ext_background_effect_manager_v1` varies (some
  Wayland compositors have no blur protocol); the caps probe must report
  `Translucent` there, which the hardware row checks.
- Promotion to `implemented` needs every Compile/ABI and Validator/Runtime
  row PASS with run evidence.

## Done means

- A plugin opens a frosted settings pane on X11 with a compositor, on native
  Wayland (floating editor and standalone), on Windows 11 and on macOS. Each one
  falls back to `Translucent` or `Opaque` where the caps say so.
- `plugin_window_count() == 0` after every `close`, in the contract tests.
- No plugin keeps its own top-level window code.
