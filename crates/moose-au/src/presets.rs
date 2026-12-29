//! Factory presets (`kAudioUnitProperty_FactoryPresets`).

use crate::callbacks::load_custom_state;

use moose_core::cast::len_u32;
use moose_core::export::PluginExport;
use moose_core::presets::{LEGACY_PRESET_FILE_EXT, PresetScope, enumerate_scope_extensions};
use moose_core::state;
use moose_core::wrapper::run_extern_callback_with;
use std::ffi::CString;
use std::os::raw::c_char;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Factory presets (kAudioUnitProperty_FactoryPresets backing)
// ---------------------------------------------------------------------------

/// One bundled factory preset: the display name handed to the shim
/// (C-string, lives for the process) plus the file to load.
pub(crate) struct FactoryPresetEntry {
    pub(crate) name: CString,
    pub(crate) path: std::path::PathBuf,
}

/// Lazily-enumerated factory presets from the component bundle's
/// `Contents/Resources/Presets/`. One static per shared library, like
/// the registration statics: an AU dylib ships exactly one plugin
/// type, so the single `OnceLock` never sees a second
/// monomorphization. Empty when the bundle ships no presets (or when
/// the dylib isn't inside a component bundle, e.g. the AU v3 appex
/// layout - the shim then reports the property as invalid).
pub(crate) static FACTORY_PRESETS: OnceLock<Vec<FactoryPresetEntry>> = OnceLock::new();

pub(crate) fn factory_presets<P: PluginExport>() -> &'static [FactoryPresetEntry] {
    FACTORY_PRESETS.get_or_init(|| {
        let Some(root) = component_presets_root() else {
            return Vec::new();
        };
        let info = P::info();
        let mut extensions = Vec::with_capacity(2);
        if !info.preset_extension.is_empty() {
            extensions.push(info.preset_extension);
        }
        if !info
            .preset_extension
            .eq_ignore_ascii_case(LEGACY_PRESET_FILE_EXT)
        {
            extensions.push(LEGACY_PRESET_FILE_EXT);
        }
        let mut seen_uuids = std::collections::HashSet::new();
        let mut refs: Vec<_> = enumerate_scope_extensions(
            &root,
            PresetScope::Factory,
            info.vendor,
            info.name,
            state::shared_plugin_state_hash(&info),
            &extensions,
        )
        .into_iter()
        .filter(|preset| preset.uuid.is_empty() || seen_uuids.insert(preset.uuid.clone()))
        .collect();
        // The library's `default = true` preset leads the list: hosts
        // treat factory preset 0 as the de-facto initial sound. The
        // stable sort keeps the walk's alphabetical order behind it.
        refs.sort_by_key(|preset| !preset.default);
        refs.into_iter()
            .filter_map(|preset| {
                // Hosts show the factory list flat; keep the category
                // visible the way the LV2 labels do.
                let display = match &preset.category {
                    Some(category) => format!("{category}/{}", preset.name),
                    None => preset.name.clone(),
                };
                Some(FactoryPresetEntry {
                    name: CString::new(display).ok()?,
                    path: preset.path,
                })
            })
            .collect()
    })
}

/// AU v2 component and AU v3 macOS / iOS framework layouts.
fn component_presets_root() -> Option<std::path::PathBuf> {
    let exe = moose_core::tasks::own_module_path()?;
    moose_core::presets::factory_path(&exe).filter(|root| root.is_dir())
}

pub(crate) unsafe extern "C" fn cb_factory_preset_count<P: PluginExport>(
    _ctx: *mut std::ffi::c_void,
) -> u32 {
    run_extern_callback_with::<P, u32>("au", "factory_preset_count", 0, || {
        len_u32(factory_presets::<P>().len())
    })
}

pub(crate) unsafe extern "C" fn cb_factory_preset_name<P: PluginExport>(
    _ctx: *mut std::ffi::c_void,
    index: u32,
) -> *const c_char {
    run_extern_callback_with::<P, *const c_char>(
        "au",
        "factory_preset_name",
        std::ptr::null(),
        || {
            factory_presets::<P>()
                .get(index as usize)
                .map_or(std::ptr::null(), |entry| entry.name.as_ptr())
        },
    )
}

pub(crate) unsafe extern "C" fn cb_factory_preset_load<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    index: u32,
) -> i32 {
    // SAFETY: `latched` null-checks `ctx`; otherwise the shim's live instance. A panic mid-apply
    // trips the latch: params may be half-restored.
    unsafe {
        crate::callbacks::latched::<P, i32>(ctx, "AU factory_preset_load", 0, |inst| {
            let Some(entry) = factory_presets::<P>().get(index as usize) else {
                return 0;
            };
            // Migration-aware read: the plugin's `StateMigrationChain` runs and
            // v2 string IDs resolve before the params are touched.
            let Some(deserialized) =
                state::load_preset_file::<P>(&entry.path, inst.plugin_id_hash, &inst.params_arc)
            else {
                return 0;
            };
            // Same apply path as cb_state_load: params synchronously on
            // the host thread, full state through the audio-thread
            // handoff, editor notified.
            let backup = state::ParamsBackup::capture(&*inst.params_arc);
            state::apply_params(&*inst.params_arc, &deserialized);
            if !load_custom_state(inst, deserialized, &backup, state::StateContext::Preset) {
                return 0;
            }
            if let Some(mut gui) = inst.gui.try_enter()
                && let Some(ref mut editor) = gui.editor
            {
                editor.state_changed();
            }
            1
        })
    }
}
