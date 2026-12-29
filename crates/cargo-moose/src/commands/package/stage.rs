//! Format-specific staging: copy the built dylib into a bundle layout,
//! write the per-format Info.plist, and codesign.

#[cfg(target_os = "macos")]
use super::PkgFormat;
use crate::commands::install::presets;
#[cfg(target_os = "macos")]
use crate::install_scope::PkgScope;
use crate::preset_codec::xml_escape;
use crate::{Config, PluginDef, Res};
#[cfg(target_os = "macos")]
use crate::{MacosPackagingConfig, codesign_bundle, copy_dir_recursive};
#[cfg(target_os = "macos")]
use std::fmt::Write;
use std::fs;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;

/// Build a standalone pkg component for an out-of-bundle preset
/// payload: stage `payload` (relative path -> bytes) under a private
/// pkgroot, then `pkgbuild` it with `install_location` as the target.
/// Used for VST3 presets, which install to the OS preset folder rather
/// than the plugin bundle. Produces `<file_stem>-<label>.pkg` in
/// `components_dir`. No `--scripts`: the preset dir is shared with
/// user / host presets, so the component only adds its own files (BOM
/// removal on upgrade leaves user presets untouched) and never wipes.
#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_preset_component(
    staging: &Path,
    components_dir: &Path,
    file_stem: &str,
    pkg_id: &str,
    label: &str,
    install_location: &str,
    version: &str,
    payload: &[(PathBuf, Vec<u8>)],
) -> Res {
    let root = staging.join(format!("_presetroot_{label}"));
    let _ = fs::remove_dir_all(&root);
    for (rel, bytes) in payload {
        let dst = root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dst, bytes)?;
    }
    let component_pkg = components_dir.join(format!("{file_stem}-{label}.pkg"));
    let status = Command::new("pkgbuild")
        .args([
            "--root",
            root.to_str().unwrap(),
            "--install-location",
            install_location,
            "--identifier",
            pkg_id,
            "--version",
            version,
            "--ownership",
            "preserve",
            component_pkg.to_str().unwrap(),
        ])
        .status()?;
    if !status.success() {
        return Err(format!("pkgbuild failed for {file_stem} {label}").into());
    }
    Ok(())
}

/// Stage a CLAP bundle into the staging directory. `target` selects
/// which `target/<triple>/release/` to read from (`None` = host's
/// `target/release/`).
///
/// macOS uses the loadable-bundle layout that hosts like Bitwig expect
/// (`{name}.clap/Contents/MacOS/<name>` + `Info.plist`). Linux and
/// Windows keep the flat `.so` / `.dll` renamed `.clap`.
pub(crate) fn stage_clap(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    staging: &Path,
    identity: &str,
    target: Option<&str>,
) -> Res {
    // Branch on the *target* OS, not the host: macOS ships an
    // `MH_BUNDLE` `.clap` directory, Linux / Windows a single-file
    // `.clap` (the cdylib renamed). A cross build must lay out the
    // target's shape, not the host's.
    let triple = target.unwrap_or_else(|| moose_build::host_triple());
    let bundle = staging.join(format!("{}.clap", p.file_stem()));
    if crate::target_os_of(triple) == "macos" {
        stage_clap_macos(root, p, config, &bundle, identity, target)
    } else {
        stage_clap_shared_lib(root, p, config, staging, &bundle, target)
    }
}

/// Return Apple's period-separated numeric core (`MAJOR.MINOR.PATCH`) for
/// `CFBundleVersion` by stripping any `-prerelease` or `+build` suffix, while
/// `CFBundleShortVersionString` retains the full `SemVer` string.
fn cf_bundle_version(version: &str) -> &str {
    version.split(['-', '+']).next().unwrap_or(version)
}

/// Render the `pkgbuild --component-plist` manifest for a native macOS bundle.
///
/// Sets `BundleIsRelocatable = false` (so Installer always writes to the
/// declared `install_location` instead of relocating into a build tree) and
/// `BundleIsVersionChecked = false` (so installing a real `0.x` bundle over a
/// legacy `"1"` / `"1.0"` install is never skipped as a downgrade after
/// `preinstall` has removed the prior bundle).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_pkgbuild_component_plist(bundle_name: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<array>
    <dict>
        <key>RootRelativeBundlePath</key>
        <string>{bundle_name_escaped}</string>
        <key>BundleIsRelocatable</key>
        <false/>
        <key>BundleIsVersionChecked</key>
        <false/>
        <key>BundleHasStrictIdentifier</key>
        <true/>
        <key>BundleOverwriteAction</key>
        <string>upgrade</string>
    </dict>
</array>
</plist>
"#,
        bundle_name_escaped = xml_escape(bundle_name),
    )
}

/// Render `Contents/Info.plist` for a macOS CLAP or VST3 bundle, stamping the
/// plugin's full `SemVer` into `CFBundleShortVersionString` and its numeric
/// `MAJOR.MINOR.PATCH` core into `CFBundleVersion`.
pub(crate) fn render_bundle_info_plist(
    p: &PluginDef,
    config: &Config,
    exec_name: &str,
    version: &str,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>{exec_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{vendor_id}.{bundle_id}</string>
    <key>CFBundleName</key>
    <string>{display_name}</string>
    <key>CFBundlePackageType</key>
    <string>BNDL</string>
    <key>CFBundleShortVersionString</key>
    <string>{short_version}</string>
    <key>CFBundleVersion</key>
    <string>{bundle_version}</string>
</dict>
</plist>"#,
        display_name = xml_escape(&p.name),
        bundle_id = xml_escape(&p.bundle_id),
        vendor_id = xml_escape(&config.vendor.id),
        exec_name = xml_escape(exec_name),
        short_version = xml_escape(version),
        bundle_version = xml_escape(cf_bundle_version(version)),
    )
}

/// Render `Contents/Info.plist` for a macOS AU v2 `.component` bundle,
/// stamping `CFBundleShortVersionString` (full `SemVer`), `CFBundleVersion`
/// (numeric `MAJOR.MINOR.PATCH` core), and the checked 32-bit packed
/// `AudioComponents[0].version` integer.
///
/// # Errors
///
/// Returns `Err` when `version` is malformed or overflows AU's 16/8/8-bit
/// packed bounds (`major <= 65535`, `minor <= 255`, `patch <= 255`).
pub(crate) fn render_au2_info_plist(
    p: &PluginDef,
    config: &Config,
    exec_name: &str,
    version: &str,
) -> Result<String, crate::CargoMooseError> {
    let packed_version = moose_utils::version::try_pack_semver(version)
        .map_err(|err| format!("invalid AU v2 version {version:?} for `{}`: {err}", p.name))?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>{exec_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{vendor_id}.{bundle_id}.component</string>
    <key>CFBundleName</key>
    <string>{display_name}</string>
    <key>CFBundlePackageType</key>
    <string>BNDL</string>
    <key>CFBundleShortVersionString</key>
    <string>{short_version}</string>
    <key>CFBundleVersion</key>
    <string>{bundle_version}</string>
    <key>AudioComponents</key>
    <array>
        <dict>
            <key>type</key>
            <string>{au_type}</string>
            <key>subtype</key>
            <string>{au_subtype}</string>
            <key>manufacturer</key>
            <string>{au_mfr}</string>
            <key>name</key>
            <string>{vendor}: {display_name}</string>
            <key>description</key>
            <string>{display_name}</string>
            <key>version</key>
            <integer>{packed_version}</integer>
            <key>factoryFunction</key>
            <string>MooseAUFactory</string>
            <key>sandboxSafe</key>
            <true/>
            <key>tags</key>
            <array>
                <string>{au_tag}</string>
            </array>
        </dict>
    </array>
</dict>
</plist>"#,
        display_name = xml_escape(&p.name),
        bundle_id = xml_escape(&p.bundle_id),
        vendor_id = xml_escape(&config.vendor.id),
        vendor = xml_escape(&config.vendor.name),
        au_type = xml_escape(p.resolved_au_type()),
        au_subtype = xml_escape(p.resolved_fourcc()),
        au_mfr = xml_escape(&config.vendor.au_manufacturer),
        au_tag = xml_escape(&p.au_tag),
        exec_name = xml_escape(exec_name),
        short_version = xml_escape(version),
        bundle_version = xml_escape(cf_bundle_version(version)),
    ))
}

#[derive(Clone, Copy)]
enum MacosBundlePlist {
    Standard,
    Au2,
}

/// Shared macOS bundle staging sequence: verify the built binary exists,
/// render and write `Contents/Info.plist`, copy the binary into
/// `Contents/MacOS/<exec_name>`, run the format-specific sealed-resources
/// step, then codesign last (or note an unsigned cross-build off macOS).
#[allow(clippy::too_many_arguments)]
fn stage_macos_bundle(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    dylib: &Path,
    bundle: &Path,
    plist_kind: MacosBundlePlist,
    identity: Option<&str>,
    stage_resources: impl FnOnce(&Path, &str) -> Res,
) -> Res {
    if !dylib.exists() {
        return Err(format!("Missing: {}", dylib.display()).into());
    }
    let version = crate::resolve_plugin_version(root, p)?;
    let exec_name = p.file_stem();
    let plist = match plist_kind {
        MacosBundlePlist::Standard => render_bundle_info_plist(p, config, &exec_name, &version),
        MacosBundlePlist::Au2 => render_au2_info_plist(p, config, &exec_name, &version)?,
    };
    let macos_dir = bundle.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir)?;
    let exec_dst = macos_dir.join(&exec_name);
    fs::copy(dylib, &exec_dst)?;
    fs::write(bundle.join("Contents/Info.plist"), &plist)?;
    stage_resources(&exec_dst, &exec_name)?;
    #[cfg(target_os = "macos")]
    {
        let owned;
        let id = if let Some(id) = identity {
            id
        } else {
            owned = crate::application_identity();
            &owned
        };
        codesign_bundle(bundle.to_str().unwrap(), id, false)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = identity;
        crate::vprintln!(
            "  Note: cross-built macOS bundle is unsigned; sign on macOS before distribution"
        );
    }
    Ok(())
}

/// Emit factory presets into a macOS bundle's sealed `Contents/Resources/Presets`
/// directory (called before codesigning so the signature covers them).
fn emit_macos_bundle_presets(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    bundle: &Path,
    tag_suffix: &str,
) -> Res {
    if let Some(fp) = presets::load_factory_presets(root, p, config)? {
        presets::emit_native_preset_tree(
            &fp,
            &bundle.join("Contents/Resources/Presets"),
            false,
            &format!("{}-{tag_suffix}", p.bundle_id),
        )?;
    }
    Ok(())
}

/// macOS `.clap`: an `MH_BUNDLE` under `Contents/MacOS` + plist + sealed
/// factory presets + codesign (skipped on cross-host builds, which emit an
/// unsigned bundle ready to sign on macOS).
fn stage_clap_macos(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    bundle: &Path,
    identity: &str,
    target: Option<&str>,
) -> Res {
    let dylib = crate::release_bundle_bin_for_target(root, &p.dylib_stem(), "_clap", target);
    stage_macos_bundle(
        root,
        p,
        config,
        &dylib,
        bundle,
        MacosBundlePlist::Standard,
        Some(identity),
        |_, _| emit_macos_bundle_presets(root, p, config, bundle, "clap"),
    )
}

/// Single-file `.clap` for Linux / Windows: the cdylib renamed to
/// `<name>.clap`, with factory presets in a `<name>.presets/` sibling
/// where the discovery provider looks. No codesign (not a macOS
/// bundle), so it runs on any build host - including a macOS cross build.
fn stage_clap_shared_lib(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    staging: &Path,
    bundle: &Path,
    target: Option<&str>,
) -> Res {
    let dylib = crate::release_lib_for_target(root, &format!("{}_clap", p.dylib_stem()), target);
    if !dylib.exists() {
        return Err(format!("Missing: {}", dylib.display()).into());
    }
    fs::copy(&dylib, bundle)?;
    if let Some(fp) = presets::load_factory_presets(root, p, config)? {
        presets::emit_native_preset_tree(
            &fp,
            &staging.join(format!("{}.presets", p.file_stem())),
            false,
            &format!("{}-clap", p.bundle_id),
        )?;
    }
    Ok(())
}

/// Stage a VST3 bundle into the staging directory. `target` selects
/// which `target/<triple>/release/` to read from (`None` = host's
/// `target/release/`) and also drives the VST3 inner-arch subdir
/// (`Contents/x86_64-linux/`, `Contents/aarch64-linux/`, etc.).
pub(crate) fn stage_vst3(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    staging: &Path,
    target: Option<&str>,
) -> Res {
    // VST3 bundle layout is platform-specific (Steinberg "Bundle Locations"):
    //   macOS:   Contents/MacOS/<name>             (Mach-O, no extension)
    //   Linux:   Contents/<arch>-linux/<name>.so   (ELF, .so)
    //   Windows: Contents/<arch>-win/<name>.vst3   (PE, .vst3)
    // Branch on the *target* OS, not the host, so a cross build lays out
    // the bundle for where it will load.
    let triple = target.unwrap_or_else(|| moose_build::host_triple());
    let bundle = staging.join(format!("{}.vst3", p.file_stem()));
    if crate::target_os_of(triple) == "macos" {
        stage_vst3_macos(root, p, config, &bundle, target)
    } else {
        stage_vst3_shared_lib(root, p, &bundle, triple, target)
    }
}

/// macOS `.vst3`: an `MH_BUNDLE` under `Contents/MacOS` + plist +
/// codesign (skipped on cross-host builds, which emit an unsigned bundle
/// ready to sign on macOS).
fn stage_vst3_macos(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    bundle: &Path,
    target: Option<&str>,
) -> Res {
    let dylib = crate::release_bundle_bin_for_target(root, &p.dylib_stem(), "_vst3", target);
    stage_macos_bundle(
        root,
        p,
        config,
        &dylib,
        bundle,
        MacosBundlePlist::Standard,
        None,
        |exec_dst, exec_name| {
            // Before signing: the seal covers Contents/Resources. Only a native
            // macOS host-arch binary can be dlopened to query moduleinfo.json.
            let host_arch =
                cfg!(target_os = "macos") && target.is_none_or(|t| t == moose_build::host_triple());
            if let Some(json) = crate::vst3_moduleinfo::generate(exec_dst, exec_name, host_arch) {
                crate::vst3_moduleinfo::write(bundle, &json)?;
            }
            Ok(())
        },
    )
}

/// Linux / Windows `.vst3`: the cdylib into
/// `Contents/<arch>-{linux,win}/<name>.{so,vst3}` per the SDK "Bundle
/// Locations" spec. No macOS host tools, so it runs on any build host.
fn stage_vst3_shared_lib(
    root: &Path,
    p: &PluginDef,
    bundle: &Path,
    triple: &str,
    target: Option<&str>,
) -> Res {
    let dylib = crate::release_lib_for_target(root, &format!("{}_vst3", p.dylib_stem()), target);
    if !dylib.exists() {
        return Err(format!("Missing: {}", dylib.display()).into());
    }
    let arch_dir = bundle.join("Contents").join(vst3_arch_subdir(triple));
    fs::create_dir_all(&arch_dir)?;
    let inner_filename = format!("{}.{}", p.file_stem(), vst3_inner_extension(triple));
    let inner = arch_dir.join(inner_filename);
    fs::copy(&dylib, &inner)?;
    let host_arch = triple == moose_build::host_triple();
    if let Some(json) = crate::vst3_moduleinfo::generate(&inner, &p.file_stem(), host_arch) {
        crate::vst3_moduleinfo::write(bundle, &json)?;
    }
    Ok(())
}

/// VST3 bundle inner-directory name per the VST3 SDK "Bundle Locations"
/// spec. Maps a cargo target triple to the bundle's `Contents/<dir>/`.
/// macOS callers don't reach this - they use the special `MacOS` dir.
fn vst3_arch_subdir(triple: &str) -> &'static str {
    match triple {
        "x86_64-unknown-linux-gnu" | "x86_64-unknown-linux-musl" => "x86_64-linux",
        "aarch64-unknown-linux-gnu" | "aarch64-unknown-linux-musl" => "aarch64-linux",
        "x86_64-pc-windows-msvc" | "x86_64-pc-windows-gnu" => "x86_64-win",
        "aarch64-pc-windows-msvc" => "aarch64-win",
        // Linux/Windows on a non-mainstream arch - VST3 hosts on those
        // arches wouldn't load it anyway. Emit something deterministic
        // so the bundle structure stays parseable.
        _ => "unknown",
    }
}

/// VST3 inner-binary extension per the VST3 SDK spec. Linux uses
/// `.so`; Windows uses `.vst3`.
fn vst3_inner_extension(triple: &str) -> &'static str {
    if triple.contains("linux") {
        "so"
    } else if triple.contains("windows") {
        "vst3"
    } else {
        "so"
    }
}

/// Stage an AU v2 bundle (`.component` directory) into the staging
/// directory. Audio Unit is macOS-only by target; cross-host builds emit
/// an unsigned `.component` bundle ready to sign on macOS.
pub(crate) fn stage_au2(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    staging: &Path,
    target: Option<&str>,
) -> Res {
    let dylib = crate::release_lib_for_target(root, &format!("{}_au", p.dylib_stem()), target);
    let bundle = staging.join(format!("{}.component", p.file_stem()));
    stage_macos_bundle(
        root,
        p,
        config,
        &dylib,
        &bundle,
        MacosBundlePlist::Au2,
        None,
        |_, _| {
            // The shim's kAudioUnitProperty_FactoryPresets handler enumerates
            // these from the sealed bundle - emit before codesign.
            emit_macos_bundle_presets(root, p, config, &bundle, "au-bundle")
        },
    )
}

/// Stage an AU v3 `.app` bundle into the staging directory for pkgbuild.
///
/// Reads from `target/bundles/{Plugin}.app/` - the fully-signed output
/// of `emit_au_v3_bundle` - and copies it into the staging tree.
/// The bundle is already signed + has its embedded framework, so this
/// is a pure copy.
#[cfg(target_os = "macos")]
pub(crate) fn stage_au3(root: &Path, p: &PluginDef, _config: &Config, staging: &Path) -> Res {
    let app_name = format!("{}.app", p.au3_app_name());
    let built_app = moose_build::target_dir(root)
        .join("bundles")
        .join(&app_name);
    if !built_app.exists() {
        return Err(format!(
            "AU v3 bundle missing at {}. Run `cargo moose build --au3 -p {}` first.",
            built_app.display(),
            p.bundle_id,
        )
        .into());
    }

    let dst = staging.join(&app_name);
    // May be root-owned from a previous install-based run. Best-effort
    // `rm -rf` covers that case; surface a pointed error if it still
    // fails so the user knows exactly which command to run by hand.
    if dst.exists() && fs::remove_dir_all(&dst).is_err() {
        let status = Command::new("rm")
            .args(["-rf", dst.to_str().unwrap()])
            .status();
        if dst.exists() {
            return Err(format!(
                "could not remove stale staging dir {} \
                 (rm exit: {status:?}). \
                 This is usually root-owned leftovers from an earlier \
                 `cargo moose install`. Run:\n    \
                 sudo rm -rf {}",
                dst.display(),
                dst.display(),
            )
            .into());
        }
    }
    copy_dir_recursive(&built_app, &dst)?;
    Ok(())
}

/// Stage an AAX `.aaxplugin` bundle into the packaging staging tree by
/// statically linking the universal Rust `staticlib` (`lib{stem}_aax.a`)
/// against the Avid AAX SDK (`AAX_SDK_PATH`).
#[cfg(target_os = "macos")]
pub(crate) fn stage_aax(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    staging: &Path,
    archs: &[crate::MacArch],
) -> Res {
    let slices: Vec<_> = archs.iter().map(|arch| arch.cmake_arch()).collect();
    crate::commands::install::aax::emit_aax_bundle(root, p, config, staging, None, &slices)
}

/// Stage the standalone host as a `.app` bundle inside the packaging
/// staging tree. Reads the per-arch standalone binaries built by
/// `build_and_lipo_standalone`, lipo-merges (or copies, single-arch)
/// into `<staging>/<Plugin>.app/Contents/MacOS/<bin>`, writes the
/// Info.plist, and codesigns. The pkgbuild step downstream installs
/// the resulting `.app` to `/Applications/`.
#[cfg(target_os = "macos")]
pub(crate) fn stage_standalone(root: &Path, p: &PluginDef, config: &Config, staging: &Path) -> Res {
    use std::os::unix::fs::PermissionsExt;

    let bin_stem = super::standalone_bin_stem(p);

    // Universal output written by `build_and_lipo_standalone` to
    // `target/release/<bin_stem>` (single-arch falls through to the
    // same path via `cp`).
    let built = moose_build::target_dir(root)
        .join("release")
        .join(&bin_stem);
    if !built.exists() {
        return Err(format!(
            "Standalone binary missing at {}. \
             The build step should have produced it - make sure the \
             plugin's Cargo.toml declares a [[bin]] target named '{}'.",
            built.display(),
            bin_stem,
        )
        .into());
    }

    let staged_app = staging.join(format!("{}.app", p.file_stem()));
    let _ = fs::remove_dir_all(&staged_app);
    let macos_dir = staged_app.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir)?;
    let exe_dst = macos_dir.join(&bin_stem);
    fs::copy(&built, &exe_dst)?;

    // Mark the binary executable. `pkgbuild` preserves the staged
    // mode bits; without this the installed app refuses to launch
    // ("permission denied") on the end user's machine.
    let mut perms = fs::metadata(&exe_dst)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&exe_dst, perms)?;

    // Optional per-plugin app icon. Drop the `.icns` into
    // `Contents/Resources/icon.icns` and let `write_standalone_info_plist`
    // emit the matching `CFBundleIconFile` key. Absent = no icon
    // (system default folder-with-cog).
    let icon_present = if let Some(icon_rel) = &p.macos_icon {
        let icon_src = crate::project_root().join(icon_rel);
        if !icon_src.exists() {
            return Err(format!(
                "macos_icon for `{}` points to {} but no file is there.",
                p.name,
                icon_src.display()
            )
            .into());
        }
        let resources_dir = staged_app.join("Contents/Resources");
        fs::create_dir_all(&resources_dir)?;
        fs::copy(&icon_src, resources_dir.join("icon.icns"))?;
        true
    } else {
        false
    };

    let version = crate::resolve_plugin_version(root, p)?;
    write_standalone_info_plist(
        &staged_app,
        p,
        &bin_stem,
        &config.vendor,
        icon_present,
        &version,
    )?;

    // Factory presets into Contents/Resources/Presets, before
    // codesign so the seal covers them. The installed app resolves
    // them through its own `installed_factory_root`.
    crate::commands::install::presets::emit_standalone_factory(root, p, config, &exe_dst)?;

    codesign_bundle(
        staged_app.to_str().unwrap(),
        &crate::application_identity(),
        false,
    )?;

    Ok(())
}

/// Render a `.app/Contents/Info.plist` for a standalone host bundle, stamping
/// `CFBundleShortVersionString` and `CFBundleVersion` with `version`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_standalone_info_plist(
    plugin: &PluginDef,
    bin_stem: &str,
    vendor: &crate::config::VendorConfig,
    icon_present: bool,
    version: &str,
) -> String {
    let mic_usage = format!(
        "{} would like to use the microphone for plugin audio input.",
        plugin.name
    );
    // Emit `CFBundleIconFile` only when the caller staged an
    // `icon.icns` next to Info.plist. macOS will otherwise scribble a
    // missing-resource error in the system log on first launch.
    let icon_key = if icon_present {
        "    <key>CFBundleIconFile</key>\n    <string>icon</string>\n"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>{name}</string>
    <key>CFBundleDisplayName</key>
    <string>{name}</string>
    <key>CFBundleIdentifier</key>
    <string>{vendor_id}.{bundle_id}.standalone</string>
    <key>CFBundleExecutable</key>
    <string>{exe}</string>
{icon_key}    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleVersion</key>
    <string>{bundle_version}</string>
    <key>CFBundleShortVersionString</key>
    <string>{short_version}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSMicrophoneUsageDescription</key>
    <string>{mic_usage}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.music</string>
</dict>
</plist>
"#,
        name = xml_escape(&plugin.name),
        vendor_id = xml_escape(&vendor.id),
        bundle_id = xml_escape(&plugin.bundle_id),
        exe = xml_escape(bin_stem),
        bundle_version = xml_escape(cf_bundle_version(version)),
        short_version = xml_escape(version),
        mic_usage = xml_escape(&mic_usage),
    )
}

/// Write a `.app/Contents/Info.plist` for a standalone host bundle.
/// Shared between `commands::run` (dev iteration) and the packaging
/// pipeline so the live-run app and the installed app present
/// identically to the OS - same Dock name, same mic-permission prompt,
/// same hi-DPI flag.
#[cfg(target_os = "macos")]
pub(crate) fn write_standalone_info_plist(
    bundle_root: &Path,
    plugin: &PluginDef,
    bin_stem: &str,
    vendor: &crate::config::VendorConfig,
    icon_present: bool,
    version: &str,
) -> Res {
    let plist = render_standalone_info_plist(plugin, bin_stem, vendor, icon_present, version);
    fs::write(bundle_root.join("Contents/Info.plist"), plist)?;
    Ok(())
}

/// Generate the distribution.xml for the macOS .pkg installer.
#[cfg(target_os = "macos")]
/// A standalone pkg component carrying out-of-bundle payload (VST3
/// presets install to the OS preset folder, not the plugin bundle).
/// It needs its own pkg because the install-location differs from the
/// bundle, but it isn't a separate user choice: its `<pkg-ref>` rides
/// inside `parent`'s `<choice>`, so it installs whenever that format
/// does, and inherits that format's `auth` treatment.
#[cfg(target_os = "macos")]
pub(crate) struct ExtraComponent {
    /// pkg-id suffix, e.g. `vst3presets`.
    pub suffix: String,
    /// File-name segment, e.g. `VST3-Presets` (the component pkg is
    /// `<plugin>-<label>.pkg`).
    pub label: String,
    /// The format whose `<choice>` this component rides inside.
    pub parent: PkgFormat,
}

/// Append one format's `<choice>` and top-level `<pkg-ref>` entries (plus any
/// out-of-bundle [`ExtraComponent`] entries riding inside that choice) to a
/// macOS `distribution.xml`.
#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_format_choice_and_refs(
    choices: &mut String,
    pkg_refs: &mut String,
    choice_id: &str,
    file_stem: &str,
    vendor_id: &str,
    bundle_id: &str,
    fmt: &PkgFormat,
    extras: &[ExtraComponent],
    version: &str,
    scope: PkgScope,
    au3_is_standalone_host: bool,
) {
    let pkg_id = format!("{vendor_id}.{bundle_id}.{}", fmt.pkg_id_suffix());
    let label = fmt.label();
    // AU v3's app *is* the standalone host when the plugin ships a
    // standalone bin (we drop the separate Standalone format then), so
    // surface that the one app does both. `label` stays the format
    // label for the component filename; only the choice text changes.
    let (title, desc): (&str, &str) = if *fmt == PkgFormat::Au3 && au3_is_standalone_host {
        ("AU3 + Standalone", "Audio Unit v3 (appex) + standalone app")
    } else {
        (label, fmt.choice_description())
    };
    let component_file = format!("{file_stem}-{label}.pkg");

    // Per-choice auth override. pkgbuild stamps every component
    // with `auth="root"` because the install-location sits under
    // `/Library/...` or `/Applications/`; left as-is the
    // installer's `shove` step tries to chown the payload to
    // `root:wheel` even when "Install for me only" relocated the
    // destination to the user's home, and fails with EACCES.
    //
    // - `--user` (explicit): user-viable formats (CLAP, VST3,
    //   AU v2) override to `auth="None"` so the relocated
    //   `~/Library/Audio/Plug-Ins/...` install runs as the
    //   current user with no chown. System-only formats (AU v3,
    //   standalone) keep `auth="Root"` so they escalate
    //   for `/Library/...` / `/Applications/`.
    // - `--ask` (default): leave user-viable formats at the
    //   component default - the user might pick "System" at
    //   install time, which needs root either way. System-only
    //   formats still get `auth="Root"` so they always escalate.
    // - `--system`: leave defaults; admin is needed regardless.
    let pkg_ref_auth = match (scope, fmt.is_system_only_on_macos()) {
        (PkgScope::User | PkgScope::Ask, true) => " auth=\"Root\"",
        (PkgScope::User, false) => " auth=\"None\"",
        (PkgScope::Ask | PkgScope::System, _) => "",
    };

    // Out-of-bundle components ride inside this format's choice
    // rather than as their own: VST3 presets install whenever VST3
    // does. They stay a separate *pkg* (their install-location is
    // the OS preset folder, not the bundle) but not a separate
    // user-facing choice. Same auth as the parent format.
    let mut extra_refs = String::new();
    for ec in extras.iter().filter(|e| e.parent == *fmt) {
        let ex_id = format!("{vendor_id}.{bundle_id}.{}", ec.suffix);
        let _ = writeln!(
            extra_refs,
            "        <pkg-ref id=\"{ex_id}\"{pkg_ref_auth}/>"
        );
    }

    // Every format ships checked by default.
    let _ = write!(
        choices,
        r#"    <choice id="{choice_id}" title="{title}" description="{desc}">
        <pkg-ref id="{pkg_id}"{pkg_ref_auth}/>
{extra_refs}    </choice>
"#
    );
    let _ = writeln!(
        pkg_refs,
        "    <pkg-ref id=\"{pkg_id}\" version=\"{version}\">{component_file}</pkg-ref>"
    );
    for ec in extras.iter().filter(|e| e.parent == *fmt) {
        let ex_id = format!("{vendor_id}.{bundle_id}.{}", ec.suffix);
        let ex_file = format!("{file_stem}-{}.pkg", ec.label);
        let _ = writeln!(
            pkg_refs,
            "    <pkg-ref id=\"{ex_id}\" version=\"{version}\">{ex_file}</pkg-ref>"
        );
    }
}

/// Wrap rendered outline, choices, and pkg-refs in the macOS
/// `installer-gui-script` XML envelope.
#[cfg(target_os = "macos")]
pub(crate) fn render_distribution_envelope(
    title: &str,
    resources: Option<&MacosPackagingConfig>,
    scope: PkgScope,
    outline: &str,
    choices: &str,
    pkg_refs: &str,
) -> String {
    let welcome = resources
        .and_then(|r| r.welcome_html.as_deref())
        .map_or("", |_| "    <welcome file=\"welcome.html\"/>\n");
    let license = resources
        .and_then(|r| r.license_html.as_deref())
        .map_or("", |_| "    <license file=\"license.html\"/>\n");

    // Per-scope <domains> drives Installer.app's "Destination Select"
    // page. `--ask` enables both - Installer.app shows the radio
    // buttons. `--user` / `--system` hard-lock the prefix, no page.
    let domains = match scope {
        PkgScope::User => {
            "    <domains enable_anywhere=\"false\" enable_currentUserHome=\"true\" \
             enable_localSystem=\"false\"/>\n"
        }
        PkgScope::System => {
            "    <domains enable_anywhere=\"false\" enable_currentUserHome=\"false\" \
             enable_localSystem=\"true\"/>\n"
        }
        PkgScope::Ask => {
            "    <domains enable_anywhere=\"false\" enable_currentUserHome=\"true\" \
             enable_localSystem=\"true\"/>\n"
        }
    };

    let title = xml_escape(title);
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>{title}</title>
{welcome}{license}{domains}    <options customize="always" require-scripts="false"/>

    <choices-outline>
{outline}    </choices-outline>
{choices}
{pkg_refs}</installer-gui-script>
"#
    )
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn generate_distribution_xml(
    plugin_name: &str,
    vendor_id: &str,
    bundle_id: &str,
    formats: &[PkgFormat],
    extras: &[ExtraComponent],
    version: &str,
    resources: Option<&MacosPackagingConfig>,
    scope: PkgScope,
    au3_is_standalone_host: bool,
) -> String {
    let mut choices_outline = String::new();
    let mut choices = String::new();
    let mut pkg_refs = String::new();

    for fmt in formats {
        let id = fmt.pkg_id_suffix();
        let _ = writeln!(choices_outline, "        <line choice=\"{id}\"/>");
        choices.push('\n');
        write_format_choice_and_refs(
            &mut choices,
            &mut pkg_refs,
            id,
            plugin_name,
            vendor_id,
            bundle_id,
            fmt,
            extras,
            version,
            scope,
            au3_is_standalone_host,
        );
    }

    render_distribution_envelope(
        plugin_name,
        resources,
        scope,
        &choices_outline,
        &choices,
        &pkg_refs,
    )
}

/// Build per-format pkgbuild scripts under `staging/<fmt>_scripts/`
/// and return the directory path. Every format gets a `preinstall`
/// that removes any existing bundle at the destination before shove
/// runs - without this, a stale leftover (especially one owned by
/// root from a prior admin install) blocks the new payload with
/// `Permission denied` during the relink step. AU v2 additionally
/// gets a `postinstall` that clears the AU cache so Logic / Garage-
/// Band re-scan and pick up the new bundle; AU v3 gets one that
/// registers its app-extension with `pluginkit` (see
/// [`AU3_REGISTER_POSTINSTALL`]) - without it the component lists in
/// hosts but won't open.
///
/// The preinstall reads `$2` (the resolved install destination -
/// already accounts for `enable_currentUserHome` relocation) and
/// removes `<destination>/<bundle_name>` if present. When running
/// under root auth (`Install for all users` or a per-pkg-ref
/// `auth="Root"`) the rm succeeds regardless of leftover owner;
/// when running as the user the rm only works on user-owned
/// leftovers and fails loudly with an actionable message otherwise
/// (so the developer doing `cargo moose package --user` after a
/// `--system` round sees what to clean up).
/// AU v3 postinstall: schedule a deferred, one-shot registration of the
/// app-extensions with `pluginkit`.
///
/// Registering inline from the postinstall does not work: pkg scripts run
/// as root in the installer sandbox, but the installer re-touches every app
/// bundle as its final step (after all postinstalls), which makes `pkd`
/// drop any registration made earlier in the run. A `LaunchAgent` would run
/// late enough but trips the macOS "Background Items Added" notification,
/// which has no place in a plugin installer. A backgrounded child of the
/// postinstall (`nohup ... &`) doesn't survive - the installer kills the
/// sandbox process tree on teardown.
///
/// So hand the one-shot to the user's `launchd` via `launchctl submit` (a
/// transient job - no plist in a monitored folder, so no notification;
/// launchd-owned, so it outlives the installer). The job waits until the
/// app bundles stop changing (finalization done), then registers every AU
/// v3 appex in `/Applications` and refreshes the AU cache. Each AU v3
/// component re-submits, replacing any prior submission, so the last one
/// runs after the whole install settles; the postinstall returns at once so
/// the install never blocks. No console user (CI / SSH / login window) ->
/// skip.
#[cfg(target_os = "macos")]
const AU3_REGISTER_POSTINSTALL: &str = r#"#!/bin/bash
set -u
uid=$(stat -f %u /dev/console 2>/dev/null || true)
user=$(stat -f %Su /dev/console 2>/dev/null || true)
if [ -z "${uid:-}" ] || [ "$user" = "root" ]; then
    exit 0
fi
DIR="/Library/Application Support/Moose"
SCRIPT="$DIR/au3-register.sh"
mkdir -p "$DIR"
cat > "$SCRIPT" <<'EOF'
#!/bin/bash
# Deferred AU v3 registration: launchd runs this once in the user's GUI
# session. Registration made during the install is wiped by the installer's
# final bundle touch, so wait until the bundles stop changing, then register
# every AU v3 appex and refresh the AU cache.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
prev=""
stable=0
for i in $(seq 1 60); do
    cur=$(ls -dlT /Applications/*.app 2>/dev/null | md5)
    if [ "$cur" = "$prev" ]; then
        stable=$((stable + 1))
    else
        stable=0
    fi
    if [ "$stable" -ge 3 ]; then
        break
    fi
    prev="$cur"
    sleep 2
done
for ax in /Applications/*.app/Contents/PlugIns/AUExt.appex; do
    if [ -d "$ax" ]; then
        pluginkit -a "$ax" >/dev/null 2>&1
    fi
done
killall -9 AudioComponentRegistrar 2>/dev/null || true
launchctl remove com.moose.au3-register 2>/dev/null || true
exit 0
EOF
chmod 755 "$SCRIPT"
# Submit to the user's launchd. `remove` first so a re-submit replaces the
# prior one; the last component's job is the one that runs to completion.
launchctl asuser "$uid" sudo -u "$user" launchctl remove com.moose.au3-register 2>/dev/null || true
launchctl asuser "$uid" sudo -u "$user" launchctl submit -l com.moose.au3-register -- /bin/bash "$SCRIPT"
exit 0
"#;

#[cfg(target_os = "macos")]
pub(crate) fn write_format_scripts(
    staging: &Path,
    fmt: &PkgFormat,
    bundle_name: &str,
    appex_id: Option<&str>,
) -> std::result::Result<PathBuf, crate::CargoMooseError> {
    let scripts_dir = staging.join(format!("{}_scripts", fmt.pkg_id_suffix()));
    let _ = fs::remove_dir_all(&scripts_dir);
    fs::create_dir_all(&scripts_dir)?;

    let escaped_bundle = bundle_name.replace('"', "\\\"");
    let preinstall = scripts_dir.join("preinstall");
    fs::write(
        &preinstall,
        format!(
            "#!/bin/bash\n\
             # `cargo moose package` preinstall: remove any prior\n\
             # bundle at the destination before shove writes ours.\n\
             # `$2` is the resolved install destination (with\n\
             # `enable_currentUserHome` redirection applied).\n\
             set -u\n\
             BUNDLE=\"$2/{escaped_bundle}\"\n\
             if [ -e \"$BUNDLE\" ]; then\n    \
                 if rm -rf \"$BUNDLE\" 2>/dev/null; then\n        \
                     echo \"preinstall: removed existing $BUNDLE\"\n    \
                 else\n        \
                     owner=$(stat -f '%Su' \"$BUNDLE\" 2>/dev/null || echo unknown)\n        \
                     echo \"\" >&2\n        \
                     echo \"ERROR: Cannot remove $BUNDLE (owner: $owner).\" >&2\n        \
                     echo \"Either re-run with 'Install for all users of this computer',\" >&2\n        \
                     echo \"or run: sudo rm -rf \\\"$BUNDLE\\\"\" >&2\n        \
                     exit 1\n    \
                 fi\n\
             fi\n\
             exit 0\n",
        ),
    )?;
    Command::new("chmod")
        .args(["+x", preinstall.to_str().unwrap()])
        .status()?;

    if *fmt == PkgFormat::Au2 {
        let postinstall = scripts_dir.join("postinstall");
        fs::write(
            &postinstall,
            "#!/bin/bash\n\
             killall -9 AudioComponentRegistrar 2>/dev/null || true\n\
             rm -rf ~/Library/Caches/AudioUnitCache/ 2>/dev/null || true\n\
             rm -f ~/Library/Preferences/com.apple.audio.InfoHelper.plist 2>/dev/null || true\n\
             exit 0\n",
        )?;
        Command::new("chmod")
            .args(["+x", postinstall.to_str().unwrap()])
            .status()?;
    }

    // AU v3 is an app-extension: dropping the `.app` into `/Applications`
    // isn't enough, the appex has to be registered with `pluginkit` or
    // hosts get a component that lists but won't open. The postinstall
    // schedules a deferred one-shot that does this in the user's GUI
    // session, since registering inline from the root sandbox doesn't
    // survive the installer's final bundle touch.
    if *fmt == PkgFormat::Au3 && appex_id.is_some() {
        let postinstall = scripts_dir.join("postinstall");
        fs::write(&postinstall, AU3_REGISTER_POSTINSTALL)?;
        Command::new("chmod")
            .args(["+x", postinstall.to_str().unwrap()])
            .status()?;
    }

    Ok(scripts_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_config() -> Config {
        toml::from_str(
            r#"
[vendor]
name = "Acme Audio"
id = "com.acme"
au_manufacturer = "Acme"

[[plugin]]
name = "Acme Gain"
bundle_id = "gain"
crate = "acme-gain"
category = "effect"
fourcc = "AGan"
"#,
        )
        .expect("parse sample moose.toml")
    }

    fn parse_plist_dict(xml: &str) -> plist::Dictionary {
        plist::Value::from_reader_xml(Cursor::new(xml.as_bytes()))
            .expect("generated plist must be valid XML")
            .into_dictionary()
            .expect("plist root must be a dictionary")
    }

    #[test]
    fn bundle_plist_stamps_real_version() {
        let cfg = sample_config();
        let p = &cfg.plugin[0];
        let xml = render_bundle_info_plist(p, &cfg, "Acme Gain", "1.4.2");
        let dict = parse_plist_dict(&xml);
        assert_eq!(
            dict.get("CFBundleShortVersionString")
                .and_then(plist::Value::as_string),
            Some("1.4.2")
        );
        assert_eq!(
            dict.get("CFBundleVersion")
                .and_then(plist::Value::as_string),
            Some("1.4.2")
        );
    }

    #[test]
    fn au2_plist_stamps_version_and_packed_integer() {
        let cfg = sample_config();
        let p = &cfg.plugin[0];
        let xml = render_au2_info_plist(p, &cfg, "Acme Gain", "1.4.2")
            .expect("valid SemVer must render AU v2 plist");
        let dict = parse_plist_dict(&xml);
        assert_eq!(
            dict.get("CFBundleShortVersionString")
                .and_then(plist::Value::as_string),
            Some("1.4.2")
        );
        assert_eq!(
            dict.get("CFBundleVersion")
                .and_then(plist::Value::as_string),
            Some("1.4.2")
        );
        let comps = dict
            .get("AudioComponents")
            .and_then(plist::Value::as_array)
            .expect("AudioComponents array");
        let comp = comps[0].as_dictionary().expect("component dict");
        assert_eq!(
            comp.get("version")
                .and_then(plist::Value::as_unsigned_integer),
            Some((1_u64 << 16) | (4_u64 << 8) | 2_u64)
        );
    }

    #[test]
    fn au2_plist_handles_prerelease_and_rejects_overflow() {
        let cfg = sample_config();
        let p = &cfg.plugin[0];

        let pre_xml = render_au2_info_plist(p, &cfg, "Acme Gain", "1.2.3-beta.1")
            .expect("prerelease SemVer must render AU v2 plist");
        let pre_dict = parse_plist_dict(&pre_xml);
        assert_eq!(
            pre_dict
                .get("CFBundleShortVersionString")
                .and_then(plist::Value::as_string),
            Some("1.2.3-beta.1")
        );
        assert_eq!(
            pre_dict
                .get("CFBundleVersion")
                .and_then(plist::Value::as_string),
            Some("1.2.3")
        );
        let comps = pre_dict
            .get("AudioComponents")
            .and_then(plist::Value::as_array)
            .expect("AudioComponents array");
        assert_eq!(
            comps[0]
                .as_dictionary()
                .and_then(|c| c.get("version"))
                .and_then(plist::Value::as_unsigned_integer),
            Some(0x0001_0203)
        );

        let err_minor = render_au2_info_plist(p, &cfg, "Acme Gain", "0.256.0")
            .expect_err("minor=256 must fail AU v2 plist generation");
        assert!(
            err_minor.to_string().contains("minor"),
            "unexpected error: {err_minor}"
        );

        let err_patch = render_au2_info_plist(p, &cfg, "Acme Gain", "0.7.256")
            .expect_err("patch=256 must fail AU v2 plist generation");
        assert!(
            err_patch.to_string().contains("patch"),
            "unexpected error: {err_patch}"
        );

        let err_major = render_au2_info_plist(p, &cfg, "Acme Gain", "65536.0.0")
            .expect_err("major=65536 must fail AU v2 plist generation");
        assert!(
            err_major.to_string().contains("major"),
            "unexpected error: {err_major}"
        );
    }

    #[test]
    fn standalone_plist_stamps_real_version() {
        let cfg = sample_config();
        let p = &cfg.plugin[0];
        let xml = render_standalone_info_plist(
            p,
            "acme-gain-standalone",
            &cfg.vendor,
            false,
            "1.4.2-rc.1+2026",
        );
        let dict = parse_plist_dict(&xml);
        assert_eq!(
            dict.get("CFBundleShortVersionString")
                .and_then(plist::Value::as_string),
            Some("1.4.2-rc.1+2026")
        );
        assert_eq!(
            dict.get("CFBundleVersion")
                .and_then(plist::Value::as_string),
            Some("1.4.2")
        );
    }

    #[test]
    fn pkgbuild_component_plist_disables_version_check_for_0x_upgrades() {
        let xml = render_pkgbuild_component_plist("Acme Dry & Wet.component");
        let entries = plist::Value::from_reader_xml(Cursor::new(xml.as_bytes()))
            .expect("component plist must be valid XML")
            .into_array()
            .expect("component plist root must be an array");
        assert_eq!(entries.len(), 1);
        let entry = entries[0]
            .as_dictionary()
            .expect("component entry must be a dict");
        assert_eq!(
            entry
                .get("RootRelativeBundlePath")
                .and_then(plist::Value::as_string),
            Some("Acme Dry & Wet.component")
        );
        assert_eq!(
            entry
                .get("BundleIsRelocatable")
                .and_then(plist::Value::as_boolean),
            Some(false)
        );
        assert_eq!(
            entry
                .get("BundleIsVersionChecked")
                .and_then(plist::Value::as_boolean),
            Some(false)
        );
        assert_eq!(
            entry
                .get("BundleHasStrictIdentifier")
                .and_then(plist::Value::as_boolean),
            Some(true)
        );
        assert_eq!(
            entry
                .get("BundleOverwriteAction")
                .and_then(plist::Value::as_string),
            Some("upgrade")
        );
    }

    #[test]
    fn resolve_plugin_version_reads_workspace_and_respects_override() {
        let mut cfg = sample_config();
        let tmp = std::env::temp_dir().join(format!(
            "cargo_moose_ver_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).expect("create temp dir");
        fs::write(
            tmp.join("Cargo.toml"),
            "[workspace]\n[workspace.package]\nversion = \"1.4.2\"\n",
        )
        .expect("write temp Cargo.toml");

        let resolved =
            crate::resolve_plugin_version(&tmp, &cfg.plugin[0]).expect("read workspace version");
        assert_eq!(resolved, "1.4.2");

        cfg.plugin[0].shared.version = Some("2.0.1".to_string());
        let overridden =
            crate::resolve_plugin_version(&tmp, &cfg.plugin[0]).expect("plugin override wins");
        assert_eq!(overridden, "2.0.1");

        // Leading/trailing whitespace is rejected identically to `moose::plugin_info!()`.
        cfg.plugin[0].shared.version = Some(" 2.0.1 ".to_string());
        assert!(
            crate::resolve_plugin_version(&tmp, &cfg.plugin[0]).is_err(),
            "whitespace-padded moose.toml override must be rejected"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_package_metadata_skips_dependency_entries_before_package() {
        // Regression: a dependent workspace crate listed earlier in `packages`
        // contains `"name":"acme-plugin"` inside its `"dependencies"` array.
        // We must skip that dependency entry and return the actual package's
        // version and manifest_path (not the dependent's `0.0.0` manifest).
        let json = r#"{
            "packages": [
                {
                    "name": "acme-window",
                    "version": "0.0.0",
                    "dependencies": [
                        {"name": "acme-plugin", "source": null, "req": "*", "path": "/ws/plugin"}
                    ],
                    "targets": [
                        {"kind": ["bin"], "name": "acme-window", "src_path": "/ws/tools/window/src/main.rs"}
                    ],
                    "manifest_path": "/ws/tools/window/Cargo.toml"
                },
                {
                    "name": "acme-plugin",
                    "version": "1.2.1",
                    "dependencies": [],
                    "targets": [
                        {"kind": ["lib"], "name": "acme-plugin", "src_path": "/ws/plugin/src/lib.rs"}
                    ],
                    "manifest_path": "/ws/plugin/Cargo.toml"
                }
            ]
        }"#;
        let parsed = crate::util::parse_package_metadata(json, "acme-plugin");
        assert_eq!(
            parsed,
            Some((
                "1.2.1".to_string(),
                std::path::PathBuf::from("/ws/plugin/Cargo.toml")
            ))
        );

        // Escaped Windows path round-trips cleanly.
        let win_json = r#"{"packages":[{"name":"acme-plugin","version":"1.2.1","manifest_path":"C:\\ws\\plugin\\Cargo.toml"}]}"#;
        assert_eq!(
            crate::util::parse_package_metadata(win_json, "acme-plugin"),
            Some((
                "1.2.1".to_string(),
                std::path::PathBuf::from(r"C:\ws\plugin\Cargo.toml")
            ))
        );
    }

    #[test]
    fn resolve_plugin_version_prefers_crate_override_over_workspace_version() {
        let cfg: Config = toml::from_str(
            r#"
[vendor]
name = "Acme Audio"
id = "com.acme"
au_manufacturer = "Acme"

[[plugin]]
name = "Acme Gain"
bundle_id = "gain"
crate = "acme-gain"
category = "effect"
fourcc = "AGan"

[[plugin]]
name = "Acme EQ"
bundle_id = "eq"
crate = "acme-eq"
category = "effect"
fourcc = "AcEq"
"#,
        )
        .expect("parse multi-plugin moose.toml");

        let tmp = std::env::temp_dir().join(format!(
            "cargo_moose_ws_override_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("crates/acme-gain/src")).expect("create gain crate");
        fs::create_dir_all(tmp.join("crates/acme-eq/src")).expect("create eq crate");
        fs::write(
            tmp.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/acme-gain\", \"crates/acme-eq\"]\n\
             [workspace.package]\nversion = \"1.0.0\"\n",
        )
        .expect("write workspace Cargo.toml");
        fs::write(
            tmp.join("crates/acme-gain/Cargo.toml"),
            "[package]\nname = \"acme-gain\"\nversion = \"2.3.4\"\nedition = \"2024\"\n",
        )
        .expect("write gain Cargo.toml");
        fs::write(tmp.join("crates/acme-gain/src/lib.rs"), "").expect("write gain lib.rs");
        fs::write(
            tmp.join("crates/acme-eq/Cargo.toml"),
            "[package]\nname = \"acme-eq\"\nversion.workspace = true\nedition = \"2024\"\n",
        )
        .expect("write eq Cargo.toml");
        fs::write(tmp.join("crates/acme-eq/src/lib.rs"), "").expect("write eq lib.rs");

        // Crate-level `[package] version = "2.3.4"` overrides `[workspace.package] version = "1.0.0"`.
        assert_eq!(
            crate::resolve_plugin_version(&tmp, &cfg.plugin[0]).expect("resolve overridden crate"),
            "2.3.4"
        );
        // Crate with `version.workspace = true` resolves to `"1.0.0"`.
        assert_eq!(
            crate::resolve_plugin_version(&tmp, &cfg.plugin[1]).expect("resolve inherited crate"),
            "1.0.0"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
