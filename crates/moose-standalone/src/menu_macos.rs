//! macOS native menu bar for the standalone host.
//!
//! Builds an `NSMenu` with two top-level items: an autopopulated
//! App menu (Quit / Hide / About) and a single "Settings" menu
//! carrying both the audio and MIDI controls:
//!
//! - **Mic Input** (toggle, ⌘I, checkmark when on; effect plugins only)
//! - **Audio Output** (toggle, ⌘O, checkmark when unmuted)
//! - **Input Device** submenu - lists cpal-visible inputs (effects only)
//! - **Output Device** submenu - same for outputs
//! - **Input / Output Channels** submenus - channel routing (when the
//!   device exposes >= 2 channels)
//! - **MIDI Input** submenu(s) - one per plugin MIDI input port
//!   ("MIDI Input - Port k" when the plugin declares more than one),
//!   each listing the MIDI devices (repopulated on open)
//! - **MIDI Channel** submenu - Omni / channel 1-16 filter
//!
//! Installed via `NSApp.setMainMenu(...)`.
//!
//! Action wiring uses a custom `MooseMenuTarget` Objective-C
//! class declared at runtime. The class has one ivar - a raw
//! pointer to a `MenuState` heap-allocated by Rust - and four
//! action selectors (`toggleInputAction:`, `toggleOutputAction:`,
//! `selectInputDeviceAction:`, `selectOutputDeviceAction:`) that
//! dereference the pointer and route the click to the matching
//! `InputController` / `OutputController` method.
//!
//! Menu state (the mic + output checkmarks + the active-device
//! checkmark in each device submenu) is refreshed on
//! `menuWillOpen:`. Device submenus are also *repopulated* on each
//! open from cpal's live device list, so hot-plug is reflected
//! without restarting.

#![cfg(all(target_os = "macos", feature = "gui"))]

use std::ffi::{CStr, c_void};
use std::sync::Arc;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{class, msg_send, sel};

use crate::audio::{ChannelRoute, DeviceCache, InputController, OutputController};
use crate::menu::{self, MenuEntry};
use crate::midi::{MidiChannel, MidiController};
use crate::presets::PresetController;
use crate::vlog;

/// Heap-allocated state the Objective-C class points at via ivar.
struct MenuState {
    input: InputController,
    output: OutputController,
    /// Preset library handle backing the Presets menu.
    presets: PresetController,
    /// Mic-toggle item - checkmark refreshed on Plugin-menu open.
    /// Null for instrument plugins (item not added).
    mic_item: *mut AnyObject,
    /// Output mute-toggle item - checkmark refreshed on
    /// Plugin-menu open.
    output_item: *mut AnyObject,
    /// QWERTY-keyboard-to-MIDI flag, shared with the key handler and
    /// the Cmd+K shortcut. The toggle action flips it.
    keyboard: Arc<AtomicBool>,
    /// "Computer Keyboard" toggle item - checkmark refreshed on open.
    keyboard_item: *mut AnyObject,
    /// Input device submenu - repopulated on open from cpal.
    /// Null for instrument plugins (submenu not added).
    input_device_menu: *mut AnyObject,
    /// Output device submenu - repopulated on open from cpal.
    output_device_menu: *mut AnyObject,
    /// Pointer to the action-target object itself, for re-targeting
    /// the device items repopulated each open.
    target: *mut AnyObject,
    /// Background-refreshed device-name cache. Read on menu open
    /// (instant) instead of enumerating cpal synchronously on the
    /// GUI thread.
    device_cache: DeviceCache,
    /// MIDI device / channel control. `None`-as-feature: the MIDI
    /// submenus are only built for plugins that take note input.
    midi: MidiController,
    /// One MIDI-input device submenu per plugin MIDI input port,
    /// indexed by port. Each is repopulated on open. Empty when the
    /// MIDI menu isn't built.
    midi_input_menus: Vec<*mut AnyObject>,
    /// The Presets menu - identified on open to refresh its children.
    presets_menu: *mut AnyObject,
    /// Presets > Load submenu - re-enumerated on each open so saves
    /// appear without a relaunch.
    preset_load_menu: *mut AnyObject,
    /// The "Save Preset" item - on open its title shows the file
    /// Save will write, and it's grayed out unless an editable
    /// preset is loaded to overwrite.
    preset_save_item: *mut AnyObject,
}

/// Install the native menu bar.
///
/// `is_effect` controls whether mic-input and input-device items
/// appear - input-side controls are useless for instruments and
/// analyzers since the runner feeds them silence.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn install(
    app_name: &str,
    is_effect: bool,
    channels: usize,
    input: &InputController,
    output: &OutputController,
    midi: &MidiController,
    presets: &PresetController,
    qwerty: &Arc<AtomicBool>,
    bus_layouts: &[(u16, u16)],
) {
    // SAFETY: `install` runs on the main thread before the run loop starts. Every message sent here
    // exists on `NSApplication`/`NSMenu`/`NSMenuItem` with the declared types, and each object is
    // created here and retained by the menu tree for the process lifetime.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let main_menu = make_menu("");
        let target = make_menu_target(
            input.clone(),
            output.clone(),
            midi.clone(),
            presets.clone(),
            qwerty.clone(),
        );

        // App menu - macOS does not auto-fill the app name here, so we
        // spell out `Quit <App>` ourselves.
        let app_menu = add_submenu(main_menu, app_name, std::ptr::null_mut());
        add_item(
            app_menu,
            &format!("Quit {app_name}"),
            "q",
            sel!(terminate:),
            std::ptr::null_mut(),
        );

        // Settings menu (audio + MIDI).
        let plugin_menu = add_submenu(main_menu, "Settings", std::ptr::null_mut());

        // Mic toggle (⌘I) - only meaningful for effects.
        let mic_item = if is_effect {
            add_item(
                plugin_menu,
                "Mic Input",
                "i",
                sel!(toggleInputAction:),
                target,
            )
        } else {
            std::ptr::null_mut()
        };

        // Output toggle (⌘O) - applies to every plugin category.
        let output_item = add_item(
            plugin_menu,
            "Audio Output",
            "o",
            sel!(toggleOutputAction:),
            target,
        );

        // Computer-keyboard-to-MIDI toggle (⌘K) - off by default. Added
        // for every plugin, like the MIDI section below (any can receive
        // notes; effects that ignore them simply see no-ops).
        let keyboard_item = add_item(
            plugin_menu,
            "Computer Keyboard",
            "k",
            sel!(toggleKeyboardAction:),
            target,
        );

        // Separator before device pickers.
        add_separator(plugin_menu);

        // Input / Output device submenus - empty at install, repopulated
        // on open. Submenu parent items carry `noopAction:` and must
        // point at `target` so AppKit's menu validation keeps them
        // enabled (top-level menu-bar items dodge this because AppKit
        // always enables them for navigation).
        let input_dev_menu = if is_effect {
            add_submenu(plugin_menu, "Input Device", target)
        } else {
            std::ptr::null_mut()
        };
        let output_dev_menu = add_submenu(plugin_menu, "Output Device", target);

        // Channel-routing submenus. Pointless on a mono device (nothing
        // to choose), so only shown when the device has >= 2 channels.
        // The channel count is fixed for the session, so these are
        // populated once here; the select action updates the checkmark.
        if channels >= 2 {
            add_separator(plugin_menu);
            if is_effect {
                let in_ch_menu = add_submenu(plugin_menu, "Input Channels", target);
                populate_channel_menu(
                    in_ch_menu,
                    target,
                    channels,
                    input.channel_route(),
                    sel!(selectInputChannelsAction:),
                );
            }
            let out_ch_menu = add_submenu(plugin_menu, "Output Channels", target);
            populate_channel_menu(
                out_ch_menu,
                target,
                channels,
                output.channel_route(),
                sel!(selectOutputChannelsAction:),
            );
        }

        // Bus Layout submenu - only when the plugin declares more than
        // one layout. Selecting one rebuilds the plugin at that exact
        // (in, out) (its `set_layout` command). The select action moves
        // the checkmark; the layout is otherwise session-stable.
        if bus_layouts.len() > 1 {
            add_separator(plugin_menu);
            let bus_menu = add_submenu(plugin_menu, "Bus Layout", target);
            populate_bus_layout_menu(
                bus_menu,
                target,
                bus_layouts,
                output.current_index(),
                sel!(selectBusLayoutAction:),
            );
        }

        // MIDI section, appended into the same Settings menu behind a
        // separator. One device submenu per plugin MIDI input port
        // (capped at `MIDI_MENU_MAX_PORTS` to match Windows), plus a
        // static channel-filter submenu.
        add_separator(plugin_menu);
        let midi_input_menus: Vec<*mut AnyObject> = menu::midi_input_port_labels(midi.port_count())
            .into_iter()
            .map(|label| add_submenu(plugin_menu, &label, target))
            .collect();

        let midi_chan_menu = add_submenu(plugin_menu, "MIDI Channel", target);
        populate_midi_channel_menu(midi_chan_menu, target, midi.channel());

        // Wire `menuWillOpen:` on the Settings menu (toggle checkmarks)
        // and each dynamically repopulated device submenu.
        let _: () = msg_send![plugin_menu, setDelegate: target];
        if !input_dev_menu.is_null() {
            let _: () = msg_send![input_dev_menu, setDelegate: target];
        }
        let _: () = msg_send![output_dev_menu, setDelegate: target];
        for &menu in &midi_input_menus {
            let _: () = msg_send![menu, setDelegate: target];
        }

        // Presets menu - Load submenu + Previous / Next / Save /
        // Save As. The Load list and the Save title are refreshed on
        // open (`menuWillOpen:`); items act through the same target.
        let presets_menu = add_submenu(main_menu, "Presets", std::ptr::null_mut());
        // Manage enabled state ourselves (autoenable would re-enable
        // Save since the target responds to its action).
        let _: () = msg_send![presets_menu, setDelegate: target];
        let _: () = msg_send![presets_menu, setAutoenablesItems: Bool::NO];

        let load_menu = add_submenu(presets_menu, "Load", target);
        populate_preset_load_menu(load_menu, target, &presets.entries());

        add_separator(presets_menu);
        add_item(
            presets_menu,
            "Previous Preset",
            "[",
            sel!(prevPresetAction:),
            target,
        );
        add_item(
            presets_menu,
            "Next Preset",
            "]",
            sel!(nextPresetAction:),
            target,
        );

        add_separator(presets_menu);
        // No key equivalents: Cmd-S / Cmd-Shift-S are handled by the
        // window's own key handler; a menu item with the same
        // shortcut would shadow it. The title is set on open.
        let save_item = add_item(
            presets_menu,
            "Save Preset",
            "",
            sel!(savePresetAction:),
            target,
        );
        add_item(
            presets_menu,
            "Save Preset As...",
            "",
            sel!(saveAsPresetAction:),
            target,
        );

        // Stash all menu/item pointers in MenuState before handing the
        // menu bar to AppKit so `menuWillOpen:` can address each one.
        with_state_mut(target, |state| {
            state.mic_item = mic_item;
            state.output_item = output_item;
            state.keyboard_item = keyboard_item;
            state.input_device_menu = input_dev_menu;
            state.output_device_menu = output_dev_menu;
            state.midi_input_menus = midi_input_menus;
            state.target = target;
            state.presets_menu = presets_menu;
            state.preset_load_menu = load_menu;
            state.preset_save_item = save_item;
        });

        let _: () = msg_send![app, setMainMenu: main_menu];
    }
}

unsafe fn make_menu(title: &str) -> *mut AnyObject {
    // SAFETY: Main-thread AppKit construction. `NSMenu` responds to `alloc`/`initWithTitle:` with
    // the declared types, and `ns_string` returns a live `NSString`.
    unsafe {
        let title = ns_string(title);
        let menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        msg_send![menu, initWithTitle: title]
    }
}

unsafe fn make_item(
    title: &str,
    key_equiv: &str,
    action: Sel,
    target: *mut AnyObject,
) -> *mut AnyObject {
    // SAFETY: Main-thread AppKit construction. `NSMenuItem` responds to
    // `alloc`/`initWithTitle:action:keyEquivalent:`/`setTarget:`, and `target` (when non-null) is
    // our live `MooseMenuTarget`.
    unsafe {
        let title = ns_string(title);
        let key = ns_string(key_equiv);
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let item: *mut AnyObject = msg_send![
            item,
            initWithTitle: title,
            action: action,
            keyEquivalent: key
        ];
        if !target.is_null() {
            let _: () = msg_send![item, setTarget: target];
        }
        item
    }
}

unsafe fn add_item(
    menu: *mut AnyObject,
    title: &str,
    key_equiv: &str,
    action: Sel,
    target: *mut AnyObject,
) -> *mut AnyObject {
    // SAFETY: `menu` is a live `NSMenu`, and `make_item` returns a live `NSMenuItem`.
    unsafe {
        let item = make_item(title, key_equiv, action, target);
        let _: () = msg_send![menu, addItem: item];
        item
    }
}

unsafe fn add_separator(menu: *mut AnyObject) {
    // SAFETY: `menu` is a live `NSMenu`, and `NSMenuItem.separatorItem` returns a live separator.
    unsafe {
        let sep: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
        let _: () = msg_send![menu, addItem: sep];
    }
}

unsafe fn add_submenu(
    parent: *mut AnyObject,
    title: &str,
    target: *mut AnyObject,
) -> *mut AnyObject {
    // SAFETY: `parent` is a live `NSMenu`; `item` and `menu` are newly created live AppKit
    // objects, and `target` (when non-null) is our live `MooseMenuTarget`.
    unsafe {
        let item = make_item(title, "", sel!(noopAction:), target);
        let menu = make_menu(title);
        let _: () = msg_send![item, setSubmenu: menu];
        let _: () = msg_send![parent, addItem: item];
        menu
    }
}

unsafe fn add_disabled_item(menu: *mut AnyObject, title: &str) {
    // SAFETY: `menu` is a live `NSMenu`, and `make_item` returns a live `NSMenuItem`.
    unsafe {
        let item = make_item(title, "", sel!(noopAction:), std::ptr::null_mut());
        let _: () = msg_send![item, setEnabled: Bool::NO];
        let _: () = msg_send![menu, addItem: item];
    }
}

unsafe fn add_checked_item(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    action: Sel,
    title: &str,
    tag: Option<i64>,
    checked: bool,
) {
    // SAFETY: `menu` is a live `NSMenu`, `target` is our live `MooseMenuTarget`, and `item` is a
    // live `NSMenuItem` that responds to `setTag:` and `setState:`.
    unsafe {
        let item = make_item(title, "", action, target);
        if let Some(tag) = tag {
            let _: () = msg_send![item, setTag: tag];
        }
        let _: () = msg_send![item, setState: i64::from(checked)];
        let _: () = msg_send![menu, addItem: item];
    }
}

unsafe fn set_item_checked(item: *mut AnyObject, checked: bool) {
    if item.is_null() {
        return;
    }
    // SAFETY: `item` is null-checked above and is a live `NSMenuItem`.
    unsafe {
        let _: () = msg_send![item, setState: i64::from(checked)];
    }
}

/// Fill the Presets > Load submenu, one item per entry titled with
/// its display label; `loadPresetAction:` dispatches by that title.
/// Empty libraries get a disabled placeholder.
unsafe fn populate_preset_load_menu(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    entries: &[crate::presets::PresetMenuEntry],
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        let _: () = msg_send![menu, removeAllItems];
        if entries.is_empty() {
            add_disabled_item(menu, "(no presets)");
            return;
        }
        for entry in entries {
            add_item(menu, &entry.label, "", sel!(loadPresetAction:), target);
        }
    }
}

/// Replace the contents of `menu` with a fresh device list. Items
/// fire `action` on `target`; the chosen item gets a checkmark
/// when its title matches `current`.
unsafe fn populate_device_menu(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    devices: &[String],
    current: Option<&str>,
    action: Sel,
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        let _: () = msg_send![menu, removeAllItems];
        if devices.is_empty() {
            add_disabled_item(menu, "(no devices)");
            return;
        }
        for name in devices {
            let is_current = current.is_some_and(|c| c == name.as_str());
            add_checked_item(menu, target, action, name, None, is_current);
        }
    }
}

/// Replace `menu` with a list of tagged items and separators,
/// checkmarking the item whose tag matches `current_tag`.
unsafe fn populate_tagged_entries<T>(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    action: Sel,
    entries: Vec<MenuEntry<T>>,
    current_tag: i64,
    to_tag: impl Fn(T) -> i64,
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        let _: () = msg_send![menu, removeAllItems];
        for entry in entries {
            match entry {
                MenuEntry::Separator => add_separator(menu),
                MenuEntry::Item { label, value } => {
                    let tag = to_tag(value);
                    add_checked_item(menu, target, action, &label, Some(tag), tag == current_tag);
                }
            }
        }
    }
}

/// Fill a channel-routing submenu: a "direct" default, then one item
/// per stereo pair, then one per mono channel. Each item carries its
/// [`ChannelRoute`] encoded in the `NSMenuItem` `tag`; the checkmark
/// lands on the item matching `current`.
unsafe fn populate_channel_menu(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    channels: usize,
    current: ChannelRoute,
    action: Sel,
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        populate_tagged_entries(
            menu,
            target,
            action,
            menu::channel_route_entries(channels),
            encoded_tag(current),
            encoded_tag,
        );
    }
}

/// Populate the Bus Layout submenu: one item per declared layout,
/// labelled by its I/O channel counts and tagged by its layout index
/// so `selectBusLayoutAction:` can hand the layout index to `set_layout`.
/// Two layouts that share a maximum width still get distinct tags (and
/// checkmarks).
unsafe fn populate_bus_layout_menu(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    layouts: &[(u16, u16)],
    current_index: usize,
    action: Sel,
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        let current_tag = i64::try_from(current_index).unwrap_or(-1);
        for (idx, (in_ch, out_ch)) in layouts.iter().enumerate() {
            let label = format!("{in_ch} in / {out_ch} out");
            let tag = i64::try_from(idx).unwrap_or(-1);
            add_checked_item(menu, target, action, &label, Some(tag), tag == current_tag);
        }
    }
}

/// `ChannelRoute` packed into an `NSMenuItem` `tag` (`NSInteger` = i64).
fn encoded_tag(route: ChannelRoute) -> i64 {
    i64::try_from(route.encode()).unwrap_or(0)
}

/// Move the checkmark in a channel submenu to the item whose tag is
/// `selected_tag`. Skips separators (whose default tag is 0 and would
/// otherwise collide with the "direct" item).
unsafe fn update_channel_checkmarks(menu: *mut AnyObject, selected_tag: i64) {
    // SAFETY: `menu` is null-checked; otherwise it is a live `NSMenu`, and
    // `numberOfItems`/`itemAtIndex:`/`isSeparatorItem`/`tag`/`setState:` have the declared types.
    unsafe {
        if menu.is_null() {
            return;
        }
        let count: i64 = msg_send![menu, numberOfItems];
        for i in 0..count {
            let item: *mut AnyObject = msg_send![menu, itemAtIndex: i];
            if item.is_null() {
                continue;
            }
            let is_sep: Bool = msg_send![item, isSeparatorItem];
            if is_sep.as_bool() {
                continue;
            }
            let tag: i64 = msg_send![item, tag];
            set_item_checked(item, tag == selected_tag);
        }
    }
}

/// Encode a MIDI-input item's target port into its `NSMenuItem` tag.
/// Device rows carry the plugin port (`0..N`); the "None" row for a
/// port carries `-1 - port` so it's distinct from every device row.
/// A device's name still comes from the item title.
fn midi_input_device_tag(port: u8) -> i64 {
    i64::from(port)
}
fn midi_input_none_tag(port: u8) -> i64 {
    -1 - i64::from(port)
}

/// Decode a MIDI-input item tag back to `(port, is_none)`.
fn decode_midi_input_tag(tag: i64) -> (u8, bool) {
    if tag < 0 {
        (u8::try_from(-1 - tag).unwrap_or(0), true)
    } else {
        (u8::try_from(tag).unwrap_or(0), false)
    }
}

/// Rebuild one port's MIDI-input submenu: a "None" row (disconnect)
/// followed by one row per available device. The active device (or
/// "None") is checkmarked. Every item's tag encodes `port` so the
/// action routes to the right plugin MIDI port.
unsafe fn populate_midi_input_menu(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    port: u8,
    devices: &[String],
    current: Option<&str>,
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        let _: () = msg_send![menu, removeAllItems];
        let action = sel!(selectMidiInputAction:);
        add_checked_item(
            menu,
            target,
            action,
            "None",
            Some(midi_input_none_tag(port)),
            current.is_none(),
        );
        if devices.is_empty() {
            return;
        }
        add_separator(menu);
        let dev_tag = Some(midi_input_device_tag(port));
        for name in devices {
            let on = current.is_some_and(|c| c == name.as_str());
            add_checked_item(menu, target, action, name, dev_tag, on);
        }
    }
}

/// Fill the MIDI-channel submenu: an "Omni" default then channels
/// 1-16, each tagged with its `MidiChannel::encode()`. Checkmark on
/// `current`.
unsafe fn populate_midi_channel_menu(
    menu: *mut AnyObject,
    target: *mut AnyObject,
    current: MidiChannel,
) {
    // SAFETY: Main-thread AppKit construction on a live `NSMenu` and live `MooseMenuTarget`.
    unsafe {
        populate_tagged_entries(
            menu,
            target,
            sel!(selectMidiChannelAction:),
            menu::midi_channel_entries(),
            i64::from(current.encode()),
            |ch| i64::from(ch.encode()),
        );
    }
}

unsafe fn ns_string(s: &str) -> *mut AnyObject {
    // SAFETY: `initWithBytes:length:encoding:` copies `bytes.len()` bytes of valid UTF-8 from the
    // live `&str` (encoding 4 = UTF-8) and returns a +1 `NSString` owned by the caller.
    unsafe {
        let bytes = s.as_bytes();
        let cls = class!(NSString);
        let nsstr: *mut AnyObject = msg_send![cls, alloc];
        msg_send![
            nsstr,
            initWithBytes: bytes.as_ptr().cast::<c_void>(),
            length: bytes.len(),
            encoding: 4_usize // NSUTF8StringEncoding
        ]
    }
}

/// Read an `NSMenuItem`'s title back as a Rust String.
unsafe fn item_title(item: *mut AnyObject) -> Option<String> {
    if item.is_null() {
        return None;
    }
    // SAFETY: `item` is null-checked above and is a live `NSMenuItem`. `title` returns an
    // `NSString` borrowed from it, and `UTF8String` is copied into an owned `String` before the
    // item can change.
    unsafe {
        let nsstr: *mut AnyObject = msg_send![item, title];
        if nsstr.is_null() {
            return None;
        }
        let cstr: *const std::os::raw::c_char = msg_send![nsstr, UTF8String];
        if cstr.is_null() {
            return None;
        }
        // SAFETY: `UTF8String` returns a NUL-terminated buffer owned by
        // the autoreleased NSString - valid for the duration of this call.
        Some(CStr::from_ptr(cstr).to_string_lossy().into_owned())
    }
}

// ---------------------------------------------------------------------------
// Custom MooseMenuTarget class
// ---------------------------------------------------------------------------

static REGISTER_CLASS: Once = Once::new();

const STATE_IVAR: &CStr = c"_moose_menu_state";

type ActionCallback = extern "C" fn(*mut AnyObject, Sel, *mut AnyObject);

unsafe fn with_state(this: *mut AnyObject, f: impl FnOnce(&MenuState)) {
    // SAFETY: `this` is a live `MooseMenuTarget` on the main thread; `state_from` null-checks it
    // and borrows the leaked `MenuState`.
    unsafe {
        if let Some(state) = state_from(this) {
            f(state);
        }
    }
}

unsafe fn toggle_sender(
    this: *mut AnyObject,
    sender: *mut AnyObject,
    f: impl FnOnce(&MenuState) -> bool,
) {
    // SAFETY: `this` is our live `MooseMenuTarget` and `sender` is the clicked `NSMenuItem`.
    unsafe {
        with_state(this, |state| {
            set_item_checked(sender, f(state));
        });
    }
}

unsafe fn with_sender_title(
    this: *mut AnyObject,
    sender: *mut AnyObject,
    f: impl FnOnce(&MenuState, String),
) {
    // SAFETY: `this` is our live `MooseMenuTarget` and `sender` is the clicked `NSMenuItem`.
    unsafe {
        with_state(this, |state| {
            if let Some(title) = item_title(sender) {
                f(state, title);
            }
        });
    }
}

unsafe fn with_sender_tag(
    this: *mut AnyObject,
    sender: *mut AnyObject,
    f: impl FnOnce(&MenuState, i64),
) {
    // SAFETY: `this` is our live `MooseMenuTarget` and `sender` is the clicked `NSMenuItem`,
    // which responds to `tag` and `menu`.
    unsafe {
        with_state(this, |state| {
            let tag: i64 = msg_send![sender, tag];
            f(state, tag);
            let menu: *mut AnyObject = msg_send![sender, menu];
            update_channel_checkmarks(menu, tag);
        });
    }
}

extern "C" fn toggle_input_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe { toggle_sender(this, sender, |s| menu::toggle_input(&s.input)) };
}

extern "C" fn toggle_output_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe { toggle_sender(this, sender, |s| menu::toggle_output(&s.output)) };
}

extern "C" fn toggle_keyboard_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe { toggle_sender(this, sender, |s| menu::toggle_keyboard(&s.keyboard)) };
}

extern "C" fn select_input_device_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe {
        with_sender_title(this, sender, |s, name| {
            menu::select_input_device(&s.input, name);
        });
    }
}

extern "C" fn select_output_device_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe {
        with_sender_title(this, sender, |s, name| {
            menu::select_output_device(&s.output, name);
        });
    }
}

extern "C" fn select_input_channels_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe {
        with_sender_tag(this, sender, |s, tag| {
            let route = ChannelRoute::decode(usize::try_from(tag).unwrap_or(0));
            vlog!("input channels: {route:?}");
            s.input.set_channel_route(route);
        });
    }
}

extern "C" fn select_output_channels_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe {
        with_sender_tag(this, sender, |s, tag| {
            let route = ChannelRoute::decode(usize::try_from(tag).unwrap_or(0));
            vlog!("output channels: {route:?}");
            s.output.set_channel_route(route);
        });
    }
}

extern "C" fn select_bus_layout_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe {
        with_sender_tag(this, sender, |s, tag| {
            let idx = usize::try_from(tag).unwrap_or(0);
            vlog!("bus layout: index {idx}");
            if let Err(e) = s.output.set_layout(idx) {
                moose_core::log_line!("audio: {e}");
            }
        });
    }
}

extern "C" fn select_midi_input_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem` (which responds to `tag` and `title`).
    unsafe {
        with_state(this, |state| {
            let tag: i64 = msg_send![sender, tag];
            let (port, is_none) = decode_midi_input_tag(tag);
            if is_none {
                menu::select_midi_input(&state.midi, port, None);
            } else if let Some(name) = item_title(sender) {
                menu::select_midi_input(&state.midi, port, Some(name));
            }
        });
    }
}

extern "C" fn select_midi_channel_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe {
        with_sender_tag(this, sender, |s, tag| {
            let channel = MidiChannel::decode(u8::try_from(tag).unwrap_or(0xFF));
            vlog!("midi channel: {channel:?}");
            s.midi.set_channel(channel);
        });
    }
}

/// `-(void) menuWillOpen:(NSMenu *)menu` - refresh state for the
/// about-to-open menu. Dispatch by pointer comparison so we know
/// whether to refresh toggle checkmarks or repopulate a submenu.
extern "C" fn menu_will_open(this: *mut AnyObject, _: Sel, menu: *mut AnyObject) {
    // SAFETY: AppKit sends `menuWillOpen:` on the main thread to our delegate `this`, whose
    // ivar points at the leaked `MenuState`. `menu` is the live `NSMenu` that is about to open,
    // and the menu pointers in `MenuState` are retained by the menu bar.
    unsafe {
        let Some(state) = state_from(this) else {
            return;
        };

        if !state.input_device_menu.is_null() && menu == state.input_device_menu {
            let names = state.device_cache.inputs();
            let current = state.input.current_name();
            populate_device_menu(
                state.input_device_menu,
                state.target,
                &names,
                current.as_deref(),
                sel!(selectInputDeviceAction:),
            );
            // Refresh off-thread so the next open reflects hot-plugged /
            // removed devices without blocking this one.
            state.device_cache.refresh_async();
            return;
        }

        if menu == state.output_device_menu {
            let names = state.device_cache.outputs();
            let current = state.output.current_name();
            populate_device_menu(
                state.output_device_menu,
                state.target,
                &names,
                current.as_deref(),
                sel!(selectOutputDeviceAction:),
            );
            state.device_cache.refresh_async();
            return;
        }

        if let Some(port) = state
            .midi_input_menus
            .iter()
            .position(|&m| !m.is_null() && m == menu)
        {
            let names = crate::midi::list_midi_devices();
            // Port index fits u8 (bounded by the plugin's MIDI input port count).
            #[allow(clippy::cast_possible_truncation)]
            let port = port as u8;
            let current = state.midi.current_name_on(port);
            populate_midi_input_menu(menu, state.target, port, &names, current.as_deref());
            return;
        }

        // Presets menu: re-enumerate the library (saves this session
        // appear) and retitle Save to its target file.
        if !state.presets_menu.is_null() && menu == state.presets_menu {
            if !state.preset_load_menu.is_null() {
                populate_preset_load_menu(
                    state.preset_load_menu,
                    state.target,
                    &state.presets.entries(),
                );
            }
            if !state.preset_save_item.is_null() {
                let title = ns_string(&state.presets.save_menu_title());
                let _: () = msg_send![state.preset_save_item, setTitle: title];
                // Gray Save out unless an editable preset is loaded;
                // Save As stays the way forward.
                let enabled = Bool::from(state.presets.save_enabled());
                let _: () = msg_send![state.preset_save_item, setEnabled: enabled];
            }
            return;
        }

        // Settings menu (any other we delegate) - refresh the toggle
        // checkmarks.
        set_item_checked(state.mic_item, state.input.is_enabled());
        set_item_checked(state.output_item, state.output.is_enabled());
        set_item_checked(state.keyboard_item, state.keyboard.load(Ordering::Relaxed));
    }
}

/// Placeholder selector used by non-action items (separators, disabled
/// placeholder rows, submenu parent items).
extern "C" fn noop_action(_: *mut AnyObject, _: Sel, _sender: *mut AnyObject) {}

/// Preset: a Load-submenu item chosen. Dispatch by the item's title
/// (its display label) so re-enumeration can't desync a stale index.
extern "C" fn load_preset_action(this: *mut AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget` and
    // clicked `NSMenuItem`.
    unsafe { with_sender_title(this, sender, |s, label| s.presets.load_by_label(&label)) };
}

extern "C" fn next_preset_action(this: *mut AnyObject, _: Sel, _sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget`.
    unsafe { with_state(this, |s| s.presets.step(1)) };
}

extern "C" fn prev_preset_action(this: *mut AnyObject, _: Sel, _sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget`.
    unsafe { with_state(this, |s| s.presets.step(-1)) };
}

extern "C" fn save_preset_action(this: *mut AnyObject, _: Sel, _sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget`.
    unsafe { with_state(this, |s| s.presets.save()) };
}

extern "C" fn save_as_preset_action(this: *mut AnyObject, _: Sel, _sender: *mut AnyObject) {
    // SAFETY: AppKit invokes this action on the main thread with our live `MooseMenuTarget`.
    unsafe { with_state(this, |s| s.presets.save_as()) };
}

fn ensure_class() -> &'static AnyClass {
    // SAFETY: Runs once (`Once`) to declare `MooseMenuTarget` on `NSObject`. `add_method` derives
    // each type encoding from `ActionCallback`'s `extern "C"` fn signature, and the ivar is the
    // `*mut c_void` that `STATE_IVAR` readers load.
    REGISTER_CLASS.call_once(|| unsafe {
        let superclass = class!(NSObject);
        let mut decl = ClassBuilder::new(c"MooseMenuTarget", superclass)
            .expect("MooseMenuTarget already registered (this should be unreachable - Once gate)");

        decl.add_ivar::<*mut c_void>(STATE_IVAR);

        let methods: [(Sel, ActionCallback); 17] = [
            (sel!(toggleInputAction:), toggle_input_action),
            (sel!(toggleOutputAction:), toggle_output_action),
            (sel!(toggleKeyboardAction:), toggle_keyboard_action),
            (sel!(selectInputDeviceAction:), select_input_device_action),
            (sel!(selectOutputDeviceAction:), select_output_device_action),
            (
                sel!(selectInputChannelsAction:),
                select_input_channels_action,
            ),
            (
                sel!(selectOutputChannelsAction:),
                select_output_channels_action,
            ),
            (sel!(selectBusLayoutAction:), select_bus_layout_action),
            (sel!(selectMidiInputAction:), select_midi_input_action),
            (sel!(selectMidiChannelAction:), select_midi_channel_action),
            (sel!(menuWillOpen:), menu_will_open),
            (sel!(noopAction:), noop_action),
            (sel!(loadPresetAction:), load_preset_action),
            (sel!(nextPresetAction:), next_preset_action),
            (sel!(prevPresetAction:), prev_preset_action),
            (sel!(savePresetAction:), save_preset_action),
            (sel!(saveAsPresetAction:), save_as_preset_action),
        ];
        for (selector, imp) in methods {
            decl.add_method(selector, imp);
        }

        decl.register();
    });
    AnyClass::get(c"MooseMenuTarget").unwrap()
}

unsafe fn state_from<'a>(this: *mut AnyObject) -> Option<&'a MenuState> {
    if this.is_null() {
        return None;
    }
    // SAFETY: `this` is non-null and, per the caller, a live `MooseMenuTarget` whose `STATE_IVAR`
    // holds a `*mut c_void`. That pointer is null or the leaked `MenuState`, which is never freed,
    // so the returned borrow is valid for any `'a`.
    unsafe {
        let this = &*this;
        let ivar = this.class().instance_variable(STATE_IVAR)?;
        let state_ptr: *mut c_void = *ivar.load::<*mut c_void>(this);
        if state_ptr.is_null() {
            None
        } else {
            Some(&*(state_ptr as *const MenuState))
        }
    }
}

unsafe fn make_menu_target(
    input: InputController,
    output: OutputController,
    midi: MidiController,
    presets: PresetController,
    keyboard: Arc<AtomicBool>,
) -> *mut AnyObject {
    // SAFETY: `MooseMenuTarget` is registered by `ensure_class`, so `alloc`/`init` yield a live
    // instance whose `STATE_IVAR` is a `*mut c_void`. The `MenuState` box is leaked into it for the
    // process lifetime.
    unsafe {
        let cls = ensure_class();
        let target: *mut AnyObject = msg_send![cls, alloc];
        let target: *mut AnyObject = msg_send![target, init];
        let state = Box::into_raw(Box::new(MenuState {
            input,
            output,
            presets,
            mic_item: std::ptr::null_mut(),
            output_item: std::ptr::null_mut(),
            keyboard,
            keyboard_item: std::ptr::null_mut(),
            input_device_menu: std::ptr::null_mut(),
            output_device_menu: std::ptr::null_mut(),
            target: std::ptr::null_mut(),
            device_cache: DeviceCache::new(),
            midi,
            midi_input_menus: Vec::new(),
            presets_menu: std::ptr::null_mut(),
            preset_load_menu: std::ptr::null_mut(),
            preset_save_item: std::ptr::null_mut(),
        }));
        // SAFETY: `target` was just `alloc`+`init`'d above; it's a valid
        // MooseMenuTarget instance whose ivar layout we declared.
        if let Some(ivar) = (*target).class().instance_variable(STATE_IVAR) {
            *ivar.load_ptr::<*mut c_void>(&*target) = state.cast::<c_void>();
        }
        target
    }
}

unsafe fn with_state_mut(target: *mut AnyObject, f: impl FnOnce(&mut MenuState)) {
    // SAFETY: `target` is our live `MooseMenuTarget`, and its ivar is null or the leaked
    // `MenuState`. `install` calls this on the main thread before any menu action can run, so this
    // `&mut` is unique.
    unsafe {
        let Some(ivar) = (*target).class().instance_variable(STATE_IVAR) else {
            return;
        };
        let state_ptr: *mut c_void = *ivar.load::<*mut c_void>(&*target);
        if state_ptr.is_null() {
            return;
        }
        f(&mut *state_ptr.cast::<MenuState>());
    }
}
