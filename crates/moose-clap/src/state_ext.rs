//! Extensions: `clap.state` and `clap.preset-load`.

use crate::data::ClapPluginData;
use crate::{run_latched_main_callback, try_data_from_plugin};

use clap_sys::ext::preset_load::clap_plugin_preset_load;
use clap_sys::ext::state::clap_plugin_state;
use clap_sys::ext::state_context::{
    CLAP_STATE_CONTEXT_FOR_DUPLICATE, CLAP_STATE_CONTEXT_FOR_PRESET,
    CLAP_STATE_CONTEXT_FOR_PROJECT, clap_plugin_state_context_type,
};
use clap_sys::factory::preset_discovery::{
    CLAP_PRESET_DISCOVERY_LOCATION_FILE, clap_preset_discovery_location_kind,
};
use clap_sys::plugin::clap_plugin;
use clap_sys::stream::{clap_istream, clap_ostream};
use moose_core::events::{EventBody, EventList};
use moose_core::export::PluginExport;
use moose_core::host_queue::HostSignal;
use moose_core::presets::parse_preset_file;
use moose_core::state::{self, PluginFormat, StateContext};
use moose_core::wrapper::{
    apply_or_queue_state_with_context, custom_state_for_save_with_context, run_extern_callback_with,
};
use moose_params::Params;
use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::atomic::Ordering;

// ---------------------------------------------------------------------------
// Extension: state
// ---------------------------------------------------------------------------

pub(crate) fn clap_state_context(context: clap_plugin_state_context_type) -> StateContext {
    match context {
        CLAP_STATE_CONTEXT_FOR_PRESET => StateContext::Preset,
        CLAP_STATE_CONTEXT_FOR_DUPLICATE => StateContext::Duplicate,
        CLAP_STATE_CONTEXT_FOR_PROJECT => StateContext::Project,
        _ => StateContext::Unknown,
    }
}

pub(crate) unsafe extern "C" fn state_save<P: PluginExport>(
    plugin: *const clap_plugin,
    stream: *const clap_ostream,
) -> bool {
    // SAFETY: Forwards the host's live `plugin` and `stream` unchanged.
    unsafe { state_save_with_context::<P>(plugin, stream, StateContext::Unknown) }
}

unsafe fn state_save_with_context<P: PluginExport>(
    plugin: *const clap_plugin,
    stream: *const clap_ostream,
    context: StateContext,
) -> bool {
    if stream.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // Guard the user's `save_state()` against panics without short-circuiting on
    // `panic_latch`: a prior `process()` panic must never prevent the host from
    // saving the user's project state.
    run_extern_callback_with::<P, bool>("CLAP", "state_save", false, || {
        // SAFETY: `stream` is non-null (checked above) and live per CLAP.
        let Some(write_fn) = (unsafe { (*stream).write }) else {
            return false;
        };
        #[cfg(feature = "clap-draft")]
        if let Some(snapshot) = {
            // SAFETY: `state.save` during an undo `change_made` runs on `[main-thread]`.
            let main = unsafe { moose_core::thread::MainThread::assume() };
            data.undo_save_state_override.borrow(&main).clone()
        } {
            let Ok(snapshot) = snapshot else { return false };
            let mut rest = snapshot.as_slice();
            while !rest.is_empty() {
                // SAFETY: `stream` is live and `rest` is readable for `rest.len()` bytes.
                let count = unsafe { write_fn(stream, rest.as_ptr().cast(), rest.len() as u64) };
                let Ok(n) = usize::try_from(count) else {
                    return false;
                };
                if n == 0 || n > rest.len() {
                    return false;
                }
                rest = &rest[n..];
            }
            return true;
        }
        // A stopped save can otherwise drain an active recall without
        // replaying newer flushes. Save the queued custom bytes and live
        // parameter values, leaving the drain to process or deactivate.
        let can_own =
            !data.processing.load(Ordering::Acquire) && data.pending_state.unapplied().is_none();
        let extra = custom_state_for_save_with_context(
            &data.plugin,
            &data.snapshot,
            &data.pending_state,
            can_own,
            context,
        );
        write_snapshot::<P>(data.plugin_id_hash, &data.params_arc, &extra, |bytes| {
            // SAFETY: `stream` is live and `bytes` is readable for `bytes.len()` bytes.
            unsafe { write_fn(stream, bytes.as_ptr().cast::<c_void>(), bytes.len() as u64) }
        })
    })
}

pub(crate) fn write_snapshot<P: PluginExport>(
    plugin_id: u64,
    params: &P::Params,
    extra: &[u8],
    write: impl FnMut(&[u8]) -> i64,
) -> bool {
    let (ids, values) = params.collect_values();
    let Ok(persist) = params.prepare_persist_write() else {
        return false;
    };
    state::write_plugin_state_stream::<P>(
        plugin_id,
        params,
        &ids,
        &values,
        extra,
        persist.byte_len(),
        P::max_host_state_bytes(),
        |output| moose_params::write_prepared_persist(persist.as_ref(), output),
        write,
    )
}

/// Largest state blob a host stream may hand us. Anything bigger is a
/// misbehaving stream (or an unrelated file), not a moose state.
#[cfg(test)]
pub(crate) const MAX_HOST_STATE_BYTES: usize = 32 * 1024 * 1024;

/// Drain a host `clap_istream` into one bounded blob. `read` fills the
/// buffer and returns the host's byte count: `0` is end of stream, a
/// negative count is a read error. A count larger than the buffer, or a
/// stream past [`MAX_HOST_STATE_BYTES`], fails the load before any
/// further allocation.
#[cfg(test)]
pub(crate) fn read_host_state(mut read: impl FnMut(&mut [u8]) -> i64) -> Option<Vec<u8>> {
    let mut blob = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = usize::try_from(read(&mut buf)).ok()?;
        if n == 0 {
            return Some(blob);
        }
        if n > buf.len() || blob.len() + n > MAX_HOST_STATE_BYTES {
            return None;
        }
        blob.extend_from_slice(&buf[..n]);
    }
}

pub(crate) unsafe extern "C" fn state_load<P: PluginExport>(
    plugin: *const clap_plugin,
    stream: *const clap_istream,
) -> bool {
    // SAFETY: Forwards the host's live `plugin` and `stream` unchanged.
    unsafe { state_load_with_context::<P>(plugin, stream, StateContext::Unknown) }
}

unsafe fn state_load_with_context<P: PluginExport>(
    plugin: *const clap_plugin,
    stream: *const clap_istream,
    context: StateContext,
) -> bool {
    if stream.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // Guard the user's `load_state()` / custom deserialize against
    // panics and trip `panic_latch` so a panicking load cannot leave
    // subsequent calls running on half-mutated state.
    run_latched_main_callback::<P, bool>(data, "state_load", false, || {
        // SAFETY: `stream` is non-null (checked above) and live per CLAP.
        let Some(read_fn) = (unsafe { (*stream).read }) else {
            return false;
        };

        let backup = state::ParamsBackup::capture(&*data.params_arc);
        let rollback = state::ParamsRollbackGuard::new(&backup, &*data.params_arc);
        let Some((deserialized, context)) = state::read_and_apply_params_with_context::<P>(
            |buf| {
                // SAFETY: `stream` is live and `buf` is writable for `buf.len()` bytes.
                unsafe { read_fn(stream, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u64) }
            },
            data.plugin_id_hash,
            state::PluginFormat::Clap,
            None,
            &*data.params_arc,
            P::max_host_state_bytes(),
            context,
        ) else {
            return false;
        };

        // Apply params synchronously on the host thread (atomic-safe)
        // so host queries that read parameter values right after
        // `clap_plugin_state.load` see the restored values without
        // first running a process block - clap-validator reads back
        // immediately after a load round-trip.

        if !load_custom_state_with_context(data, deserialized, &backup, context) {
            return false;
        }
        rollback.commit();

        if let Some(mut gui) = data.gui.try_enter()
            && let Some(ref mut editor) = gui.editor
        {
            editor.state_changed();
        }
        // SAFETY: `data` is live for this call.
        unsafe { request_value_rescan(data) };

        true
    })
}

/// Apply a recalled state's custom part: synchronously on the host thread
/// while processing is stopped (inactive, or active between
/// `stop_processing` and `start_processing`), else through the audio
/// thread with a bounded wait. Either way the editor's `state_changed`,
/// which the callers fire next, sees the applied state (or, if no block ran
/// in time, reads the queued bytes through `custom_state_view`).
/// `false`: the plugin's `load_state` rejected it and params and
/// `#[persist]` were put back; the caller reports failure to the host.
pub(crate) fn load_custom_state_with_context<P: PluginExport>(
    data: &ClapPluginData<P>,
    deserialized: state::DeserializedState,
    backup: &state::ParamsBackup,
    context: StateContext,
) -> bool {
    // A stopped flush owns audio scratch but never enters the plugin.
    // If it overlaps recall, queue the load so its generation also
    // supersedes edits the flush has yet to append. Release scratch
    // before decoding or invoking plugin code so later flushes can run.
    let can_own = !data.processing.load(Ordering::Acquire)
        && data.audio.try_enter().is_some_and(|mut audio| {
            audio.deferred_params.clear();
            true
        });
    match apply_or_queue_state_with_context(
        &data.plugin,
        &*data.params_arc,
        &data.snapshot,
        &data.pending_state,
        deserialized,
        backup,
        can_own,
        context,
    ) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("moose: CLAP state load rejected by load_state: {e}");
            false
        }
    }
}

/// Metadata work belongs on the host main thread, including when an active
/// plugin receives `params.flush` on its audio thread (CLAP 1.2.7 params.h).
pub(crate) unsafe fn request_changed_presentation<P: PluginExport>(
    data: &ClapPluginData<P>,
    events: &EventList,
) {
    if events.iter().any(|event| {
        matches!(event.body, EventBody::ParamChange { id, .. }
            if data.params_arc.parameter_affects_presentation(id))
    }) {
        data.host_queue.signal(HostSignal::PRESENTATION);
    }
}

/// A recalled state may change every parameter behind the host's back, and
/// the host must hear it through `clap_host_params::rescan`. Coalesce onto
/// `on_main_thread` like editor-originated changes, so a host that loads
/// state from another thread still gets the rescan on the main thread.
pub(crate) unsafe fn request_value_rescan<P: PluginExport>(data: &ClapPluginData<P>) {
    data.host_queue.signal(HostSignal::PARAM_RESCAN);
}

/// `clap.state-context/2`: forwards the host's `context_type` as a
/// [`StateContext`] so plugins can discriminate project, preset, and
/// duplicate state saves/loads while staying backwards-compatible with plain
/// `clap.state`.
pub(crate) unsafe extern "C" fn state_context_save<P: PluginExport>(
    plugin: *const clap_plugin,
    stream: *const clap_ostream,
    context: clap_plugin_state_context_type,
) -> bool {
    // SAFETY: Forwards the host's live `plugin` and `stream` unchanged.
    unsafe { state_save_with_context::<P>(plugin, stream, clap_state_context(context)) }
}

pub(crate) unsafe extern "C" fn state_context_load<P: PluginExport>(
    plugin: *const clap_plugin,
    stream: *const clap_istream,
    context: clap_plugin_state_context_type,
) -> bool {
    // SAFETY: Forwards the host's live `plugin` and `stream` unchanged.
    unsafe { state_load_with_context::<P>(plugin, stream, clap_state_context(context)) }
}

pub(crate) fn make_state_extension<P: PluginExport>() -> clap_plugin_state {
    clap_plugin_state {
        save: Some(state_save::<P>),
        load: Some(state_load::<P>),
    }
}

// ---------------------------------------------------------------------------
// Extension: preset-load
// ---------------------------------------------------------------------------

/// Largest `.moosepreset` container `preset_load` will read from disk for
/// a plugin with the default 32 MiB host-state ceiling (state envelope plus
/// 64 KiB headroom for the `TRPS` header and `key=value` metadata block).
pub(crate) const MAX_PRESET_FILE_BYTES: usize = 32 * 1024 * 1024 + 64 * 1024;
const PRESET_METADATA_HEADROOM_BYTES: usize = 64 * 1024;

pub(crate) fn read_preset_file_bounded(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().is_ok_and(|m| m.len() > max_bytes as u64) {
        return None;
    }
    let limit = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= max_bytes).then_some(bytes)
}

/// `CLAP_EXT_PRESET_LOAD.from_location`: read a `.moosepreset` (or legacy
/// `.trucepreset`) file the discovery provider surfaced and apply its
/// embedded state envelope - the same host-thread-apply + audio-thread-handoff
/// path `state_load` takes, so preset recall and session restore are one
/// code path from here down.
pub(crate) unsafe extern "C" fn preset_load_from_location<P: PluginExport>(
    plugin: *const clap_plugin,
    location_kind: clap_preset_discovery_location_kind,
    location: *const c_char,
    load_key: *const c_char,
) -> bool {
    if location_kind != CLAP_PRESET_DISCOVERY_LOCATION_FILE || location.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    // Runs author `migrate_state`, and (on the inactive branch) a
    // synchronous `load_state` + `editor.state_changed()`. Firewall and
    // latch it like `state_load` so a panic degrades to "load failed"
    // and trips `panic_latch`.
    run_latched_main_callback::<P, bool>(data, "preset_load", false, || {
        // SAFETY: `location` is non-null (checked above) and NUL-terminated per CLAP.
        let Ok(path) = unsafe { CStr::from_ptr(location) }.to_str() else {
            return false;
        };

        // Same classification as a session load: an envelope under a
        // different plugin id (a pre-identity-change save) is offered
        // to the plugin's `migrate_state` hook instead of refused
        // outright. Discovery only lists same-id presets, but a host
        // can hand any path here (drag-drop, saved location).
        let max_bytes = P::max_host_state_bytes()
            .saturating_add(PRESET_METADATA_HEADROOM_BYTES)
            .max(MAX_PRESET_FILE_BYTES);
        let path = Path::new(path);
        let selected;
        let (path, load_key) = if path.is_dir() {
            if load_key.is_null() {
                return false;
            }
            // SAFETY: the host supplied a non-null CLAP string for this call.
            let Ok(key) = unsafe { CStr::from_ptr(load_key) }.to_str() else {
                return false;
            };
            let Some(preset) = crate::presets::directory_presets::<P>(path).find(|p| p.uuid == key)
            else {
                return false;
            };
            selected = preset.path;
            (selected.as_path(), load_key)
        } else {
            // Older browsers may still send the UUID for a single-preset
            // file. Accept the location and notify the host with a null key.
            (path, std::ptr::null())
        };
        let Some(bytes) = read_preset_file_bounded(path, max_bytes) else {
            return false;
        };
        let Some((meta, blob)) = parse_preset_file(&bytes) else {
            return false;
        };
        let Some(deserialized) = state::parse_preset_with_source::<P>(
            &*data.params_arc,
            &blob,
            data.plugin_id_hash,
            PluginFormat::Clap,
            None,
            &meta.uuid,
        ) else {
            return false;
        };

        let backup = state::ParamsBackup::capture(&*data.params_arc);
        let rollback = state::ParamsRollbackGuard::new(&backup, &*data.params_arc);
        state::apply_params(&*data.params_arc, &deserialized);
        if !load_custom_state_with_context(data, deserialized, &backup, StateContext::Preset) {
            return false;
        }
        rollback.commit();
        if let Some(mut gui) = data.gui.try_enter()
            && let Some(ref mut editor) = gui.editor
        {
            editor.state_changed();
        }
        // SAFETY: `data` is live for this call.
        unsafe { request_value_rescan(data) };

        // Tell the host the preset landed so it can update its
        // preset chrome (Bitwig's preset name display reads this).
        // SAFETY: `preset_load.from_location` is `[main-thread]`.
        let main = unsafe { moose_core::thread::MainThread::assume() };
        // SAFETY: `data.host` is live; `location`/`load_key` are valid for this call.
        unsafe {
            data.host
                .on_main_thread(&main)
                .preset_loaded(location_kind, location, load_key);
        }
        true
    })
}

pub(crate) fn make_preset_load_extension<P: PluginExport>() -> clap_plugin_preset_load {
    clap_plugin_preset_load {
        from_location: Some(preset_load_from_location::<P>),
    }
}
