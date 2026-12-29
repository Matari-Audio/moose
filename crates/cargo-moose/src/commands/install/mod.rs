//! `cargo moose install` - build per-format dylibs and install into the
//! standard plug-in directories.

use super::CommonBuildArgs;
use crate::format::Format;
use crate::install_scope::{InstallScope, effective_scope, note_once, set_cli_install_scope};
use crate::util::fs_ctx;
use crate::{
    CargoMooseError, Config, PluginDef, Res, deployment_target, load_config, project_root,
};
// `run_sudo` shells out to `/usr/bin/sudo` and is therefore macOS-only.
// Windows admin elevation is per-process; the non-macOS install branches
// below use `fs_ctx` directly and surface the OS-level EACCES if the user
// isn't elevated for a system-scope write.
#[cfg(target_os = "macos")]
use crate::run_sudo;
// CLAP / VST3 read the cdylib from `release_lib` on non-macOS
// targets only; on macOS those formats consume the bundle-bin produced
// by the `clang -bundle` link step, so `release_lib` is unused there.
#[cfg(not(target_os = "macos"))]
use crate::release_lib;
// Plist scratch (VST3 / AU) only happens on macOS - gate the
// import so Windows / Linux builds don't see it as unused.
#[cfg(target_os = "macos")]
use crate::tmp_manifests;
#[cfg(target_os = "macos")]
use crate::{codesign_bundle, dirs};
// `OsStr` (run_sudo args) and `fs` (AU cache wipe, pre-install
// remove_dir) are only touched from macOS-gated branches below.
#[cfg(target_os = "macos")]
use std::ffi::OsStr;
#[cfg(target_os = "macos")]
use std::fs;
use std::path::{Path, PathBuf};

// AAX build & install driver (macOS / Windows; skips cleanly on Linux).
pub(crate) mod aax;
// AU is macOS only.
#[cfg(target_os = "macos")]
pub(crate) mod au_v3;
pub(crate) mod presets;

use presets::FactoryPresets;

#[cfg(target_os = "macos")]
use au_v3::build_and_install_au_v3;

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_install(args: &[String]) -> Res {
    let config = load_config()?;

    let mut no_build = false;
    let mut cli_scope: Option<InstallScope> = None;
    let Some(mut opts) = CommonBuildArgs::parse(args, print_help, |flag, _args, _i| {
        match flag {
            "--no-build" => no_build = true,
            "--user" => set_cli_install_scope(&mut cli_scope, InstallScope::User)?,
            "--system" => set_cli_install_scope(&mut cli_scope, InstallScope::System)?,
            "--ask" => {
                return Err(
                    "--ask is not valid for `cargo moose install` (no end user to prompt). \
                     Use --user or --system."
                        .into(),
                );
            }
            other => return Err(format!("Unknown flag: {other}").into()),
        }
        Ok(())
    })?
    else {
        return Ok(());
    };

    // Extra Cargo features and `--no-default-features` apply to every
    // underlying build (desktop formats, shell logic) via globals.
    opts.apply_feature_globals();

    // Scope is resolved per-format inside `scope_for` / `effective_scope`:
    // - explicit `--user` / `--system` wins (subject to hard upgrades);
    // - no flag falls back to the per-(format, OS) default (user
    //   everywhere except VST3 on Windows, which defaults to system).

    opts.resolve_defaults();

    // Shell-mode preflight: bail early if the user's Cargo.toml is
    // missing `[profile.shell]`. Catching this here gives a one-line
    // copy-paste fix instead of cargo's terser "profile `shell` is not
    // declared" downstream.
    if opts.shell_mode {
        crate::verify_shell_profile_declared()?;
    }

    // AU v3 + shell is unreliable: the appex's sandbox blocks
    // `dlopen` of arbitrary `target/` paths. Until the entitlement
    // workaround lands, warn and let the build proceed; the user
    // might still want the bundle for non-hot-reload smoke testing.
    if opts.shell_mode && opts.formats.contains(&Format::Au3) && cfg!(target_os = "macos") {
        eprintln!(
            "note: AU v3 + --shell is unreliable. The appex sandbox blocks dlopen of \
             target/<profile>/lib<crate>.dylib, so hot-reload won't fire. Use --au2 \
             for hot-reload iteration; run `cargo moose install --au3` (no --shell) \
             for AU v3 smoke tests."
        );
    }

    // Filter plugins if -p specified
    let plugins: Vec<&PluginDef> = super::pick_plugins(&config, opts.plugin_filter.as_deref())?;

    // Profile of the logic dylib that the shell dlopens at runtime.
    // For shell-mode builds the per-format cargo invocation uses the
    // custom `[profile.shell]`; non-shell builds honor `--debug` /
    // `--fast` / `--profile` directly.
    let logic_profile = opts.apply_profile_and_cpu()?;
    let formats = &opts.formats;

    let root = project_root();
    let dt = &deployment_target();

    // --- Build ---
    if !no_build {
        opts.build_dylibs(&plugins, &root, dt, None)?;

        // Shell mode: also build the logic dylibs the installed shells
        // dlopen at runtime. Profile follows `--debug` (release otherwise).
        if opts.shell_mode {
            super::build_dylibs::build_logic_dylibs(&plugins, logic_profile, dt)?;
        }
    }

    // --- Install ---
    //
    // Per-format scope is resolved through `effective_scope`, which
    // applies the per-(format, OS) default (when no CLI flag is set)
    // and silently upgrades AU v3 to system scope, emitting a one-line
    // note (printed at most once per message via `note_once`).
    // Only these formats re-envelope the loop's factory presets. AU v3
    // loads its own (after building its framework, which writes the param
    // index), so an au3-only install must not read the param index here,
    // which for `--au3` after a clean hasn't been written yet.
    let needs_loop_presets = formats.contains(&Format::Clap)
        || formats.contains(&Format::Vst3)
        || formats.contains(&Format::Au2);

    for p in &plugins {
        // Parsed once per plugin; each format re-envelopes the same
        // canonical state blobs into its native preset files.
        let factory_presets = if needs_loop_presets {
            presets::load_factory_presets(&root, p, &config)?
        } else {
            None
        };
        let fp = factory_presets.as_ref();
        if formats.contains(&Format::Clap) {
            install_clap(&root, p, &config, scope_for(Format::Clap, cli_scope), fp)?;
        }
        if formats.contains(&Format::Vst3) {
            install_vst3(&root, p, &config, scope_for(Format::Vst3, cli_scope), fp)?;
        }
        if formats.contains(&Format::Au2) {
            #[cfg(target_os = "macos")]
            install_au(&root, p, &config, scope_for(Format::Au2, cli_scope), fp)?;
            // Non-macOS skip line was already pushed in the build phase.
        }
    }

    if formats.contains(&Format::Aax) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let _ = scope_for(Format::Aax, cli_scope);
            let bundles_dir = moose_build::target_dir(&root).join("bundles");
            fs_ctx::create_dir_all(&bundles_dir)?;
            for p in &plugins {
                if !no_build {
                    aax::emit_aax_bundle(&root, p, &config, &bundles_dir, None, &[])?;
                }
                aax::install_aax(&root, p, &config)?;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = cli_scope;
    }

    if formats.contains(&Format::Au3) {
        #[cfg(target_os = "macos")]
        {
            // AU v3 is always system-scope on macOS - emit the note
            // once before delegating to the (system-only) installer.
            let _ = scope_for(Format::Au3, cli_scope);
            build_and_install_au_v3(&root, &config, &plugins, no_build)?;
        }
        #[cfg(not(target_os = "macos"))]
        crate::log_skip(
            "AU v3: not supported on this platform. Audio Unit is macOS-only.".to_string(),
        );
    }

    #[cfg(target_os = "macos")]
    if formats.contains(&Format::Au2)
        && let Some(home) = dirs::home_dir()
    {
        let cache = home.join("Library/Caches/AudioUnitCache");
        let _ = fs::remove_dir_all(&cache);
        crate::vprintln!("Cleared AU cache.");
    }

    super::print_command_summary("Installed:");
    eprintln!("\nDone. Restart your DAW to rescan.");
    Ok(())
}

fn print_help() {
    eprintln!(
        "\
Usage: cargo moose install [--clap] [--vst3] [--au2] [--au3] [--aax]
                           [--user|--system] [--shell] [--debug] [--no-build] [-p <crate>]
                           [--target-cpu <value>]

Build and install plugins into the host's plug-in directories. Defaults
to release. Defaults to whichever formats are in the plugin's Cargo.toml
default features (typically clap + vst3).

Per-format scope is per-user by default; pass --system for the shared
system directories. AU v3 is always system-scope. VST3 on
Windows defaults to system scope (the directory every commercial host
scans); pass --user for the per-user `%LOCALAPPDATA%\\Programs\\Common\\VST3`
location.

x86_64 builds default to `-C target-cpu=x86-64-v2` (SSE4.2 + POPCNT);
`--target-cpu v3` requires AVX2 on every user's machine. aarch64
builds use NEON unconditionally and get no extra flag. `--debug` builds
skip the default so they share plain cargo's target cache. Override
with `--target-cpu`.

Options:
  --clap           CLAP only
  --vst3           VST3 only
  --au2            AU v2 only (.component, macOS only)
  --au3            AU v3 only (.appex, macOS only)
  --aax            AAX only (.aaxplugin, macOS/Windows with AAX_SDK_PATH)
  --user           Install per-user (default; exception: VST3 on Windows
                   defaults to system - pass --user to override).
  --system         Install system-wide (sudo / admin required).
  --shell          Build dynamic shells + per-plugin logic dylibs.
  --debug          Cargo dev profile (faster compile, slower DSP).
  --no-build       Skip build, install existing artifacts.
  --features <list>
                   Extra Cargo features for the plugin crate, comma/space-
                   separated. Additive, applied to every underlying build.
                   Format features (clap/vst3/...) are reserved.
  --no-default-features
                   Don't re-add the plugin's non-format default features
                   (e.g. ara) to each per-format build.
  -p <crate>       Install only the plugin with this cargo crate name.
  --target-cpu <value>
                   Override the x86_64 default. Accepted values:
                     baseline   no flag (rustc default = x86-64 / SSE2)
                     v2|v3|v4   x86-64-v<N> (v3 is the implicit default)
                     native     -C target-cpu=native (local-dev only;
                                won't run on machines without the
                                build host's exact feature set)
                     <literal>  passed verbatim to rustc (apple-m1, znver4)
  -h, --help       Show this message"
    );
}

/// Resolve the per-format effective scope and print the policy note
/// (once per `cargo moose` invocation) when the user-visible result
/// differs from a plain `--user`: a hard upgrade (AU v3) or a
/// per-(format, OS) default (Windows VST3).
fn scope_for(format: Format, requested: Option<InstallScope>) -> InstallScope {
    let (effective, note) = effective_scope(format, requested);
    if let Some(msg) = note {
        note_once(msg);
    }
    effective
}

fn format_dylib(root: &Path, p: &PluginDef, suffix: &str) -> Result<PathBuf, CargoMooseError> {
    #[cfg(not(target_os = "macos"))]
    let dylib = release_lib(root, &format!("{}{suffix}", p.dylib_stem()));
    #[cfg(target_os = "macos")]
    let dylib = crate::release_bundle_bin(root, &p.dylib_stem(), suffix);
    if !dylib.exists() {
        return Err(format!("Missing: {}", dylib.display()).into());
    }
    Ok(dylib)
}

/// Assemble, populate sealed resources inside, and codesign a macOS plug-in
/// bundle (`Contents/MacOS/<exec>` + `Contents/Info.plist`).
#[cfg(target_os = "macos")]
fn install_macos_bundle(
    bundle: &Path,
    dylib: &Path,
    p: &PluginDef,
    plist_tag: &str,
    plist: &str,
    sudo: bool,
    write_resources: impl FnOnce(&Path) -> Res,
) -> Res {
    let contents = bundle.join("Contents");
    let macos_dir = contents.join("MacOS");
    let plist_tmp = tmp_manifests().join(format!("{}_{plist_tag}.plist", p.bundle_id));
    fs_ctx::write(&plist_tmp, plist)?;

    let dst_dylib = macos_dir.join(p.file_stem());
    let dst_plist = contents.join("Info.plist");
    if sudo {
        run_sudo("mkdir", &[OsStr::new("-p"), macos_dir.as_os_str()])?;
        run_sudo("cp", &[dylib.as_os_str(), dst_dylib.as_os_str()])?;
        run_sudo("cp", &[plist_tmp.as_os_str(), dst_plist.as_os_str()])?;
    } else {
        fs_ctx::create_dir_all(&macos_dir)?;
        fs_ctx::copy(dylib, dst_dylib)?;
        fs_ctx::copy(&plist_tmp, dst_plist)?;
    }

    // Sealed Resources must land before codesign so the signature covers them.
    write_resources(&contents)?;

    codesign_bundle(
        bundle.to_str().unwrap(),
        &crate::application_identity(),
        sudo,
    )
}

#[cfg(target_os = "macos")]
fn render_standard_plist(
    root: &Path,
    p: &PluginDef,
    config: &Config,
) -> Result<String, CargoMooseError> {
    let version = crate::resolve_plugin_version(root, p)?;
    Ok(crate::commands::package::stage::render_bundle_info_plist(
        p,
        config,
        &p.file_stem(),
        &version,
    ))
}

#[cfg(target_os = "macos")]
fn emit_bundle_presets(
    contents: &Path,
    factory_presets: Option<&FactoryPresets>,
    sudo: bool,
    tag: &str,
) -> Res {
    if let Some(fp) = factory_presets {
        presets::emit_native_preset_tree(fp, &contents.join("Resources/Presets"), sudo, tag)?;
    }
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
pub(crate) fn install_clap(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    scope: InstallScope,
    factory_presets: Option<&FactoryPresets>,
) -> Res {
    let dylib = format_dylib(root, p, "_clap")?;
    let clap_dir = scope.clap_dir();
    let bundle = clap_dir.join(format!("{}.clap", p.file_stem()));

    #[cfg(target_os = "macos")]
    {
        // CLAP on macOS uses the loadable-bundle layout that hosts
        // (Bitwig, Studio One) require per Apple's bundle conventions.
        // Earlier moose versions wrote a flat dylib renamed `.clap`;
        // if that's still on disk at `bundle`, clear it before
        // building the directory.
        let plist = render_standard_plist(root, p, config)?;
        let sudo = scope.needs_sudo();
        if bundle.exists() && !bundle.is_dir() {
            if sudo {
                run_sudo("rm", &[OsStr::new("-f"), bundle.as_os_str()])?;
            } else {
                fs::remove_file(&bundle)?;
            }
        }
        install_macos_bundle(&bundle, &dylib, p, "clap", &plist, sudo, |contents| {
            emit_bundle_presets(
                contents,
                factory_presets,
                sudo,
                &format!("{}-clap", p.bundle_id),
            )
        })?;
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Linux installs are always per-user; Windows system-scope
        // writes succeed when the cargo-moose process is elevated and
        // bubble an OS-level EACCES otherwise (Windows has no per-
        // command sudo - elevation is per-process via UAC).
        fs_ctx::create_dir_all(&clap_dir)?;
        fs_ctx::copy(&dylib, &bundle)?;
    }

    #[cfg(not(target_os = "macos"))]
    if let Some(fp) = factory_presets {
        // The `.clap` is a single file here, so presets land in a
        // `<stem>.presets/` sibling directory; the wrapper's
        // discovery provider derives the same path from its own
        // dylib location at scan time.
        presets::emit_native_preset_tree(
            fp,
            &clap_dir.join(format!("{}.presets", p.file_stem())),
            scope.needs_sudo(),
            &format!("{}-clap", p.bundle_id),
        )?;
    }

    crate::log_output(format!("CLAP: {}", bundle.display()));
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
fn install_vst3(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    scope: InstallScope,
    factory_presets: Option<&FactoryPresets>,
) -> Res {
    let dylib = format_dylib(root, p, "_vst3")?;
    let bundle = scope.vst3_dir().join(format!("{}.vst3", p.file_stem()));
    let moduleinfo = crate::vst3_moduleinfo::generate(&dylib, &p.file_stem(), true);

    #[cfg(target_os = "macos")]
    {
        let plist = render_standard_plist(root, p, config)?;
        let sudo = scope.needs_sudo();
        install_macos_bundle(&bundle, &dylib, p, "vst3", &plist, sudo, |contents| {
            if let Some(json) = &moduleinfo {
                if sudo {
                    let tmp = tmp_manifests().join(format!("{}_moduleinfo.json", p.bundle_id));
                    fs_ctx::write(&tmp, json)?;
                    let dst = bundle.join(crate::vst3_moduleinfo::PATH);
                    let dir = dst.parent().unwrap_or(contents);
                    run_sudo("mkdir", &[OsStr::new("-p"), dir.as_os_str()])?;
                    run_sudo("cp", &[tmp.as_os_str(), dst.as_os_str()])?;
                } else {
                    crate::vst3_moduleinfo::write(&bundle, json)?;
                }
            }
            Ok(())
        })?;
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        let (arch_subdir, ext) = if cfg!(target_os = "windows") {
            ("x86_64-win", "vst3")
        } else {
            ("x86_64-linux", "so")
        };
        let arch_dir = bundle.join("Contents").join(arch_subdir);
        fs_ctx::create_dir_all(&arch_dir)?;
        fs_ctx::copy(&dylib, arch_dir.join(format!("{}.{ext}", p.file_stem())))?;
        if let Some(json) = &moduleinfo {
            crate::vst3_moduleinfo::write(&bundle, json)?;
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    crate::log_output(format!("VST3: {}", bundle.display()));

    // The VST3 spec has no in-bundle preset location - hosts scan
    // the per-OS preset directories, so the files land there.
    if let Some(fp) = factory_presets {
        presets::emit_vst3_presets(fp, p, config, scope)?;
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn install_au(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    scope: InstallScope,
    factory_presets: Option<&FactoryPresets>,
) -> Res {
    // Profile-aware like every other format - hardcoding `release/`
    // here used to make `--debug` silently re-install a stale release
    // build.
    let dylib = crate::util::release_lib(root, &format!("{}_au", p.dylib_stem()));
    if !dylib.exists() {
        return Err(format!("Missing: {}", dylib.display()).into());
    }
    let bundle = scope
        .au_v2_dir()
        .join(format!("{}.component", p.file_stem()));
    let version = crate::resolve_plugin_version(root, p)?;
    let plist = crate::commands::package::stage::render_au2_info_plist(
        p,
        config,
        &p.file_stem(),
        &version,
    )?;
    let sudo = scope.needs_sudo();
    if sudo {
        let _ = run_sudo("rm", &[OsStr::new("-rf"), bundle.as_os_str()]);
    } else {
        let _ = fs::remove_dir_all(&bundle);
    }

    install_macos_bundle(&bundle, &dylib, p, "au", &plist, sudo, |contents| {
        // The shim's kAudioUnitProperty_FactoryPresets handler enumerates
        // these at runtime. Part of the sealed bundle - must precede codesign.
        emit_bundle_presets(
            contents,
            factory_presets,
            sudo,
            &format!("{}-au-bundle", p.bundle_id),
        )
    })?;
    crate::log_output(format!("AU:   {}", bundle.display()));

    // `.aupreset` files live outside the component bundle (the
    // `Library/Audio/Presets` walk hosts do), so they don't interact
    // with the codesign seal above.
    if let Some(fp) = factory_presets {
        presets::emit_au_presets(fp, p, config, scope)?;
    }
    Ok(())
}
