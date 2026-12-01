//! `clap.voice-info`: voice count and capacity from
//! [`MainThreadHooks::voice_info`]. A [`HostNotice::VOICE_INFO`] sends
//! `clap_host_voice_info.changed` via
//! [`crate::host_handle::HostHandle::voice_info_changed`].
//!
//! [`HostNotice::VOICE_INFO`]: moose_core::main_thread::HostNotice::VOICE_INFO
//!
//! The extension is offered only when the hooks report `Some` at init:
//! `get_extension` can't call the hooks (it is `[thread-safe]`), and hosts
//! query extensions after `init`. A plugin that later returns `None` makes
//! `get` fail instead.
//!
//! [`MainThreadHooks::voice_info`]: moose_core::main_thread::MainThreadHooks::voice_info

use clap_sys::ext::voice_info::{
    CLAP_VOICE_INFO_SUPPORTS_OVERLAPPING_NOTES, clap_plugin_voice_info, clap_voice_info,
};
use clap_sys::plugin::clap_plugin;
use moose_core::export::PluginExport;
use moose_core::main_thread::VoiceInfo;
use moose_core::thread::MainThread;
use moose_core::wrapper::run_extern_callback_with;

use crate::{ClapPluginData, try_data_from_plugin};

pub(crate) fn make_extension<P: PluginExport>() -> clap_plugin_voice_info {
    clap_plugin_voice_info {
        get: Some(get::<P>),
    }
}

/// [main-thread] The hooks' current voice info.
pub(crate) fn query<P: PluginExport>(
    data: &ClapPluginData<P>,
    main: &MainThread,
) -> Option<VoiceInfo> {
    run_extern_callback_with::<P, Option<VoiceInfo>>("CLAP", "voice_info", None, || {
        data.with_hooks(main, |hooks| hooks.voice_info(main))
            .flatten()
    })
}

unsafe extern "C" fn get<P: PluginExport>(
    plugin: *const clap_plugin,
    out: *mut clap_voice_info,
) -> bool {
    if out.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or the live instance created for `P`.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_extern_callback_with::<P, bool>("CLAP", "voice_info_get", false, || {
        // SAFETY: `clap_plugin_voice_info.get` is [main-thread] (voice-info.h).
        let main = unsafe { MainThread::assume() };
        let Some(info) = query(data, &main) else {
            return false;
        };
        let voice = clap_voice_info {
            voice_count: info.count,
            voice_capacity: info.capacity,
            flags: if info.overlapping_notes {
                CLAP_VOICE_INFO_SUPPORTS_OVERLAPPING_NOTES
            } else {
                0
            },
        };
        // SAFETY: `out` is non-null (checked on entry) and writable per CLAP.
        unsafe { std::ptr::write(out, voice) };
        true
    })
}
