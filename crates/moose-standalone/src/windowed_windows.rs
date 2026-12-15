//! Windows helpers that tidy up the outer baseview window: lock it to
//! a fixed-size, close-only frame and give it the app's title-bar /
//! taskbar icon.
//!
//! Plugin editors don't currently expose a resize protocol, so
//! maximizing or dragging the parent window just stretches the
//! editor's child surface without re-laying-out content. Clearing
//! `WS_SIZEBOX` makes the window non-resizable; clearing both
//! `WS_MAXIMIZEBOX` and `WS_MINIMIZEBOX` hides the maximize and
//! minimize buttons entirely (Win32 renders both glyphs - one
//! greyed - whenever *either* box style is set, so the maximize
//! button can only be hidden by dropping minimize too). What's left
//! is the close button from baseview's `WS_SYSMENU`. The Linux side
//! does the size-locking equivalent by pinning WM size hints
//! (`windowed_x11::pin_size`).
//!
//! baseview registers its window class without an icon, so the title
//! bar defaults to the generic application glyph. [`set_window_icon`]
//! loads the icon `cargo moose package` embedded in the standalone
//! `.exe` and attaches it to the window.

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    GetDC, GetDeviceCaps, HMONITOR, LOGPIXELSX, MONITOR_DEFAULTTONEAREST, MonitorFromWindow,
    ReleaseDC,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, GWL_EXSTYLE, GWL_STYLE, GetMenu, GetSystemMetrics, GetWindowLongW,
    ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, MINMAXINFO,
    SM_CXSMICON, SM_CYMENU, SM_CYSMICON, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOSIZE as SWP_NOSIZE_FLAG, SWP_NOZORDER, SendMessageW, SetWindowLongW, SetWindowPos,
    USER_DEFAULT_SCREEN_DPI, WINDOWPOS, WM_GETMINMAXINFO, WM_NCDESTROY, WM_SETICON, WM_SIZING,
    WM_WINDOWPOSCHANGING, WMSZ_BOTTOM, WMSZ_LEFT, WMSZ_RIGHT, WMSZ_TOP, WMSZ_TOPLEFT,
    WMSZ_TOPRIGHT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SIZEBOX,
};
use windows_sys::core::{BOOL, HRESULT};

/// Resource name of the embedded app-icon group. `cargo moose`'s
/// `embed_icon` writes the `RT_GROUP_ICON` under numeric name `1`.
const APP_ICON_ID: u16 = 1;

/// `MONITOR_DPI_TYPE::MDT_EFFECTIVE_DPI` from `shellscalingapi.h`.
const MDT_EFFECTIVE_DPI: i32 = 0;

/// NUL-terminated UTF-16 `"user32.dll"`.
const USER32_DLL: &[u16] = &[
    b'u' as u16,
    b's' as u16,
    b'e' as u16,
    b'r' as u16,
    b'3' as u16,
    b'2' as u16,
    b'.' as u16,
    b'd' as u16,
    b'l' as u16,
    b'l' as u16,
    0,
];

/// NUL-terminated UTF-16 `"shcore.dll"`.
const SHCORE_DLL: &[u16] = &[
    b's' as u16,
    b'h' as u16,
    b'c' as u16,
    b'o' as u16,
    b'r' as u16,
    b'e' as u16,
    b'.' as u16,
    b'd' as u16,
    b'l' as u16,
    b'l' as u16,
    0,
];

type FarProc = unsafe extern "system" fn() -> isize;
type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> u32;
type AdjustWindowRectExForDpiFn = unsafe extern "system" fn(*mut RECT, u32, BOOL, u32, u32) -> BOOL;
type GetDpiForMonitorFn = unsafe extern "system" fn(HMONITOR, i32, *mut u32, *mut u32) -> HRESULT;

/// Dynamically resolved Windows 10 1607+ / 8.1 DPI exports.
/// Avoiding static `user32` Win10-1607 imports keeps standalone binaries
/// loadable on Windows 7 and Windows 8.1 hosts.
struct DpiApi {
    get_dpi_for_window: Option<GetDpiForWindowFn>,
    adjust_window_rect_ex_for_dpi: Option<AdjustWindowRectExForDpiFn>,
    get_dpi_for_monitor: Option<GetDpiForMonitorFn>,
}

fn load_system_module(name: &[u16]) -> HMODULE {
    // SAFETY: `name` is a static NUL-terminated UTF-16 system DLL name.
    let existing = unsafe { GetModuleHandleW(name.as_ptr()) };
    if !existing.is_null() {
        return existing;
    }
    // SAFETY: `LOAD_LIBRARY_SEARCH_SYSTEM32` restricts loading strictly to System32.
    unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
}

fn resolve_proc(module: HMODULE, symbol: &CStr) -> Option<FarProc> {
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a live system DLL HMODULE and `symbol` is NUL-terminated ASCII.
    unsafe { GetProcAddress(module, symbol.as_ptr().cast::<u8>()) }
}

fn dpi_api() -> &'static DpiApi {
    static API: OnceLock<DpiApi> = OnceLock::new();
    API.get_or_init(|| {
        let user32 = load_system_module(USER32_DLL);
        let get_dpi_for_window = resolve_proc(user32, c"GetDpiForWindow").map(|proc| {
            // SAFETY: `user32.dll!GetDpiForWindow` has ABI `UINT WINAPI(HWND)`.
            unsafe { std::mem::transmute::<FarProc, GetDpiForWindowFn>(proc) }
        });
        let adjust_window_rect_ex_for_dpi =
            resolve_proc(user32, c"AdjustWindowRectExForDpi").map(|proc| {
                // SAFETY: `user32.dll!AdjustWindowRectExForDpi` has ABI
                // `BOOL WINAPI(LPRECT, DWORD, BOOL, DWORD, UINT)`.
                unsafe { std::mem::transmute::<FarProc, AdjustWindowRectExForDpiFn>(proc) }
            });
        let get_dpi_for_monitor = if get_dpi_for_window.is_none() {
            let shcore = load_system_module(SHCORE_DLL);
            resolve_proc(shcore, c"GetDpiForMonitor").map(|proc| {
                // SAFETY: `shcore.dll!GetDpiForMonitor` has ABI
                // `HRESULT WINAPI(HMONITOR, MONITOR_DPI_TYPE, UINT*, UINT*)`.
                unsafe { std::mem::transmute::<FarProc, GetDpiForMonitorFn>(proc) }
            })
        } else {
            None
        };
        DpiApi {
            get_dpi_for_window,
            adjust_window_rect_ex_for_dpi,
            get_dpi_for_monitor,
        }
    })
}

/// Effective DPI for `hwnd` (never zero): `GetDpiForWindow` on Windows 10 1607+,
/// `GetDpiForMonitor` on Windows 8.1, GDI `LOGPIXELSX` on Windows 7, else 96.
pub(crate) fn window_dpi(hwnd: HWND) -> u32 {
    let api = dpi_api();
    if let Some(get_dpi_for_window) = api.get_dpi_for_window {
        // SAFETY: `hwnd` is a live window queried on its owning thread.
        let dpi = unsafe { get_dpi_for_window(hwnd) };
        if dpi > 0 {
            return dpi;
        }
    }
    if let Some(get_dpi_for_monitor) = api.get_dpi_for_monitor {
        // SAFETY: `MonitorFromWindow` accepts any HWND and returns the nearest monitor.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if !monitor.is_null() {
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            // SAFETY: Valid HMONITOR and writable out-pointers.
            let hr = unsafe {
                get_dpi_for_monitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y)
            };
            if hr >= 0 && dpi_x > 0 {
                return dpi_x;
            }
        }
    }
    // SAFETY: Paired `GetDC`/`ReleaseDC` query on the live window.
    unsafe {
        let dc = GetDC(hwnd);
        if !dc.is_null() {
            let dpi = GetDeviceCaps(dc, LOGPIXELSX.cast_signed());
            ReleaseDC(hwnd, dc);
            if dpi > 0 {
                return dpi.cast_unsigned();
            }
        }
    }
    USER_DEFAULT_SCREEN_DPI
}

/// Effective scale factor for `hwnd` (`dpi / 96.0`, never zero or non-finite).
pub(crate) fn window_scale(hwnd: *mut c_void) -> f64 {
    if hwnd.is_null() {
        return 1.0;
    }
    let scale = f64::from(window_dpi(hwnd as HWND)) / f64::from(USER_DEFAULT_SCREEN_DPI);
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// Strip the sizing border and the maximize / minimize buttons from
/// `hwnd`, leaving a fixed-size window with only a close button.
/// No-op if the handle is null or the styles are already clear.
///
/// Must run on the thread that owns the baseview window (the main
/// thread) - `SetWindowLongW` / `SetWindowPos` target a window the
/// event loop also services.
// Why: `... as i32` on the style flags - they're `u32` bit flags
// (the OR is 0x0007_0000) that fit in `i32` without wrapping; the cast
// is just matching `GetWindowLongW`'s `LONG` return type for the mask.
#[allow(clippy::cast_possible_wrap)]
pub fn lock_window(hwnd: *mut c_void) {
    if hwnd.is_null() {
        return;
    }
    let hwnd = hwnd as HWND;

    // SAFETY: `hwnd` is the live baseview window handle and we're on
    // the event-loop thread. `GetWindowLongW` / `SetWindowLongW`
    // read and write the window's style word; `SetWindowPos` with
    // `SWP_FRAMECHANGED` forces the non-client area to repaint so the
    // dropped buttons / border show immediately.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let cleared = style & !((WS_MAXIMIZEBOX | WS_MINIMIZEBOX | WS_SIZEBOX) as i32);
        if cleared == style {
            return;
        }
        SetWindowLongW(hwnd, GWL_STYLE, cleared);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
}

/// Disable maximize on `hwnd` while keeping it resizable: clear
/// `WS_MAXIMIZEBOX` but leave `WS_SIZEBOX` (the resize border) and
/// `WS_MINIMIZEBOX` in place. For a resizable editor that opts out of
/// maximize, this stops the window jumping past the editor's
/// `max_size` (via the maximize button or a title-bar double-click)
/// and leaving an unpainted margin around the clamped child surface.
///
/// Because Win32 renders the maximize glyph greyed (not hidden)
/// whenever `WS_MINIMIZEBOX` is still set - the same quirk
/// [`lock_window`] documents - the button stays visible but disabled,
/// which is the intended "maximize off, minimize on" frame for a
/// resizable window. Linux equivalent: `windowed_x11::disable_maximize`
/// (Motif `MWM_FUNC_MAXIMIZE`); macOS: `windowed_macos::disable_zoom`.
/// No-op if the handle is null or `WS_MAXIMIZEBOX` is already clear.
///
/// Must run on the thread that owns the baseview window (the main
/// thread).
// `WS_MAXIMIZEBOX as i32`: a single `u32` bit flag (0x0001_0000) that
// fits in `i32` without wrapping; the cast matches `GetWindowLongW`'s
// `LONG` return type, same as `lock_window`.
#[allow(clippy::cast_possible_wrap)]
pub fn disable_maximize(hwnd: *mut c_void) {
    if hwnd.is_null() {
        return;
    }
    let hwnd = hwnd as HWND;

    // SAFETY: `hwnd` is the live baseview window handle and we're on
    // the event-loop thread. Same style-word read/modify/write +
    // `SWP_FRAMECHANGED` repaint as `lock_window`.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let cleared = style & !(WS_MAXIMIZEBOX as i32);
        if cleared == style {
            return;
        }
        SetWindowLongW(hwnd, GWL_STYLE, cleared);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
}

/// Editor size limits installed on the outer window by
/// [`install_size_limits`]. Logical points; converted with the
/// window's live DPI on every message so monitor moves stay correct.
struct SizeLimits {
    min_w: u32,
    min_h: u32,
    max_w: u32,
    max_h: u32,
    aspect: Option<(u32, u32)>,
}

/// Subclass id for the size-limits subclass (arbitrary tag, unique
/// within this window).
const SIZE_LIMITS_SUBCLASS: usize = 0x7472_6373; // "trcs"

/// Clamp a physical window extent to `[min, max]`, flooring `max` at
/// `min` first. An editor with inconsistent bounds can report a max
/// below its min; `i32::clamp` panics when its lo > hi, and a panic
/// unwinding out of the `extern "system"` subclass proc aborts the
/// host - so pin a bad editor to its min instead (matches the macOS
/// window subclass).
fn clamp_extent(v: i32, min: i32, max: i32) -> i32 {
    v.clamp(min, max.max(min))
}

/// Enforce the editor's `min_size` / `max_size` (and `aspect_ratio`,
/// when set) on the outer standalone window itself.
///
/// Only backends whose `Editor::set_size` clamps (the built-in grid)
/// kept the outer window in bounds before; egui / iced / Slint accept
/// any size verbatim and letterbox the content, which left the OS
/// window free to shrink below `min_size` (clipping the UI) or grow
/// past `max_size` (a sea of letterbox). A `WM_GETMINMAXINFO`
/// subclass clamps both interactive drags and programmatic
/// `SetWindowPos` calls (`DefWindowProc` consults it from
/// `WM_WINDOWPOSCHANGING`); `WM_SIZING` reshapes interactive drags to
/// the locked aspect ratio.
///
/// Sizes are logical editor points; the non-client frame (border,
/// title bar, menu) is added per-message at the window's current DPI.
/// `u32::MAX` on a max axis means unbounded. Must run on the window's
/// thread. No-op on a null handle.
pub fn install_size_limits(
    hwnd: *mut c_void,
    min: (u32, u32),
    max: (u32, u32),
    aspect: Option<(u32, u32)>,
) {
    if hwnd.is_null() {
        return;
    }
    let limits = Box::new(SizeLimits {
        min_w: min.0,
        min_h: min.1,
        max_w: max.0,
        max_h: max.1,
        aspect,
    });
    // SAFETY: `hwnd` is the live baseview window on its own thread.
    // The box rides along as the subclass reference data and is
    // reclaimed in the `WM_NCDESTROY` arm of `size_limits_proc`.
    unsafe {
        SetWindowSubclass(
            hwnd as HWND,
            Some(size_limits_proc),
            SIZE_LIMITS_SUBCLASS,
            Box::into_raw(limits) as usize,
        );
    }
}

/// Physical pixels the window's non-client frame (border + caption +
/// menu bar) adds around the client area at `dpi`.
fn chrome_extents(hwnd: HWND, dpi: u32) -> (i32, i32) {
    // SAFETY: read-only queries against the live window plus a pure
    // rect computation.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE).cast_unsigned();
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE).cast_unsigned();
        let has_menu = i32::from(!GetMenu(hwnd).is_null());
        let mut r = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if let Some(adjust_for_dpi) = dpi_api().adjust_window_rect_ex_for_dpi {
            adjust_for_dpi(&raw mut r, style, has_menu, ex_style, dpi);
        } else {
            AdjustWindowRectEx(&raw mut r, style, has_menu, ex_style);
        }
        (r.right - r.left, r.bottom - r.top)
    }
}

/// Logical editor points → physical pixels at `dpi`.
// Editor sizes stay far below i32::MAX at any real DPI.
#[allow(clippy::cast_possible_truncation)]
fn to_phys(logical: u32, dpi: u32) -> i32 {
    (f64::from(logical) * f64::from(dpi) / 96.0).round() as i32
}

/// The size-limits subclass procedure - see [`install_size_limits`].
// Win32 callback: the pointer casts on `lparam` follow the message
// contracts (MINMAXINFO* for WM_GETMINMAXINFO, RECT* for WM_SIZING).
unsafe extern "system" fn size_limits_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    refdata: usize,
) -> LRESULT {
    // SAFETY: `refdata` is checked non-zero and is the `SizeLimits` box
    // registered with `SetWindowSubclass` in `install_size_limits`, live until
    // the `WM_NCDESTROY` arm frees it as the window's last message. Each
    // `lparam` is checked non-zero before dereferencing as the message-specific
    // Win32 struct.
    unsafe {
        if refdata == 0 {
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
        match msg {
            WM_GETMINMAXINFO => {
                if lparam == 0 {
                    return DefSubclassProc(hwnd, msg, wparam, lparam);
                }
                let limits = &*(refdata as *const SizeLimits);
                let dpi = window_dpi(hwnd);
                let (chrome_w, chrome_h) = chrome_extents(hwnd, dpi);
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                mmi.ptMinTrackSize.x = to_phys(limits.min_w, dpi) + chrome_w;
                mmi.ptMinTrackSize.y = to_phys(limits.min_h, dpi) + chrome_h;
                if limits.max_w != u32::MAX {
                    mmi.ptMaxTrackSize.x = to_phys(limits.max_w, dpi) + chrome_w;
                }
                if limits.max_h != u32::MAX {
                    mmi.ptMaxTrackSize.y = to_phys(limits.max_h, dpi) + chrome_h;
                }
                0
            }
            WM_WINDOWPOSCHANGING => {
                if lparam == 0 {
                    return DefSubclassProc(hwnd, msg, wparam, lparam);
                }
                // Belt-and-braces clamp for programmatic resizes.
                // `DefWindowProc` only honors WM_GETMINMAXINFO track
                // sizes for windows with a sizing frame, so a
                // `lock_window`-pinned (fixed-size) window would
                // still follow any `SetWindowPos` verbatim.
                let limits = &*(refdata as *const SizeLimits);
                let wp = &mut *(lparam as *mut WINDOWPOS);
                if wp.flags & SWP_NOSIZE_FLAG == 0 {
                    let dpi = window_dpi(hwnd);
                    let (chrome_w, chrome_h) = chrome_extents(hwnd, dpi);
                    let max_px = |v: u32, chrome: i32| {
                        if v == u32::MAX {
                            i32::MAX
                        } else {
                            to_phys(v, dpi) + chrome
                        }
                    };
                    wp.cx = clamp_extent(
                        wp.cx,
                        to_phys(limits.min_w, dpi) + chrome_w,
                        max_px(limits.max_w, chrome_w),
                    );
                    wp.cy = clamp_extent(
                        wp.cy,
                        to_phys(limits.min_h, dpi) + chrome_h,
                        max_px(limits.max_h, chrome_h),
                    );
                }
                DefSubclassProc(hwnd, msg, wparam, lparam)
            }
            WM_SIZING => {
                if lparam == 0 {
                    return DefSubclassProc(hwnd, msg, wparam, lparam);
                }
                let limits = &*(refdata as *const SizeLimits);
                let Some((aw, ah)) = limits.aspect.filter(|&(w, h)| w > 0 && h > 0) else {
                    return DefSubclassProc(hwnd, msg, wparam, lparam);
                };
                let dpi = window_dpi(hwnd);
                let (chrome_w, chrome_h) = chrome_extents(hwnd, dpi);
                let r = &mut *(lparam as *mut RECT);
                let client_w = (r.right - r.left) - chrome_w;
                let client_h = (r.bottom - r.top) - chrome_h;
                // Derive the axis the user isn't dragging from the one
                // they are (corners derive height from width), clamped
                // to the limits so the derived edge can't escape them.
                let clamp = |v: i32, lo: u32, hi: u32| -> i32 {
                    let lo = to_phys(lo, dpi);
                    let hi = if hi == u32::MAX {
                        i32::MAX
                    } else {
                        to_phys(hi, dpi)
                    };
                    // Floors max at min - see `clamp_extent`; inconsistent
                    // editor bounds must not panic this `extern "system"`
                    // proc and abort the host.
                    clamp_extent(v, lo, hi)
                };
                // WMSZ_* edge codes are tiny (1..=8); the truncation
                // is nominal.
                #[allow(clippy::cast_possible_truncation)]
                let edge = wparam as u32;
                let (aw, ah) = (i64::from(aw), i64::from(ah));
                if edge == WMSZ_TOP || edge == WMSZ_BOTTOM {
                    let scaled = (i64::from(client_h) * aw / ah)
                        .clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                    #[allow(clippy::cast_possible_truncation)]
                    let w = clamp(scaled as i32, limits.min_w, limits.max_w);
                    r.right = r.left + w + chrome_w;
                } else {
                    let scaled = (i64::from(client_w) * ah / aw)
                        .clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                    #[allow(clippy::cast_possible_truncation)]
                    let h = clamp(scaled as i32, limits.min_h, limits.max_h);
                    if edge == WMSZ_TOPLEFT || edge == WMSZ_TOPRIGHT || edge == WMSZ_TOP {
                        r.top = r.bottom - h - chrome_h;
                    } else {
                        r.bottom = r.top + h + chrome_h;
                    }
                }
                let _ = (WMSZ_LEFT, WMSZ_RIGHT);
                1
            }
            WM_NCDESTROY => {
                RemoveWindowSubclass(hwnd, Some(size_limits_proc), SIZE_LIMITS_SUBCLASS);
                drop(Box::from_raw(refdata as *mut SizeLimits));
                DefSubclassProc(hwnd, msg, wparam, lparam)
            }
            _ => DefSubclassProc(hwnd, msg, wparam, lparam),
        }
    }
}

/// Give `hwnd` the app icon embedded in the running `.exe`.
///
/// `cargo moose package` embeds the plugin's `[[plugin]].windows_icon`
/// as the executable's `RT_GROUP_ICON` (name `APP_ICON_ID`); this
/// loads that group and hands the large (taskbar / Alt-Tab) and small
/// (title-bar) variants to the window via `WM_SETICON`. No-op when the
/// handle is null or the resource isn't present - dev `cargo run`
/// builds don't embed it, and there the title bar keeps the default
/// glyph.
///
/// Must run on the window's thread (the main thread).
pub fn set_window_icon(hwnd: *mut c_void) {
    if hwnd.is_null() {
        return;
    }
    let hwnd = hwnd as HWND;

    // SAFETY: all handles come from / target the live window on its
    // own thread. `GetModuleHandleW(null)` returns the running .exe's
    // base; `LoadImageW` reads its embedded icon resources (returns
    // null if absent, which we skip); `SendMessageW(WM_SETICON)` hands
    // the loaded `HICON` to the window. `LR_SHARED` lets the system own
    // each icon's lifetime, so we never destroy them.
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());

        // Large icon: taskbar / Alt-Tab. `LR_DEFAULTSIZE` picks the
        // system large-icon metric (`SM_CXICON`).
        let big = LoadImageW(
            hinst,
            make_int_resource(APP_ICON_ID),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        );
        if !big.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
        }

        // Small icon: the title-bar glyph, sized to `SM_CXSMICON`.
        let small = LoadImageW(
            hinst,
            make_int_resource(APP_ICON_ID),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        );
        if !small.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
        }
    }
}

/// Extra **logical** height to add to a requested window height so
/// baseview's `Window::resize` leaves room for the menu bar. Returns
/// `0` when the window has no menu.
///
/// baseview computes the outer window size with `AdjustWindowRectEx(..,
/// bMenu = FALSE, ..)`, so it never reserves the `SM_CYMENU` band the
/// menu bar steals from the client area - undoing the one-shot
/// reservation [`crate::menu_windows`] installs at startup and
/// clipping the editor child by the menu-bar height on every
/// programmatic resize. We can't `SetWindowPos` ourselves from inside
/// an event handler (baseview already holds its handler `RefCell`
/// borrow, and the synchronous `WM_SIZE` would re-enter and panic -
/// the very reason baseview defers its own resizes). Instead we pad
/// the height handed to baseview's deferred resize by the menu band:
/// the menu eats the padding, leaving the intended client area.
///
/// The padding is the physical `SM_CYMENU` (matching
/// `menu_windows::grow_window_for_menu`) converted back to logical
/// points, since baseview re-multiplies by the window scale.
///
/// Must run on the window's thread (the main thread).
// `GetSystemMetrics` returns a non-negative menu height; the ceil'd
// logical value stays tiny.
#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
pub fn menu_reserve_logical(hwnd: *mut c_void) -> u32 {
    if hwnd.is_null() {
        return 0;
    }
    let hwnd = hwnd as HWND;

    // SAFETY: `hwnd` is the live baseview window on its own thread;
    // these are read-only metric / state queries with no re-entrancy.
    unsafe {
        if GetMenu(hwnd).is_null() {
            return 0;
        }
        let menu_px = GetSystemMetrics(SM_CYMENU);
        if menu_px <= 0 {
            return 0;
        }
        let dpi = window_dpi(hwnd);
        let scale = f64::from(dpi) / f64::from(USER_DEFAULT_SCREEN_DPI);
        (f64::from(menu_px) / scale).ceil() as u32
    }
}

/// `MAKEINTRESOURCEW`: Win32 reads pointer-sized integers below
/// 0x10000 as numeric resource IDs rather than wide-string pointers.
/// `without_provenance` is the strict-provenance-clean "address but no
/// allocation" form - the same shape `cargo moose`'s `embed_icon` uses
/// to write the resource we're loading here.
fn make_int_resource(id: u16) -> *const u16 {
    std::ptr::without_provenance(id as usize)
}

#[cfg(test)]
mod tests {
    use super::clamp_extent;

    #[test]
    fn clamp_extent_floors_max_at_min_instead_of_panicking() {
        // Inconsistent bounds (max < min): the raw `clamp(min, max)`
        // would panic and abort the host; we pin to min instead.
        assert_eq!(clamp_extent(50, 100, 20), 100);
        // Normal bounds still clamp both ways.
        assert_eq!(clamp_extent(50, 10, 100), 50);
        assert_eq!(clamp_extent(5, 10, 100), 10);
        assert_eq!(clamp_extent(500, 10, 100), 100);
    }
}
