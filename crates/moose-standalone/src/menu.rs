//! Platform-neutral menu item enumeration and controller actions shared
//! by the macOS (`menu_macos`) and Windows (`menu_windows`) standalone
//! menu bars.

#![cfg(all(any(target_os = "macos", target_os = "windows"), feature = "gui"))]

use std::sync::atomic::{AtomicBool, Ordering};

use crate::audio::{ChannelRoute, InputController, OutputController};
use crate::midi::{MIDI_MENU_MAX_PORTS, MidiChannel, MidiController};
use crate::vlog;

/// One row in a static submenu: either a separator or a labelled value.
pub(crate) enum MenuEntry<T> {
    Separator,
    Item { label: String, value: T },
}

/// Enumerate channel-routing choices for a device with `channels`
/// channels: direct, then complete stereo pairs (1 & 2, 3 & 4, ...),
/// then individual mono channels, with separators between groups.
pub(crate) fn channel_route_entries(channels: usize) -> Vec<MenuEntry<ChannelRoute>> {
    let mut entries = Vec::with_capacity(channels + channels / 2 + 3);
    entries.push(MenuEntry::Item {
        label: "All channels (direct)".to_string(),
        value: ChannelRoute::Direct,
    });

    // Stereo pairs (1 & 2, 3 & 4, ...). Only emit a pair when both
    // of its channels exist.
    if channels >= 2 {
        entries.push(MenuEntry::Separator);
        let mut base = 0;
        while base + 1 < channels {
            entries.push(MenuEntry::Item {
                label: format!("Channels {} & {}", base + 1, base + 2),
                value: ChannelRoute::Stereo { base },
            });
            base += 2;
        }
    }

    // Mono channels (1, 2, 3, ...).
    entries.push(MenuEntry::Separator);
    for c in 0..channels {
        entries.push(MenuEntry::Item {
            label: format!("Channel {} (mono)", c + 1),
            value: ChannelRoute::Mono { base: c },
        });
    }
    entries
}

/// Enumerate MIDI-channel filter choices: Omni followed by channels 1-16.
pub(crate) fn midi_channel_entries() -> Vec<MenuEntry<MidiChannel>> {
    let mut entries = Vec::with_capacity(18);
    entries.push(MenuEntry::Item {
        label: "Omni (all channels)".to_string(),
        value: MidiChannel::Omni,
    });
    entries.push(MenuEntry::Separator);
    for n in 0..16u8 {
        entries.push(MenuEntry::Item {
            label: format!("Channel {}", n + 1),
            value: MidiChannel::Channel(n),
        });
    }
    entries
}

/// Submenu titles for the plugin's MIDI input ports, capped at
/// [`MIDI_MENU_MAX_PORTS`]. A single-port plugin gets `"MIDI Input"`;
/// multi-port plugins get `"MIDI Input - Port 1"`, `"MIDI Input - Port 2"`,
/// etc. Logs via [`vlog!`] when deeper ports are omitted from the menu.
pub(crate) fn midi_input_port_labels(port_count: usize) -> Vec<String> {
    let midi_ports = port_count.max(1);
    let menu_ports = midi_ports.min(MIDI_MENU_MAX_PORTS);
    if midi_ports > menu_ports {
        vlog!(
            "MIDI menu shows the first {menu_ports} of {midi_ports} input ports; \
             route the rest with --midi-input"
        );
    }
    if menu_ports == 1 {
        vec!["MIDI Input".to_string()]
    } else {
        (0..menu_ports)
            .map(|port| format!("MIDI Input - Port {}", port + 1))
            .collect()
    }
}

fn log_toggle(label: &str, on: bool) {
    vlog!(
        "{label}: {} (request, via menu)",
        if on { "ON" } else { "OFF" }
    );
}

pub(crate) fn toggle_input(input: &InputController) -> bool {
    let want = !input.is_enabled();
    if let Err(e) = input.set_enabled(want) {
        moose_core::log_line!("audio: {e}");
    }
    log_toggle("mic", want);
    want
}

pub(crate) fn toggle_output(output: &OutputController) -> bool {
    let want = !output.is_enabled();
    output.set_enabled(want);
    log_toggle("output", want);
    want
}

pub(crate) fn toggle_keyboard(keyboard: &AtomicBool) -> bool {
    let want = !keyboard.load(Ordering::Relaxed);
    keyboard.store(want, Ordering::Relaxed);
    log_toggle("computer keyboard", want);
    want
}

pub(crate) fn select_input_device(input: &InputController, name: String) {
    vlog!("input device: {name}");
    if let Err(e) = input.set_device(Some(name)) {
        moose_core::log_line!("audio: {e}");
    }
}

pub(crate) fn select_output_device(output: &OutputController, name: String) {
    vlog!("output device: {name}");
    if let Err(e) = output.set_device(Some(name)) {
        moose_core::log_line!("audio: {e}");
    }
}

pub(crate) fn select_midi_input(midi: &MidiController, port: u8, device: Option<String>) {
    if let Some(name) = device {
        vlog!("midi input (port {port}): {name}");
        midi.set_device_on(port, Some(name));
    } else {
        vlog!("midi input (port {port}): none");
        midi.set_device_on(port, None);
    }
}
