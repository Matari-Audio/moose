//! `clap.track-info`: the host's track name, colour and channel count,
//! passed to [`MainThreadHooks::track_info_changed`] at init and on every
//! `changed`.
//!
//! [`MainThreadHooks::track_info_changed`]: moose_core::main_thread::MainThreadHooks::track_info_changed

use std::ffi::CStr;

use clap_sys::color::clap_color;
use clap_sys::ext::track_info::{
    CLAP_TRACK_INFO_HAS_AUDIO_CHANNEL, CLAP_TRACK_INFO_HAS_TRACK_COLOR,
    CLAP_TRACK_INFO_HAS_TRACK_NAME, CLAP_TRACK_INFO_IS_FOR_BUS, CLAP_TRACK_INFO_IS_FOR_MASTER,
    CLAP_TRACK_INFO_IS_FOR_RETURN_TRACK, clap_plugin_track_info, clap_track_info,
};
use clap_sys::plugin::clap_plugin;
use moose_core::export::PluginExport;
use moose_core::main_thread::{HostColor, TrackInfo, TrackKind};
use moose_core::thread::MainThread;
use moose_core::wrapper::run_extern_callback_latched;

use crate::{ClapPluginData, run_latched_main_callback, try_data_from_plugin};

pub(crate) fn make_extension<P: PluginExport>() -> clap_plugin_track_info {
    clap_plugin_track_info {
        changed: Some(changed::<P>),
    }
}

pub(crate) fn host_color(color: clap_color) -> HostColor {
    HostColor {
        r: color.red,
        g: color.green,
        b: color.blue,
        a: color.alpha,
    }
}

fn track_info(raw: &clap_track_info) -> TrackInfo {
    let has = |flag| raw.flags & flag != 0;
    let mut info = TrackInfo::new();
    if has(CLAP_TRACK_INFO_HAS_TRACK_NAME) {
        // SAFETY: `name` is a CLAP_NAME_SIZE buffer whose last byte `notify`
        // forces to NUL, so the scan stays inside it.
        let name = unsafe { CStr::from_ptr(raw.name.as_ptr()) };
        info.name = Some(name.to_string_lossy().into_owned());
    }
    if has(CLAP_TRACK_INFO_HAS_TRACK_COLOR) {
        info.color = Some(host_color(raw.color));
    }
    if has(CLAP_TRACK_INFO_HAS_AUDIO_CHANNEL) {
        info.audio_channels = u32::try_from(raw.audio_channel_count).ok();
    }
    info.kind = if has(CLAP_TRACK_INFO_IS_FOR_MASTER) {
        TrackKind::Master
    } else if has(CLAP_TRACK_INFO_IS_FOR_RETURN_TRACK) {
        TrackKind::Return
    } else if has(CLAP_TRACK_INFO_IS_FOR_BUS) {
        TrackKind::Bus
    } else {
        TrackKind::Track
    };
    info
}

/// [main-thread] Read the host's track info and hand it to the hooks.
///
/// # Safety
/// `data` belongs to a live instance; `host_track_info` is null or valid.
pub(crate) unsafe fn notify<P: PluginExport>(data: &ClapPluginData<P>, main: &MainThread) {
    // SAFETY: `clap_track_info` is plain C data; all-zero is a valid value.
    let mut raw: clap_track_info = unsafe { std::mem::zeroed() };
    // SAFETY: `track_info_get` is [main-thread]; `raw` is writable for the call.
    if !unsafe {
        data.host
            .on_main_thread(main)
            .track_info_get(data.host_track_info, &mut raw)
    } {
        return;
    }
    if let Some(last) = raw.name.last_mut() {
        *last = 0;
    }
    let info = track_info(&raw);
    if run_extern_callback_latched::<P, ()>(&data.panic_latch, "CLAP", "track_info", || {
        data.with_hooks(main, |hooks| hooks.track_info_changed(main, &info));
    })
    .is_none()
    {
        // SAFETY: `data` belongs to a live instance on the main thread.
        unsafe { crate::plugin::report_latched_panic(data) };
    }
}

unsafe extern "C" fn changed<P: PluginExport>(plugin: *const clap_plugin) {
    // SAFETY: `plugin` is null or the live instance created for `P`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "track_info_changed", (), || {
        // SAFETY: `clap_plugin_track_info.changed` is [main-thread] (track-info.h).
        let main = unsafe { MainThread::assume() };
        // SAFETY: live instance; the host pointer was fetched at init.
        unsafe { notify(data, &main) };
    });
}
