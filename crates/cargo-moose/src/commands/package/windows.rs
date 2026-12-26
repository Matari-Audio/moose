//! Windows packaging: Authenticode signing + Inno Setup installer.
//!
//! Flow: build each format (release) → stage into `target\package\windows\{suffix}\`
//! → Authenticode-sign binaries → render `.iss`
//! → run `ISCC.exe` → Authenticode-sign the installer → output to `dist\`.
//!
//! Builds are **universal by default** - both `x86_64-pc-windows-msvc` and
//! `aarch64-pc-windows-msvc` slices are produced and stitched into a single
//! Inno Setup installer that runs on both architectures. Bundle formats
//! (VST3) carry both archs in architecture-scoped subdirectories inside
//! the bundle and let the host pick at load time; single-file formats
//! (CLAP) use Inno Setup `Check:` directives to install the matching DLL for
//! the installing machine. Pass `--host-only` to skip the cross-arch build
//! for faster dev iteration (or use `--universal` explicitly as a no-op).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::PkgFormat;
use crate::install_scope::PkgScope;
use crate::{
    Config, PluginDef, Res, cargo_build, detect_default_features, load_config, project_root,
    read_workspace_version, release_lib_for_target, rustup_has_target, tag_ok, tag_warn,
    tmp_manifests,
};

// ---------------------------------------------------------------------------
// Target architectures
// ---------------------------------------------------------------------------

/// Windows CPU architecture we can build for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetArch {
    X64,
    Arm64,
}

impl TargetArch {
    /// Architecture of the host running `cargo moose package`. Currently x64
    /// always - we don't have arm64 Windows as a supported host yet.
    fn host() -> Self {
        if cfg!(target_arch = "aarch64") {
            TargetArch::Arm64
        } else {
            TargetArch::X64
        }
    }

    /// Rust target triple passed to `cargo build --target`.
    fn triple(self) -> &'static str {
        match self {
            TargetArch::X64 => "x86_64-pc-windows-msvc",
            TargetArch::Arm64 => "aarch64-pc-windows-msvc",
        }
    }

    /// Short tag used in staging paths (`target/package/windows/{bundle_id}/clap/{tag}/…`).
    fn tag(self) -> &'static str {
        match self {
            TargetArch::X64 => "x64",
            TargetArch::Arm64 => "arm64",
        }
    }

    /// Arch sub-directory name inside a VST3 bundle (e.g. `Contents/x86_64-win/`).
    /// Steinberg defined `x86_64-win` and `arm64-win` for VST3 bundles on Windows.
    fn vst3_bundle_subdir(self) -> &'static str {
        match self {
            TargetArch::X64 => "x86_64-win",
            TargetArch::Arm64 => "arm64-win",
        }
    }

    /// Inno Setup `Check:` predicate to guard this arch's `[Files]` entries.
    /// Returns the Pascal expression that should be true when the arch
    /// matches the machine running the installer.
    fn iss_check(self) -> &'static str {
        match self {
            TargetArch::X64 => "not IsArm64",
            TargetArch::Arm64 => "IsArm64",
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_package_windows(args: &[String], selection: &super::SuiteSelection) -> Res {
    let opts = parse_args(args)?;

    // Fail fast: `cargo moose package` ends with an Inno Setup run,
    // and dual-arch builds can spend 20+ minutes before reaching it.
    // Surface a missing toolchain now instead of after every cargo
    // build and signtool step. `--no-installer` skips
    // ISCC entirely, so the check is gated on that.
    if !opts.no_installer {
        require_iscc()?;
    }

    let target_cpu = opts
        .target_cpu_arg
        .as_deref()
        .map_or_else(Default::default, crate::util::parse_target_cpu_arg);
    crate::set_target_cpu(target_cpu);

    let config = load_config()?;
    let root = project_root();
    let version = read_workspace_version(&root).unwrap_or_else(|e| {
        eprintln!("WARNING: {e}; defaulting installer version to 0.0.0");
        "0.0.0".to_string()
    });

    let formats = resolve_formats(&config, opts.format_str.as_deref())?;
    let plugins = resolve_plugins(&config, opts.plugin_filter.as_deref())?;
    let archs = opts.archs();

    // `-p <crate>` narrows the per-plugin loop to one plugin; that
    // can't satisfy a multi-member suite. Skip suite installers when
    // -p is active so the run doesn't fail looking for unstaged
    // siblings at the suite step.
    let suites: Vec<crate::config::ResolvedSuite<'_>> = if opts.plugin_filter.is_some() {
        if !config.suites.is_empty() {
            eprintln!("(-p set; skipping suite installers - they need every member plugin staged)");
        }
        Vec::new()
    } else {
        config
            .suites
            .iter()
            .filter(|s| selection.want_suite(&s.name, &s.bundle_id))
            .map(|s| s.resolve(&config.plugin))
            .collect::<std::result::Result<_, _>>()?
    };
    let need_staging_for_suites = !selection.want_per_plugin() && !suites.is_empty();

    // Scope resolution: CLI > moose.toml [packaging] preferred_scope >
    // OS default (`--ask`).
    let scope = resolve_pkg_scope(opts.cli_scope, &config)?;
    eprintln!("Package scope: {}", scope.label());

    // Warn about missing signing credentials unless --no-sign was passed.
    if !opts.no_sign && !WindowsSigningEnv::from_env().is_configured() {
        eprintln!(
            "WARNING: no Windows signing credentials configured. Binaries and \
             installer will be unsigned. Pass --no-sign to silence this warning, or \
             set MOOSE_AZURE_ACCOUNT (+ MOOSE_AZURE_PROFILE), MOOSE_CERT_SHA1, or \
             MOOSE_PFX_PATH in .cargo/config.toml [env]. See \
             https://github.com/Matari-Audio/moose for the full list."
        );
    }

    build_all_formats(&plugins, &formats, &archs, &root)?;

    let dist_dir = moose_build::target_dir(&root).join("dist");
    fs::create_dir_all(&dist_dir)?;

    for p in &plugins {
        eprintln!("\nPackaging: {} ({})", p.name, archs_label(&archs));

        let staging = moose_build::target_dir(&root)
            .join("package/windows/plugin")
            .join(&p.bundle_id);
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging)?;

        let mut all_signable: Vec<PathBuf> = Vec::new();
        for &arch in &archs {
            let staged = stage_plugin(&root, &config, p, &formats, &staging, arch)?;
            all_signable.extend(staged.signable);
        }
        // Factory presets (arch-independent, not signed). Staged here
        // so all output modes carry them; the per-plugin `render_iss`
        // below references them via the returned flags.
        let presets = stage_windows_presets(&root, &config, p, &formats, &staging)?;

        if !opts.no_sign {
            sign_files(&all_signable)?;
        }

        if opts.no_installer {
            eprintln!(
                "  Skipped installer build (--no-installer). Staging at {}",
                staging.display()
            );
            continue;
        }

        if !selection.want_per_plugin() {
            // Suite-only output: keep the staging dir on disk so the
            // suite step below can reference it; skip per-plugin .iss /
            // ISCC / signtool.
            if need_staging_for_suites {
                eprintln!("  (--no-per-plugin) Skipping per-plugin .exe; staging kept for suite.");
            }
            continue;
        }

        let iss = render_iss(
            &config, p, &formats, &archs, &staging, &version, &dist_dir, scope, presets,
        );
        let iss_path = staging.join("installer.iss");
        fs::write(&iss_path, &iss)?;
        run_iscc(&iss_path)?;

        let installer = dist_dir.join(format!(
            "{}-{}-windows{}.exe",
            p.crate_name,
            version,
            scope.dist_suffix()
        ));
        if !installer.exists() {
            return Err(format!(
                "ISCC reported success but installer is missing: {}",
                installer.display()
            )
            .into());
        }

        // Inno Setup's bootstrap is ~700 KB on its own; any installer
        // with actual payload should be well above the 50 KB floor.
        // Catches `.iss` regressions that compress to nothing.
        super::verify::assert_min_size(&installer)?;

        if !opts.no_sign {
            sign_files(std::slice::from_ref(&installer))?;
        }
        eprintln!("  Installer: {}", installer.display());
    }

    if !suites.is_empty() {
        eprintln!("\nSuite installers");
        let plugins_root = moose_build::target_dir(&root).join("package/windows/plugin");
        let suite_root = moose_build::target_dir(&root).join("package/windows/suite");
        for suite in &suites {
            package_one_suite(
                &config,
                suite,
                &formats,
                &archs,
                &plugins_root,
                &suite_root,
                &version,
                &dist_dir,
                scope,
                opts.no_sign,
            )?;
        }
    }

    eprintln!("\nDone. Installers in {}", dist_dir.display());
    Ok(())
}

fn archs_label(archs: &[TargetArch]) -> String {
    archs.iter().map(|a| a.tag()).collect::<Vec<_>>().join("+")
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

// Sparse independent CLI flags; bitflags would just add ceremony.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct Opts {
    plugin_filter: Option<String>,
    format_str: Option<String>,
    no_sign: bool,
    no_installer: bool,
    /// Build only the host arch. Default is universal (x64 + ARM64) so a
    /// single `cargo moose package` run produces the release artefact users
    /// expect; `--host-only` opts out for dev iteration speed.
    host_only: bool,
    /// Install scope the resulting installer targets. `--ask` (the
    /// default) lets the end user pick at install time via Inno
    /// Setup's "Choose installation mode" page; `--user` /
    /// `--system` hard-lock to one mode.
    cli_scope: Option<PkgScope>,
    /// Raw `--target-cpu` value (parsed into `TargetCpu` via
    /// `parse_target_cpu_arg`). `None` keeps the per-arch default.
    target_cpu_arg: Option<String>,
}

impl Opts {
    fn archs(&self) -> Vec<TargetArch> {
        if self.host_only {
            vec![TargetArch::host()]
        } else {
            vec![TargetArch::X64, TargetArch::Arm64]
        }
    }
}

fn set_cli_scope(slot: &mut Option<PkgScope>, want: PkgScope) -> Res {
    if let Some(prev) = *slot
        && prev != want
    {
        return Err("--user, --system, and --ask are mutually exclusive".into());
    }
    *slot = Some(want);
    Ok(())
}

fn resolve_pkg_scope(
    cli: Option<PkgScope>,
    config: &Config,
) -> Result<PkgScope, crate::CargoMooseError> {
    if let Some(s) = cli {
        return Ok(s);
    }
    if let Some(ref raw) = config.packaging.preferred_scope {
        return raw.parse::<PkgScope>().map_err(Into::into);
    }
    Ok(PkgScope::os_default())
}

fn parse_args(args: &[String]) -> std::result::Result<Opts, crate::CargoMooseError> {
    let mut opts = Opts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                opts.plugin_filter = Some(crate::util::arg_value(args, &mut i, "-p")?.to_string());
            }
            "--formats" => {
                opts.format_str =
                    Some(crate::util::arg_value(args, &mut i, "--formats")?.to_string());
            }
            "--no-sign" => opts.no_sign = true,
            "--no-installer" => opts.no_installer = true,
            "--user" => set_cli_scope(&mut opts.cli_scope, PkgScope::User)?,
            "--system" => set_cli_scope(&mut opts.cli_scope, PkgScope::System)?,
            "--ask" => set_cli_scope(&mut opts.cli_scope, PkgScope::Ask)?,
            // Universal is the default; accepted explicitly as a no-op so
            // existing CI scripts (and cross-platform invocations) keep working.
            // Bodies match `--no-notarize` - kept as separate arms so each
            // flag's rationale stays adjacent to its name.
            #[allow(clippy::match_same_arms)]
            "--universal" => {}
            "--host-only" => opts.host_only = true,
            "--target-cpu" => {
                opts.target_cpu_arg =
                    Some(crate::util::arg_value(args, &mut i, "--target-cpu")?.to_string());
            }
            // --no-notarize is a macOS concept; accept and ignore on Windows so
            // cross-platform CI scripts don't break.
            "--no-notarize" => {}
            other => return Err(format!("unknown flag: {other}").into()),
        }
        i += 1;
    }
    Ok(opts)
}

fn resolve_formats(
    config: &Config,
    format_str: Option<&str>,
) -> std::result::Result<Vec<PkgFormat>, crate::CargoMooseError> {
    let raw = if let Some(s) = format_str {
        PkgFormat::parse_list(s)?
    } else if !config.packaging.formats.is_empty() {
        PkgFormat::parse_list(&config.packaging.formats.join(","))?
    } else {
        let available: HashSet<String> = detect_default_features();
        let mut fmts = Vec::new();
        if available.contains("clap") {
            fmts.push(PkgFormat::Clap);
        }
        if available.contains("vst3") {
            fmts.push(PkgFormat::Vst3);
        }
        if available.contains("aax")
            && crate::commands::install::aax::resolve_aax_sdk_path().is_some()
        {
            fmts.push(PkgFormat::Aax);
        }
        if available.contains("standalone") {
            fmts.push(PkgFormat::Standalone);
        }
        fmts
    };

    // AU v2 / v3 are macOS-only. Drop silently: cross-platform moose.toml
    // files shouldn't error on the Windows runner just because they list
    // au2/au3 for macOS.
    let formats: Vec<PkgFormat> = raw
        .into_iter()
        .filter(|f| !matches!(f, PkgFormat::Au2 | PkgFormat::Au3))
        .collect();

    if formats.is_empty() {
        return Err("no Windows-eligible formats selected (AU is macOS-only)".into());
    }
    Ok(formats)
}

fn resolve_plugins<'a>(
    config: &'a Config,
    filter: Option<&str>,
) -> std::result::Result<Vec<&'a PluginDef>, crate::CargoMooseError> {
    crate::commands::pick_plugins(config, filter)
}

// ---------------------------------------------------------------------------
// Build
// ---------------------------------------------------------------------------

/// Run the cargo builds for each selected format x arch. One
/// `cargo build` per format with distinct `--features` so the
/// format-specific code paths can't cross-contaminate, plus an outer
/// loop over architectures.
///
/// Within a single arch the dylib at `target/{triple}/release/{stem}.dll` is
/// overwritten by successive format builds, so we save per-format copies
/// (`{stem}_clap`, `{stem}_vst3`) after each
/// build. Archs have separate `target/{triple}/` directories so they don't
/// clash with each other.
fn build_all_formats(
    plugins: &[&PluginDef],
    formats: &[PkgFormat],
    archs: &[TargetArch],
    root: &Path,
) -> Res {
    let dt = ""; // MACOSX_DEPLOYMENT_TARGET is ignored on Windows

    let has_clap = formats.iter().any(|f| matches!(f, PkgFormat::Clap));
    let has_vst3 = formats.iter().any(|f| matches!(f, PkgFormat::Vst3));
    let has_aax = formats.iter().any(|f| matches!(f, PkgFormat::Aax));
    let has_standalone = formats.iter().any(|f| matches!(f, PkgFormat::Standalone));

    for &arch in archs {
        eprintln!("Building for {}", arch.tag());
        let triple = arch.triple();

        if has_clap {
            eprintln!("Building CLAP ({})...", arch.tag());
            let mut build_args: Vec<String> = vec!["--target".into(), triple.into()];
            for p in plugins {
                build_args.push("-p".into());
                build_args.push(p.crate_name.clone());
            }
            build_args.extend_from_slice(&[
                "--no-default-features".into(),
                "--features".into(),
                "clap".into(),
            ]);
            let arg_refs: Vec<&str> = build_args.iter().map(std::string::String::as_str).collect();
            cargo_build(&[], &arg_refs, dt)?;
            for p in plugins {
                let src = release_lib_for_target(root, &p.dylib_stem(), Some(triple));
                let saved =
                    release_lib_for_target(root, &format!("{}_clap", p.dylib_stem()), Some(triple));
                if src.exists() {
                    fs::copy(&src, &saved)?;
                    if triple == moose_build::host_triple() {
                        crate::param_index::write_param_index(root, p, &saved)?;
                    }
                }
            }
        }

        if has_vst3 {
            eprintln!("Building VST3 ({})...", arch.tag());
            let mut build_args: Vec<String> = vec!["--target".into(), triple.into()];
            for p in plugins {
                build_args.push("-p".into());
                build_args.push(p.crate_name.clone());
            }
            build_args.extend_from_slice(&[
                "--no-default-features".into(),
                "--features".into(),
                "vst3".into(),
            ]);
            let arg_refs: Vec<&str> = build_args.iter().map(std::string::String::as_str).collect();
            cargo_build(&[], &arg_refs, dt)?;
            for p in plugins {
                let src = release_lib_for_target(root, &p.dylib_stem(), Some(triple));
                let saved =
                    release_lib_for_target(root, &format!("{}_vst3", p.dylib_stem()), Some(triple));
                if src.exists() {
                    fs::copy(&src, &saved)?;
                    if !has_clap && triple == moose_build::host_triple() {
                        crate::param_index::write_param_index(root, p, &saved)?;
                    }
                }
            }
        }

        if has_aax {
            eprintln!("Building AAX ({})...", arch.tag());
            let mut build_args: Vec<String> = vec!["--target".into(), triple.into()];
            for p in plugins {
                build_args.push("-p".into());
                build_args.push(p.crate_name.clone());
            }
            build_args.extend_from_slice(&[
                "--no-default-features".into(),
                "--features".into(),
                "aax".into(),
            ]);
            let arg_refs: Vec<&str> = build_args.iter().map(std::string::String::as_str).collect();
            cargo_build(&[], &arg_refs, dt)?;
            for p in plugins {
                let src = crate::release_static_for_target(root, &p.dylib_stem(), Some(triple));
                let saved = crate::release_static_for_target(
                    root,
                    &format!("{}_aax", p.dylib_stem()),
                    Some(triple),
                );
                if src.exists() {
                    fs::copy(&src, &saved)?;
                }
            }
        }

        if has_standalone {
            // Standalone is a `[[bin]]` not a cdylib, so the build
            // outputs land at `target/{triple}/release/{bin_stem}.exe`
            // - no per-format suffix to manage. We just leave the
            // per-arch outputs in place; `stage_standalone` reads
            // them directly.
            //
            // Suppress the stray console window the packaged `.exe`
            // would otherwise pop next to the plugin GUI when launched
            // from Start Menu / Explorer. Done at the build level (not
            // a `#![windows_subsystem = "windows"]` attribute on every
            // plugin's `main.rs`) so plugin authors get this for free.
            // `/ENTRY:mainCRTStartup` keeps the standard Rust entry
            // point - without it, `link.exe` defaults to `WinMainCRTStartup`
            // under `/SUBSYSTEM:WINDOWS` and fails because Rust didn't
            // emit a `WinMain`. `moose_standalone::run` re-attaches to
            // the parent console at startup, so `--help`, `--list-devices`,
            // and error diagnostics still print when the same `.exe` is
            // run from cmd or PowerShell. Override with
            // `MOOSE_STANDALONE_KEEP_CONSOLE=1` (or in `.cargo/config.toml`
            // `[env]`) when you want the console subsystem back -
            // useful for debugging a release build's startup output.
            //
            // Per-bin via `cargo rustc --bin` rather than `RUSTFLAGS`
            // on a multi-target `cargo build`: RUSTFLAGS is process-
            // global, so it would also be applied to the plugin's own
            // cdylib link step (which happens because the bin depends
            // on the lib). `/SUBSYSTEM:WINDOWS /ENTRY:mainCRTStartup`
            // on a DLL link tells `link.exe` to look for `main`, and
            // it fails with `LNK2019: unresolved external symbol main`.
            // `cargo rustc -- <flags>` only forwards the flags to the
            // chosen target's final rustc invocation.
            eprintln!("Building Standalone ({})...", arch.tag());
            let keep_console = crate::read_build_env("MOOSE_STANDALONE_KEEP_CONSOLE")
                .is_some_and(|v| v != "0" && !v.is_empty());
            let link_args: &[&str] = if keep_console {
                &[]
            } else {
                &[
                    "-C",
                    "link-arg=/SUBSYSTEM:WINDOWS",
                    "-C",
                    "link-arg=/ENTRY:mainCRTStartup",
                ]
            };
            let base_args: Vec<String> = vec![
                "--target".into(),
                triple.into(),
                "--no-default-features".into(),
                "--features".into(),
                "standalone".into(),
            ];
            let base_refs: Vec<&str> = base_args.iter().map(std::string::String::as_str).collect();
            for p in plugins {
                let bin_name = crate::read_standalone_bin_name(&p.crate_name)
                    .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
                crate::cargo_rustc_bin(&[], &base_refs, &p.crate_name, &bin_name, link_args)?;
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Staging
// ---------------------------------------------------------------------------

struct StagedPlugin {
    /// Files to feed signtool for one arch's staging pass.
    signable: Vec<PathBuf>,
}

/// Stage a single plugin for one architecture. Multi-arch packaging calls
/// this once per arch; the bundle formats (VST3) accumulate arch-scoped
/// subdirectories in the same bundle root across calls.
fn stage_plugin(
    root: &Path,
    config: &Config,
    p: &PluginDef,
    formats: &[PkgFormat],
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<StagedPlugin, crate::CargoMooseError> {
    let mut signable = Vec::new();
    for fmt in formats {
        eprint!("  Staging {} ({})... ", fmt.label(), arch.tag());
        match fmt {
            PkgFormat::Clap => {
                signable.push(stage_clap(root, p, staging, arch)?);
            }
            PkgFormat::Vst3 => {
                signable.push(stage_vst3(root, p, staging, arch)?);
            }
            PkgFormat::Aax => {
                signable.push(stage_aax(root, config, p, staging, arch)?);
            }
            PkgFormat::Au2 | PkgFormat::Au3 => {
                return Err("AU is macOS-only; should have been filtered".into());
            }
            PkgFormat::Standalone => {
                signable.push(stage_standalone(root, p, staging, arch)?);
            }
        }
        eprintln!("ok");
    }
    Ok(StagedPlugin { signable })
}

fn stage_aax(
    root: &Path,
    config: &Config,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoMooseError> {
    let aax_dir = staging.join("aax").join(arch.tag());
    fs::create_dir_all(&aax_dir)?;
    if !crate::commands::install::aax::emit_aax_bundle(
        root,
        p,
        config,
        &aax_dir,
        Some(arch.triple()),
        &[],
    )? {
        return Err(
            "AAX packaging requested, but AAX_SDK_PATH is not set to a valid Avid AAX SDK directory."
                .into(),
        );
    }
    Ok(aax_dir
        .join(format!("{}.aaxplugin", p.file_stem()))
        .join("Contents")
        .join(arch.tag())
        .join(format!("{}.aaxplugin", p.file_stem())))
}

fn stage_clap(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoMooseError> {
    let dll = release_lib_for_target(
        root,
        &format!("{}_clap", p.dylib_stem()),
        Some(arch.triple()),
    );
    if !dll.exists() {
        return Err(format!("Missing: {}", dll.display()).into());
    }
    let dst_dir = staging.join("clap").join(arch.tag());
    fs::create_dir_all(&dst_dir)?;
    let dst = dst_dir.join(format!("{}.clap", p.file_stem()));
    fs::copy(&dll, &dst)?;
    Ok(dst)
}

/// Stage the standalone host `.exe` for one architecture. Build step
/// upstream produced `target/{triple}/release/{bin_stem}.exe`; we copy
/// it to `<staging>/standalone/<arch>/{bin_stem}.exe`, embed the
/// per-monitor v2 DPI manifest (crisp editor on non-100% displays),
/// and - if the plugin sets `windows_icon` and the path resolves on
/// disk - embed it as the standalone's `RT_GROUP_ICON`. Returned path
/// is fed to signtool.
fn stage_standalone(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoMooseError> {
    let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
        .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
    let exe_name = format!("{bin_stem}.exe");

    let built = moose_build::target_dir(root)
        .join(arch.triple())
        .join("release")
        .join(&exe_name);
    if !built.exists() {
        return Err(format!(
            "Standalone build produced no binary at {}. \
             Make sure the plugin's Cargo.toml declares a [[bin]] target named '{bin_stem}'.",
            built.display()
        )
        .into());
    }

    let dst_dir = staging.join("standalone").join(arch.tag());
    fs::create_dir_all(&dst_dir)?;
    let dst = dst_dir.join(&exe_name);
    fs::copy(&built, &dst)?;
    super::windows_manifest::embed_dpi_manifest(&dst)?;
    if let Some(icon) = plugin_windows_icon(p, root) {
        super::windows_manifest::embed_icon(&dst, &icon)?;
    }
    Ok(dst)
}

/// Resolve `[[plugin]].windows_icon` to an absolute on-disk path.
/// Missing file → `None` (non-fatal: a developer mid-rebrand
/// shouldn't get a packaging error from a stale path).
fn plugin_windows_icon(p: &PluginDef, root: &Path) -> Option<PathBuf> {
    p.windows_icon
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists())
}

fn stage_vst3(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoMooseError> {
    // VST3 on Windows is a bundle directory. Multi-arch bundles carry both
    // arch subdirs side-by-side - the host picks at load time.
    let dll = release_lib_for_target(
        root,
        &format!("{}_vst3", p.dylib_stem()),
        Some(arch.triple()),
    );
    if !dll.exists() {
        return Err(format!("Missing: {}", dll.display()).into());
    }
    let bundle_root = staging.join("vst3");
    let bundle = bundle_root.join(format!("{}.vst3", p.file_stem()));
    let arch_dir = bundle.join("Contents").join(arch.vst3_bundle_subdir());
    fs::create_dir_all(&arch_dir)?;
    let inner = arch_dir.join(format!("{}.vst3", p.file_stem()));
    fs::copy(&dll, &inner)?;
    // Multi-arch bundles share one moduleinfo.json; the host-arch pass
    // writes it.
    let host_arch = arch.triple() == moose_build::host_triple();
    // The metadata reader keeps its library mapped; sign the separate staged copy.
    if host_arch && let Some(json) = crate::vst3_moduleinfo::generate(&dll, &p.file_stem(), true) {
        crate::vst3_moduleinfo::write(&bundle, &json)?;
    }
    Ok(inner)
}

/// Which factory-preset payloads were staged, to drive the extra
/// `[Files]` entries in `render_iss`.
#[derive(Default, Clone, Copy)]
struct WindowsPresets {
    /// CLAP `<stem>.presets/` sibling staged under `clap-presets/`.
    clap: bool,
    /// VST3 `.vstpreset` tree staged under `vst3-presets/`.
    vst3: bool,
    /// Standalone `<bin_stem>.presets/` sibling staged under
    /// `standalone-presets/`, installed next to the `.exe` in `{app}`.
    standalone: bool,
}

/// Emit `p`'s factory presets into the Windows staging tree, once
/// (presets are arch-independent). CLAP gets a `<stem>.presets/`
/// sibling, VST3 presets stage as a loose `<Vendor>/<Plugin>/` tree the installer
/// merges into the shared VST3 Presets folder, and the standalone gets
/// a `<bin_stem>.presets/` sibling the installer drops next to its
/// `.exe`. No-op when the plugin ships no preset library.
fn stage_windows_presets(
    root: &Path,
    config: &Config,
    p: &PluginDef,
    formats: &[PkgFormat],
    staging: &Path,
) -> std::result::Result<WindowsPresets, crate::CargoMooseError> {
    use crate::commands::install::presets;

    let Some(fp) = presets::load_factory_presets(root, p, config)? else {
        return Ok(WindowsPresets::default());
    };
    let mut out = WindowsPresets::default();

    if formats.contains(&PkgFormat::Clap) {
        let dir = staging
            .join("clap-presets")
            .join(format!("{}.presets", p.file_stem()));
        presets::emit_native_preset_tree(&fp, &dir, false, &format!("{}-clap", p.bundle_id))?;
        out.clap = true;
    }
    if formats.contains(&PkgFormat::Vst3) {
        let payload = presets::vst3_preset_payload(&fp, p, config);
        out.vst3 = !payload.is_empty();
        for (rel, bytes) in &payload {
            let dst = staging.join("vst3-presets").join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst, bytes)?;
        }
    }
    if formats.contains(&PkgFormat::Standalone) {
        // The installed standalone resolves factory presets from a
        // sibling `<bin_stem>.presets/` next to its `.exe`
        // (`standalone_factory_root`). Stage that tree under a
        // placeholder exe path so the directory name matches exactly
        // what `emit_standalone_factory` writes for `cargo moose run`
        // and the macOS bundle - the installer then drops it into
        // `{app}` beside the real `.exe`.
        let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
            .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
        let placeholder_exe = staging
            .join("standalone-presets")
            .join(format!("{bin_stem}.exe"));
        presets::emit_standalone_factory(root, p, config, &placeholder_exe)?;
        out.standalone = true;
    }
    Ok(out)
}

/// Whether a plugin's CLAP / VST3 preset payloads are present in its
/// staging dir (emitted by [`stage_windows_presets`]). Lets the suite
/// renderer pick them up without threading per-plugin flags through.
fn detect_windows_presets(p: &PluginDef, staging: &Path) -> WindowsPresets {
    let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
        .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
    WindowsPresets {
        clap: staging
            .join("clap-presets")
            .join(format!("{}.presets", p.file_stem()))
            .is_dir(),
        vst3: staging.join("vst3-presets").is_dir(),
        standalone: staging
            .join("standalone-presets")
            .join(format!("{bin_stem}.presets"))
            .is_dir(),
    }
}

/// `[Files]` entries for the staged presets: the CLAP `<stem>.presets/`
/// sibling, the VST3 preset tree, and the standalone
/// `<bin_stem>.presets/` sibling. Inno `[Files]`
/// merges into the destination (it never wipes), so dropping the VST3
/// tree into the shared preset folder leaves user presets intact.
/// `component_prefix` namespaces the `Components:` clause for suite
/// installers (`<plugin>\clap`); `None` for the per-plugin installer.
fn iss_preset_files(
    p: &PluginDef,
    staging: &Path,
    scope: PkgScope,
    presets: WindowsPresets,
    component_prefix: Option<&str>,
) -> String {
    let comp = |suffix: &str| -> String {
        match component_prefix {
            Some(prefix) => format!("{prefix}\\{suffix}"),
            None => suffix.to_string(),
        }
    };
    let mut out = String::new();
    if presets.clap {
        let src = staging
            .join("clap-presets")
            .join(format!("{}.presets", p.file_stem()))
            .join("*");
        let name = iss_escape_quoted(&p.file_stem());
        let dest = format!("{}\\CLAP\\{name}.presets", scoped_cf(scope));
        out.push_str(&iss_dual_dest(
            &iss_escape_path(&src),
            &dest,
            &comp("clap"),
            None,
            /* is_dir = */ true,
        ));
    }
    if presets.vst3 {
        let src = staging.join("vst3-presets").join("*");
        // System scope -> %PROGRAMDATA%, otherwise the user's Documents,
        // mirroring the runtime VST3 preset root.
        let dest = if matches!(scope, PkgScope::System) {
            "{commonappdata}\\VST3 Presets"
        } else {
            "{userdocs}\\VST3 Presets"
        };
        out.push_str(&iss_dual_dest(
            &iss_escape_path(&src),
            dest,
            &comp("vst3"),
            None,
            /* is_dir = */ true,
        ));
    }
    if presets.standalone {
        // Factory presets ride next to the `.exe` in `{app}` as a
        // sibling `<bin_stem>.presets/` - the exact path the installed
        // standalone resolves at runtime. Gated under the `standalone`
        // component so a custom install that drops the standalone also
        // drops its presets.
        let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
            .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
        let src = staging
            .join("standalone-presets")
            .join(format!("{bin_stem}.presets"))
            .join("*");
        let dest = format!("{{app}}\\{}.presets", iss_escape_quoted(&bin_stem));
        out.push_str(&iss_dual_dest(
            &iss_escape_path(&src),
            &dest,
            &comp("standalone"),
            None,
            /* is_dir = */ true,
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Authenticode signing (signtool.exe)
// ---------------------------------------------------------------------------

/// Authenticode signing credentials, read from per-developer build
/// env (`.cargo/config.toml [env]` or shell). One of three credential
/// sources must be set: Azure Trusted Signing, a cert thumbprint
/// already in the store, or a `.pfx` file.
struct WindowsSigningEnv {
    azure_account: Option<String>,
    azure_profile: Option<String>,
    azure_endpoint: Option<String>,
    azure_dlib: Option<String>,
    cert_sha1: Option<String>,
    cert_store: Option<String>,
    pfx_path: Option<String>,
    pfx_password: Option<String>,
    timestamp_url: String,
}

impl WindowsSigningEnv {
    fn from_env() -> Self {
        Self {
            azure_account: crate::read_build_env("MOOSE_AZURE_ACCOUNT"),
            azure_profile: crate::read_build_env("MOOSE_AZURE_PROFILE"),
            azure_endpoint: crate::read_build_env("MOOSE_AZURE_ENDPOINT"),
            azure_dlib: crate::read_build_env("MOOSE_AZURE_DLIB"),
            cert_sha1: crate::read_build_env("MOOSE_CERT_SHA1"),
            cert_store: crate::read_build_env("MOOSE_CERT_STORE"),
            pfx_path: crate::read_build_env("MOOSE_PFX_PATH"),
            pfx_password: crate::read_build_env("MOOSE_PFX_PASSWORD"),
            timestamp_url: crate::read_build_env("MOOSE_TIMESTAMP_URL")
                .unwrap_or_else(|| "http://timestamp.digicert.com".to_string()),
        }
    }

    fn is_configured(&self) -> bool {
        self.azure_account.is_some() || self.cert_sha1.is_some() || self.pfx_path.is_some()
    }
}

fn sign_files(files: &[PathBuf]) -> Res {
    if files.is_empty() {
        return Ok(());
    }
    let env = WindowsSigningEnv::from_env();
    if !env.is_configured() {
        // No creds - emit a single notice and carry on. The warning at the top
        // of cmd_package already covered the "why."
        return Ok(());
    }
    let signtool = locate_signtool()
        .ok_or("signtool.exe not found on PATH. Install the Windows 10 SDK or Windows 11 SDK.")?;

    let mut args: Vec<String> = vec![
        "sign".into(),
        "/fd".into(),
        "SHA256".into(),
        "/tr".into(),
        env.timestamp_url.clone(),
        "/td".into(),
        "SHA256".into(),
    ];

    // Credential source - Azure wins, then thumbprint, then pfx.
    if let (Some(account), Some(profile)) = (&env.azure_account, &env.azure_profile) {
        let dlib = env.azure_dlib.clone().unwrap_or_else(default_azure_dlib);
        let endpoint = azure_endpoint(env.azure_endpoint.as_deref());
        let metadata_path = tmp_manifests().join("moose_azure_signing_metadata.json");
        let metadata = format!(
            r#"{{
  "Endpoint": "{endpoint}",
  "CodeSigningAccountName": "{account}",
  "CertificateProfileName": "{profile}"
}}"#,
        );
        fs::write(&metadata_path, metadata)?;
        args.extend_from_slice(&[
            "/dlib".into(),
            dlib,
            "/dmdf".into(),
            metadata_path.display().to_string(),
        ]);
    } else if let Some(sha1) = &env.cert_sha1 {
        args.extend_from_slice(&["/sha1".into(), sha1.clone()]);
        if let Some(store) = &env.cert_store {
            args.extend_from_slice(&["/s".into(), store.clone()]);
        }
    } else if let Some(pfx) = &env.pfx_path {
        args.extend_from_slice(&["/f".into(), pfx.clone()]);
        if let Some(pw) = &env.pfx_password {
            args.extend_from_slice(&["/p".into(), pw.clone()]);
        }
    }

    for f in files {
        args.push(f.display().to_string());
    }

    eprintln!("  signtool: signing {} file(s)", files.len());
    let status = Command::new(&signtool).args(&args).status()?;
    if !status.success() {
        return Err("signtool failed".into());
    }
    Ok(())
}

fn default_azure_dlib() -> String {
    r"C:\Program Files\Microsoft Trusted Signing Client\bin\x64\Azure.CodeSigning.Dlib.dll"
        .to_string()
}

fn azure_endpoint(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) if v.starts_with("http://") || v.starts_with("https://") => v.to_string(),
        Some(v) => format!("https://{}.codesigning.azure.net", v.trim_matches('/')),
        None => "https://eus.codesigning.azure.net".to_string(),
    }
}

fn locate_signtool() -> Option<PathBuf> {
    if let Ok(p) = which("signtool.exe") {
        return Some(p);
    }
    let candidates = [r"C:\Program Files (x86)\Windows Kits\10\bin\x64\signtool.exe"];
    for c in &candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Some(p);
        }
    }
    // Fallback: highest-versioned SDK subdir. Win10 SDK directory
    // names sort correctly lexically (`10.0.22621.0` > `10.0.19041.0`),
    // so `Iterator::max` on the path pulls out the newest.
    let sdk_bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    fs::read_dir(&sdk_bin)
        .ok()?
        .flatten()
        .map(|e| e.path().join(r"x64\signtool.exe"))
        .filter(|p| p.exists())
        .max()
}

pub(crate) fn locate_iscc() -> Option<PathBuf> {
    if let Ok(p) = which("ISCC.exe") {
        return Some(p);
    }
    for c in [
        r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 6\ISCC.exe",
    ] {
        let p = PathBuf::from(c);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn which(name: &str) -> Result<PathBuf, std::io::Error> {
    let path = std::env::var_os("PATH")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "PATH not set"))?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        name.to_string(),
    ))
}

// ---------------------------------------------------------------------------
// Inno Setup
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_iss(
    config: &Config,
    p: &PluginDef,
    formats: &[PkgFormat],
    archs: &[TargetArch],
    staging: &Path,
    version: &str,
    dist_dir: &Path,
    scope: PkgScope,
    presets: WindowsPresets,
) -> String {
    let publisher = config
        .windows
        .packaging
        .publisher
        .as_deref()
        .unwrap_or(&config.vendor.name);
    let publisher_url = config
        .windows
        .packaging
        .publisher_url
        .clone()
        .or_else(|| config.vendor.url.clone())
        .unwrap_or_default();

    let app_id = config
        .windows
        .packaging
        .app_id
        .clone()
        .unwrap_or_else(|| format!("{}.{}", config.vendor.id, p.bundle_id));

    let root = project_root();

    let installer_icon = config
        .windows
        .packaging
        .installer_icon
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let welcome_bmp = config
        .windows
        .packaging
        .welcome_bmp
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let license_rtf = config
        .windows
        .packaging
        .license_rtf
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());

    let universal = archs.len() > 1;

    let mut setup = String::new();
    setup.push_str("[Setup]\r\n");
    let _ = write!(setup, "AppId={{{{{}}}}}\r\n", iss_escape_directive(&app_id));
    let _ = write!(setup, "AppName={}\r\n", iss_escape_directive(&p.name));
    let _ = write!(setup, "AppVersion={}\r\n", iss_escape_directive(version));
    let _ = write!(
        setup,
        "AppPublisher={}\r\n",
        iss_escape_directive(publisher)
    );
    if !publisher_url.is_empty() {
        let _ = write!(
            setup,
            "AppPublisherURL={}\r\n",
            iss_escape_directive(&publisher_url)
        );
    }
    // `{autopf}` resolves to `{commonpf}` in admin install mode and
    // `{userpf}` (`%LOCALAPPDATA%\Programs`) in non-admin mode - right
    // for `--ask`. `--user` pins to `{userpf}` directly so the
    // standalone .exe never lands system-wide under `--user`.
    let pf_const = scoped_pf(scope);
    // `DefaultDirName` is a real path - any `/` in `p.name` would be
    // parsed as a directory separator by Inno (and downstream Windows
    // file APIs reject literal `/` in a leaf name), so route through
    // the same `file_stem` the install side uses. `AppName` /
    // `UninstallDisplayName` above still show the raw display name.
    let _ = write!(
        setup,
        "DefaultDirName={}\\{}\\{}\r\n",
        pf_const,
        iss_escape_directive(publisher),
        iss_escape_directive(&p.file_stem()),
    );
    setup.push_str("DisableDirPage=yes\r\n");
    let _ = write!(setup, "OutputDir={}\r\n", iss_escape_path(dist_dir));
    // Output filename uses `crate_name` so plugins-vs-suites + the
    // three OSes all line up on a single slug-style basename - see
    // matching note in `macos.rs::run_productbuild` for the
    // reasoning. The wizard UI still shows the display `p.name`
    // (set above as the `AppName`); only the .exe filename changes.
    let _ = write!(
        setup,
        "OutputBaseFilename={}-{}-windows\r\n",
        iss_escape_directive(&p.crate_name),
        iss_escape_directive(version),
    );
    setup.push_str("Compression=lzma2\r\n");
    setup.push_str("SolidCompression=yes\r\n");
    if universal {
        // x64compatible includes both x64 and ARM64 hosts; that's what we want
        // for a universal installer. Inno Setup 6.3+ exposes IsArm64 so [Files]
        // entries can split on arch.
        setup.push_str("ArchitecturesInstallIn64BitMode=x64compatible\r\n");
        setup.push_str("ArchitecturesAllowed=x64compatible\r\n");
    } else {
        // Single-arch x64 installer. Explicitly rule out ARM64 so the installer
        // doesn't run on machines where none of its binaries would work.
        setup.push_str("ArchitecturesInstallIn64BitMode=x64compatible\r\n");
        setup.push_str("ArchitecturesAllowed=x64compatible and not arm64\r\n");
    }
    write_privileges_required(&mut setup, scope);
    setup.push_str("WizardStyle=modern\r\n");
    setup.push_str("UninstallDisplayName=");
    setup.push_str(&iss_escape_directive(&p.name));
    setup.push_str("\r\n");
    if let Some(icon) = &installer_icon {
        let _ = write!(setup, "SetupIconFile={}\r\n", iss_escape_path(icon));
    }
    if let Some(bmp) = &welcome_bmp {
        let _ = write!(setup, "WizardImageFile={}\r\n", iss_escape_path(bmp));
    }
    if let Some(rtf) = &license_rtf {
        let _ = write!(setup, "LicenseFile={}\r\n", iss_escape_path(rtf));
    }
    setup.push_str("\r\n");

    // [Types] - full vs custom
    setup.push_str("[Types]\r\n");
    setup.push_str("Name: \"full\"; Description: \"Full installation\"\r\n");
    setup.push_str(
        "Name: \"custom\"; Description: \"Custom installation\"; Flags: iscustom\r\n\r\n",
    );

    // [Components] - one per format. ExtraDiskSpaceRequired drives the size
    // shown on the Components wizard page: Inno Setup excludes [Files] entries
    // with a `Check:` from that auto-sum, so without this only VST3 (the one
    // unconditional format) would display a size. We compute the install
    // footprint per component from staging and emit it explicitly.
    setup.push_str("[Components]\r\n");
    for fmt in formats {
        let (name, desc, types) = iss_component_spec(fmt);
        let size = component_install_size(fmt, p, staging, archs, universal);
        let _ = write!(
            setup,
            "Name: \"{name}\"; Description: \"{desc}\"; Types: {types}; ExtraDiskSpaceRequired: {size}\r\n"
        );
    }
    setup.push_str("\r\n");

    // [Files] - one block per format × arch.
    setup.push_str("[Files]\r\n");
    for fmt in formats {
        for &arch in archs {
            let block = iss_files_block(
                fmt, p, staging, arch, universal, scope, /* component_prefix = */ None,
            );
            setup.push_str(&block);
        }
    }
    // Factory presets (arch-independent): CLAP sibling + VST3 tree.
    setup.push_str(&iss_preset_files(
        p, staging, scope, presets, /* component_prefix = */ None,
    ));
    setup.push_str("\r\n");

    // [Icons] - Start Menu shortcut for the standalone host. Other
    // formats install into DAW plug-in directories with no `.exe` to
    // launch directly, so they don't get an icon. Skip when the
    // component isn't selected - Inno honours the `Components:` clause
    // and won't write the shortcut on a custom install that drops it.
    if formats.contains(&PkgFormat::Standalone) {
        let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
            .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
        // `[Icons] Name:` is a Start Menu path under `{programs}` -
        // a `/` in `p.name` would split into a "Moose Dry" subfolder
        // with a "Wet" shortcut inside. Use the sanitised stem to
        // match the on-disk install layout.
        write_icons_section(
            &mut setup,
            &iss_escape_quoted(&p.file_stem()),
            &bin_stem,
            "standalone",
            scope,
        );
    }

    // [UninstallDelete] - per-format (bundle dirs get wholesale cleanup).
    setup.push_str("[UninstallDelete]\r\n");
    for fmt in formats {
        for line in iss_uninstall_lines(fmt, &p.name, scope, /* component_prefix = */ None) {
            setup.push_str(&line);
            setup.push_str("\r\n");
        }
    }

    setup
}

/// Emit the `PrivilegesRequired=…` line(s) for an Inno `[Setup]`
/// section. Centralises the scope/admin matrix so the per-plugin and
/// per-suite renderers stay in sync.
///
///   --user   → `lowest`. CLAP / VST3 / standalone target user paths.
///   --system → `admin`. UAC on launch, lands under system paths.
///   --ask    → `admin` + `PrivilegesRequiredOverridesAllowed=...`
///              shows the "Select Setup Install Mode" page with
///              "Install for all users" pre-selected. UAC fires only
///              when the end user keeps the default; picking "for me
///              only" skips elevation entirely.
///
/// Suppress ISCC's `UsedUserAreasWarning` for the `--ask`
/// admin-default + user-area combination.
fn write_privileges_required(setup: &mut String, scope: PkgScope) {
    match scope {
        PkgScope::User => setup.push_str("PrivilegesRequired=lowest\r\n"),
        PkgScope::System => setup.push_str("PrivilegesRequired=admin\r\n"),
        PkgScope::Ask => {
            setup.push_str("PrivilegesRequired=admin\r\n");
            setup.push_str("PrivilegesRequiredOverridesAllowed=commandline dialog\r\n");
            setup.push_str("UsedUserAreasWarning=no\r\n");
        }
    }
}

/// Emit an `[Icons]` section with one Start Menu shortcut for the
/// plugin's standalone host. `component` is the qualified Inno
/// component name (`"standalone"` per-plugin, `"<plugin>\standalone"`
/// inside a suite installer) so the shortcut is gated to the same
/// custom-install slot as the `.exe`.
fn write_icons_section(
    setup: &mut String,
    plugin_name: &str,
    bin_stem: &str,
    component: &str,
    scope: PkgScope,
) {
    let programs = scoped_programs(scope);
    setup.push_str("[Icons]\r\n");
    let _ = write!(
        setup,
        "Name: \"{programs}\\{plugin_name}\"; Filename: \"{{app}}\\{bin_stem}.exe\"; \
         Components: {component}\r\n\r\n"
    );
}

// ---------------------------------------------------------------------------
// Suite installer (Inno [Components] tree wrapping multiple plugins)
// ---------------------------------------------------------------------------

/// Build one suite installer: render an Inno `.iss` whose `[Components]`
/// tree exposes each member plugin as a parent group with per-format
/// children, then run ISCC to produce a single `.exe` covering every
/// member's bundles. Member plugins must already be staged on disk
/// (per-plugin loop or `--no-per-plugin` staging path).
///
/// Reads from `<plugins_root>/<bundle_id>/` for each member's staging,
/// and writes the `.iss` to `<suite_root>/<suite.bundle_id>/`. The two
/// roots are sibling directories under `target/package/windows/` so
/// suites and per-plugin installers don't collide on disk.
#[allow(clippy::too_many_arguments)]
fn package_one_suite(
    config: &Config,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &[PkgFormat],
    archs: &[TargetArch],
    plugins_root: &Path,
    suite_root: &Path,
    workspace_version: &str,
    dist_dir: &Path,
    scope: PkgScope,
    no_sign: bool,
) -> Res {
    let suite_name = &suite.def.name;
    eprintln!(
        "\n  → {} ({} plugins, {})",
        suite_name,
        suite.plugins.len(),
        archs_label(archs)
    );

    // Check every member plugin's staging dir exists. Without this we'd
    // hand ISCC a Source path that doesn't exist and get a less-clear
    // error far from the cause.
    for plugin in &suite.plugins {
        let plugin_staging = plugins_root.join(&plugin.bundle_id);
        if !plugin_staging.exists() {
            return Err(format!(
                "suite '{}': missing staging for {} at {}. \
                 Run `cargo moose package` without --no-per-plugin first, \
                 or omit --no-per-plugin so the suite flow stages it.",
                suite_name,
                plugin.name,
                plugin_staging.display()
            )
            .into());
        }
    }

    let suite_version = suite.def.version.as_deref().unwrap_or(workspace_version);
    let suite_staging = suite_root.join(&suite.def.bundle_id);
    let _ = fs::remove_dir_all(&suite_staging);
    fs::create_dir_all(&suite_staging)?;

    let iss = render_suite_iss(
        config,
        suite,
        formats,
        archs,
        plugins_root,
        suite_version,
        dist_dir,
        scope,
    );
    let iss_path = suite_staging.join("installer.iss");
    fs::write(&iss_path, &iss)?;
    run_iscc(&iss_path)?;

    let installer = dist_dir.join(format!(
        "{}-{}-windows{}.exe",
        suite.def.bundle_id,
        suite_version,
        scope.dist_suffix()
    ));
    if !installer.exists() {
        return Err(format!(
            "ISCC reported success but suite installer is missing: {}",
            installer.display()
        )
        .into());
    }

    super::verify::assert_min_size(&installer)?;

    if !no_sign {
        sign_files(std::slice::from_ref(&installer))?;
    }
    eprintln!("    Suite installer: {}", installer.display());
    Ok(())
}

/// Render an `.iss` for a multi-plugin suite installer. The
/// `[Components]` tree is hierarchical (`Name: "<plugin>"; ...`
/// parent + `Name: "<plugin>\<fmt>"; ...` children) and `[Files]` /
/// `[UninstallDelete]` aggregate every member.
#[allow(clippy::too_many_arguments)]
fn render_suite_iss(
    config: &Config,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &[PkgFormat],
    archs: &[TargetArch],
    staging_root: &Path,
    version: &str,
    dist_dir: &Path,
    scope: PkgScope,
) -> String {
    let universal = archs.len() > 1;

    let mut setup = String::new();
    write_suite_setup_section(&mut setup, config, suite, version, dist_dir, scope);
    setup.push_str("\r\n");

    setup.push_str("[Types]\r\n");
    setup.push_str("Name: \"full\"; Description: \"Full installation\"\r\n");
    setup.push_str(
        "Name: \"custom\"; Description: \"Custom installation\"; Flags: iscustom\r\n\r\n",
    );

    write_suite_components_section(&mut setup, suite, formats, archs, staging_root);
    setup.push_str("\r\n");

    // [Files] - aggregate every plugin × format × arch under its
    // `<plugin>\<fmt>` component name.
    setup.push_str("[Files]\r\n");
    for plugin in &suite.plugins {
        let prefix = sanitize_component_name(&plugin.name);
        let plugin_staging = staging_root.join(&plugin.bundle_id);
        for fmt in formats {
            for &arch in archs {
                let block = iss_files_block(
                    fmt,
                    plugin,
                    &plugin_staging,
                    arch,
                    universal,
                    scope,
                    Some(&prefix),
                );
                setup.push_str(&block);
            }
        }
        // Factory presets staged for this member (CLAP sibling + VST3
        // tree).
        let presets = detect_windows_presets(plugin, &plugin_staging);
        setup.push_str(&iss_preset_files(
            plugin,
            &plugin_staging,
            scope,
            presets,
            Some(&prefix),
        ));
    }
    setup.push_str("\r\n");

    // [Icons] - one Start Menu shortcut per member plugin's standalone
    // host. The component clause keeps each shortcut tied to its
    // `<plugin>\standalone` component, so a partial install only emits
    // shortcuts for the plugins the user actually picked.
    if formats.contains(&PkgFormat::Standalone) {
        let prefixed_components: Vec<(String, String, String)> = suite
            .plugins
            .iter()
            .map(|plugin| {
                let prefix = sanitize_component_name(&plugin.name);
                let bin_stem = crate::read_standalone_bin_name(&plugin.crate_name)
                    .unwrap_or_else(|| format!("{}-standalone", plugin.crate_name));
                // Suite-installer Start Menu shortcut: same path-vs-
                // display split as the per-plugin renderer above.
                (
                    iss_escape_quoted(&plugin.file_stem()),
                    bin_stem,
                    format!("{prefix}\\standalone"),
                )
            })
            .collect();
        let programs = scoped_programs(scope);
        setup.push_str("[Icons]\r\n");
        for (plugin_name, bin_stem, component) in &prefixed_components {
            let _ = write!(
                setup,
                "Name: \"{programs}\\{plugin_name}\"; Filename: \"{{app}}\\{bin_stem}.exe\"; \
                 Components: {component}\r\n"
            );
        }
        setup.push_str("\r\n");
    }

    // [UninstallDelete] - same iteration; per-format helpers pick up
    // the qualified component name so an uninstall with one plugin
    // deselected leaves the others alone.
    setup.push_str("[UninstallDelete]\r\n");
    for plugin in &suite.plugins {
        let prefix = sanitize_component_name(&plugin.name);
        for fmt in formats {
            for line in iss_uninstall_lines(fmt, &plugin.name, scope, Some(&prefix)) {
                setup.push_str(&line);
                setup.push_str("\r\n");
            }
        }
    }

    setup
}

/// Render the `[Setup]` section of a suite installer. Same scope/admin
/// matrix as per-plugin (`render_iss`), but with a suite-specific
/// `AppId` / `OutputBaseFilename` / `DefaultDirName` so the suite's
/// upgrade lineage is independent of any per-plugin installer the
/// developer also ships.
fn write_suite_setup_section(
    setup: &mut String,
    config: &Config,
    suite: &crate::config::ResolvedSuite<'_>,
    version: &str,
    dist_dir: &Path,
    scope: PkgScope,
) {
    let publisher = config
        .windows
        .packaging
        .publisher
        .as_deref()
        .unwrap_or(&config.vendor.name);
    let publisher_url = config
        .windows
        .packaging
        .publisher_url
        .clone()
        .or_else(|| config.vendor.url.clone())
        .unwrap_or_default();
    let suite_app_id = format!("{}.{}", config.vendor.id, suite.def.bundle_id);
    let root = project_root();
    let installer_icon = config
        .windows
        .packaging
        .installer_icon
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let welcome_bmp = config
        .windows
        .packaging
        .welcome_bmp
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let license_rtf = config
        .windows
        .packaging
        .license_rtf
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());

    setup.push_str("[Setup]\r\n");
    let _ = write!(
        setup,
        "AppId={{{{{}}}}}\r\n",
        iss_escape_directive(&suite_app_id)
    );
    let _ = write!(
        setup,
        "AppName={}\r\n",
        iss_escape_directive(&suite.def.name)
    );
    let _ = write!(setup, "AppVersion={}\r\n", iss_escape_directive(version));
    let _ = write!(
        setup,
        "AppPublisher={}\r\n",
        iss_escape_directive(publisher)
    );
    if !publisher_url.is_empty() {
        let _ = write!(
            setup,
            "AppPublisherURL={}\r\n",
            iss_escape_directive(&publisher_url)
        );
    }
    // Same `{userpf}`/`{autopf}` matrix as per-plugin - see
    // `render_iss` for the rationale.
    let pf_const = scoped_pf(scope);
    let _ = write!(
        setup,
        "DefaultDirName={}\\{}\\{}\r\n",
        pf_const,
        iss_escape_directive(publisher),
        iss_escape_directive(&suite.def.name),
    );
    setup.push_str("DisableDirPage=yes\r\n");
    let _ = write!(setup, "OutputDir={}\r\n", iss_escape_path(dist_dir));
    let _ = write!(
        setup,
        "OutputBaseFilename={}-{}-windows\r\n",
        iss_escape_directive(&suite.def.bundle_id),
        iss_escape_directive(version),
    );
    setup.push_str("Compression=lzma2\r\n");
    setup.push_str("SolidCompression=yes\r\n");
    setup.push_str("ArchitecturesInstallIn64BitMode=x64compatible\r\n");
    setup.push_str("ArchitecturesAllowed=x64compatible\r\n");
    write_privileges_required(setup, scope);
    setup.push_str("WizardStyle=modern\r\n");
    let _ = write!(
        setup,
        "UninstallDisplayName={}\r\n",
        iss_escape_directive(&suite.def.name)
    );
    if let Some(icon) = &installer_icon {
        let _ = write!(setup, "SetupIconFile={}\r\n", iss_escape_path(icon));
    }
    if let Some(bmp) = &welcome_bmp {
        let _ = write!(setup, "WizardImageFile={}\r\n", iss_escape_path(bmp));
    }
    if let Some(rtf) = &license_rtf {
        let _ = write!(setup, "LicenseFile={}\r\n", iss_escape_path(rtf));
    }
}

/// Render the `[Components]` section of a suite installer: one parent
/// per member plugin and a child per format underneath, so the wizard's
/// component picker exposes a `Tremolo > CLAP` / `Tremolo > VST3` tree.
fn write_suite_components_section(
    setup: &mut String,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &[PkgFormat],
    archs: &[TargetArch],
    staging_root: &Path,
) {
    let universal = archs.len() > 1;
    setup.push_str("[Components]\r\n");
    for plugin in &suite.plugins {
        let prefix = sanitize_component_name(&plugin.name);
        let _ = write!(
            setup,
            "Name: \"{prefix}\"; Description: \"{}\"; Types: full custom\r\n",
            iss_escape_quoted(&plugin.name)
        );
        let plugin_staging = staging_root.join(&plugin.bundle_id);
        for fmt in formats {
            let (suffix, desc, types) = iss_component_spec(fmt);
            let size = component_install_size(fmt, plugin, &plugin_staging, archs, universal);
            let _ = write!(
                setup,
                "Name: \"{prefix}\\{suffix}\"; Description: \"{desc}\"; Types: {types}; ExtraDiskSpaceRequired: {size}\r\n"
            );
        }
    }
}

/// Inno Setup component names (the `Name:` field) accept ASCII letters,
/// digits, `_`, `\` (path separator) and a few others. Plugin display
/// names can contain spaces / Unicode / punctuation, so collapse to a
/// safe form before using as a component identifier. The `\` in
/// `<plugin>\<fmt>` paths is added by callers, not produced here.
fn sanitize_component_name(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Bytes to add via `ExtraDiskSpaceRequired` so the wizard's per-component
/// size column reflects the install footprint.
///
/// Inno's `[Components]` page auto-sums `[Files]` entries - but excludes any
/// entry carrying a `Check:` directive (since those may not install).
/// `ExtraDiskSpaceRequired` is then *added on top* of that auto-sum. So we
/// only emit a non-zero hint when every `[Files]` entry for the component is
/// `Check:`-gated; otherwise the auto-sum already covers it and a hint would
/// double-count (e.g. universal VST3 was reading ~3× actual install size).
///
/// For multi-arch components we report one arch's worth (max-of-arches). The
/// host loads only the matching arch, so reporting the sum makes the entry
/// look 2× larger than its peers for no reason a user cares about.
fn component_install_size(
    fmt: &PkgFormat,
    p: &PluginDef,
    staging: &Path,
    archs: &[TargetArch],
    universal: bool,
) -> u64 {
    if !files_all_check_gated(fmt, universal) {
        // Inno's `[Files]` auto-sum already counts this component correctly.
        return 0;
    }
    match fmt {
        PkgFormat::Clap => archs
            .iter()
            .filter_map(|a| {
                let f = staging
                    .join("clap")
                    .join(a.tag())
                    .join(format!("{}.clap", p.file_stem()));
                fs::metadata(&f).ok().map(|m| m.len())
            })
            .max()
            .unwrap_or(0),
        PkgFormat::Vst3 => {
            let contents = staging
                .join("vst3")
                .join(format!("{}.vst3", p.file_stem()))
                .join("Contents");
            archs
                .iter()
                .map(|a| dir_size_recursive(&contents.join(a.vst3_bundle_subdir())))
                .max()
                .unwrap_or(0)
        }
        PkgFormat::Aax => archs
            .iter()
            .map(|a| {
                dir_size_recursive(
                    &staging
                        .join("aax")
                        .join(a.tag())
                        .join(format!("{}.aaxplugin", p.file_stem())),
                )
            })
            .max()
            .unwrap_or(0),
        PkgFormat::Standalone => {
            let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
                .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
            archs
                .iter()
                .filter_map(|a| {
                    let f = staging
                        .join("standalone")
                        .join(a.tag())
                        .join(format!("{bin_stem}.exe"));
                    fs::metadata(&f).ok().map(|m| m.len())
                })
                .max()
                .unwrap_or(0)
        }
        PkgFormat::Au2 | PkgFormat::Au3 => 0,
    }
}

/// Whether every `[Files]` entry this component will emit carries a `Check:`
/// directive. Inno excludes such entries from the per-component size auto-sum
/// (since they may not install), so we have to supply the size ourselves via
/// `ExtraDiskSpaceRequired:`. When this returns `false` the auto-sum is
/// already correct and we must not emit a hint, or it will double-count.
///
/// The gating predicate is what `iss_files_block` also encodes; if
/// the two drift apart the installer's size hint goes wrong.
// CLAP / VST3 / standalone share `=> universal` but the arms are kept
// split so each format's gating rationale stays adjacent to its variant.
#[allow(clippy::match_same_arms)]
fn files_all_check_gated(fmt: &PkgFormat, universal: bool) -> bool {
    match fmt {
        // Single-file: arch-gated (`Check: not IsArm64` etc.) only when universal.
        PkgFormat::Clap => universal,
        // Bundle, but only the matching arch's sub-dir installs - same arch
        // gating as CLAP when universal.
        PkgFormat::Vst3 => universal,
        // AAX bundle: arch-gated when universal.
        PkgFormat::Aax => universal,
        // Standalone is single-file like CLAP - universal mode arch-gates.
        PkgFormat::Standalone => universal,
        PkgFormat::Au2 | PkgFormat::Au3 => false,
    }
}

fn dir_size_recursive(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        match fs::metadata(&p) {
            Ok(md) if md.is_dir() => total += dir_size_recursive(&p),
            Ok(md) => total += md.len(),
            Err(_) => {}
        }
    }
    total
}

fn iss_component_spec(fmt: &PkgFormat) -> (&'static str, &'static str, &'static str) {
    // Every format is in `Types: full` so the default install pre-checks
    // it; users who want a subset switch the wizard's Setup Type radio
    // to "Custom" and pick.
    match fmt {
        PkgFormat::Clap => ("clap", "CLAP", "full"),
        PkgFormat::Vst3 => ("vst3", "VST3", "full"),
        PkgFormat::Aax => ("aax", "AAX", "full"),
        PkgFormat::Standalone => ("standalone", "Standalone app", "full"),
        PkgFormat::Au2 | PkgFormat::Au3 => unreachable!("AU is filtered out on Windows"),
    }
}

/// Build the `[Files]` entries for one format × arch. For single-file formats
/// (CLAP, standalone) we gate with a `Check:` directive so only the matching
/// arch's DLL is installed on a given machine. Bundle formats (VST3) install
/// only the matching arch's sub-directory.
///
/// Scope-driven destinations:
/// - `--system` pins to `{commoncf}` (admin-only install mode).
/// - `--user` pins to `{usercf}` (`%LOCALAPPDATA%\Programs\Common`).
/// - `--ask` uses `{autocf}` so Inno picks per the runtime install mode.
fn iss_files_block(
    fmt: &PkgFormat,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
    universal: bool,
    scope: PkgScope,
    component_prefix: Option<&str>,
) -> String {
    // For single-arch installers the Check: directive is unnecessary - drop it
    // so the output .iss stays simple.
    let arch_check = if universal {
        Some(arch.iss_check())
    } else {
        None
    };

    let comp = |suffix: &str| -> String {
        match component_prefix {
            Some(prefix) => format!("{prefix}\\{suffix}"),
            None => suffix.to_string(),
        }
    };

    match fmt {
        PkgFormat::Clap => {
            let src = staging
                .join("clap")
                .join(arch.tag())
                .join(format!("{}.clap", p.file_stem()));
            let src_quoted = iss_escape_path(&src);
            let dest = format!("{}\\CLAP", scoped_cf(scope));
            iss_dual_dest(
                &src_quoted,
                &dest,
                &comp("clap"),
                arch_check,
                /* is_dir= */ false,
            )
        }
        PkgFormat::Vst3 => {
            // Bundle: install only the matching arch's sub-directory. The
            // staging tree carries both, but we arch-gate at install time so
            // an ARM64 machine doesn't waste ~9MB on an x86_64-win sub-bundle
            // it won't load (x64 hosts running on ARM64 via emulation are not
            // a use case we're optimizing for here).
            let src_dir = staging
                .join("vst3")
                .join(format!("{}.vst3", p.file_stem()))
                .join("Contents")
                .join(arch.vst3_bundle_subdir());
            let src_glob = src_dir.join("*");
            let src_quoted = iss_escape_path(&src_glob);
            // Dest is a real path - reuse the same `file_stem` the
            // source side (`format!("{}.vst3", p.file_stem())` above)
            // and the per-plugin install go through, so "Moose Dry/
            // Wet.vst3" doesn't land as a nested `Moose Dry\Wet.vst3`.
            let name = iss_escape_quoted(&p.file_stem());
            let subdir = arch.vst3_bundle_subdir();
            let dest = format!(
                "{}\\VST3\\{name}.vst3\\Contents\\{subdir}",
                scoped_cf(scope)
            );
            iss_dual_dest(
                &src_quoted,
                &dest,
                &comp("vst3"),
                arch_check,
                /* is_dir = */ true,
            )
        }
        PkgFormat::Aax => {
            let src_dir = staging
                .join("aax")
                .join(arch.tag())
                .join(format!("{}.aaxplugin", p.file_stem()));
            let src_glob = src_dir.join("*");
            let src_quoted = iss_escape_path(&src_glob);
            let name = iss_escape_quoted(&p.file_stem());
            // Pro Tools always loads AAX from the system-wide Common Files path.
            let dest = format!("{{commoncf}}\\Avid\\Audio\\Plug-Ins\\{name}.aaxplugin");
            iss_dual_dest(
                &src_quoted,
                &dest,
                &comp("aax"),
                arch_check,
                /* is_dir = */ true,
            )
        }
        PkgFormat::Standalone => {
            // Single .exe installed under DefaultDirName ({autopf}\<Vendor>\<Plugin>).
            // Like CLAP it's a single-file format, so universal mode
            // arch-gates with `Check: not IsArm64` / `Check: IsArm64` to
            // pick the right binary at install time. The {app} constant
            // resolves to the Inno-Setup-managed install dir, which is
            // also where the uninstaller lives - keeping the .exe there
            // means the user can right-click → "Open file location" and
            // see the standalone alongside the uninstaller.
            let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
                .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
            let src = staging
                .join("standalone")
                .join(arch.tag())
                .join(format!("{bin_stem}.exe"));
            let src_quoted = iss_escape_path(&src);
            iss_dual_dest(
                &src_quoted,
                "{app}",
                &comp("standalone"),
                arch_check,
                /* is_dir = */ false,
            )
        }
        PkgFormat::Au2 | PkgFormat::Au3 => unreachable!(),
    }
}

/// Inno Setup "common files" constant for the requested scope.
/// `{autocf}` does the right thing under `--ask` (resolves per the
/// runtime install mode picked by the user); `--system` and `--user`
/// pin to fixed constants so the destination doesn't depend on whether
/// the installer happened to escalate for a sibling system-only format.
fn scoped_cf(scope: PkgScope) -> &'static str {
    match scope {
        PkgScope::System => "{commoncf}",
        PkgScope::User => "{usercf}",
        PkgScope::Ask => "{autocf}",
    }
}

/// Inno Setup "program files" constant for the requested scope. Used
/// for `DefaultDirName` (the standalone .exe lives there). Same logic
/// as `scoped_cf`: pin `--user` and `--system` to fixed constants.
fn scoped_pf(scope: PkgScope) -> &'static str {
    match scope {
        PkgScope::System => "{commonpf}",
        PkgScope::User => "{userpf}",
        PkgScope::Ask => "{autopf}",
    }
}

/// Inno Setup Start-Menu Programs constant for the requested scope.
/// Under `--user` the shortcut belongs in the installing user's
/// Start Menu.
fn scoped_programs(scope: PkgScope) -> &'static str {
    match scope {
        PkgScope::System => "{commonprograms}",
        PkgScope::User => "{userprograms}",
        PkgScope::Ask => "{autoprograms}",
    }
}

fn iss_dual_dest(
    src_quoted: &str,
    dest: &str,
    component: &str,
    arch_check: Option<&str>,
    is_dir: bool,
) -> String {
    let dir_flags = if is_dir {
        " recursesubdirs createallsubdirs"
    } else {
        ""
    };
    let arch = arch_check.map_or_else(Default::default, |c| format!(" Check: {c};"));
    format!(
        "Source: \"{src_quoted}\"; DestDir: \"{dest}\"; \
         Components: {component};{arch} \
         Flags: ignoreversion overwritereadonly{dir_flags}\r\n"
    )
}

fn iss_uninstall_lines(
    fmt: &PkgFormat,
    plugin_name: &str,
    scope: PkgScope,
    component_prefix: Option<&str>,
) -> Vec<String> {
    // VST3 path components must match what the install side
    // wrote, which goes through `PluginDef::file_stem()` → here we
    // mirror that with the same `safe_filename` so a display name
    // like "Moose Dry/Wet" lands and unlands on the same on-disk
    // `Moose Dry-Wet.vst3`. Bypassing this produced
    // an uninstaller that ran cleanly but left the bundle in place
    // (Windows file APIs reject literal `/` in a leaf name, so the
    // mismatched delete silently no-op'd).
    let safe_stem = iss_escape_quoted(&moose_utils::safe_filename(plugin_name));
    let comp = |suffix: &str| -> String {
        match component_prefix {
            Some(prefix) => format!("{prefix}\\{suffix}"),
            None => suffix.to_string(),
        }
    };
    match fmt {
        PkgFormat::Vst3 => {
            // Mirror the install destination: `{autocf}` under `--ask`
            // matches whichever mode the user picked at install time, so
            // the uninstall hits the same path the bundle was written to.
            let path = format!("{}\\VST3\\{safe_stem}.vst3", scoped_cf(scope));
            let component = comp("vst3");
            vec![format!(
                "Type: filesandordirs; Name: \"{path}\"; Components: {component}"
            )]
        }
        PkgFormat::Aax => {
            let path = format!("{{commoncf}}\\Avid\\Audio\\Plug-Ins\\{safe_stem}.aaxplugin");
            let component = comp("aax");
            vec![format!(
                "Type: filesandordirs; Name: \"{path}\"; Components: {component}"
            )]
        }
        _ => Vec::new(),
    }
}

/// Verify Inno Setup is installed before kicking off any builds. Used
/// by `cmd_package` as a preflight; returns the same error `run_iscc`
/// would produce later, just much earlier in the pipeline so the
/// developer doesn't sit through a full dual-arch rebuild before
/// learning ISCC is missing.
fn require_iscc() -> Res {
    if locate_iscc().is_some() {
        return Ok(());
    }
    Err(ISCC_MISSING_MSG.into())
}

const ISCC_MISSING_MSG: &str = "ISCC.exe not found. Install Inno Setup 6 from https://jrsoftware.org/isinfo.php, \
     or pass --no-installer to skip installer generation. \
     (`cargo moose doctor` will confirm once it's installed.)";

fn run_iscc(iss_path: &Path) -> Res {
    let iscc = locate_iscc().ok_or(ISCC_MISSING_MSG)?;
    eprintln!("  iscc: {}", iss_path.display());
    let status = Command::new(&iscc).arg(iss_path).status()?;
    if !status.success() {
        return Err("ISCC.exe failed".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// .iss value escaping
// ---------------------------------------------------------------------------

/// Escape a value for an unquoted `[Setup]` directive (`AppName=`,
/// `AppPublisher=`, `UninstallDisplayName=`, ...), which Inno reads
/// literally to end of line. `"` is an ordinary character there, so
/// doubling it would show a spurious quote; but `{` still opens a
/// constant (`{app}`, `{sys}`), so a literal brace must be `{{` or
/// ISCC aborts on an unknown constant (or expands a known one).
fn iss_escape_directive(s: &str) -> String {
    s.replace('{', "{{")
}

/// Escape a value that sits inside a double-quoted parameter string in
/// `[Files]` / `[Icons]` / `[Components]` / `[UninstallDelete]`
/// (`Source: "..."`, `Name: "..."`, `Description: "..."`). Inside the
/// quotes Inno treats `""` as an escaped quote and still expands
/// `{...}` constants, so double both.
fn iss_escape_quoted(s: &str) -> String {
    s.replace('{', "{{").replace('"', "\"\"")
}

/// Escape a filesystem path for either context. A Windows path can't
/// contain `"` (a reserved filename char), so only `{` needs doubling -
/// correct inside a quoted `Source:` and after an unquoted `OutputDir=`
/// alike. Also normalizes `/` to `\`.
fn iss_escape_path(p: &Path) -> String {
    p.display()
        .to_string()
        .replace('/', "\\")
        .replace('{', "{{")
}

// ---------------------------------------------------------------------------
// Doctor hook
// ---------------------------------------------------------------------------

pub(crate) fn doctor() {
    match locate_iscc() {
        Some(p) => eprintln!(
            "    {} Inno Setup 6 (ISCC.exe) at {}",
            tag_ok(),
            p.display()
        ),
        None => eprintln!(
            "    {} ISCC.exe not found - install Inno Setup 6 to produce installers",
            tag_warn()
        ),
    }
    match locate_signtool() {
        Some(p) => eprintln!("    {} signtool.exe at {}", tag_ok(), p.display()),
        None => eprintln!(
            "    {} signtool.exe not found - install Windows 10/11 SDK for Authenticode",
            tag_warn()
        ),
    }

    // ARM64 readiness. Universal is the default, so missing ARM64 toolchain
    // downgrades to a warning (packages with `--host-only` still work).
    let has_rust_arm64 = rustup_has_target("aarch64-pc-windows-msvc");
    let has_msvc_arm64 = has_arm64_msvc_toolchain();
    match (has_rust_arm64, has_msvc_arm64) {
        (true, true) => eprintln!(
            "    {} ARM64 cross-compile available - `cargo moose package` will produce dual-arch installers by default",
            tag_ok()
        ),
        (true, false) => eprintln!(
            "    {} Rust has aarch64-pc-windows-msvc but VS is missing the ARM64 MSVC toolchain - C++ shims won't cross-compile. Install \"MSVC v143 - VS 2022 C++ ARM64/ARM64EC build tools\" via the VS Installer, or pass `--host-only` to skip ARM64.",
            tag_warn()
        ),
        (false, true) => eprintln!(
            "    {} VS has ARM64 MSVC but the Rust target isn't installed - run: rustup target add aarch64-pc-windows-msvc (or pass `--host-only` to skip)",
            tag_warn()
        ),
        (false, false) => eprintln!(
            "    {} ARM64 cross-compile not set up. `cargo moose package` defaults to universal and will fail without it - add the Rust target and the VS ARM64 toolchain, or pass `--host-only` to skip ARM64.",
            tag_warn()
        ),
    }
}

/// Look for a *complete* ARM64 cross-compile toolchain under any VS MSVC
/// version. The Clang/LLVM and sanitizer components both drop sparse
/// `lib\arm64\` and `bin\HostArm64\arm64\` directories that contain only
/// `clang_rt.*-aarch64.lib` and `llvm-symbolizer.exe` - so a
/// dir-existence check alone reports "ARM64 ready" on a machine that
/// can't actually cross-compile a single C call (no `msvcrt.lib`, no
/// `cl.exe`, link fails with `LNK1104 cannot open file 'msvcrt.lib'`).
///
/// The real signal is either:
/// - `bin\Hostx64\arm64\cl.exe` (x64 → arm64 cross-compiler), or
/// - `lib\arm64\msvcrt.lib` (the ARM64 CRT import lib)
///
/// Both are dropped by the proper "MSVC v143/v145 - C++ ARM64/ARM64EC
/// build tools" component and absent without it.
fn has_arm64_msvc_toolchain() -> bool {
    for vs_root in crate::vs_install_paths() {
        let msvc_root = vs_root.join(r"VC\Tools\MSVC");
        let Ok(versions) = fs::read_dir(&msvc_root) else {
            continue;
        };
        for v in versions.flatten() {
            let root = v.path();
            if root.join(r"bin\Hostx64\arm64\cl.exe").is_file()
                || root.join(r"lib\arm64\msvcrt.lib").is_file()
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{iss_escape_directive, iss_escape_path, iss_escape_quoted};
    use std::path::Path;

    #[test]
    fn directive_doubles_brace_leaves_quote() {
        // Inno reads `[Setup]` directive values literally to EOL: `{`
        // opens a constant (must be `{{` for a literal), `"` is plain.
        assert_eq!(iss_escape_directive("Acme {Labs}"), "Acme {{Labs}");
        assert_eq!(
            iss_escape_directive("Acme {sys} Audio"),
            "Acme {{sys} Audio"
        );
        assert_eq!(iss_escape_directive("Acme \"Audio\""), "Acme \"Audio\"");
        assert_eq!(iss_escape_directive("Plain Name"), "Plain Name");
    }

    #[test]
    fn quoted_doubles_brace_and_quote() {
        // Inside a `"..."` parameter, `""` is an escaped quote and
        // `{...}` still expands, so both double.
        assert_eq!(iss_escape_quoted("Acme {Labs}"), "Acme {{Labs}");
        assert_eq!(iss_escape_quoted("Comp \"X\""), "Comp \"\"X\"\"");
        assert_eq!(iss_escape_quoted("{app}\"x\""), "{{app}\"\"x\"\"");
    }

    #[test]
    fn path_doubles_brace_and_normalizes_separators() {
        // A Windows path can't hold `"`, so only `{` needs doubling.
        assert_eq!(
            iss_escape_path(Path::new("C:/Users/{weird}/x")),
            r"C:\Users\{{weird}\x"
        );
        assert_eq!(
            iss_escape_path(Path::new("C:/plain/path")),
            r"C:\plain\path"
        );
    }
}
