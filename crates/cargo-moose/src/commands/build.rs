//! `cargo moose build` - produce per-format bundles in `target/bundles/`
//! without installing.
//!
//! Every format flag (`--clap` / `--vst3` / `--au2` / `--au3`) produces a self-contained, signed bundle in
//! `target/bundles/`; `cargo moose install` then copies those bundles
//! to system paths.

use super::CommonBuildArgs;
use super::build_dylibs::build_logic_dylibs;
use crate::commands::package::stage::{stage_au2, stage_clap, stage_vst3};
use crate::format::Format;
use crate::util::fs_ctx;
use crate::{Res, deployment_target, load_config, project_root};
use moose_build::{BundleEntry, BundleManifest};
use std::path::PathBuf;

struct TargetPlan<'a> {
    target: Option<&'a str>,
    stage_dir: PathBuf,
    triple: String,
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_build(args: &[String]) -> Res {
    let config = load_config()?;

    let mut targets: Vec<String> = Vec::new();
    let Some(mut opts) = CommonBuildArgs::parse(args, print_help, |flag, args, i| match flag {
        "--target" => {
            targets.push(crate::util::arg_value(args, i, "--target")?.to_string());
            Ok(())
        }
        other => Err(format!("unknown flag: {other}").into()),
    })?
    else {
        return Ok(());
    };

    opts.resolve_defaults();

    let plugins = super::pick_plugins(&config, opts.plugin_filter.as_deref())?;
    if plugins.is_empty() {
        return Err("no matching plugins".into());
    }

    // In shell mode `--debug` selects the *logic* profile (the dylib
    // the shell dlopens at runtime). The shell itself goes to
    // `target/shell/` via the custom `[profile.shell]`; default logic
    // profile is release for better DSP perf, debug for fast iteration.
    opts.logic_profile()?;
    if opts.shell_mode {
        // Bail early if the user's Cargo.toml is missing
        // `[profile.shell]` - clearer than cargo's downstream
        // "profile `shell` is not declared" message.
        crate::verify_shell_profile_declared()?;
    }
    opts.apply_feature_globals();
    let logic_profile = opts.apply_profile_and_cpu()?;
    let formats = &opts.formats;

    // AU v3 + shell is unreliable due to the appex sandbox. Same
    // warning as `cargo moose install --shell --au3`.
    if opts.shell_mode && formats.contains(&Format::Au3) && cfg!(target_os = "macos") {
        eprintln!(
            "note: AU v3 + --shell is unreliable. The appex sandbox blocks dlopen of \
             target/<profile>/lib<crate>.dylib, so hot-reload won't fire. Use --au2 \
             for hot-reload iteration."
        );
    }

    let root = project_root();
    let dt = &deployment_target();
    let bundles_dir = moose_build::target_dir(&root).join("bundles");
    fs_ctx::create_dir_all(&bundles_dir)?;

    // Per-target staging plan. When the user passes one or more
    // `--target <triple>` flags, each target builds + stages into
    // `target/bundles/<triple>/`. With no `--target`, we keep the
    // historical flat layout (`target/bundles/<filename>`) so existing
    // macOS / Windows workflows that inspect that directory don't
    // change shape.
    let target_plans: Vec<TargetPlan<'_>> = if targets.is_empty() {
        vec![TargetPlan {
            target: None,
            stage_dir: bundles_dir.clone(),
            triple: moose_build::host_triple().to_string(),
        }]
    } else {
        targets
            .iter()
            .map(|t| TargetPlan {
                target: Some(t.as_str()),
                stage_dir: bundles_dir.join(t),
                triple: t.clone(),
            })
            .collect()
    };

    let identity = crate::application_identity();

    for plan in &target_plans {
        fs_ctx::create_dir_all(&plan.stage_dir)?;

        // --- Build dylibs per format ---
        opts.build_dylibs(&plugins, &root, dt, plan.target)?;

        // Shell mode: also build the per-plugin logic dylibs the shells
        // dlopen at runtime. Host-only - shell relies on dlopen of a
        // freshly built binary.
        if opts.shell_mode && plan.target.is_none() {
            build_logic_dylibs(&plugins, logic_profile, dt)?;
        }

        // --- Stage each format's bundle into the per-target dir ---
        //
        // Each successful stage_* call appends a BundleEntry to
        // `produced`; we serialize the lot into `manifest.toml` at
        // the end so `cargo moose package` has an explicit list of
        // what to ship.
        let mut produced: Vec<BundleEntry> = Vec::new();
        let mut record = |p: &crate::PluginDef, prefix: &str, format: &str, filename: String| {
            crate::log_output(format!(
                "{prefix} {}",
                plan.stage_dir.join(&filename).display()
            ));
            produced.push(BundleEntry {
                plugin_crate: p.crate_name.clone(),
                plugin_name: p.name.clone(),
                plugin_bundle_id: p.bundle_id.clone(),
                format: format.to_string(),
                filename,
            });
        };

        for p in &plugins {
            if formats.contains(&Format::Clap) {
                stage_clap(&root, p, &config, &plan.stage_dir, &identity, plan.target)?;
                record(p, "CLAP:", "clap", format!("{}.clap", p.file_stem()));
            }
            if formats.contains(&Format::Vst3) {
                stage_vst3(&root, p, &config, &plan.stage_dir, plan.target)?;
                record(p, "VST3:", "vst3", format!("{}.vst3", p.file_stem()));
            }
            if formats.contains(&Format::Au2) && crate::target_os_of(&plan.triple) == "macos" {
                // AU v2 is macOS-only by *target* OS: native macOS builds
                // sign the bundle; cross-host builds produce an unsigned
                // `.component` ready for macOS signing/validation.
                // Non-macOS targets already emitted `log_skip` above.
                stage_au2(&root, p, &config, &plan.stage_dir, plan.target)?;
                record(p, "AU:  ", "au2", format!("{}.component", p.file_stem()));
            }
            if formats.contains(&Format::Aax) {
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                {
                    crate::commands::install::aax::emit_aax_bundle(
                        &root,
                        p,
                        &config,
                        &plan.stage_dir,
                        plan.target,
                        &[],
                    )?;
                    record(p, "AAX: ", "aax", format!("{}.aaxplugin", p.file_stem()));
                }
            }
        }

        // AU v3 has its own driver that builds Rust-framework +
        // xcodebuild + codesign inside-out. Host arch only; the
        // universal flow lives in `cargo moose package`. AU v3 only
        // makes sense when this plan is the host build (no --target),
        // so we gate on `plan.target.is_none()`. Cross-target users
        // get a clear log_skip line per target.
        if formats.contains(&Format::Au3) {
            if plan.target.is_some() {
                crate::log_skip(format!(
                    "AU v3 ({}): cross-target builds are unsupported (AU v3 wraps a \
                     macOS host xcodebuild step).",
                    plan.triple,
                ));
            } else {
                #[cfg(target_os = "macos")]
                {
                    use crate::{MacArch, extract_team_id};
                    // Same gate as install: ad-hoc / no-team-id makes
                    // AU v3 unbuildable. The "no team id" case is
                    // project-wide (signing identity isn't per-plugin),
                    // so emit one skip line and bypass the per-plugin
                    // loop.
                    let sign_id = crate::application_identity();
                    if extract_team_id(&sign_id).is_empty() {
                        crate::log_skip(
                            "AU v3: needs a Developer ID with team ID. \
                             Set MOOSE_SIGNING_IDENTITY in .cargo/config.toml \
                             [env] (e.g., \"Developer ID Application: Your Name (TEAMID)\"); \
                             ad-hoc signing (\"-\") is not supported for AU v3 appex bundles."
                                .to_string(),
                        );
                    } else {
                        crate::commands::install::au_v3::emit_au_v3_bundle(
                            &root,
                            &config,
                            &plugins,
                            &[MacArch::host()],
                            // `cargo moose build --au3` doesn't run AU2,
                            // so there's no AU artifact to reuse.
                            false,
                        )?;
                        for p in &plugins {
                            record(p, "AU3: ", "au3", format!("{}.app", p.au3_app_name()));
                        }
                    }
                }
                #[cfg(not(target_os = "macos"))]
                crate::log_skip(
                    "AU v3: not supported on this platform. Audio Unit is macOS-only.".to_string(),
                );
            }
        }

        // Persist the manifest for this target before printing
        // summaries so a post-build `cargo moose package` always sees
        // the latest entries. Merge with any existing manifest in the
        // same dir so partial builds (`--clap` then `--vst3`) accumulate.
        write_bundle_manifest(
            &plan.stage_dir,
            &plan.triple,
            opts.shell_mode,
            logic_profile,
            &produced,
        )?;
    }

    super::print_command_summary("Built:");
    eprintln!("\nBundles in {}", bundles_dir.display());
    Ok(())
}

fn write_bundle_manifest(
    bundles_dir: &std::path::Path,
    target_triple: &str,
    shell_mode: bool,
    logic_profile: &str,
    produced: &[BundleEntry],
) -> Res {
    let profile = if shell_mode { "shell" } else { logic_profile };
    let mut next = BundleManifest::new(target_triple, profile);
    next.bundles = produced.to_vec();

    // Missing or corrupt manifest starts empty - the manifest is a derived
    // artifact, not user data, so replacing beats failing.
    let mut manifest = BundleManifest::load_if_present(bundles_dir)
        .ok()
        .flatten()
        .unwrap_or_else(|| BundleManifest::new(target_triple, profile));
    manifest.merge(next);
    manifest.save(bundles_dir)?;
    Ok(())
}

fn print_help() {
    eprintln!(
        "\
Usage: cargo moose build [--clap] [--vst3] [--au2] [--au3] [--aax]
                         [-p <crate>] [--target <triple>]... [--shell] [--debug]
                         [--target-cpu <value>]

Build per-format bundles into target/bundles/ without installing.
Defaults to release; pass --debug for the cargo dev profile.
Defaults match `install`: when no format flags are passed, every
format in the project's default Cargo features is built.

Pass --target <triple> (repeatable) to cross-build for a specific
cargo target; bundles land in target/bundles/<triple>/. Without
--target, the host build lands in target/bundles/ (flat layout, as
before).

x86_64 builds default to `-C target-cpu=x86-64-v2` (SSE4.2 +
POPCNT), which every CPU a current DAW loads on has; `v3` (AVX2)
faults on Sandy/Ivy Bridge machines. Keep AVX2 behind runtime
detection, or pass `--target-cpu v3` to require it. aarch64 builds use NEON
unconditionally and get no extra flag. `--debug` builds skip the
default so they share plain `cargo build`/`test`/`clippy`'s target
cache. Override with `--target-cpu`.

Options:
  --clap           CLAP only
  --vst3           VST3 only
  --au2            AU v2 only (.component, macOS only)
  --au3            AU v3 only (.appex inside .app, macOS only)
  --aax            AAX only (.aaxplugin, macOS/Windows with AAX_SDK_PATH)
  -p <crate>       Build only the plugin with this cargo crate name
  --target <triple>
                   Cargo target triple (e.g. aarch64-unknown-linux-gnu).
                   Repeatable. Outputs land at target/bundles/<triple>/.
                   Shell-mode is host-only; cross-target invocations
                   log_skip it.
  --shell          Build dynamic shells + per-plugin logic dylibs
  --features <list>
                   Extra Cargo features to enable for the plugin crate,
                   comma/space-separated (e.g. --features fancy-dsp,extra).
                   Additive, applied to every underlying build. Format
                   features (clap/vst3/...) are reserved - use the format
                   flags instead.
  --no-default-features
                   Don't re-add the plugin's non-format default features
                   (e.g. ara) to each per-format build. By default a
                   format build keeps them (only the other formats are
                   stripped).
  --debug          Cargo dev profile (faster compile, slower DSP)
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

#[cfg(test)]
mod tests {
    use super::write_bundle_manifest;
    use moose_build::{BundleEntry, BundleManifest};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn write_bundle_manifest_records_fast_profile_and_replaces_on_release() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "cargo-moose-manifest-fast-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");

        let fast_entries = vec![
            BundleEntry {
                plugin_crate: "korrelate".into(),
                plugin_name: "KORRELATE".into(),
                plugin_bundle_id: "com.matariaudio.korrelate".into(),
                format: "clap".into(),
                filename: "KORRELATE.clap".into(),
            },
            BundleEntry {
                plugin_crate: "korrelate".into(),
                plugin_name: "KORRELATE".into(),
                plugin_bundle_id: "com.matariaudio.korrelate".into(),
                format: "vst3".into(),
                filename: "KORRELATE.vst3".into(),
            },
        ];
        write_bundle_manifest(
            &dir,
            "x86_64-unknown-linux-gnu",
            false,
            "fast",
            &fast_entries,
        )
        .expect("write fast manifest");

        let loaded_fast = BundleManifest::load_if_present(&dir)
            .expect("load fast")
            .expect("fast manifest present");
        assert_eq!(loaded_fast.profile, "fast");
        assert_eq!(loaded_fast.bundles.len(), 2);

        // Subsequent partial release build must wipe stale fast entries rather
        // than merging release CLAP with fast VST3.
        let release_clap = vec![BundleEntry {
            plugin_crate: "korrelate".into(),
            plugin_name: "KORRELATE".into(),
            plugin_bundle_id: "com.matariaudio.korrelate".into(),
            format: "clap".into(),
            filename: "KORRELATE.clap".into(),
        }];
        write_bundle_manifest(
            &dir,
            "x86_64-unknown-linux-gnu",
            false,
            "release",
            &release_clap,
        )
        .expect("write release manifest");

        let loaded_release = BundleManifest::load_if_present(&dir)
            .expect("load release")
            .expect("release manifest present");
        assert_eq!(loaded_release.profile, "release");
        assert_eq!(loaded_release.bundles.len(), 1);
        assert_eq!(loaded_release.bundles[0].format, "clap");

        // Shell mode overrides logic_profile.
        write_bundle_manifest(
            &dir,
            "x86_64-unknown-linux-gnu",
            true,
            "fast",
            &release_clap,
        )
        .expect("write shell manifest");
        let loaded_shell = BundleManifest::load_if_present(&dir)
            .expect("load shell")
            .expect("shell manifest present");
        assert_eq!(loaded_shell.profile, "shell");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
