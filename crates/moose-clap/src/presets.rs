//! CLAP preset discovery: the `clap_preset_discovery_factory_t`
//! provider hosts use to index this plugin's presets.
//!
//! The provider declares the factory presets shipped inside the
//! installed plugin (written by `cargo moose install`), the per-OS
//! moose user root, and any existing legacy user roots, and parses
//! `.moosepreset` (plus legacy `.trucepreset`) containers on demand
//! when the host crawls them. Loading goes through the
//! `CLAP_EXT_PRESET_LOAD` extension in `lib.rs`, which feeds the
//! embedded state envelope down the same handoff path session restore
//! uses.
//!
//! Everything here runs on the host's scan thread with no plugin
//! instance alive; plugin identity comes from `P::info()`, which is
//! statically reachable.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

use crate::CLAP_VERSION;
use clap_sys::factory::preset_discovery::{
    CLAP_PRESET_DISCOVERY_IS_FACTORY_CONTENT, CLAP_PRESET_DISCOVERY_IS_USER_CONTENT,
    CLAP_PRESET_DISCOVERY_LOCATION_FILE, clap_preset_discovery_factory,
    clap_preset_discovery_filetype, clap_preset_discovery_indexer, clap_preset_discovery_location,
    clap_preset_discovery_location_kind, clap_preset_discovery_metadata_receiver,
    clap_preset_discovery_provider, clap_preset_discovery_provider_descriptor,
};
use clap_sys::universal_plugin_id::clap_universal_plugin_id;

use moose_core::export::PluginExport;
use moose_core::presets::{
    LEGACY_PRESET_FILE_EXT, PresetRef, PresetScope, enumerate_scope_extensions,
    legacy_user_preset_roots, read_preset_ref, user_preset_root,
};
use moose_core::state::shared_plugin_state_hash;
use moose_core::wrapper::run_extern_callback_with;

/// The dylib's own path, captured from `clap_plugin_entry.init`
/// (which the CLAP spec guarantees runs before any `get_factory`
/// call). The factory-preset location is derived from it. One static
/// per shared library matches CLAP's one-entry-per-library model.
static PLUGIN_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Record the plugin path the host passed to `clap_plugin_entry.init`.
///
/// # Safety
///
/// `plugin_path` must be a valid NUL-terminated string or null
/// (tolerated: factory-preset discovery is skipped).
pub unsafe fn set_plugin_path(plugin_path: *const c_char) {
    if plugin_path.is_null() {
        return;
    }
    // SAFETY: `plugin_path` is non-null (checked above) and NUL-terminated per CLAP.
    let path = unsafe { CStr::from_ptr(plugin_path) };
    if let Ok(s) = path.to_str()
        && !s.is_empty()
    {
        let _ = PLUGIN_PATH.set(PathBuf::from(s));
    }
}

/// Where `cargo moose install` put the factory presets, derived from
/// the plugin's own location: inside the bundle on macOS
/// (`<X>.clap/Contents/Resources/Presets/`), a `<stem>.presets/`
/// sibling directory where the `.clap` is a single file.
fn factory_preset_root() -> Option<PathBuf> {
    let plugin_path = PLUGIN_PATH.get()?;
    let root = if plugin_path.is_dir() {
        plugin_path.join("Contents/Resources/Presets")
    } else {
        moose_core::presets::factory_path(plugin_path)?
    };
    root.is_dir().then_some(root)
}

/// Owns the C strings the provider descriptor points into. The
/// strings are heap allocations (stable across moves of the holder),
/// so handing out `desc` pointers from the `OnceLock`-pinned value is
/// sound.
struct ProviderDescHolder {
    _id: CString,
    _name: CString,
    _vendor: CString,
    desc: clap_preset_discovery_provider_descriptor,
}

// SAFETY: the raw pointers inside `desc` reference the owned
// `CString`s above, which are immutable after construction; the
// holder is only ever read once initialized.
unsafe impl Send for ProviderDescHolder {}
// SAFETY: Same as `Send`: the holder is immutable after initialisation and only read.
unsafe impl Sync for ProviderDescHolder {}

/// One per shared library, like every other CLAP static here - a
/// `.clap` ships exactly one plugin type, so the single `OnceLock`
/// never sees a second monomorphization.
static PROVIDER_DESC: OnceLock<ProviderDescHolder> = OnceLock::new();

fn provider_descriptor<P: PluginExport>() -> &'static ProviderDescHolder {
    PROVIDER_DESC.get_or_init(|| {
        let info = P::info();
        let id = CString::new(format!("{}.presets", info.clap_id)).unwrap_or_default();
        let name = CString::new(format!("{} presets", info.name)).unwrap_or_default();
        let vendor = CString::new(info.vendor).unwrap_or_default();
        let desc = clap_preset_discovery_provider_descriptor {
            clap_version: CLAP_VERSION,
            id: id.as_ptr(),
            name: name.as_ptr(),
            vendor: vendor.as_ptr(),
        };
        ProviderDescHolder {
            _id: id,
            _name: name,
            _vendor: vendor,
            desc,
        }
    })
}

/// Build the preset-discovery factory for the export macro's
/// `entry_get_factory`.
#[must_use]
pub fn discovery_factory<P: PluginExport>() -> *const clap_preset_discovery_factory {
    struct Holder<P>(std::marker::PhantomData<P>);
    impl<P: PluginExport> Holder<P> {
        const FACTORY: clap_preset_discovery_factory = clap_preset_discovery_factory {
            count: Some(factory_count),
            get_descriptor: Some(factory_get_descriptor::<P>),
            create: Some(factory_create::<P>),
        };
    }
    &<Holder<P>>::FACTORY
}

unsafe extern "C" fn factory_count(_factory: *const clap_preset_discovery_factory) -> u32 {
    1
}

unsafe extern "C" fn factory_get_descriptor<P: PluginExport>(
    _factory: *const clap_preset_discovery_factory,
    index: u32,
) -> *const clap_preset_discovery_provider_descriptor {
    run_extern_callback_with::<P, *const clap_preset_discovery_provider_descriptor>(
        "CLAP",
        "preset_factory_get_descriptor",
        ptr::null(),
        || {
            if index == 0 {
                &raw const provider_descriptor::<P>().desc
            } else {
                ptr::null()
            }
        },
    )
}

/// Provider instance handed to the host. `provider` must stay the
/// first field: the host's pointer to it is what `destroy` reboxes.
#[repr(C)]
struct ProviderHandle {
    provider: clap_preset_discovery_provider,
    indexer: *const clap_preset_discovery_indexer,
}

unsafe extern "C" fn factory_create<P: PluginExport>(
    _factory: *const clap_preset_discovery_factory,
    indexer: *const clap_preset_discovery_indexer,
    provider_id: *const c_char,
) -> *const clap_preset_discovery_provider {
    run_extern_callback_with::<P, *const clap_preset_discovery_provider>(
        "CLAP",
        "preset_factory_create",
        ptr::null(),
        || {
            if indexer.is_null() || provider_id.is_null() {
                return ptr::null();
            }
            // SAFETY: `provider_id` is non-null (checked above) and NUL-terminated per CLAP.
            let requested = unsafe { CStr::from_ptr(provider_id) };
            let ours = provider_descriptor::<P>();
            // SAFETY: `desc.id` points into the holder's owned CString.
            if requested != unsafe { CStr::from_ptr(ours.desc.id) } {
                return ptr::null();
            }

            let handle = Box::new(ProviderHandle {
                provider: clap_preset_discovery_provider {
                    desc: &raw const ours.desc,
                    provider_data: ptr::null_mut(),
                    init: Some(provider_init::<P>),
                    destroy: Some(provider_destroy),
                    get_metadata: Some(provider_get_metadata::<P>),
                    get_extension: Some(provider_get_extension),
                },
                indexer,
            });
            let raw = Box::into_raw(handle);
            // SAFETY: `raw` is the freshly leaked allocation above.
            unsafe {
                (*raw).provider.provider_data = raw.cast::<c_void>();
            }
            raw.cast::<clap_preset_discovery_provider>()
        },
    )
}

unsafe extern "C" fn provider_init<P: PluginExport>(
    provider: *const clap_preset_discovery_provider,
) -> bool {
    // Declares filetypes/locations through host callbacks and reads
    // `P::info()`; firewall so a panic degrades to "init failed" instead of
    // unwinding across this `extern "C"` boundary and aborting the host.
    run_extern_callback_with::<P, bool>("CLAP", "preset_provider_init", false, || {
        // SAFETY: `provider` is null or the `clap_preset_discovery_provider` we allocated, whose
        // first field is `ProviderHandle`'s; `as_ref` maps null to `None`.
        let Some(handle) = (unsafe { provider.cast::<ProviderHandle>().as_ref() }) else {
            return false;
        };
        // SAFETY: `handle.indexer` is null or the host's indexer, which outlives the provider;
        // `as_ref` maps null to `None`.
        let indexer = unsafe { handle.indexer.as_ref() };
        let Some(indexer) = indexer else {
            return false;
        };

        let info = P::info();
        if let Some(declare_filetype) = indexer.declare_filetype
            && !declare_filetypes(handle.indexer, declare_filetype, info.preset_extension)
        {
            return false;
        }

        let Some(declare_location) = indexer.declare_location else {
            return false;
        };
        // Only existing directories are declared: hosts (clap-validator
        // enforces this) treat a declared location they can't stat as a
        // crawl error, not as "empty". The user root is not created
        // here - it appears when the first user preset is saved
        // (`PresetStore::save` creates it), and hosts pick it up on
        // their next plugin rescan. Same posture as Surge XT's provider.
        //
        // A host rejecting a declaration is not fatal: the remaining
        // locations (and a zero-location provider) are still valid.
        // clap-validator rejects spec-compliant Windows paths outright
        // (it requires a leading '/', while the CLAP header says FILE
        // locations are OS paths where '\' works on Windows), so
        // treating rejection as an init failure would kill the whole
        // provider there.
        if let Some(root) = factory_preset_root() {
            declare_dir(
                handle.indexer,
                declare_location,
                &root,
                c"Factory",
                CLAP_PRESET_DISCOVERY_IS_FACTORY_CONTENT,
            );
        }
        let primary_user_root = user_preset_root(info.vendor, info.name, info.preset_user_dir);
        let legacy_roots = legacy_user_preset_roots(info.vendor, info.name, info.preset_user_dir);
        declare_user_locations(
            handle.indexer,
            declare_location,
            primary_user_root.as_deref(),
            &legacy_roots,
        );
        true
    })
}

fn declare_filetypes(
    indexer: *const clap_preset_discovery_indexer,
    declare_filetype: unsafe extern "C" fn(
        *const clap_preset_discovery_indexer,
        *const clap_preset_discovery_filetype,
    ) -> bool,
    primary_extension: &str,
) -> bool {
    let name = c"moose preset";
    let description = c"moose plugin preset";
    let extension = CString::new(primary_extension).unwrap_or_default();
    let filetype = clap_preset_discovery_filetype {
        name: name.as_ptr(),
        description: description.as_ptr(),
        file_extension: extension.as_ptr(),
    };
    // SAFETY: `indexer` is the live host indexer, and `filetype` and its strings are
    // locals that outlive the call.
    if !unsafe { declare_filetype(indexer, &raw const filetype) } {
        return false;
    }
    if !primary_extension.is_empty()
        && !primary_extension.eq_ignore_ascii_case(LEGACY_PRESET_FILE_EXT)
    {
        let legacy_name = c"moose preset (legacy)";
        let legacy_description = c"legacy trucepreset plugin preset";
        let legacy_extension = CString::new(LEGACY_PRESET_FILE_EXT).unwrap_or_default();
        let legacy_filetype = clap_preset_discovery_filetype {
            name: legacy_name.as_ptr(),
            description: legacy_description.as_ptr(),
            file_extension: legacy_extension.as_ptr(),
        };
        // SAFETY: `indexer` is the live host indexer, and `legacy_filetype` and its
        // strings are locals that outlive the call.
        if !unsafe { declare_filetype(indexer, &raw const legacy_filetype) } {
            return false;
        }
    }
    true
}

fn declare_user_locations(
    indexer: *const clap_preset_discovery_indexer,
    declare_location: unsafe extern "C" fn(
        *const clap_preset_discovery_indexer,
        *const clap_preset_discovery_location,
    ) -> bool,
    primary_root: Option<&Path>,
    legacy_roots: &[PathBuf],
) {
    let mut seen_canonical: Vec<PathBuf> = Vec::new();
    let mut record_if_new = |dir: &Path| -> bool {
        if !dir.is_dir() {
            return false;
        }
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if seen_canonical.contains(&canonical) {
            return false;
        }
        seen_canonical.push(canonical);
        true
    };

    if let Some(root) = primary_root
        && record_if_new(root)
    {
        declare_dir(
            indexer,
            declare_location,
            root,
            c"User",
            CLAP_PRESET_DISCOVERY_IS_USER_CONTENT,
        );
    }

    let mut legacy_index = 0usize;
    for legacy_root in legacy_roots {
        if !record_if_new(legacy_root) {
            continue;
        }
        legacy_index += 1;
        let label = if legacy_index == 1 {
            CString::new("User (legacy)").expect("static ASCII label has no NUL")
        } else {
            CString::new(format!("User (legacy {legacy_index})")).expect("ASCII label has no NUL")
        };
        declare_dir(
            indexer,
            declare_location,
            legacy_root,
            &label,
            CLAP_PRESET_DISCOVERY_IS_USER_CONTENT,
        );
    }
}

fn discovery_extensions(primary_extension: &str) -> Vec<&str> {
    let mut extensions = Vec::with_capacity(2);
    if !primary_extension.is_empty() {
        extensions.push(primary_extension);
    }
    if !primary_extension.eq_ignore_ascii_case(LEGACY_PRESET_FILE_EXT) {
        extensions.push(LEGACY_PRESET_FILE_EXT);
    }
    extensions
}

fn declare_dir(
    indexer: *const clap_preset_discovery_indexer,
    declare_location: unsafe extern "C" fn(
        *const clap_preset_discovery_indexer,
        *const clap_preset_discovery_location,
    ) -> bool,
    dir: &Path,
    name: &CStr,
    flags: u32,
) -> bool {
    let Some(path) = dir.to_str() else {
        return false;
    };
    let Ok(location) = CString::new(path) else {
        return false;
    };
    let loc = clap_preset_discovery_location {
        flags,
        name: name.as_ptr(),
        kind: CLAP_PRESET_DISCOVERY_LOCATION_FILE,
        location: location.as_ptr(),
    };
    // SAFETY: `indexer` is the live host indexer, and `loc` and its strings are locals that outlive
    // the call.
    unsafe { declare_location(indexer, &raw const loc) }
}

unsafe extern "C" fn provider_destroy(provider: *const clap_preset_discovery_provider) {
    if !provider.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `provider` is the `Box<ProviderHandle>` leaked in
            // `factory_create` (provider is the first, repr(C) field).
            drop(unsafe { Box::from_raw(provider.cast_mut().cast::<ProviderHandle>()) });
        }));
    }
}

unsafe extern "C" fn provider_get_extension(
    _provider: *const clap_preset_discovery_provider,
    _extension_id: *const c_char,
) -> *const c_void {
    ptr::null()
}

unsafe extern "C" fn provider_get_metadata<P: PluginExport>(
    _provider: *const clap_preset_discovery_provider,
    location_kind: clap_preset_discovery_location_kind,
    location: *const c_char,
    metadata_receiver: *const clap_preset_discovery_metadata_receiver,
) -> bool {
    // Parses attacker-controllable on-disk preset files (a malformed
    // preset file dropped into the user preset dir) and runs `P::info()`;
    // firewall so one bad file during a rescan degrades to "crawl failed"
    // instead of aborting the host across this `extern "C"` boundary.
    run_extern_callback_with::<P, bool>("CLAP", "preset_get_metadata", false, || {
        if location_kind != CLAP_PRESET_DISCOVERY_LOCATION_FILE
            || location.is_null()
            || metadata_receiver.is_null()
        {
            return false;
        }
        // SAFETY: `location` is non-null (checked above) and NUL-terminated per CLAP.
        let Ok(location) = (unsafe { CStr::from_ptr(location) }).to_str() else {
            return false;
        };
        let path = Path::new(location);
        // SAFETY: `metadata_receiver` is non-null (checked above) and live for this call.
        let receiver = unsafe { &*metadata_receiver };
        if receiver.begin_preset.is_none() {
            return false;
        }
        let info = P::info();

        // A directory is a multi-preset location. Its load keys must
        // round-trip through from_location, even after files are renamed.
        if path.is_dir() {
            for preset in directory_presets::<P>(path) {
                let Ok(key) = CString::new(preset.uuid.as_str()) else {
                    continue;
                };
                if !report_preset::<P>(receiver, metadata_receiver, &preset, Some(&key)) {
                    break;
                }
            }
            return true;
        }

        // A file we skip - foreign payload (another plugin's export, a
        // pre-identity-change save), corrupt, or not a preset at all - is
        // "successfully crawled, nothing to declare": return true without
        // reporting. `false` means the crawl itself errored, and hosts
        // (and clap-validator) fail the whole location on it.
        let Some(preset) = read_preset_ref(
            path.parent(),
            path,
            PresetScope::User,
            info.vendor,
            info.name,
            shared_plugin_state_hash(&info),
        ) else {
            return true;
        };
        report_preset::<P>(receiver, metadata_receiver, &preset, None);
        true
    })
}

pub(crate) fn directory_presets<P: PluginExport>(path: &Path) -> impl Iterator<Item = PresetRef> {
    let info = P::info();
    let scope = if factory_preset_root().is_some_and(|f| path.starts_with(f)) {
        PresetScope::Factory
    } else {
        PresetScope::User
    };
    let mut seen = std::collections::HashSet::new();
    enumerate_scope_extensions(
        path,
        scope,
        info.vendor,
        info.name,
        shared_plugin_state_hash(&info),
        &discovery_extensions(info.preset_extension),
    )
    .into_iter()
    .filter(move |p| !p.uuid.is_empty() && seen.insert(p.uuid.clone()))
}

/// False means the receiver requested an immediate stop.
fn report_preset<P: PluginExport>(
    receiver: &clap_preset_discovery_metadata_receiver,
    receiver_ptr: *const clap_preset_discovery_metadata_receiver,
    preset: &PresetRef,
    key: Option<&CStr>,
) -> bool {
    let Some(begin_preset) = receiver.begin_preset else {
        return false;
    };
    let Ok(name) = CString::new(preset.name.as_str()) else {
        return true; // skip this preset, keep scanning
    };
    let load_key = key.map_or(ptr::null(), CStr::as_ptr);
    // SAFETY: the receiver and strings live across this call. A standalone
    // file contains exactly one preset, so its key is null.
    if !unsafe { begin_preset(receiver_ptr, name.as_ptr(), load_key) } {
        return false;
    }

    if let Some(add_plugin_id) = receiver.add_plugin_id {
        let info = P::info();
        if let Ok(id) = CString::new(info.clap_id) {
            let universal = clap_universal_plugin_id {
                abi: c"clap".as_ptr(),
                id: id.as_ptr(),
            };
            // SAFETY: `receiver_ptr` is the live receiver, and `universal` and its strings are
            // locals that outlive the call.
            unsafe { add_plugin_id(receiver_ptr, &raw const universal) };
        }
    }
    if let (Some(add_creator), Some(author)) = (receiver.add_creator, preset.author.as_deref())
        && let Ok(author) = CString::new(author)
    {
        // SAFETY: `receiver_ptr` is the live receiver, and `author` outlives the call.
        unsafe { add_creator(receiver_ptr, author.as_ptr()) };
    }
    if let (Some(set_description), Some(comment)) =
        (receiver.set_description, preset.comment.as_deref())
        && let Ok(comment) = CString::new(comment)
    {
        // SAFETY: `receiver_ptr` is the live receiver, and `comment` outlives the call.
        unsafe { set_description(receiver_ptr, comment.as_ptr()) };
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;

    use crate::host_value_fixture::{TestParams, TestPlugin};
    use moose_core::EventList;
    use moose_core::buffer::AudioBuffer;
    use moose_core::config::AudioConfig;
    use moose_core::info::PluginInfo;
    use moose_core::meters::MeterStore;
    use moose_core::plugin::PluginRuntime;
    use moose_core::presets::{PRESET_FILE_EXT, PresetMeta, write_preset_file};
    use moose_core::process::{ProcessContext, ProcessStatus};
    use moose_core::snapshot::SnapshotSlot;
    use moose_core::state::serialize_state;

    struct DiscoveryTestPlugin(TestPlugin);

    impl PluginExport for DiscoveryTestPlugin {
        type Params = TestParams;
        fn create() -> Self {
            Self(TestPlugin::create())
        }
        fn params(&self) -> &TestParams {
            self.0.params()
        }
        fn params_arc(&self) -> Arc<TestParams> {
            self.0.params_arc()
        }
        fn meter_store(&self) -> Arc<MeterStore> {
            self.0.meter_store()
        }
        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            self.0.snapshot_slot()
        }
    }

    impl PluginRuntime for DiscoveryTestPlugin {
        type Sample = f32;
        fn info() -> PluginInfo {
            let mut info = TestPlugin::info();
            info.preset_extension = PRESET_FILE_EXT;
            info
        }
        fn reset(&mut self, config: &AudioConfig) {
            self.0.reset(config);
        }
        fn process(
            &mut self,
            buffer: &mut AudioBuffer<'_, f32>,
            events: &EventList,
            ctx: &mut ProcessContext<'_>,
        ) -> ProcessStatus {
            self.0.process(buffer, events, ctx)
        }
    }

    struct RecordedIndexer {
        filetypes: RefCell<Vec<String>>,
        locations: RefCell<Vec<(String, PathBuf)>>,
    }

    unsafe extern "C" fn record_filetype(
        indexer: *const clap_preset_discovery_indexer,
        ft: *const clap_preset_discovery_filetype,
    ) -> bool {
        // SAFETY: Test passes a valid `clap_preset_discovery_indexer` whose `indexer_data`
        // points to our local `RecordedIndexer`, and `ft` is valid for the duration of the call.
        let rec = unsafe { &*(*indexer).indexer_data.cast::<RecordedIndexer>() };
        // SAFETY: `file_extension` is a valid NUL-terminated C string from `declare_filetypes`.
        let ext = unsafe { CStr::from_ptr((*ft).file_extension) }
            .to_string_lossy()
            .into_owned();
        rec.filetypes.borrow_mut().push(ext);
        true
    }

    unsafe extern "C" fn record_location(
        indexer: *const clap_preset_discovery_indexer,
        loc: *const clap_preset_discovery_location,
    ) -> bool {
        // SAFETY: Test passes a valid `clap_preset_discovery_indexer` whose `indexer_data`
        // points to our local `RecordedIndexer`, and `loc` is valid for the duration of the call.
        let rec = unsafe { &*(*indexer).indexer_data.cast::<RecordedIndexer>() };
        // SAFETY: `name` and `location` are valid NUL-terminated C strings from `declare_dir`.
        let name = unsafe { CStr::from_ptr((*loc).name) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: see above.
        let path = unsafe { CStr::from_ptr((*loc).location) }
            .to_string_lossy()
            .into_owned();
        rec.locations.borrow_mut().push((name, PathBuf::from(path)));
        true
    }

    fn make_indexer(rec: &RecordedIndexer) -> clap_preset_discovery_indexer {
        clap_preset_discovery_indexer {
            clap_version: CLAP_VERSION,
            name: c"test".as_ptr(),
            vendor: c"test".as_ptr(),
            url: c"".as_ptr(),
            version: c"0".as_ptr(),
            indexer_data: ptr::from_ref(rec).cast_mut().cast::<c_void>(),
            declare_filetype: Some(record_filetype),
            declare_location: Some(record_location),
            declare_soundpack: None,
            get_extension: None,
        }
    }

    #[test]
    fn declare_filetype_deduplicates_legacy_case_variants_and_empty_wildcard() {
        let cases: &[(&str, &[&str])] = &[
            (PRESET_FILE_EXT, &[PRESET_FILE_EXT, LEGACY_PRESET_FILE_EXT]),
            (LEGACY_PRESET_FILE_EXT, &[LEGACY_PRESET_FILE_EXT]),
            ("TRUCEPRESET", &["TRUCEPRESET"]),
            ("custom", &["custom", LEGACY_PRESET_FILE_EXT]),
            ("", &[""]),
        ];
        for &(primary, expected) in cases {
            let rec = RecordedIndexer {
                filetypes: RefCell::new(Vec::new()),
                locations: RefCell::new(Vec::new()),
            };
            let indexer = make_indexer(&rec);
            assert!(declare_filetypes(
                &raw const indexer,
                record_filetype,
                primary
            ));
            assert_eq!(
                *rec.filetypes.borrow(),
                expected
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>(),
                "primary={primary:?}"
            );
        }

        // Also verify `discovery_extensions` omits empty primary extension.
        assert_eq!(discovery_extensions(""), vec![LEGACY_PRESET_FILE_EXT]);
        assert_eq!(discovery_extensions("TRUCEPRESET"), vec!["TRUCEPRESET"]);
        assert_eq!(
            discovery_extensions(PRESET_FILE_EXT),
            vec![PRESET_FILE_EXT, LEGACY_PRESET_FILE_EXT]
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O")]
    fn declare_user_locations_deduplicates_canonical_paths_and_disambiguates_labels() {
        let base =
            std::env::temp_dir().join(format!("moose_clap_loc_dedup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let primary = base.join("primary");
        let legacy1 = base.join("legacy1");
        let legacy2 = base.join("legacy2");
        let missing = base.join("does_not_exist");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&legacy1).unwrap();
        std::fs::create_dir_all(&legacy2).unwrap();

        #[cfg(unix)]
        let mut legacy_list = {
            let symlink_to_primary = base.join("symlink_primary");
            let symlink_to_legacy1 = base.join("symlink_legacy1");
            std::os::unix::fs::symlink(&primary, &symlink_to_primary).unwrap();
            std::os::unix::fs::symlink(&legacy1, &symlink_to_legacy1).unwrap();
            vec![
                symlink_to_primary,
                missing,
                legacy1.clone(),
                symlink_to_legacy1,
                legacy2.clone(),
            ]
        };
        #[cfg(not(unix))]
        let mut legacy_list = vec![primary.clone(), missing, legacy1.clone(), legacy2.clone()];
        // Redundant non-canonical path pointing at legacy1.
        legacy_list.push(legacy1.join("."));

        let rec = RecordedIndexer {
            filetypes: RefCell::new(Vec::new()),
            locations: RefCell::new(Vec::new()),
        };
        let indexer = make_indexer(&rec);
        declare_user_locations(
            &raw const indexer,
            record_location,
            Some(&primary),
            &legacy_list,
        );

        let locs = rec.locations.borrow();
        assert_eq!(
            locs.len(),
            3,
            "expected primary + 2 distinct legacy roots: {locs:?}"
        );
        assert_eq!(locs[0].0, "User");
        assert_eq!(locs[1].0, "User (legacy)");
        assert_eq!(locs[2].0, "User (legacy 2)");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O")]
    fn provider_get_metadata_directory_crawl_deduplicates_primary_over_legacy_by_uuid() {
        unsafe extern "C" fn on_begin_preset(
            receiver: *const clap_preset_discovery_metadata_receiver,
            name: *const c_char,
            load_key: *const c_char,
        ) -> bool {
            // SAFETY: `receiver_data` points to `captured`, and `name`/`load_key` are C strings.
            let log = unsafe {
                &*(*receiver)
                    .receiver_data
                    .cast::<RefCell<Vec<(String, String)>>>()
            };
            // SAFETY: see above.
            let name = unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: see above.
            let key = unsafe { CStr::from_ptr(load_key) }
                .to_string_lossy()
                .into_owned();
            log.borrow_mut().push((name, key));
            true
        }

        let dir =
            std::env::temp_dir().join(format!("moose_clap_crawl_dedup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let info = DiscoveryTestPlugin::info();
        let hash = shared_plugin_state_hash(&info);
        let blob = serialize_state(hash, &[], &[], b"", &[]);

        // Same UUID in both `.moosepreset` and `.trucepreset` (choose filenames so
        // `.trucepreset` sorts earlier alphabetically; primary ext must still win).
        let write = |filename: &str, uuid: &str, name: &str| {
            let meta = PresetMeta {
                uuid: uuid.into(),
                name: name.into(),
                ..PresetMeta::default()
            };
            std::fs::write(dir.join(filename), write_preset_file(&meta, &blob)).unwrap();
        };
        write("aaa.trucepreset", "u-dup", "Legacy Copy");
        write("zzz.moosepreset", "u-dup", "Primary Copy");
        write("only-legacy.trucepreset", "u-only-leg", "Legacy Only");

        let captured: RefCell<Vec<(String, String)>> = RefCell::new(Vec::new());
        let receiver = clap_preset_discovery_metadata_receiver {
            receiver_data: ptr::from_ref(&captured).cast_mut().cast::<c_void>(),
            on_error: None,
            begin_preset: Some(on_begin_preset),
            add_plugin_id: None,
            set_soundpack_id: None,
            set_flags: None,
            add_creator: None,
            set_description: None,
            set_timestamps: None,
            add_feature: None,
            add_extra_info: None,
        };

        let dir_c = CString::new(dir.to_str().unwrap()).unwrap();
        // SAFETY: `receiver` and `dir_c` are valid locals for the duration of the call;
        // `provider` is unused by `provider_get_metadata`.
        let ok = unsafe {
            provider_get_metadata::<DiscoveryTestPlugin>(
                ptr::null(),
                CLAP_PRESET_DISCOVERY_LOCATION_FILE,
                dir_c.as_ptr(),
                &raw const receiver,
            )
        };
        assert!(ok);
        assert_eq!(
            *captured.borrow(),
            vec![
                ("Primary Copy".to_string(), "u-dup".to_string()),
                ("Legacy Only".to_string(), "u-only-leg".to_string()),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
