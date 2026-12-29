//! Factory-preset emission.
//!
//! Reads native containers and the authored `.preset` TOML library
//! (`moose_build::presets`), renders each preset's canonical state
//! envelope once, and re-envelopes it into every format's native
//! preset file during install:
//!
//! - CLAP: `.moosepreset` containers in the bundle (macOS) or a
//!   `<plugin>.presets/` sibling directory (Windows / Linux, where
//!   the `.clap` is a single file). The CLAP wrapper's discovery
//!   provider declares this directory to the host.
//! - VST3: `.vstpreset` files under the OS preset root,
//!   grouped by vendor and plug-in name.
//! - AU v2: `.aupreset` plists under the OS preset location
//!   (`[~]/Library/Audio/Presets/<Vendor>/<Plugin>/`), which Logic
//!   and `GarageBand` walk.
//!
//! The state-envelope hash is derived from the same
//! `moose_build::plugin_id` string `moose::plugin_info!()` bakes into
//! the binary, so emitted blobs load through the exact session-restore
//! path at runtime.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::install_scope::InstallScope;
use crate::util::fs_ctx;
use crate::{Config, PluginDef, Res};
#[cfg(target_os = "macos")]
use crate::{run_sudo, tmp_manifests};
#[cfg(target_os = "macos")]
use std::ffi::OsStr;

// The `.aupreset` emitters only run from the macOS-gated AU install.
use crate::preset_codec::vstpreset_bytes;
#[cfg(target_os = "macos")]
use crate::preset_codec::{aupreset_xml, fourcc_int};
use moose_utils::preset::{PresetMeta, parse_preset_exact, write_preset_file};
use moose_utils::{safe_filename, state};

/// One preset ready for per-format emission.
pub(crate) struct EmittablePreset {
    pub(crate) meta: PresetMeta,
    pub(crate) native: (PathBuf, Vec<u8>),
    // Authored TOML has plain session values. Native patches may require
    // product-specific decoding, so their host payload includes the header.
    host_start: usize,
}

impl EmittablePreset {
    pub(crate) fn host_payload(&self) -> &[u8] {
        &self.native.1[self.host_start..]
    }

    pub(crate) fn display_rel_path(&self, ext: &str) -> PathBuf {
        let name = safe_filename(&self.meta.name);
        let path = &self.native.0;
        if path.components().count() > 2 {
            // Keep distinct banks with the same leaf category and display name.
            return path.with_file_name(format!("{name}.{ext}"));
        }
        Self::rel(&self.meta, &name, ext)
    }

    fn rel(meta: &PresetMeta, file_stem: &str, ext: &str) -> PathBuf {
        let file = format!("{file_stem}.{ext}");
        if meta.category.is_empty() {
            PathBuf::from(file)
        } else {
            PathBuf::from(safe_filename(&meta.category)).join(file)
        }
    }
}

/// A plugin's parsed factory-preset library.
pub(crate) struct FactoryPresets {
    pub(crate) presets: Vec<EmittablePreset>,
}

/// The plugin's authored-library directory (`presets/` next to the
/// crate, or the `[plugin.presets]` `factory_dir` override), whether
/// or not it exists yet. `None` when the crate dir can't be located.
pub(crate) fn authored_presets_dir(root: &Path, p: &PluginDef) -> Option<PathBuf> {
    let manifest = crate::util::locate_plugin_manifest(root, &p.crate_name)?;
    let crate_dir = manifest.parent()?;
    Some(crate_dir.join(authored_presets_rel_dir(p)))
}

fn authored_presets_rel_dir(p: &PluginDef) -> &str {
    p.presets
        .as_ref()
        .map_or("presets", moose_build::PresetsConfig::factory_dir)
}

fn explicit_factory_dir(p: &PluginDef) -> Option<&str> {
    p.presets
        .as_ref()
        .and_then(|c| c.factory_dir.as_deref())
        .filter(|d| !d.is_empty())
}

fn resolve_factory_presets_dir(
    crate_dir: Option<&Path>,
    p: &PluginDef,
) -> Result<Option<PathBuf>, crate::CargoMooseError> {
    let has_explicit_dir = explicit_factory_dir(p).is_some();

    let Some(crate_dir) = crate_dir else {
        if has_explicit_dir {
            return Err(format!(
                "[plugin.presets] factory_dir set for \"{}\" but its crate dir could not be located",
                p.name
            )
            .into());
        }
        return Ok(None);
    };

    let dir = crate_dir.join(authored_presets_rel_dir(p));
    if !dir.is_dir() {
        if has_explicit_dir {
            return Err(format!(
                "[plugin.presets] points at {} but it does not exist",
                dir.display()
            )
            .into());
        }
        return Ok(None);
    }

    Ok(Some(dir))
}

/// Reject an unusable `[plugin.presets]` `user_dir` loudly at tool
/// time. The runtime resolver falls back to the default path
/// silently (it can't error mid-host-scan); the CLI is where the
/// author hears about the mistake.
pub(crate) fn validate_user_dir(p: &PluginDef) -> Res {
    if let Some(raw) = p.presets.as_ref().and_then(|c| c.user_dir.as_deref())
        && moose_core::presets::sanitize_preset_user_dir(raw).is_none()
    {
        return Err(format!(
            "[plugin.presets] user_dir \"{raw}\" is not a usable relative path \
             (needs at least one valid segment; `..` is rejected)"
        )
        .into());
    }
    Ok(())
}

/// Load and canonicalise the plugin's factory presets, stamping
/// missing uuids back into the authored files. Returns `Ok(None)`
/// when the plugin has no preset library: no explicit `factory_dir`
/// in `[plugin.presets]` and no `presets/` directory next to the
/// crate. An explicit `[plugin.presets] factory_dir` pointing at a
/// missing directory is an error.
pub(crate) fn load_factory_presets(
    root: &Path,
    p: &PluginDef,
    config: &Config,
) -> Result<Option<FactoryPresets>, crate::CargoMooseError> {
    validate_user_dir(p)?;
    let crate_dir = crate::util::locate_plugin_manifest(root, &p.crate_name)
        .and_then(|manifest| manifest.parent().map(Path::to_path_buf));

    let Some(dir) = resolve_factory_presets_dir(crate_dir.as_deref(), p)? else {
        return Ok(None);
    };

    let annotations = moose_build::presets::read_param_annotations(
        &crate::param_index::param_index_path(root, p),
    );
    let names = moose_build::presets::ParamNameMap::from_annotations(&annotations);
    let authored = moose_build::presets::read_presets_dir(&dir, true, Some(&names))?;
    let hash = state::hash_plugin_id(&moose_build::plugin_id(&config.vendor.id, &p.bundle_id));
    let extension = moose_build::preset_extension(p);
    let mut fp = FactoryPresets {
        presets: Vec::new(),
    };
    for a in authored {
        let state = a.state_blob(hash);
        let bytes = write_preset_file(&a.meta, &state);
        let path = EmittablePreset::rel(&a.meta, &a.stem, extension);
        fp.presets.push(EmittablePreset {
            meta: a.meta,
            host_start: bytes.len() - state.len(),
            native: (path, bytes),
        });
    }
    if extension != "preset" {
        fp.read_native(&dir, Path::new(""), extension, hash)?;
    }
    // A mixed bank must not overwrite either native or host-facing files.
    let mut paths = HashSet::new();
    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    fp.presets.sort_by(|a, b| a.native.0.cmp(&b.native.0));
    for preset in &fp.presets {
        let path = &preset.native.0;
        if !paths.insert(path.as_os_str().to_ascii_lowercase())
            || !names.insert(
                preset
                    .display_rel_path("vstpreset")
                    .as_os_str()
                    .to_ascii_lowercase(),
            )
            || preset.meta.uuid.trim().is_empty()
            || safe_filename(&preset.meta.name).is_empty()
            || preset.meta.uuid.contains('\0')
            || preset.meta.name.contains('\0')
            || !ids.insert(&preset.meta.uuid)
        {
            return Err(format!("invalid or duplicate factory preset: {}", path.display()).into());
        }
    }
    Ok((!fp.presets.is_empty()).then_some(fp))
}

impl FactoryPresets {
    // Runtime discovery skips corrupt files. Packaging must report them.
    fn read_native(&mut self, root: &Path, relative: &Path, extension: &str, hash: u64) -> Res {
        for entry in std::fs::read_dir(root.join(relative))? {
            let entry = entry?;
            let rel = relative.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(format!("symlink in factory bank: {}", rel.display()).into());
            }
            if kind.is_dir() {
                if rel.components().count() > moose_core::presets::MAX_WALK_DEPTH {
                    return Err(
                        format!("factory bank exceeds discovery depth: {}", rel.display()).into(),
                    );
                }
                self.read_native(root, &rel, extension, hash)?;
            } else if kind.is_file() && rel.extension().is_some_and(|ext| ext == extension) {
                let bytes = std::fs::read(entry.path())?;
                let (mut meta, blob) = parse_preset_exact(&bytes)
                    .ok_or_else(|| format!("invalid preset: {}", entry.path().display()))?;
                if !matches!(state::parse_state(blob, hash), state::StateParse::Ok(_)) {
                    return Err(format!(
                        "invalid or mismatched preset state: {}",
                        entry.path().display()
                    )
                    .into());
                }
                if meta.category.is_empty()
                    && let Some(category) = relative.file_name()
                {
                    meta.category = category.to_string_lossy().into_owned();
                }
                self.presets.push(EmittablePreset {
                    meta,
                    native: (rel, bytes),
                    host_start: 0,
                });
            }
        }
        Ok(())
    }
}

/// Write a preset tree (relative path → bytes) under `dest_root`,
/// staging through a tmp directory + `sudo cp` when the destination
/// is root-owned (macOS system scope).
///
/// `replace` wipes `dest_root` first - right for factory-owned
/// directories inside plugin bundles (a preset deleted from the
/// authored library must not linger across re-installs), wrong for
/// shared locations like `Library/Audio/Presets` where hosts save
/// user presets next to ours.
fn write_tree<'a>(
    files: impl IntoIterator<Item = &'a (PathBuf, Vec<u8>)>,
    dest_root: &Path,
    replace: bool,
    needs_sudo: bool,
    tag: &str,
) -> Res {
    #[cfg(target_os = "macos")]
    if needs_sudo {
        if replace {
            run_sudo("rm", &[OsStr::new("-rf"), dest_root.as_os_str()])?;
        }
        let staging = tmp_manifests().join(format!("presets-{tag}"));
        let _ = std::fs::remove_dir_all(&staging);
        for (rel, bytes) in files {
            let dst = staging.join(rel);
            if let Some(parent) = dst.parent() {
                fs_ctx::create_dir_all(parent)?;
            }
            fs_ctx::write(&dst, bytes)?;
        }
        run_sudo("mkdir", &[OsStr::new("-p"), dest_root.as_os_str()])?;
        // `<staging>/.` copies the staged tree's contents into the
        // existing destination rather than nesting the tmp dir name.
        let staging_contents = staging.join(".");
        run_sudo(
            "cp",
            &[
                OsStr::new("-R"),
                staging_contents.as_os_str(),
                dest_root.as_os_str(),
            ],
        )?;
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (needs_sudo, tag);

    if replace {
        let _ = std::fs::remove_dir_all(dest_root);
    }
    for (rel, bytes) in files {
        let dst = dest_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs_ctx::create_dir_all(parent)?;
        }
        fs_ctx::write(&dst, bytes)?;
    }
    Ok(())
}

/// Emit a tree of native preset containers (`.moosepreset`, or the
/// plugin's `[presets] extension`) under `dest_root`: the CLAP factory
/// location (the wrapper's discovery provider declares it to the host),
/// the AU component's `Contents/Resources/Presets/` (the shim's
/// factory-presets property enumerates it) and the standalone's
/// factory directory.
pub(crate) fn emit_native_preset_tree(
    fp: &FactoryPresets,
    dest_root: &Path,
    needs_sudo: bool,
    tag: &str,
) -> Res {
    let files = fp.presets.iter().map(|pr| &pr.native);
    write_tree(files, dest_root, true, needs_sudo, tag)?;
    crate::log_output(format!(
        "      {} factory presets -> {}",
        fp.presets.len(),
        dest_root.display()
    ));
    Ok(())
}

/// Emit `p`'s factory presets into the location a standalone host at
/// `exec_path` resolves at runtime (`moose_core::presets::factory_path`): `<App>.app/Contents/Resources/Presets`
/// on macOS, a sibling `<bin>.presets/` directory otherwise. No-op
/// when the plugin ships no authored library. Shared by
/// `cargo moose run` (dev loop) and `stage_standalone` (packaging),
/// so the run-staged binary and the installed app find factory
/// presets through the same path - no `--presets-dir` needed.
pub(crate) fn emit_standalone_factory(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    exec_path: &Path,
) -> Res {
    let Some(fp) = load_factory_presets(root, p, config)? else {
        return Ok(());
    };
    let dest = moose_core::presets::factory_path(exec_path)
        .ok_or_else(|| format!("invalid standalone binary path: {}", exec_path.display()))?;
    emit_native_preset_tree(&fp, &dest, false, &format!("{}-standalone", p.bundle_id))
}

/// The VST3 preset payload as `(<Vendor>/<Plugin>/<file>.vstpreset
/// -> bytes)` relative paths, for packaging. Unlike [`emit_vst3_presets`]
/// (which writes straight to the OS preset root), this returns the tree
/// so a platform installer can carry it as its own component / file
/// set and place it at install time - VST3 presets live outside the
/// plugin bundle, so they can't ride inside the staged `.vst3`.
pub(crate) fn vst3_preset_payload(
    fp: &FactoryPresets,
    p: &PluginDef,
    config: &Config,
) -> Vec<(PathBuf, Vec<u8>)> {
    let dir = PathBuf::from(safe_filename(&config.vendor.name)).join(safe_filename(resolved_name(
        p.vst3_name.as_deref(),
        &p.name,
    )));
    let cid = config.vst3_cid(p);
    fp.presets
        .iter()
        .map(|pr| {
            (
                dir.join(pr.display_rel_path("vstpreset")),
                vstpreset_bytes(&cid, pr.host_payload()),
            )
        })
        .collect()
}

/// Emit `.vstpreset` files into the OS preset location hosts scan.
/// The VST3 spec defines no in-bundle preset location; the scanned
/// roots are the per-OS directories [`vst3_presets_root`] resolves.
/// On macOS that tree is shared with `.aupreset` files and host-saved
/// user presets, so emission overwrites its own files and never wipes
/// the directory. Hosts match presets to the plugin via the class ID
/// in the file header; the vendor / plugin directory names follow the
/// reported factory vendor and display name for the spec-defined walk.
pub(crate) fn emit_vst3_presets(
    fp: &FactoryPresets,
    p: &PluginDef,
    config: &Config,
    scope: InstallScope,
) -> Res {
    let Some(presets_root) = vst3_presets_root(scope) else {
        return Err("cannot resolve the VST3 preset directory".into());
    };
    let files = vst3_preset_payload(fp, p, config);
    write_tree(
        &files,
        &presets_root,
        false,
        scope.needs_sudo(),
        &format!("{}-vst3", p.bundle_id),
    )?;
    crate::log_output(format!(
        "      {} factory presets -> {}",
        files.len(),
        presets_root.display()
    ));
    Ok(())
}

/// The OS root directory VST3 hosts walk for presets, per the
/// Steinberg preset-locations spec:
///
/// - macOS: `[~]/Library/Audio/Presets/`
/// - Windows: `Documents\VST3 Presets\` (user) /
///   `%PROGRAMDATA%\VST3 Presets\` (system)
/// - Linux: `~/.vst3/presets/` (installs are always per-user)
fn vst3_presets_root(scope: InstallScope) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        match scope {
            InstallScope::User => crate::dirs::home_dir().map(|h| h.join("Library/Audio/Presets")),
            InstallScope::System => Some(PathBuf::from("/Library/Audio/Presets")),
        }
    }
    #[cfg(target_os = "windows")]
    {
        match scope {
            InstallScope::User => std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("Documents").join("VST3 Presets")),
            InstallScope::System => {
                std::env::var_os("PROGRAMDATA").map(|p| PathBuf::from(p).join("VST3 Presets"))
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = scope;
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".vst3/presets"))
    }
}

/// Per-format display name: the moose.toml override when set, else
/// the plugin name - the same resolution the format wrappers apply
/// at registration, so preset directories match the name hosts
/// group presets under.
pub(crate) fn resolved_name<'a>(name_override: Option<&'a str>, name: &'a str) -> &'a str {
    match name_override {
        Some(n) if !n.is_empty() => n,
        _ => name,
    }
}

/// Emit `.aupreset` plists into the AU preset location
/// (`[~]/Library/Audio/Presets/<Vendor>/<Plugin>/`), which Logic and
/// `GarageBand` walk on AU instantiation. macOS-only, like the AU
/// install itself.
#[cfg(target_os = "macos")]
pub(crate) fn emit_au_presets(
    fp: &FactoryPresets,
    p: &PluginDef,
    config: &Config,
    scope: InstallScope,
) -> Res {
    let presets_root = match scope {
        InstallScope::User => {
            let Some(home) = crate::dirs::home_dir() else {
                return Err("cannot resolve home directory for AU presets".into());
            };
            home.join("Library/Audio/Presets")
        }
        InstallScope::System => PathBuf::from("/Library/Audio/Presets"),
    };
    let dest_root = presets_root
        .join(safe_filename(&config.vendor.name))
        .join(safe_filename(resolved_name(p.au_name.as_deref(), &p.name)));

    let au_type = fourcc_int(p.resolved_au_type())?;
    let subtype = fourcc_int(p.resolved_fourcc())?;
    let manufacturer = fourcc_int(&config.vendor.au_manufacturer)?;

    let files: Vec<_> = fp
        .presets
        .iter()
        .map(|pr| {
            (
                pr.display_rel_path("aupreset"),
                aupreset_xml(
                    au_type,
                    subtype,
                    manufacturer,
                    &pr.meta.name,
                    pr.host_payload(),
                )
                .into_bytes(),
            )
        })
        .collect();
    // Hosts save user presets into the same directory tree - never
    // wipe it, only overwrite our own files.
    write_tree(
        &files,
        &dest_root,
        false,
        scope.needs_sudo(),
        &format!("{}-au", p.bundle_id),
    )?;
    crate::log_output(format!(
        "      {} factory presets -> {}",
        files.len(),
        dest_root.display()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "cargo-moose-presets-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parse_plugin(extra_toml: &str) -> PluginDef {
        let raw = format!(
            r#"
[vendor]
name = "Acme"
id = "com.acme"
url = "https://acme.example"
au_manufacturer = "Acme"

[[plugin]]
name = "Test"
bundle_id = "test"
crate = "test"
category = "effect"
fourcc = "Test"
{extra_toml}
"#
        );
        let cfg: Config = toml::from_str(&raw).unwrap();
        cfg.plugin.into_iter().next().unwrap()
    }

    #[test]
    fn user_dir_and_extension_without_factory_dir_does_not_require_presets_dir() {
        let tmp = TempDir::new("user-only");
        let plugin = parse_plugin(
            r#"
[plugin.presets]
user_dir = "Acme/Test"
extension = "testpreset"
"#,
        );
        assert_eq!(
            resolve_factory_presets_dir(Some(tmp.path()), &plugin).unwrap(),
            None
        );
        assert_eq!(resolve_factory_presets_dir(None, &plugin).unwrap(), None);

        let default_dir = tmp.path().join("presets");
        fs::create_dir(&default_dir).unwrap();
        assert_eq!(
            resolve_factory_presets_dir(Some(tmp.path()), &plugin).unwrap(),
            Some(default_dir)
        );
    }

    #[test]
    fn explicit_factory_dir_errors_when_missing_and_resolves_when_present() {
        let tmp = TempDir::new("explicit");
        let plugin = parse_plugin(
            r#"
[plugin.presets]
factory_dir = "custom_presets"
user_dir = "Acme/Test"
"#,
        );
        let err = resolve_factory_presets_dir(Some(tmp.path()), &plugin).unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
        assert!(resolve_factory_presets_dir(None, &plugin).is_err());

        let custom = tmp.path().join("custom_presets");
        fs::create_dir(&custom).unwrap();
        assert_eq!(
            resolve_factory_presets_dir(Some(tmp.path()), &plugin).unwrap(),
            Some(custom)
        );
    }
}
