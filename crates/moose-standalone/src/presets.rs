//! Preset library access for the standalone host.
//!
//! Standalone is the one "host" moose owns, so it browses and loads
//! presets itself rather than deferring to a DAW. This module wires
//! `moose_core::presets::PresetStore` to the plugin's identity and
//! resolves the **factory** root from two first-class sources (the
//! installed `.app`/bundle, or a `--presets-dir` handoff during
//! `cargo moose run`); user and pack scopes always resolve from
//! `P::info()` alone.
//!
//! Lean by construction: this reads only `.moosepreset` (and legacy
//! `.trucepreset`) containers through `moose-core`, never authored TOML,
//! so the shipped binary gains no `toml` / `moose-build` weight.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use moose_core::export::{PluginExport, read_custom_state_offthread};
use moose_core::presets::{PresetScope, PresetStore, mint_uuid, user_preset_root};
use moose_core::state::{
    apply_params, apply_state, hash_plugin_id, load_preset, save_user_preset, serialize_preset,
};
use moose_utils::preset::write_preset_file;
use moose_utils::safe_filename;

use crate::vlog;

/// Build a `PresetStore` for `P`, resolving the factory root from
/// `presets_dir` (the `--presets-dir` / `MOOSE_PRESETS_DIR` handoff)
/// when given, else from the host's own installed bundle.
#[must_use]
pub fn store<P: PluginExport>(presets_dir: Option<&std::path::Path>) -> PresetStore {
    let info = P::info();
    let hash = hash_plugin_id(info.clap_id);
    let mut store = PresetStore::new(info.vendor, info.name, hash, info.preset_user_dir)
        .with_extension(info.preset_extension);
    if let Some(root) = presets_dir
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(installed_factory_root)
    {
        store = store.with_factory_root(root);
    }
    store
}

/// Factory presets shipped inside the host's own installed bundle.
/// Standalone packages as `<Plugin>.app/Contents/MacOS/<bin>` on
/// macOS, so `Contents/Resources/Presets/` is two levels up from the
/// executable's directory; other platforms place the binary directly
/// in the install tree, where a sibling `<bin>.presets/` directory
/// carries them. Returns `None` when running from `target/` (no
/// bundle) - the dev loop uses `--presets-dir` instead.
fn installed_factory_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;

    #[cfg(target_os = "macos")]
    {
        // .../Contents/MacOS/<bin> -> .../Contents/Resources/Presets
        let resources = dir.parent()?.join("Resources/Presets");
        if resources.is_dir() {
            return Some(resources);
        }
    }

    // Sibling `<bin>.presets/` next to the executable (Linux/Windows
    // install trees, and a macOS fallback if the layout above misses).
    let stem = exe.file_stem()?.to_string_lossy().into_owned();
    let sibling = dir.join(format!("{stem}.presets"));
    sibling.is_dir().then_some(sibling)
}

/// Resolve a preset by uri / uuid / name and apply it to `plugin`.
/// The `&mut P` core both the build-time path (which holds the
/// plugin directly before it goes behind the `Arc<Mutex>`) and the
/// runtime path ([`load_into`]) call. Logs one line either way.
pub fn apply_selected<P: PluginExport>(store: &PresetStore, plugin: &mut P, sel: &str) -> bool {
    apply_selected_inner(store, plugin, sel).is_some()
}

fn apply_selected_inner<P: PluginExport>(
    store: &PresetStore,
    plugin: &mut P,
    sel: &str,
) -> Option<Vec<u8>> {
    let Some(preset) = store.find(sel) else {
        eprintln!("no preset matching {sel:?}");
        return None;
    };
    // Migration-aware: runs the plugin's `StateMigrationChain` and resolves
    // v2 string IDs before anything touches the live params.
    match load_preset::<P>(store, plugin.params(), &preset.uri) {
        Ok(state) => {
            // `apply_state` no longer touches `#[persist]` fields (they
            // lock, so they're kept off the audio thread); apply them here
            // on the calling thread. Harmless double-write of params.
            apply_params(plugin.params(), &state);
            apply_state(plugin, &state);
            plugin.snapshot_slot().mark_state_loaded();
            plugin.republish_snapshot();
            vlog!(
                "loaded preset \"{}\" ({})",
                preset.name,
                scope_label(preset.scope)
            );
            Some(state.extra.unwrap_or_default())
        }
        Err(e) => {
            eprintln!("failed to load preset {:?}: {e}", preset.name);
            None
        }
    }
}

/// Build-time entry: resolve the store from `presets_dir` and apply
/// `sel` to a plugin still held by value. Used where `--state` is
/// applied, before `snap_smoothers`.
pub fn apply_on_launch<P: PluginExport>(
    presets_dir: Option<&std::path::Path>,
    plugin: &mut P,
    sel: &str,
) -> bool {
    apply_selected(&store::<P>(presets_dir), plugin, sel)
}

/// Runtime entry: lock the plugin briefly on the calling (UI/main)
/// thread and apply. The audio callback `try_lock`s and skips at
/// most one block while held. For the (deferred) preset menu /
/// key bindings.
pub fn load_into<P: PluginExport>(store: &PresetStore, plugin: &Arc<Mutex<P>>, sel: &str) -> bool {
    load_into_with_state(store, plugin, sel, None)
}

/// Like [`load_into`], and also refreshes `state`'s cached custom-state
/// snapshot immediately after the preset applies so non-blocking `get_state`
/// calls never observe stale pre-preset bytes or a sticky async fallback.
pub fn load_into_with_state<P: PluginExport>(
    store: &PresetStore,
    plugin: &Arc<Mutex<P>>,
    sel: &str,
    state: Option<&crate::audio::StateLoader>,
) -> bool {
    let Ok(mut guard) = plugin.lock() else {
        eprintln!("could not lock plugin to load preset");
        return false;
    };
    let Some(extra_bytes) = apply_selected_inner(store, &mut *guard, sel) else {
        return false;
    };
    if let Some(loader) = state {
        let refreshed = read_custom_state_offthread(&*guard);
        if !refreshed.is_empty() || extra_bytes.is_empty() {
            loader.sync_cached(refreshed, None);
        } else {
            let generation = guard.snapshot_slot().generation();
            loader.sync_cached(extra_bytes, Some(generation));
        }
    }
    true
}

/// Snapshot the live plugin (params + custom state) and write it to
/// the user scope as a `.moosepreset` (or the plugin's configured
/// extension). `meta.name` is the only required field; a same-name
/// save keeps the preset's uuid.
/// Returns the saved preset's uri (its stable selection handle).
pub fn save_user<P: PluginExport>(
    store: &PresetStore,
    plugin: &Arc<Mutex<P>>,
    meta: moose_utils::preset::PresetMeta,
) -> Option<String> {
    let saved = {
        let guard = plugin.lock().ok()?;
        let extra = read_custom_state_offthread(&*guard);
        save_user_preset::<P>(store, meta, guard.params(), &extra)
    };
    match saved {
        Ok(preset) => {
            vlog!(
                "saved preset \"{}\" -> {}",
                preset.name,
                preset.path.display()
            );
            Some(preset.uri)
        }
        Err(e) => {
            eprintln!("failed to save preset: {e}");
            None
        }
    }
}

/// Print every preset across all scopes - the `--list-presets`
/// implementation, standalone's analogue of `cargo moose preset
/// list`.
pub fn print_list<P: PluginExport>(presets_dir: Option<&std::path::Path>) {
    let store = store::<P>(presets_dir);
    let presets = store.enumerate();
    if presets.is_empty() {
        eprintln!("no presets for {}", P::info().name);
        if let Some(root) = store.user_root() {
            eprintln!("(user presets would live in {})", root.display());
        }
        return;
    }
    for p in presets {
        let category = p.category.as_deref().unwrap_or("-");
        println!("{:<8} {:<14} {}", scope_label(p.scope), category, p.name);
    }
}

fn scope_label(scope: PresetScope) -> &'static str {
    match scope {
        PresetScope::Factory => "factory",
        PresetScope::User => "user",
        PresetScope::Pack => "pack",
    }
}

// ---------------------------------------------------------------------------
// PresetController - the native menu's type-erased handle
// ---------------------------------------------------------------------------

/// One row in the preset menu: the display label, the uri to load,
/// the name / category Save reuses to target the user scope, and
/// whether it lives in the (writable) user scope - Save overwrites
/// an `editable` entry in place but routes a factory / pack entry
/// through Save As.
pub struct PresetMenuEntry {
    pub label: String,
    pub uri: String,
    pub name: String,
    pub category: Option<String>,
    pub editable: bool,
}

/// A `Clone`, plugin-type-erased handle the native menus
/// (`menu_macos` / `menu_windows`) store and act on - the preset
/// analogue of `InputController` / `OutputController`. All the
/// `P`-specific work (store construction, locking, applying) is
/// captured in closures at build time, so the menu code stays
/// generic-free. The library is re-enumerated on every call
/// ([`entries`](Self::entries)), so presets saved this session show
/// up the next time a menu opens - no relaunch. The current
/// selection is tracked by uri (not a list index) so it survives the
/// list changing under it. Main-thread only - the native menu never
/// crosses threads, so the closures need no `Send`/`Sync` bound.
#[derive(Clone)]
pub struct PresetController {
    inner: std::rc::Rc<PresetControllerInner>,
}

/// Re-enumerate the whole library, freshest first.
type EnumerateFn = Box<dyn Fn() -> Vec<PresetMenuEntry>>;
/// Write the live state under the given metadata; returns the saved
/// preset's uri.
type SaveMetaFn = Box<dyn Fn(&moose_utils::preset::PresetMeta) -> Option<String>>;
/// Prompt for a destination and save; returns the saved uri iff it
/// landed in the user library.
type SaveAsFn = Box<dyn Fn() -> Option<String>>;

struct PresetControllerInner {
    /// Re-enumerate the whole library, freshest first. Called on
    /// every menu open so saves appear without a relaunch.
    enumerate: EnumerateFn,
    /// The loaded preset's uri, or `None` before any load. Tracked
    /// by uri so re-enumeration can't desync it.
    current: std::cell::RefCell<Option<String>>,
    load: Box<dyn Fn(&str) -> bool>,
    /// Overwrite an existing user preset in place. P-erased; the
    /// policy lives in `save()`.
    save_meta: SaveMetaFn,
    /// Prompt for a destination and write a new user preset.
    save_as: SaveAsFn,
    /// The plugin's preset file extension (`PluginInfo::preset_extension`).
    extension: &'static str,
}

impl PresetController {
    /// Build a controller for `plugin`, capturing the load / save
    /// operations as P-erased closures. `presets_dir` is the
    /// `--presets-dir` factory-root override (else the store finds
    /// the installed bundle). The library itself is read fresh on
    /// every menu open, not snapshotted here.
    #[must_use]
    pub fn new<P: PluginExport>(plugin: Arc<Mutex<P>>, presets_dir: Option<PathBuf>) -> Self {
        Self::with_state_loader(plugin, presets_dir, None)
    }

    /// Like [`Self::new`], wiring `state` so native preset loads refresh the
    /// [`crate::audio::StateLoader`] cache immediately.
    #[must_use]
    pub fn with_state_loader<P: PluginExport>(
        plugin: Arc<Mutex<P>>,
        presets_dir: Option<PathBuf>,
        state: Option<crate::audio::StateLoader>,
    ) -> Self {
        // The factory-root override is needed by every store the
        // controller builds, so clone it into each closure.
        let enum_dir = presets_dir.clone();
        let enumerate = Box::new(move || {
            store::<P>(enum_dir.as_deref())
                .enumerate()
                .into_iter()
                .map(|p| PresetMenuEntry {
                    label: match &p.category {
                        Some(c) => format!("{c} / {}", p.name),
                        None => p.name.clone(),
                    },
                    editable: p.scope == PresetScope::User,
                    uri: p.uri,
                    name: p.name,
                    category: p.category,
                })
                .collect()
        });

        let load_plugin = Arc::clone(&plugin);
        let load_dir = presets_dir;
        let load = Box::new(move |uri: &str| {
            load_into_with_state(
                &store::<P>(load_dir.as_deref()),
                &load_plugin,
                uri,
                state.as_ref(),
            )
        });

        let save_plugin = Arc::clone(&plugin);
        let save_meta = Box::new(move |meta: &moose_utils::preset::PresetMeta| {
            // Saving only touches the user scope; factory root is
            // irrelevant, so `None`.
            save_user::<P>(&store::<P>(None), &save_plugin, meta.clone())
        });

        let info = P::info();
        let user_root = user_preset_root(info.vendor, info.name, info.preset_user_dir);
        let save_as = Box::new(move || save_as_dialog::<P>(&plugin, user_root.as_deref()));

        Self {
            inner: std::rc::Rc::new(PresetControllerInner {
                enumerate,
                current: std::cell::RefCell::new(None),
                load,
                save_meta,
                save_as,
                extension: P::info().preset_extension,
            }),
        }
    }

    /// The full "Save Preset" menu-item title: overwriting the loaded
    /// user preset shows its file (`Save Preset (Glass.moosepreset)`);
    /// otherwise Save has nothing to overwrite (it's disabled - see
    /// [`save_enabled`]) so the title is the plain `Save Preset`. The
    /// menus refresh this each time the Presets menu opens.
    ///
    /// [`save_enabled`]: Self::save_enabled
    #[must_use]
    pub fn save_menu_title(&self) -> String {
        match self.current_editable() {
            Some(name) => format!(
                "Save Preset ({}.{})",
                safe_filename(&name),
                self.inner.extension
            ),
            None => "Save Preset".to_string(),
        }
    }

    /// Whether the Save item should be enabled: only when an editable
    /// user preset is loaded for it to overwrite. With a read-only
    /// factory / pack preset (or nothing) loaded, Save would just
    /// fall through to Save As, so the menus gray it out and nudge
    /// toward Save As instead.
    #[must_use]
    pub fn save_enabled(&self) -> bool {
        self.current_editable().is_some()
    }

    /// The loaded preset's name iff it's an editable (user-scope)
    /// preset Save can overwrite in place; `None` when nothing is
    /// loaded or the loaded preset is read-only (factory / pack).
    fn current_editable(&self) -> Option<String> {
        let uri = self.inner.current.borrow().clone()?;
        self.entries()
            .into_iter()
            .find(|e| e.uri == uri && e.editable)
            .map(|e| e.name)
    }

    /// Re-read the whole library, freshest first. Each menu open
    /// calls this, so presets saved this session appear without a
    /// relaunch.
    #[must_use]
    pub fn entries(&self) -> Vec<PresetMenuEntry> {
        (self.inner.enumerate)()
    }

    /// Load the preset whose display label matches `label` and make
    /// it current. The native menus dispatch by item title (no
    /// fragile index/tag that re-enumeration would invalidate).
    pub fn load_by_label(&self, label: &str) {
        let Some(uri) = self
            .entries()
            .into_iter()
            .find(|e| e.label == label)
            .map(|e| e.uri)
        else {
            return;
        };
        if (self.inner.load)(&uri) {
            *self.inner.current.borrow_mut() = Some(uri);
        }
    }

    /// Step the selection by `delta` through the live list, wrapping,
    /// and load it. First use (no current selection) starts at the
    /// first / last entry.
    pub fn step(&self, delta: i32) {
        let entries = self.entries();
        let n = entries.len();
        if n == 0 {
            return;
        }
        let cur = self
            .inner
            .current
            .borrow()
            .as_ref()
            .and_then(|uri| entries.iter().position(|e| &e.uri == uri));
        let next = match cur {
            #[allow(
                clippy::cast_possible_wrap,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            Some(i) => (i as i32 + delta).rem_euclid(n as i32) as usize,
            None if delta < 0 => n - 1,
            None => 0,
        };
        let uri = entries[next].uri.clone();
        if (self.inner.load)(&uri) {
            *self.inner.current.borrow_mut() = Some(uri);
        }
    }

    /// Save the live state. Overwrites the loaded preset in place
    /// when it's an editable user preset (so editing "Glass" then
    /// Save rewrites `Glass`, keeping its uuid). When nothing is
    /// loaded, or the loaded preset is read-only (factory / pack),
    /// Save can't write in place, so it routes to [`save_as`] - the
    /// destination is then explicit, never a surprise same-named
    /// override.
    ///
    /// [`save_as`]: Self::save_as
    pub fn save(&self) {
        let Some(name) = self.current_editable() else {
            self.save_as();
            return;
        };
        // Reuse the loaded entry's category so the overwrite lands on
        // the same file.
        let uri = self.inner.current.borrow().clone();
        let category = uri
            .and_then(|uri| self.entries().into_iter().find(|e| e.uri == uri))
            .and_then(|e| e.category)
            .unwrap_or_default();
        let meta = moose_utils::preset::PresetMeta {
            name,
            category,
            ..Default::default()
        };
        if let Some(saved) = (self.inner.save_meta)(&meta) {
            *self.inner.current.borrow_mut() = Some(saved);
        }
    }

    /// Save under a chosen name / location. On macOS / Windows a
    /// native save panel supplies the name and confirms any
    /// overwrite; on Linux (no panel) it writes a uniquely-named
    /// file into the user library, so it never clobbers. A preset
    /// that lands in the user library becomes the current selection.
    pub fn save_as(&self) {
        if let Some(saved) = (self.inner.save_as)() {
            *self.inner.current.borrow_mut() = Some(saved);
        }
    }
}

/// Snapshot `plugin` into a preset envelope (v1 or v2 per its schema).
fn snapshot<P: PluginExport>(plugin: &Arc<Mutex<P>>) -> Option<Vec<u8>> {
    let guard = plugin.lock().ok()?;
    let extra = read_custom_state_offthread(&*guard);
    Some(serialize_preset::<P>(guard.params(), &extra))
}

/// Write `blob` as a native preset container named after `path`'s stem.
/// Returns the preset name written, for resolving its library uri.
fn write_preset_at(path: &std::path::Path, blob: &[u8]) -> Option<String> {
    let name = path.file_stem().map_or_else(
        || "Preset".to_string(),
        |s| s.to_string_lossy().into_owned(),
    );
    let meta = moose_utils::preset::PresetMeta {
        uuid: mint_uuid(),
        name: name.clone(),
        ..Default::default()
    };
    match std::fs::write(path, write_preset_file(&meta, blob)) {
        Ok(()) => {
            vlog!("saved preset -> {}", path.display());
            Some(name)
        }
        Err(e) => {
            eprintln!("failed to write {}: {e}", path.display());
            None
        }
    }
}

/// The library uri of the just-written preset `name`, iff it landed
/// in the user scope (so the menu can select it). A Save As to a
/// path outside the library returns `None` - it's an export, not a
/// library entry.
fn saved_user_uri<P: PluginExport>(name: &str) -> Option<String> {
    store::<P>(None)
        .find(name)
        .filter(|p| p.scope == PresetScope::User)
        .map(|p| p.uri)
}

/// macOS / Windows: native save panel (which confirms overwrites),
/// defaulted to the user library. Returns the saved preset's uri
/// when it landed in the user library.
#[cfg(all(feature = "gui", any(target_os = "macos", target_os = "windows")))]
fn save_as_dialog<P: PluginExport>(
    plugin: &Arc<Mutex<P>>,
    user_root: Option<&std::path::Path>,
) -> Option<String> {
    let blob = snapshot(plugin)?;
    let mut dialog = rfd::FileDialog::new()
        .set_title(format!("Save preset for {}", P::info().name))
        .add_filter("moose preset", &[P::info().preset_extension])
        .set_file_name(format!("Preset.{}", P::info().preset_extension));
    if let Some(dir) = user_root {
        let _ = std::fs::create_dir_all(dir);
        dialog = dialog.set_directory(dir);
    }
    // `save_file` is the OS save panel; it raises its own
    // "replace existing?" confirmation, so no extra dialog here.
    let path = dialog.save_file()?;
    let name = write_preset_at(&path, &blob)?;
    saved_user_uri::<P>(&name)
}

/// Linux / no-gui: no native panel (rfd's Linux backend pulls
/// `wayland-sys`), so write a uniquely-named file into the user
/// library - never overwrites, nothing to confirm. Returns the
/// saved preset's uri.
#[cfg(not(all(feature = "gui", any(target_os = "macos", target_os = "windows"))))]
fn save_as_dialog<P: PluginExport>(
    plugin: &Arc<Mutex<P>>,
    user_root: Option<&std::path::Path>,
) -> Option<String> {
    let blob = snapshot(plugin)?;
    let Some(dir) = user_root else {
        eprintln!("save-as: no user preset directory available");
        return None;
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("save-as: mkdir {}: {e}", dir.display());
        return None;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let path = dir.join(format!("Untitled {ts}.{}", P::info().preset_extension));
    let name = write_preset_at(&path, &blob)?;
    saved_user_uri::<P>(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn controller(labels: &[&str], log: Rc<RefCell<Vec<String>>>) -> PresetController {
        let owned: Vec<String> = labels.iter().map(|l| (*l).to_string()).collect();
        let enumerate = Box::new(move || {
            owned
                .iter()
                .map(|l| PresetMenuEntry {
                    label: l.clone(),
                    uri: format!("moose-preset://v/p/{l}"),
                    name: l.clone(),
                    category: None,
                    editable: false,
                })
                .collect()
        });
        PresetController {
            inner: Rc::new(PresetControllerInner {
                enumerate,
                current: std::cell::RefCell::new(None),
                load: Box::new(move |uri: &str| {
                    log.borrow_mut().push(uri.to_string());
                    true
                }),
                save_meta: Box::new(|_| None),
                save_as: Box::new(|| None),
                extension: moose_utils::preset::PRESET_FILE_EXT,
            }),
        }
    }

    #[test]
    fn load_by_label_loads_and_sets_current() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let c = controller(&["a", "b", "c"], Rc::clone(&log));
        c.load_by_label("b");
        c.load_by_label("nope");
        assert_eq!(*log.borrow(), vec!["moose-preset://v/p/b"]);
        // Stepping from "b" advances to "c".
        c.step(1);
        assert_eq!(log.borrow().last().unwrap(), "moose-preset://v/p/c");
    }

    #[test]
    fn step_wraps_both_directions() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let c = controller(&["a", "b", "c"], Rc::clone(&log));
        c.step(1);
        c.step(1);
        c.step(-1);
        c.step(-1);
        assert_eq!(
            *log.borrow(),
            vec![
                "moose-preset://v/p/a",
                "moose-preset://v/p/b",
                "moose-preset://v/p/a",
                "moose-preset://v/p/c",
            ]
        );
    }

    #[test]
    fn step_on_empty_is_noop() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let c = controller(&[], Rc::clone(&log));
        c.step(1);
        c.step(-1);
        assert!(log.borrow().is_empty());
    }

    struct PresetSyncPlugin {
        params: Arc<moose_params::DynamicParams<0>>,
        meters: Arc<moose_core::meters::MeterStore>,
        snapshots: Arc<moose_core::snapshot::SnapshotSlot>,
        state: Vec<u8>,
        empty_save_state: bool,
    }

    impl moose_core::plugin::PluginRuntime for PresetSyncPlugin {
        type Sample = f32;
        fn info() -> moose_core::info::PluginInfo {
            moose_core::info::PluginInfo {
                name: "PresetSyncTest",
                vendor: "Test",
                url: "",
                version: "0.0.1",
                category: moose_core::info::PluginCategory::Effect,
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: false,
                emits_midi: false,
                midi_input_dialect: moose_core::info::MidiDialect::default(),
                midi_output_dialect: moose_core::info::MidiDialect::default(),
                midi_input_ports: 0,
                midi_output_ports: 0,
                bundle_id: "test.preset.sync",
                vst3_id: "test.preset.sync",
                clap_id: "test.preset.sync",
                fourcc: *b"PrSy",
                au_type: *b"aufx",
                au_manufacturer: *b"Test",
                vst3_subcategory: None,
                preset_user_dir: None,
                preset_extension: "testpreset",
                vst3_name: None,
                clap_name: None,
                au_name: None,
                au3_name: None,
                mute_preview_output: false,
                automation: moose_core::info::Automation::DEFAULT,
                legacy_au_keys: &[],
                legacy_aax_chunks: &[],
            }
        }
        fn bus_layouts() -> Vec<moose_core::bus::BusLayout> {
            vec![moose_core::bus::BusLayout::stereo()]
        }
        fn reset(&mut self, _: &moose_core::config::AudioConfig) {}
        fn process(
            &mut self,
            _buffer: &mut moose_core::buffer::AudioBuffer<f32>,
            _events: &moose_core::events::EventList,
            _ctx: &mut moose_core::process::ProcessContext,
        ) -> moose_core::process::ProcessStatus {
            moose_core::process::ProcessStatus::Normal
        }
        fn save_state(&self) -> Vec<u8> {
            if self.empty_save_state {
                Vec::new()
            } else {
                self.state.clone()
            }
        }
        fn load_state(&mut self, data: &[u8]) -> Result<(), moose_core::state::StateLoadError> {
            self.state = data.to_vec();
            Ok(())
        }
    }

    impl PluginExport for PresetSyncPlugin {
        type Params = moose_params::DynamicParams<0>;
        fn create() -> Self {
            Self {
                params: Arc::new(moose_params::DynamicParams::default()),
                meters: moose_core::meters::MeterStore::new(),
                snapshots: moose_core::snapshot::SnapshotSlot::new(),
                state: b"initial".to_vec(),
                empty_save_state: false,
            }
        }
        fn params(&self) -> &Self::Params {
            &self.params
        }
        fn params_arc(&self) -> Arc<Self::Params> {
            Arc::clone(&self.params)
        }
        fn meter_store(&self) -> Arc<moose_core::meters::MeterStore> {
            Arc::clone(&self.meters)
        }
        fn snapshot_slot(&self) -> Arc<moose_core::snapshot::SnapshotSlot> {
            Arc::clone(&self.snapshots)
        }
    }

    #[test]
    fn load_into_with_state_refreshes_cache_and_clears_sticky_fallback() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = TempDirGuard(
            std::env::temp_dir().join(format!("moose-standalone-preset-sync-{}", mint_uuid())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();

        let plugin = Arc::new(Mutex::new(PresetSyncPlugin::create()));
        let snaps = plugin.lock().unwrap().snapshot_slot();
        let params = plugin.lock().unwrap().params_arc();

        let write_preset = |name: &str, extra: &[u8]| {
            let envelope = serialize_preset::<PresetSyncPlugin>(&*params, extra);
            let meta = moose_utils::preset::PresetMeta {
                uuid: mint_uuid(),
                name: name.to_string(),
                ..Default::default()
            };
            let path = dir.0.join(format!("{name}.testpreset"));
            std::fs::write(&path, write_preset_file(&meta, &envelope)).unwrap();
        };
        write_preset("PresetCustom", b"from-menu-preset");
        write_preset("PresetEmpty", b"");

        let preset_store = store::<PresetSyncPlugin>(Some(&dir.0));
        let (state, worker) = crate::audio::StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(moose_core::wrapper::PanicLatch::new()),
            b"initial".to_vec(),
        )
        .expect("spawn state worker");

        // 1. Native preset load updates StateLoader's cached snapshot even if
        //    the plugin mutex is held immediately afterward.
        assert!(load_into_with_state(
            &preset_store,
            &plugin,
            "PresetCustom",
            Some(&state),
        ));
        {
            let held = plugin.lock().unwrap();
            assert_eq!(state.read_state(&plugin, &snaps), b"from-menu-preset");
            drop(held);
        }

        // 2. Async-publisher plugin with fallback active: loading an empty-extra
        //    preset must clear the fallback so get_state returns empty rather
        //    than sticking on the prior payload.
        plugin.lock().unwrap().empty_save_state = true;
        state.enqueue(b"async-payload".to_vec());
        assert!(state.wait_idle(std::time::Duration::from_secs(2)));
        assert_eq!(state.read_state(&plugin, &snaps), b"async-payload");

        assert!(load_into_with_state(
            &preset_store,
            &plugin,
            "PresetEmpty",
            Some(&state),
        ));
        assert!(
            state.read_state(&plugin, &snaps).is_empty(),
            "loading an empty-state preset must clear fallback_gen"
        );

        state.shutdown();
        worker.join().unwrap();
    }
}
