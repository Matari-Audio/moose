//! `cargo-moose` library - engine for `cargo moose <subcommand>`.
//!
//! `main.rs` owns argument parsing, the `cargo moose` arg strip,
//! the user-facing help block, and dispatch for `new` (single +
//! `--workspace` modes, which live in the [`scaffold`] module).
//! Every other subcommand goes through [`run`].

mod commands;
mod config;
pub(crate) mod dirs;
mod error;
mod format;
mod install_scope;
mod param_index;
pub(crate) mod preset_codec;
mod preset_pack;
pub mod scaffold;
mod templates;
mod util;
mod vst3_moduleinfo;

pub use error::CargoMooseError;

// The Windows packager + its DPI/icon manifest helper now live under
// `commands::package::{windows, windows_manifest}` (alongside the
// macOS / Linux packagers), so they no longer need a crate-root `mod`
// or a `PkgFormat` re-export - `windows.rs` reaches `super::PkgFormat`
// like its siblings.

#[cfg(target_os = "macos")]
pub(crate) use config::installer_identity;
pub(crate) use config::{
    Config, PluginDef, application_identity, deployment_target, load_config, read_build_env,
};
#[cfg(any(target_os = "macos", test))]
pub(crate) use util::tmp_verify;
pub(crate) use util::{
    apply_extra_features, cargo_build, cargo_build_debug, cargo_rustc_lib_cdylib, check_cmd,
    confirm_prompt, detect_default_features, find_on_path, is_debug_profile, log_output, log_skip,
    namespaced_nonformat_defaults, parse_extra_features, project_root, read_standalone_bin_name,
    set_build_profile, set_debug_profile, set_extra_features, set_no_default_features,
    set_target_cpu, tag_fail, tag_ok, tag_warn, take_outputs, take_skipped,
    verify_shell_profile_declared, vprintln,
};
// `run_sudo` shells out to `/usr/bin/sudo`, which only exists on macOS in
// our supported targets. Windows admin elevation is per-process (UAC, not
// per-command) and Linux installs are always per-user, so the helper has
// no meaningful implementation off macOS - the cfg gate forces callers to
// stay platform-aware rather than silently spawning a missing binary.
#[cfg(target_os = "macos")]
pub(crate) use util::codesign_bundle;
#[cfg(not(target_os = "macos"))]
pub(crate) use util::release_lib;
#[cfg(target_os = "macos")]
pub(crate) use util::run_sudo;
// `tmp_dir` is the raw escape hatch - used by `reset_au` (macOS only)
// to walk every subdir under `tmp/`. Most callers pick the typed
// helper that matches their purpose (`tmp_manifests`, `tmp_au_v3`, …).
#[cfg(target_os = "macos")]
pub(crate) use util::tmp_dir;
// `tmp_manifests` is used on both macOS (codesign / AU / VST plist
// scratch) and Windows (Azure signing metadata). Not used on Linux
// since the tarball pipeline doesn't shell out to platform tools.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) use util::tmp_manifests;

// `read_workspace_version` is consumed by all three packagers
// (macOS / Windows / Linux tarball), so it stays unconditional.
pub(crate) use util::read_workspace_version;
pub(crate) use util::resolve_plugin_version;

// `release_lib_for_target` resolves a per-triple build output path; it
// powers macOS universal lipo, Windows x64+arm64, and Linux dual-arch
// `--target` builds. Always available.
pub(crate) use util::release_lib_for_target;
// `target_os_of` maps a target triple to its OS so the build + staging
// pipeline lays out bundles by target, not the build host. Always available.
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
pub(crate) use util::release_bundle_bin;
pub(crate) use util::{
    CLAP_EXPORTS, MacArch, VST3_EXPORTS, link_macos_bundle, lipo_into, missing_staticlib_error,
    release_bundle_bin_for_target, release_static_for_target, target_os_of,
};

// `tag_info` formats the doctor/packager status prefix; the `doctor`
// command runs on every platform, so this stays unconditional.
pub(crate) use util::tag_info;

// Re-exports used only by the macOS / Windows installer pipelines.
// Linux ships plugins via distro tooling rather than the bundled
// `package` flow, so these symbols are absent there.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) use util::rustup_has_target;

// macOS-only: codesign / lipo / notary pipeline. The
// `MacosPackagingConfig` / `copy_dir_recursive` re-exports land here
// too - only `commands::package::{macos, stage}` consume them, and
// both are macOS-gated.
#[cfg(target_os = "macos")]
pub(crate) use config::MacosPackagingConfig;
#[cfg(target_os = "macos")]
pub(crate) use util::{
    cargo_build_for_arch, cargo_build_multi_arch, cargo_build_multi_arch_with_profile,
    copy_dir_recursive, extract_team_id, is_production_identity, run_codesign, run_silent,
    tmp_au_v3,
};

// Windows-only: VS / MSVC discovery + Program Files path helpers,
// used by `commands::{doctor, install}` and `commands::package::windows`.
#[cfg(target_os = "windows")]
pub(crate) use util::{
    cargo_rustc_bin, common_program_files, locate_msvc_cl, locate_vcvarsall, tmp_scripts,
    vs_install_paths, which_exe,
};

use std::process::ExitCode;

pub type Res = std::result::Result<(), CargoMooseError>;

/// Run a command with the given args (e.g. `["install", "--clap"]`).
///
/// Help, scaffold (`new`), and the `cargo moose`
/// arg-stripping live in `main.rs`. Unknown commands here surface
/// back to the caller as an error so `main` can render its own help
/// block.
pub fn run(args: &[String]) -> ExitCode {
    // Strip global `-v` / `--verbose` from anywhere in the arg list.
    // Setting the static once here means every subcommand picks it up
    // without each having to parse the flag.
    let mut filtered: Vec<String> = Vec::with_capacity(args.len());
    for a in args {
        if a == "-v" || a == "--verbose" {
            util::set_verbose(true);
        } else {
            filtered.push(a.clone());
        }
    }
    let args = &filtered[..];

    let cmd = args.first().map_or("", std::string::String::as_str);

    let result = match cmd {
        "install" => commands::install::cmd_install(&args[1..]),
        "build" => commands::build::cmd_build(&args[1..]),
        "package" => commands::package::cmd_package(&args[1..]),
        "uninstall" => commands::uninstall::cmd_uninstall(&args[1..]),
        "run" => commands::run::cmd_run(&args[1..]),
        "screenshot" => commands::screenshot::cmd_screenshot(&args[1..]),
        "controls" => param_index::controls(&args[1..]),
        "status" => commands::status::cmd_status(&args[1..]),
        "reset-au" => commands::reset_au::cmd_reset_au(&args[1..]),
        "validate" => commands::validate::cmd_validate(&args[1..]),
        "preset" => commands::preset::cmd_preset(&args[1..]),
        "pack-presets" => preset_pack::pack(&args[1..]),
        "doctor" => commands::doctor::cmd_doctor(&args[1..]),
        "log-stream-au" => commands::log_stream_au::cmd_log_stream_au(&args[1..]),
        other => Err(format!("unknown command: {other:?}").into()),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}
