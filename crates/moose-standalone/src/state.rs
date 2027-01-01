//! `--state <path>` load helper, shared by `windowed`, `headless`,
//! and `offline` runners. Wraps `moose_core::state::restore_plugin`
//! with a uniform diagnostic surface so users see the same failure
//! messages no matter which mode they launched in.

use std::path::Path;

use moose_core::export::PluginExport;

use moose_core::state::{
    DeserializedState, RestoreError, StateContext, apply_params, deserialize_state, hash_plugin_id,
    prepare_preset, restore_plugin,
};

use crate::vlog;

/// Keep container provenance until plugin parameters are available. A bare
/// session can have the same numeric layout as a legacy product preset.
pub(crate) enum InputState {
    Session(Vec<u8>),
    Preset(DeserializedState, String),
}

impl InputState {
    pub(crate) fn read<P: PluginExport>(bytes: Vec<u8>) -> Result<Self, RestoreError> {
        let id = hash_plugin_id(P::info().clap_id);
        if let Some((meta, envelope)) = moose_utils::preset::parse_preset_file(&bytes) {
            return deserialize_state(&envelope, id)
                .map(|state| Self::Preset(state, meta.uuid))
                .ok_or(RestoreError::Invalid);
        }
        Ok(Self::Session(bytes))
    }

    pub(crate) fn restore<P: PluginExport>(self, plugin: &mut P) -> Result<(), RestoreError> {
        match self {
            Self::Session(bytes) => restore_plugin(plugin, &bytes),
            Self::Preset(state, uuid) => {
                let state = prepare_preset::<P>(plugin.params(), state)
                    .and_then(|state| moose_core::state::bind_preset::<P>(state, &uuid))
                    .map_err(RestoreError::LoadState)?;
                apply_preset(plugin, &state)
            }
        }
    }
}

/// Apply once so the raw bank cannot overwrite migrated or rebound slots.
pub(crate) fn apply_preset<P: PluginExport>(
    plugin: &mut P,
    state: &DeserializedState,
) -> Result<(), RestoreError> {
    let context = StateContext::Preset;
    if let Some(extra) = &state.extra {
        P::validate_state_with_context(extra, context).map_err(RestoreError::LoadState)?;
    }
    let params = plugin.params_arc();
    let backup = moose_core::state::ParamsBackup::capture(&*params);
    let rollback = moose_core::state::ParamsRollbackGuard::new(&backup, &*params);
    apply_params(&*params, state);
    if let Some(mut decoded) = P::decode_persist_state(plugin.params(), &state.persist, context)
        .map_err(RestoreError::LoadState)?
    {
        plugin.apply_decoded_persist(&mut decoded, context);
    }
    if let Some(extra) = &state.extra {
        plugin
            .load_state_with_context(extra, context)
            .map_err(RestoreError::LoadState)?;
    }
    rollback.commit();
    Ok(())
}

/// Read `path` and apply it to `plugin`. Accepts `.moosepreset`
/// (and legacy `.trucepreset`) containers and bare `.pluginstate`
/// envelopes alike. Logs a
/// single line on success, a single line on each failure mode
/// (read error vs envelope mismatch). Never panics - state load is
/// a convenience, not a hard prereq for processing.
pub fn load_into<P: PluginExport>(plugin: &mut P, path: &Path) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            moose_core::log_line!("failed to read state {}: {e}", path.display());
            return;
        }
    };
    match InputState::read::<P>(bytes).and_then(|state| state.restore(plugin)) {
        Ok(()) => vlog!("loaded state from {}", path.display()),
        Err(moose_core::state::RestoreError::Invalid) => moose_core::log_line!(
            "{} doesn't look like a state file for {} \
             (wrong magic / version / plugin ID)",
            path.display(),
            P::info().name,
        ),
        Err(moose_core::state::RestoreError::LoadState(e)) => moose_core::log_line!(
            "{} parsed but {}'s load_state rejected the extra bytes: {e}",
            path.display(),
            P::info().name,
        ),
    }
}
