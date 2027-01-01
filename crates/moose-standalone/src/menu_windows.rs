//! Windows native menu bar for the standalone host.
//!
//! Builds a Win32 `HMENU` with one top-level "Settings" popup
//! carrying both the audio and MIDI controls:
//!
//! - **Mic Input** (checkable, `Ctrl+I` shown as the accelerator hint;
//!   effect plugins only)
//! - **Audio Output** (checkable mute toggle, `Ctrl+O`)
//! - **Input Device** submenu - repopulated from cpal on each open
//!   (effect plugins only)
//! - **Output Device** submenu - same for outputs
//! - **Input / Output Channels** submenus - channel routing (when the
//!   device exposes >= 2 channels)
//! - **MIDI Input** submenu(s) - one per plugin MIDI input port
//!   ("MIDI Input - Port k" when the plugin declares more than one,
//!   up to `MIDI_MENU_MAX_PORTS` in the menu), each listing MIDI
//!   devices (repopulated on open)
//! - **MIDI Channel** submenu - Omni / channel 1-16 filter
//!
//! Attached to the standalone outer window via `SetMenu`. Routes clicks
//! back to `InputController` / `OutputController` through a
//! `SetWindowSubclass` non-destructive subclass that intercepts
//! `WM_COMMAND` (item dispatch) and `WM_INITMENUPOPUP` (refresh
//! checkmarks + repopulate device lists).
//!
//! Differences from the macOS bridge (`menu_macos.rs`):
//!
//! - Windows menu bars sit *inside* the window's non-client area,
//!   not at the top of the screen. Adding the menu shrinks the
//!   client rect by `SM_CYMENU`, so we grow the parent window by
//!   the same amount before the editor child opens - the plugin
//!   keeps the size it asked for.
//! - There's no auto-populated "App" menu like Cocoa's. The
//!   window's `[X]` close button covers Quit; we ship just the
//!   Settings menu.
//! - Cocoa's `Cmd+I` accelerator is wired by the menu item itself.
//!   Win32 needs a separate `HACCEL` table + `TranslateAccelerator`
//!   in the message loop; the menu text shows `Ctrl+I` as a hint and the
//!   actual key is dispatched by the keyboard handler in `windowed.rs`.
//! - `WM_COMMAND` only carries the command ID, not the item's
//!   string. We use `GetMenuStringW` to look up the device name
//!   for the clicked ID rather than maintaining a parallel map.

#![cfg(all(target_os = "windows", feature = "gui"))]

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuItem, CreateMenu, CreatePopupMenu, DeleteMenu, DrawMenuBar,
    EnableMenuItem, GetMenuItemCount, GetMenuStringW, GetSystemMetrics, GetWindowRect, HMENU,
    MF_BYCOMMAND, MF_BYPOSITION, MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, ModifyMenuW, SM_CYMENU, SWP_NOMOVE, SWP_NOZORDER, SetMenu,
    SetWindowPos, WM_COMMAND, WM_INITMENUPOPUP, WM_NCDESTROY,
};

use crate::audio::{self, ChannelRoute, InputController, OutputController};
use crate::menu::{self, MenuEntry};
use crate::midi::{self, MidiChannel, MidiController};
use crate::presets::PresetController;
use crate::vlog;

/// Command ID for the mic-input toggle.
const MENU_CMD_MIC: u16 = 0xC001;
/// Command ID for the output (mute) toggle.
const MENU_CMD_OUTPUT: u16 = 0xC002;
/// Command ID for the computer-keyboard-to-MIDI toggle.
const MENU_CMD_KEYBOARD: u16 = 0xC003;

/// Reserved command-ID ranges for dynamically-built device items.
/// 256 slots per side is more than any sane system would expose.
const MENU_CMD_INPUT_DEVICE_BASE: u16 = 0xC100;
const MENU_CMD_INPUT_DEVICE_END: u16 = 0xC1FF;
const MENU_CMD_OUTPUT_DEVICE_BASE: u16 = 0xC200;
const MENU_CMD_OUTPUT_DEVICE_END: u16 = 0xC2FF;

/// Channel-routing item ranges. The command ID carries the
/// [`ChannelRoute`] directly: `cmd == base + route.encode()`, so a
/// click decodes back to the route with no name lookup. `encode()`
/// stays small (`<= 2 * channels`), well within 256 slots.
const MENU_CMD_INPUT_CHANNELS_BASE: u16 = 0xC300;
const MENU_CMD_INPUT_CHANNELS_END: u16 = 0xC3FF;
const MENU_CMD_OUTPUT_CHANNELS_BASE: u16 = 0xC400;
const MENU_CMD_OUTPUT_CHANNELS_END: u16 = 0xC4FF;
/// Bus Layout submenu. `MENU_CMD_BUS_LAYOUT_BASE + layout_index` per item,
/// so the command carries the index the handler resolves to an exact
/// `(in, out)` for `set_layout` (256 slots cover any layout count).
const MENU_CMD_BUS_LAYOUT_BASE: u16 = 0xC500;
const MENU_CMD_BUS_LAYOUT_END: u16 = 0xC5FF;

/// MIDI-input device items, one strided block per plugin MIDI input
/// port inside `[0xC900, 0xCCFF]`. Port `p`'s block starts at
/// `MENU_CMD_MIDI_INPUT_BASE + p * MENU_CMD_MIDI_PORT_STRIDE`: the
/// first ID disconnects that port ("None"), the rest are one device
/// each (name recovered via `GetMenuStringW`, like the audio device
/// menus). The 0xC900..=0xCCFF window holds stride 64 x
/// `MIDI_MENU_MAX_PORTS` (16) command ids; deeper multi-port plugins
/// still route via `--midi-input` on the CLI, just without a menu row.
const MENU_CMD_MIDI_INPUT_BASE: u16 = 0xC900;
const MENU_CMD_MIDI_INPUT_END: u16 = 0xCCFF;
const MENU_CMD_MIDI_PORT_STRIDE: u16 = 64;

/// MIDI channel items: `cmd == base + MidiChannel::encode()` (Omni
/// encodes to 0xFF, channels to 0-15).
const MENU_CMD_MIDI_CHANNEL_BASE: u16 = 0xC600;
const MENU_CMD_MIDI_CHANNEL_END: u16 = 0xC6FF;

/// Preset commands. Previous / Next / Save are fixed; the Load
/// submenu items occupy a range, command ID `BASE + index` into
/// `PresetController::entries` (libraries beyond the range are
/// truncated in the menu, logged at build).
const MENU_CMD_PRESET_PREV: u16 = 0xC701;
const MENU_CMD_PRESET_NEXT: u16 = 0xC702;
const MENU_CMD_PRESET_SAVE: u16 = 0xC703;
const MENU_CMD_PRESET_SAVE_AS: u16 = 0xC704;
const MENU_CMD_PRESET_LOAD_BASE: u16 = 0xC800;
const MENU_CMD_PRESET_LOAD_END: u16 = 0xC8FF;

/// Subclass cookie. Picked to be visually distinct in a debugger;
/// any `usize` works as long as it's unique within the window.
const SUBCLASS_ID: usize = 0x7472_7563; // 'truc'

struct MenuState {
    input: InputController,
    output: OutputController,
    /// QWERTY-keyboard-to-MIDI flag, shared with the key handler and
    /// the Ctrl+K shortcut. The menu item toggles it.
    keyboard: Arc<AtomicBool>,
    /// The Plugin popup itself - needed for `CheckMenuItem` on the
    /// toggles (whose commands live in the Plugin popup).
    hmenu_plugin: HMENU,
    /// True if the mic-input item is in the menu (effect plugins
    /// only). Gates `WM_COMMAND` dispatch and skips the
    /// checkmark refresh on `WM_INITMENUPOPUP` for instruments.
    has_mic_item: bool,
    /// `null` for instrument plugins (input device picker not built).
    hmenu_input_devices: HMENU,
    hmenu_output_devices: HMENU,
    /// Channel-routing submenus. `null` when the device exposes fewer
    /// than two channels (nothing to pick) or, for input, on
    /// instruments. Repopulated on `WM_INITMENUPOPUP`.
    hmenu_input_channels: HMENU,
    hmenu_output_channels: HMENU,
    /// Bus Layout submenu (`null` for single-layout plugins). Repopulated
    /// on `WM_INITMENUPOPUP` with the active width checked.
    hmenu_bus_layout: HMENU,
    /// The plugin's declared layouts as (in, out) channel counts, for the
    /// Bus Layout submenu.
    bus_layouts: Vec<(u16, u16)>,
    /// Device channel count, used to build the channel submenus.
    channels: usize,
    /// MIDI device / channel control + its submenus, repopulated on
    /// `WM_INITMENUPOPUP`.
    midi: MidiController,
    /// One MIDI-input device popup per plugin MIDI input port, indexed
    /// by port. Length is `min(port_count, MIDI_MENU_MAX_PORTS)`.
    hmenu_midi_inputs: Vec<HMENU>,
    hmenu_midi_channel: HMENU,
    /// Preset library handle backing the Presets menu.
    presets: PresetController,
    /// The Presets popup - matched on `WM_INITMENUPOPUP` to refresh
    /// its children.
    hmenu_presets: HMENU,
    /// The Presets > Load submenu - re-enumerated on each open so
    /// saves appear without a relaunch; also read by `get_menu_string`
    /// to dispatch a Load click by its label.
    hmenu_preset_load: HMENU,
}

/// Install the native menu bar.
///
/// `is_effect` controls whether mic-input and input-device items
/// appear - input-side controls are useless for instruments and
/// analyzers since the runner feeds them silence.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn install(
    hwnd: *mut c_void,
    _app_name: &str,
    is_effect: bool,
    channels: usize,
    input: InputController,
    output: OutputController,
    midi: MidiController,
    presets: PresetController,
    qwerty: Arc<AtomicBool>,
    bus_layouts: Vec<(u16, u16)>,
) {
    if hwnd.is_null() {
        return;
    }
    let hwnd = hwnd as HWND;

    // SAFETY: `hwnd` is non-null, and Win32 validates window handles, so a bad one makes these
    // calls fail rather than touch memory. The `MenuState` box handed to `SetWindowSubclass` stays
    // owned by the subclass until `WM_NCDESTROY` frees it, and every string is a live `wide()`
    // buffer.
    unsafe {
        let menu_bar = CreateMenu();
        let plugin_menu = CreatePopupMenu();
        let output_dev_menu = CreatePopupMenu();
        if menu_bar.is_null() || plugin_menu.is_null() || output_dev_menu.is_null() {
            return;
        }

        let input_dev_menu = if is_effect {
            let m = CreatePopupMenu();
            if m.is_null() {
                return;
            }
            m
        } else {
            std::ptr::null_mut()
        };

        // Mic-input item (effects only). `\t` separates the label from
        // the accelerator hint; Windows right-aligns the hint in the
        // popup. Actual `Ctrl+I` dispatch happens in the keyboard handler.
        if is_effect {
            append_item(
                plugin_menu,
                MF_STRING,
                MENU_CMD_MIC as usize,
                "Mic Input\tCtrl+I",
            );
        }

        // Audio output mute toggle and computer-keyboard-to-MIDI toggle.
        // Initial checkmarks are set on `WM_INITMENUPOPUP`.
        append_item(
            plugin_menu,
            MF_STRING,
            MENU_CMD_OUTPUT as usize,
            "Audio Output\tCtrl+O",
        );
        append_item(
            plugin_menu,
            MF_STRING,
            MENU_CMD_KEYBOARD as usize,
            "Computer Keyboard\tCtrl+K",
        );

        // Separator before the device pickers. Submenus stay empty at
        // install and repopulate on `WM_INITMENUPOPUP`.
        append_separator(plugin_menu);
        if is_effect {
            append_item(
                plugin_menu,
                MF_POPUP,
                input_dev_menu as usize,
                "Input Device",
            );
        }
        append_item(
            plugin_menu,
            MF_POPUP,
            output_dev_menu as usize,
            "Output Device",
        );

        // Channel-routing submenus. Only worth showing when the device
        // has >= 2 channels. Repopulated on `WM_INITMENUPOPUP`.
        let (input_ch_menu, output_ch_menu) = if channels >= 2 {
            append_separator(plugin_menu);
            let in_ch = if is_effect {
                create_and_append_popup(plugin_menu, "Input Channels")
            } else {
                std::ptr::null_mut()
            };
            let out_ch = create_and_append_popup(plugin_menu, "Output Channels");
            (in_ch, out_ch)
        } else {
            (std::ptr::null_mut(), std::ptr::null_mut())
        };

        // Bus Layout submenu - only when the plugin declares more than
        // one layout. Repopulated on `WM_INITMENUPOPUP`.
        let bus_layout_menu = if bus_layouts.len() > 1 {
            let m = CreatePopupMenu();
            if !m.is_null() {
                append_separator(plugin_menu);
                append_item(plugin_menu, MF_POPUP, m as usize, "Bus Layout");
            }
            m
        } else {
            std::ptr::null_mut()
        };

        // MIDI section, appended into the same Settings popup behind a
        // separator: one input-device picker per plugin MIDI input
        // port + a channel filter. Submenus repopulate on open.
        let midi_labels = menu::midi_input_port_labels(midi.port_count());
        let midi_channel_menu = CreatePopupMenu();
        let mut hmenu_midi_inputs: Vec<HMENU> = Vec::with_capacity(midi_labels.len());
        if !midi_channel_menu.is_null() {
            append_separator(plugin_menu);
            for label in &midi_labels {
                let popup = create_and_append_popup(plugin_menu, label);
                if popup.is_null() {
                    break;
                }
                hmenu_midi_inputs.push(popup);
            }
            append_item(
                plugin_menu,
                MF_POPUP,
                midi_channel_menu as usize,
                "MIDI Channel",
            );
        }

        // Attach the Settings popup (audio + MIDI) to the menu bar.
        append_item(menu_bar, MF_POPUP, plugin_menu as usize, "Settings");

        let (hmenu_presets, hmenu_preset_load) = build_presets_menu(menu_bar, &presets);

        SetMenu(hwnd, menu_bar);
        DrawMenuBar(hwnd);

        // Adding a menu shrinks the client area by SM_CYMENU.
        // Grow the window by the same amount so the editor child
        // keeps the dimensions it was sized for.
        grow_window_for_menu(hwnd);

        // Pin state + install subclass for WM_COMMAND routing.
        let state = Box::into_raw(Box::new(MenuState {
            input,
            output,
            keyboard: qwerty,
            hmenu_plugin: plugin_menu,
            has_mic_item: is_effect,
            hmenu_input_devices: input_dev_menu,
            hmenu_output_devices: output_dev_menu,
            hmenu_input_channels: input_ch_menu,
            hmenu_output_channels: output_ch_menu,
            hmenu_bus_layout: bus_layout_menu,
            bus_layouts,
            channels,
            midi,
            hmenu_midi_inputs,
            hmenu_midi_channel: midi_channel_menu,
            presets,
            hmenu_presets,
            hmenu_preset_load,
        }));
        SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, state as usize);
    }
}

/// Build the Presets popup (Load submenu + Previous / Next / Save /
/// Save As) and attach it to `menu_bar`. Returns
/// `(presets_popup, load_submenu)` so the subclass proc can refresh
/// them on open. Both are null if creation failed.
unsafe fn build_presets_menu(menu_bar: HMENU, presets: &PresetController) -> (HMENU, HMENU) {
    // SAFETY: Win32 menu calls on the UI thread with handles created by this module.
    unsafe {
        let presets_menu = CreatePopupMenu();
        if presets_menu.is_null() {
            return (std::ptr::null_mut(), std::ptr::null_mut());
        }
        let load_menu = CreatePopupMenu();
        if !load_menu.is_null() {
            populate_preset_load(load_menu, &presets.entries());
            append_item(presets_menu, MF_POPUP, load_menu as usize, "Load");
        }
        append_separator(presets_menu);
        append_item(
            presets_menu,
            MF_STRING,
            MENU_CMD_PRESET_PREV as usize,
            "Previous Preset",
        );
        append_item(
            presets_menu,
            MF_STRING,
            MENU_CMD_PRESET_NEXT as usize,
            "Next Preset",
        );
        append_separator(presets_menu);
        // No accelerator hint: Ctrl+S / Ctrl+Shift+S are dispatched by
        // the window's own key handler. The Save title is set on open.
        append_item(
            presets_menu,
            MF_STRING,
            MENU_CMD_PRESET_SAVE as usize,
            "Save Preset",
        );
        append_item(
            presets_menu,
            MF_STRING,
            MENU_CMD_PRESET_SAVE_AS as usize,
            "Save Preset As...",
        );
        append_item(menu_bar, MF_POPUP, presets_menu as usize, "Presets");
        (presets_menu, load_menu)
    }
}

/// Fill (or refill) the Load submenu, one item per entry titled with
/// its display label and command ID `BASE + index`. Dispatch reads
/// the clicked item's label, so the index only has to stay unique.
/// Entries beyond the command-ID range are dropped (logged).
unsafe fn populate_preset_load(load_menu: HMENU, entries: &[crate::presets::PresetMenuEntry]) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        clear_menu(load_menu);
        let cap = usize::from(MENU_CMD_PRESET_LOAD_END - MENU_CMD_PRESET_LOAD_BASE) + 1;
        if entries.is_empty() {
            append_item(load_menu, MF_STRING | MF_GRAYED, 0, "(no presets)");
            return;
        }
        if entries.len() > cap {
            vlog!(
                "presets: showing first {cap} of {} in the Load menu",
                entries.len()
            );
        }
        for (i, entry) in entries.iter().take(cap).enumerate() {
            append_item(
                load_menu,
                MF_STRING,
                MENU_CMD_PRESET_LOAD_BASE as usize + i,
                &entry.label,
            );
        }
    }
}

unsafe fn grow_window_for_menu(hwnd: HWND) {
    // SAFETY: `hwnd` is the window the menu bar was installed on; Win32 validates it, and `rect` is
    // a writable local.
    unsafe {
        let menu_h = GetSystemMetrics(SM_CYMENU);
        if menu_h <= 0 {
            return;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &raw mut rect) == 0 {
            return;
        }
        let w = rect.right - rect.left;
        let h = (rect.bottom - rect.top) + menu_h;
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            w,
            h,
            SWP_NOMOVE | SWP_NOZORDER,
        );
    }
}

/// Subclassed window procedure. Handles `WM_COMMAND` for our menu
/// items, refreshes checkmarks / repopulates submenus on
/// `WM_INITMENUPOPUP`, and tears down the boxed state on `WM_NCDESTROY`.
// Why: `(wparam & 0xFFFF) as u16` is the canonical Win32 LOWORD shape -
// the high bits of WPARAM are reserved/zero on WM_COMMAND, so the
// truncation is the contract.
#[allow(clippy::cast_possible_truncation)]
unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    dwrefdata: usize,
) -> LRESULT {
    // SAFETY: `dwrefdata` is the `MenuState` box registered with `SetWindowSubclass`, live until
    // the `WM_NCDESTROY` arm frees it. That arm is the window's last message, and no reference to
    // the state survives the arm. Messages arrive on the window's own thread, so shared references
    // never race.
    unsafe {
        let state_ptr = dwrefdata as *mut MenuState;

        match msg {
            WM_COMMAND if !state_ptr.is_null() => {
                if handle_command(&*state_ptr, (wparam & 0xFFFF) as u16) {
                    return 0;
                }
            }
            WM_INITMENUPOPUP if !state_ptr.is_null() => {
                handle_init_menu_popup(&*state_ptr, wparam as HMENU);
            }
            WM_NCDESTROY => {
                if !state_ptr.is_null() {
                    drop(Box::from_raw(state_ptr));
                }
                RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
            }
            _ => {}
        }

        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

/// Dispatch one `WM_COMMAND` ID. Returns `true` if handled (caller
/// returns `0`), or `false` to fall through to `DefSubclassProc`.
// Why: command-ID offsets into bounded ranges (`0..=0xFF`, `0..=63`)
// fit in `u8` by construction of the range bounds.
#[allow(clippy::cast_possible_truncation)]
unsafe fn handle_command(state: &MenuState, cmd_id: u16) -> bool {
    // SAFETY: Called on the window's UI thread from `subclass_proc` with live `HMENU`s stored in
    // `state`.
    unsafe {
        match cmd_id {
            MENU_CMD_MIC if state.has_mic_item => {
                let want = menu::toggle_input(&state.input);
                set_menu_checked(state.hmenu_plugin, MENU_CMD_MIC, want);
            }
            MENU_CMD_OUTPUT => {
                let want = menu::toggle_output(&state.output);
                set_menu_checked(state.hmenu_plugin, MENU_CMD_OUTPUT, want);
            }
            MENU_CMD_KEYBOARD => {
                let want = menu::toggle_keyboard(&state.keyboard);
                set_menu_checked(state.hmenu_plugin, MENU_CMD_KEYBOARD, want);
            }
            // Preset Load item: dispatch by the clicked item's label
            // (re-enumeration may have shifted indices).
            MENU_CMD_PRESET_LOAD_BASE..=MENU_CMD_PRESET_LOAD_END => {
                if let Some(label) = get_menu_string(state.hmenu_preset_load, u32::from(cmd_id)) {
                    state.presets.load_by_label(&label);
                }
            }
            MENU_CMD_PRESET_PREV => state.presets.step(-1),
            MENU_CMD_PRESET_NEXT => state.presets.step(1),
            MENU_CMD_PRESET_SAVE => state.presets.save(),
            MENU_CMD_PRESET_SAVE_AS => state.presets.save_as(),
            MENU_CMD_INPUT_DEVICE_BASE..=MENU_CMD_INPUT_DEVICE_END
                if !state.hmenu_input_devices.is_null() =>
            {
                if let Some(name) = get_menu_string(state.hmenu_input_devices, u32::from(cmd_id)) {
                    menu::select_input_device(&state.input, name);
                }
            }
            MENU_CMD_OUTPUT_DEVICE_BASE..=MENU_CMD_OUTPUT_DEVICE_END => {
                if let Some(name) = get_menu_string(state.hmenu_output_devices, u32::from(cmd_id)) {
                    menu::select_output_device(&state.output, name);
                }
            }
            MENU_CMD_INPUT_CHANNELS_BASE..=MENU_CMD_INPUT_CHANNELS_END
                if !state.hmenu_input_channels.is_null() =>
            {
                let route =
                    ChannelRoute::decode(usize::from(cmd_id - MENU_CMD_INPUT_CHANNELS_BASE));
                vlog!("input channels: {route:?}");
                state.input.set_channel_route(route);
            }
            MENU_CMD_OUTPUT_CHANNELS_BASE..=MENU_CMD_OUTPUT_CHANNELS_END
                if !state.hmenu_output_channels.is_null() =>
            {
                let route =
                    ChannelRoute::decode(usize::from(cmd_id - MENU_CMD_OUTPUT_CHANNELS_BASE));
                vlog!("output channels: {route:?}");
                state.output.set_channel_route(route);
            }
            MENU_CMD_BUS_LAYOUT_BASE..=MENU_CMD_BUS_LAYOUT_END
                if !state.hmenu_bus_layout.is_null() =>
            {
                // Command carries the layout *index*; look up its exact
                // (in, out) and rebuild the plugin at those dimensions.
                // Index (not width) so two layouts sharing a maximum
                // width stay distinct. The checkmark refreshes on open.
                let idx = usize::from(cmd_id - MENU_CMD_BUS_LAYOUT_BASE);
                if let Some(&(num_in, num_out)) = state.bus_layouts.get(idx) {
                    vlog!("bus layout: {num_in} in / {num_out} out");
                    if let Err(e) = state.output.set_layout(idx) {
                        moose_core::log_line!("audio: {e}");
                    }
                }
            }
            MENU_CMD_MIDI_INPUT_BASE..=MENU_CMD_MIDI_INPUT_END => {
                // Decode the strided block: which plugin port, and
                // whether it's that port's "None" (disconnect) row.
                let rel = cmd_id - MENU_CMD_MIDI_INPUT_BASE;
                let port = (rel / MENU_CMD_MIDI_PORT_STRIDE) as u8;
                let is_none = rel.is_multiple_of(MENU_CMD_MIDI_PORT_STRIDE);
                if is_none {
                    menu::select_midi_input(&state.midi, port, None);
                } else if let Some(popup) = state.hmenu_midi_inputs.get(usize::from(port))
                    && let Some(name) = get_menu_string(*popup, u32::from(cmd_id))
                {
                    menu::select_midi_input(&state.midi, port, Some(name));
                }
            }
            MENU_CMD_MIDI_CHANNEL_BASE..=MENU_CMD_MIDI_CHANNEL_END => {
                let channel = MidiChannel::decode((cmd_id - MENU_CMD_MIDI_CHANNEL_BASE) as u8);
                vlog!("midi channel: {channel:?}");
                state.midi.set_channel(channel);
            }
            _ => return false,
        }
        true
    }
}

/// Refresh checkmarks or repopulate the popup about to open on
/// `WM_INITMENUPOPUP`.
unsafe fn handle_init_menu_popup(state: &MenuState, popup: HMENU) {
    // SAFETY: Called on the window's UI thread from `subclass_proc` with live `HMENU`s stored in
    // `state`.
    unsafe {
        if !state.hmenu_input_devices.is_null() && popup == state.hmenu_input_devices {
            let (_, names) = audio::list_input_devices();
            let current = state.input.current_name();
            repopulate_device_menu(
                popup,
                &names,
                current.as_deref(),
                MENU_CMD_INPUT_DEVICE_BASE,
            );
        } else if popup == state.hmenu_output_devices {
            let (_, names) = audio::list_output_devices();
            let current = state.output.current_name();
            repopulate_device_menu(
                popup,
                &names,
                current.as_deref(),
                MENU_CMD_OUTPUT_DEVICE_BASE,
            );
        } else if !state.hmenu_input_channels.is_null() && popup == state.hmenu_input_channels {
            repopulate_channel_menu(
                popup,
                state.channels,
                state.input.channel_route(),
                MENU_CMD_INPUT_CHANNELS_BASE,
            );
        } else if !state.hmenu_output_channels.is_null() && popup == state.hmenu_output_channels {
            repopulate_channel_menu(
                popup,
                state.channels,
                state.output.channel_route(),
                MENU_CMD_OUTPUT_CHANNELS_BASE,
            );
        } else if !state.hmenu_bus_layout.is_null() && popup == state.hmenu_bus_layout {
            repopulate_bus_layout_menu(popup, &state.bus_layouts, state.output.current_index());
        } else if let Some(port) = state
            .hmenu_midi_inputs
            .iter()
            .position(|&m| !m.is_null() && m == popup)
        {
            let names = midi::list_midi_devices();
            // Port index fits u8 (bounded by the plugin's MIDI input
            // port count, itself capped at `MIDI_MENU_MAX_PORTS`).
            #[allow(clippy::cast_possible_truncation)]
            let port = port as u8;
            let current = state.midi.current_name_on(port);
            repopulate_midi_input_menu(popup, port, &names, current.as_deref());
        } else if !state.hmenu_midi_channel.is_null() && popup == state.hmenu_midi_channel {
            repopulate_midi_channel_menu(popup, state.midi.channel());
        } else if !state.hmenu_presets.is_null() && popup == state.hmenu_presets {
            // Re-enumerate the library (saves this session appear) and
            // retitle Save to its target file.
            if !state.hmenu_preset_load.is_null() {
                populate_preset_load(state.hmenu_preset_load, &state.presets.entries());
            }
            let save_title = wide(&state.presets.save_menu_title());
            ModifyMenuW(
                state.hmenu_presets,
                u32::from(MENU_CMD_PRESET_SAVE),
                MF_BYCOMMAND | MF_STRING,
                MENU_CMD_PRESET_SAVE as usize,
                save_title.as_ptr(),
            );
            // Gray Save out unless an editable preset is loaded;
            // Save As stays the way forward.
            let save_flag = if state.presets.save_enabled() {
                MF_ENABLED
            } else {
                MF_GRAYED
            };
            EnableMenuItem(
                state.hmenu_presets,
                u32::from(MENU_CMD_PRESET_SAVE),
                MF_BYCOMMAND | save_flag,
            );
        } else if popup == state.hmenu_plugin {
            if state.has_mic_item {
                set_menu_checked(state.hmenu_plugin, MENU_CMD_MIC, state.input.is_enabled());
            }
            set_menu_checked(
                state.hmenu_plugin,
                MENU_CMD_OUTPUT,
                state.output.is_enabled(),
            );
            set_menu_checked(
                state.hmenu_plugin,
                MENU_CMD_KEYBOARD,
                state.keyboard.load(Ordering::Relaxed),
            );
        }
    }
}

fn checked_flags(checked: bool) -> u32 {
    if checked {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    }
}

unsafe fn clear_menu(menu: HMENU) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module. Always
    // delete by position 0 since the menu shrinks as items are removed.
    unsafe {
        let count = GetMenuItemCount(menu);
        for _ in 0..count {
            DeleteMenu(menu, 0, MF_BYPOSITION);
        }
    }
}

unsafe fn append_separator(menu: HMENU) {
    // SAFETY: Win32 menu call on the UI thread with an `HMENU` created by this module.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    }
}

unsafe fn append_item(menu: HMENU, flags: u32, id: usize, label: &str) {
    let text = wide(label);
    // SAFETY: Win32 menu call on the UI thread with an `HMENU` created by this module; `text` is a
    // live NUL-terminated UTF-16 buffer that outlives `AppendMenuW`.
    unsafe {
        AppendMenuW(menu, flags, id, text.as_ptr());
    }
}

unsafe fn create_and_append_popup(parent: HMENU, label: &str) -> HMENU {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        let popup = CreatePopupMenu();
        if !popup.is_null() {
            append_item(parent, MF_POPUP, popup as usize, label);
        }
        popup
    }
}

unsafe fn set_menu_checked(menu: HMENU, cmd_id: u16, checked: bool) {
    let flag = if checked { MF_CHECKED } else { MF_UNCHECKED };
    // SAFETY: Win32 menu call on the UI thread with an `HMENU` created by this module.
    unsafe {
        CheckMenuItem(menu, u32::from(cmd_id), MF_BYCOMMAND | flag);
    }
}

/// Replace all items in `popup` with one entry per device. Items
/// fire command IDs in `[cmd_base .. cmd_base + devices.len())`;
/// the matching device gets `MF_CHECKED`.
// Why: `i as u16` for the menu command ID - the loop body breaks at
// `i >= 256` so the cast is bounded well below `u16::MAX`.
#[allow(clippy::cast_possible_truncation)]
unsafe fn repopulate_device_menu(
    popup: HMENU,
    devices: &[String],
    current: Option<&str>,
    cmd_base: u16,
) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        clear_menu(popup);
        if devices.is_empty() {
            append_item(popup, MF_STRING | MF_GRAYED, 0, "(no devices)");
            return;
        }
        for (i, name) in devices.iter().enumerate() {
            // Don't blow past the reserved range - a system with >256
            // devices on one side would silently drop the rest.
            if i >= 256 {
                break;
            }
            let cmd_id = cmd_base + i as u16;
            let checked = current.is_some_and(|c| c == name.as_str());
            append_item(popup, checked_flags(checked), cmd_id as usize, name);
        }
    }
}

/// Rebuild a static popup from `entries`, encoding each item's value
/// into `cmd_base + encode(value)` and checking `current_encoded`.
unsafe fn repopulate_entries<T>(
    popup: HMENU,
    entries: Vec<MenuEntry<T>>,
    cmd_base: u16,
    current_encoded: usize,
    encode: impl Fn(T) -> usize,
) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        clear_menu(popup);
        for entry in entries {
            match entry {
                MenuEntry::Separator => append_separator(popup),
                MenuEntry::Item { label, value } => {
                    let encoded = encode(value);
                    let cmd = cmd_base.wrapping_add(u16::try_from(encoded).unwrap_or(0));
                    append_item(
                        popup,
                        checked_flags(encoded == current_encoded),
                        cmd as usize,
                        &label,
                    );
                }
            }
        }
    }
}

/// Rebuild a channel-routing popup: a "direct" default, then one item
/// per stereo pair, then one per mono channel. Each item's command ID
/// is `cmd_base + route.encode()`; the item matching `current` gets
/// `MF_CHECKED`.
unsafe fn repopulate_channel_menu(
    popup: HMENU,
    channels: usize,
    current: ChannelRoute,
    cmd_base: u16,
) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        repopulate_entries(
            popup,
            menu::channel_route_entries(channels),
            cmd_base,
            current.encode(),
            ChannelRoute::encode,
        );
    }
}

/// Rebuild the Bus Layout popup: one item per declared layout, labelled
/// by its I/O channel counts. Each item's command ID is
/// `MENU_CMD_BUS_LAYOUT_BASE + index`; the layout at `current_index` gets
/// `MF_CHECKED`. Index (not width) so two layouts that share a maximum
/// width stay distinct commands.
unsafe fn repopulate_bus_layout_menu(popup: HMENU, layouts: &[(u16, u16)], current_index: usize) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        clear_menu(popup);
        for (idx, (in_ch, out_ch)) in layouts.iter().enumerate() {
            let Ok(idx16) = u16::try_from(idx) else {
                break;
            };
            let cmd = MENU_CMD_BUS_LAYOUT_BASE.wrapping_add(idx16);
            let label = format!("{in_ch} in / {out_ch} out");
            append_item(
                popup,
                checked_flags(idx == current_index),
                cmd as usize,
                &label,
            );
        }
    }
}

/// Rebuild the MIDI-input popup: a "None" row (disconnect) then one
/// row per port. The active device (or "None") is checked. Device rows
/// fire IDs in `[MENU_CMD_MIDI_INPUT_BASE, ..)`; their names are
/// recovered with `GetMenuStringW`, like the audio device menus.
unsafe fn repopulate_midi_input_menu(
    popup: HMENU,
    port: u8,
    devices: &[String],
    current: Option<&str>,
) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        clear_menu(popup);

        // Port `port`'s command block: `base` disconnects it, `base +
        // 1 + i` selects device `i` (bounded by the stride).
        let base = MENU_CMD_MIDI_INPUT_BASE + u16::from(port) * MENU_CMD_MIDI_PORT_STRIDE;
        append_item(
            popup,
            checked_flags(current.is_none()),
            base as usize,
            "None",
        );

        if devices.is_empty() {
            return;
        }
        append_separator(popup);
        for (i, name) in devices.iter().enumerate() {
            // One device ID per slot after `base`, capped by the stride.
            let Ok(offset) = u16::try_from(i + 1) else {
                break;
            };
            if offset >= MENU_CMD_MIDI_PORT_STRIDE {
                break;
            }
            let checked = current.is_some_and(|c| c == name.as_str());
            let cmd_id = base + offset;
            append_item(popup, checked_flags(checked), cmd_id as usize, name);
        }
    }
}

/// Rebuild the MIDI-channel popup: an "Omni" row then channels 1-16,
/// each firing `MENU_CMD_MIDI_CHANNEL_BASE + MidiChannel::encode()`.
/// The active channel is checked.
unsafe fn repopulate_midi_channel_menu(popup: HMENU, current: MidiChannel) {
    // SAFETY: Win32 menu calls on the UI thread with an `HMENU` created by this module.
    unsafe {
        repopulate_entries(
            popup,
            menu::midi_channel_entries(),
            MENU_CMD_MIDI_CHANNEL_BASE,
            usize::from(current.encode()),
            |ch| usize::from(ch.encode()),
        );
    }
}

/// Look up a menu item's display string by command ID. Returns
/// `None` if the ID isn't in the menu (or `GetMenuStringW` fails).
// Why: `GetMenuStringW` returns the char count as `int` (always
// non-negative on success - we early-return on `len <= 0`); the buffer
// is sized from that count and stays well below `i32::MAX`. Casts here
// are FFI-bounded by Win32's own API contract.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
unsafe fn get_menu_string(hmenu: HMENU, cmd_id: u32) -> Option<String> {
    // SAFETY: `GetMenuStringW` first reports the label length with a null buffer, then writes at
    // most `buf.len()` UTF-16 units into the local `buf`. `written` is at most that length.
    unsafe {
        // First call with a null buffer to get the required length.
        let len = GetMenuStringW(hmenu, cmd_id, std::ptr::null_mut(), 0, MF_BYCOMMAND);
        if len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let written = GetMenuStringW(
            hmenu,
            cmd_id,
            buf.as_mut_ptr(),
            buf.len() as i32,
            MF_BYCOMMAND,
        );
        if written <= 0 {
            return None;
        }
        // Collapse the mnemonic escaping `wide` applied on insert so
        // callers see the original label, not the menu encoding.
        Some(String::from_utf16_lossy(&buf[..written as usize]).replace("&&", "&"))
    }
}

/// UTF-8 → null-terminated UTF-16 (Win32's `W` APIs), with `&`
/// doubled on the way in: every string this module converts is a menu
/// string, and Win32 menus render a lone `&` as a mnemonic marker
/// (underline the next character) instead of a literal ampersand -
/// "Channels 1 & 2" and any device / preset name containing `&` would
/// display wrong. [`get_menu_string`] undoes the doubling so labels
/// read back verbatim for the name-keyed device / preset lookups.
fn wide(s: &str) -> Vec<u16> {
    s.replace('&', "&&")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}
