//! Top-level command implementations. Each `cmd_*` function corresponds
//! to one entry in the dispatch match in `crate::run`.

pub(crate) mod build;
pub(crate) mod build_dylibs;
pub(crate) mod doctor;
pub(crate) mod install;
pub(crate) mod log_stream_au;
pub(crate) mod package;
pub(crate) mod preset;
pub(crate) mod reset_au;
pub(crate) mod run;
pub(crate) mod screenshot;
pub(crate) mod status;
pub(crate) mod uninstall;
pub(crate) mod validate;

use std::collections::HashSet;
use std::path::Path;

use self::build_dylibs::{
    BuildFormat, DylibBuildMode, build_combined_linux_clap_vst3_cdylib, build_format_dylibs,
};
use crate::format::Format;
use crate::util::{TargetCpu, arg_value};
use crate::{CargoMooseError, Config, PluginDef, Res};

/// Strategy for building CLAP/VST3 dylibs for a target OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinuxFastPlan {
    /// Standard per-format `cargo build` (all release/debug/shell/non-Linux builds).
    Standard,
    /// Single-format Linux `--fast` build using `cargo rustc --lib --crate-type cdylib`.
    SingleCdylib,
    /// Combined Linux `--fast` CLAP+VST3 build using one `cargo rustc --lib --crate-type cdylib`.
    CombinedClapVst3Cdylib,
}

fn plan_linux_fast_mode(
    profile: &str,
    shell_mode: bool,
    target_os: &str,
    formats: &HashSet<Format>,
) -> LinuxFastPlan {
    if profile != "fast" || shell_mode || target_os != "linux" {
        return LinuxFastPlan::Standard;
    }
    let has_clap = formats.contains(&Format::Clap);
    let has_vst3 = formats.contains(&Format::Vst3);
    if has_clap && has_vst3 {
        LinuxFastPlan::CombinedClapVst3Cdylib
    } else if has_clap || has_vst3 {
        LinuxFastPlan::SingleCdylib
    } else {
        LinuxFastPlan::Standard
    }
}

/// CLI options shared between `cargo moose build` and `cargo moose install`.
pub(crate) struct CommonBuildArgs {
    formats: HashSet<Format>,
    pub(crate) shell_mode: bool,
    pub(crate) no_default_features: bool,
    logic_profile: Result<String, &'static str>,
    target_cpu: TargetCpu,
    pub(crate) plugin_filter: Option<String>,
    user_features: Vec<String>,
}

impl CommonBuildArgs {
    /// When no format flags were passed, enable every format in the project's
    /// default Cargo features (AU flips both AU v2 and AU v3 on every platform
    /// so non-macOS builds emit per-plugin skip lines).
    pub(crate) fn resolve_defaults(&mut self) {
        if self.formats.is_empty() {
            let available = crate::detect_default_features();
            for (feat, format) in [
                ("clap", Format::Clap),
                ("vst3", Format::Vst3),
                ("au", Format::Au2),
                ("au", Format::Au3),
                ("aax", Format::Aax),
            ] {
                if available.contains(feat) {
                    self.formats.insert(format);
                }
            }
        }
    }

    /// Run `build_format_dylibs` for each selected dylib-backed format.
    ///
    /// On Linux with `--fast` (and not `--shell`), compiles `cdylib`-only via
    /// `cargo rustc --lib --crate-type cdylib` (skipping the unused Linux
    /// `staticlib` archive and `rlib`). When both CLAP and VST3 are requested,
    /// compiles once with `--features clap,vst3` and stages both `_clap` and
    /// `_vst3` dylibs from that single `.so`.
    pub(crate) fn build_dylibs(
        &self,
        plugins: &[&PluginDef],
        root: &Path,
        dt: &str,
        target: Option<&str>,
    ) -> Res {
        let target_os = crate::target_os_of(target.unwrap_or_else(|| moose_build::host_triple()));
        let profile = self.logic_profile.as_deref().unwrap_or("release");
        let fast_plan = plan_linux_fast_mode(profile, self.shell_mode, target_os, &self.formats);

        if fast_plan == LinuxFastPlan::CombinedClapVst3Cdylib {
            build_combined_linux_clap_vst3_cdylib(
                plugins,
                self.extra_cargo_features(),
                root,
                dt,
                target,
            )?;
        }

        for (format, build_format) in [
            (Format::Clap, BuildFormat::Clap),
            (Format::Vst3, BuildFormat::Vst3),
            (Format::Au2, BuildFormat::Au2),
            (Format::Aax, BuildFormat::Aax),
        ] {
            if fast_plan == LinuxFastPlan::CombinedClapVst3Cdylib
                && matches!(format, Format::Clap | Format::Vst3)
            {
                continue;
            }
            if self.formats.contains(&format) {
                let mode = if fast_plan == LinuxFastPlan::SingleCdylib
                    && matches!(format, Format::Clap | Format::Vst3)
                {
                    DylibBuildMode::FastCdylibOnly
                } else {
                    DylibBuildMode::Standard
                };
                build_format_dylibs(
                    build_format,
                    mode,
                    plugins,
                    self.extra_cargo_features(),
                    root,
                    dt,
                    target,
                )?;
            }
        }
        Ok(())
    }

    /// Parse shared format, feature, profile, CPU, and shell flags. Prints
    /// help and returns `Ok(None)` immediately on `-h` / `--help`. Any other
    /// flag is delegated to `on_extra(flag, args, &mut i)`.
    pub(crate) fn parse(
        args: &[String],
        print_help: fn(),
        mut on_extra: impl FnMut(&str, &[String], &mut usize) -> Res,
    ) -> Result<Option<Self>, CargoMooseError> {
        let mut formats = HashSet::new();
        let (mut shell_mode, mut debug, mut fast, mut no_default_features) =
            (false, false, false, false);
        let (mut custom_profile, mut plugin_filter) = (None, None);
        let mut target_cpu = TargetCpu::Default;
        let mut user_features = Vec::new();

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--clap" => {
                    formats.insert(Format::Clap);
                }
                "--vst3" => {
                    formats.insert(Format::Vst3);
                }
                "--au2" => {
                    formats.insert(Format::Au2);
                }
                "--au3" => {
                    formats.insert(Format::Au3);
                }
                "--aax" => {
                    formats.insert(Format::Aax);
                }
                "--shell" => shell_mode = true,
                "--debug" => debug = true,
                "--fast" => fast = true,
                "--profile" => custom_profile = Some(arg_value(args, &mut i, "--profile")?.into()),
                "--target-cpu" => {
                    target_cpu =
                        crate::util::parse_target_cpu_arg(arg_value(args, &mut i, "--target-cpu")?);
                }
                "-p" => plugin_filter = Some(arg_value(args, &mut i, "-p")?.into()),
                "--features" => {
                    let raw = arg_value(args, &mut i, "--features")?;
                    user_features.extend(crate::parse_extra_features(raw)?);
                }
                "--no-default-features" => no_default_features = true,
                "--help" | "-h" => {
                    print_help();
                    return Ok(None);
                }
                other => on_extra(other, args, &mut i)?,
            }
            i += 1;
        }

        let logic_profile =
            if usize::from(debug) + usize::from(fast) + usize::from(custom_profile.is_some()) > 1 {
                Err("`--debug`, `--fast`, and `--profile` are mutually exclusive")
            } else {
                Ok(custom_profile.unwrap_or_else(|| {
                    if debug {
                        "debug"
                    } else if fast {
                        "fast"
                    } else {
                        "release"
                    }
                    .into()
                }))
            };

        Ok(Some(Self {
            formats,
            shell_mode,
            no_default_features,
            logic_profile,
            target_cpu,
            plugin_filter,
            user_features,
        }))
    }

    /// Return the validated logic profile name (`"debug"`, `"fast"`,
    /// `"release"`, or custom), separate from the shell build profile.
    pub(crate) fn logic_profile(&self) -> Result<&str, CargoMooseError> {
        self.logic_profile.as_deref().map_err(|&msg| msg.into())
    }

    /// Validate the logic profile and publish the build profile (`"shell"` in
    /// shell mode, otherwise the logic profile) and `--target-cpu` choice.
    pub(crate) fn apply_profile_and_cpu(&self) -> Result<&str, CargoMooseError> {
        let logic_profile = self.logic_profile()?;
        crate::set_build_profile(if self.shell_mode {
            "shell"
        } else {
            logic_profile
        });
        crate::set_target_cpu(self.target_cpu.clone());
        Ok(logic_profile)
    }

    /// Publish `--features` and `--no-default-features` to invocation globals.
    pub(crate) fn apply_feature_globals(&mut self) {
        crate::set_extra_features(std::mem::take(&mut self.user_features));
        crate::set_no_default_features(self.no_default_features);
    }

    fn extra_cargo_features(&self) -> &'static [&'static str] {
        if self.shell_mode { &["shell"] } else { &[] }
    }
}

/// Print accumulated command outputs and skip notices to stderr.
pub(crate) fn print_command_summary(outputs_heading: &str) {
    for (heading, lines) in [
        (outputs_heading, crate::take_outputs()),
        ("Skipped:", crate::take_skipped()),
    ] {
        if !lines.is_empty() {
            eprintln!("\n{heading}");
            for line in lines {
                eprintln!("  {line}");
            }
        }
    }
}

/// Filter `config.plugin` by an optional `-p <crate>` value. Returns
/// the full plugin list when `filter` is `None`. On miss, the error
/// lists available crate names so the user can fix a typo without
/// re-reading their moose.toml.
///
/// Three subcommands (`install`, `build`, `validate`) share this
/// pattern verbatim; centralizing the lookup keeps the not-found
/// message phrased identically across them.
pub(crate) fn pick_plugins<'a>(
    config: &'a Config,
    filter: Option<&str>,
) -> Result<Vec<&'a PluginDef>, CargoMooseError> {
    match filter {
        Some(f) => {
            let matched: Vec<_> = config.plugin.iter().filter(|p| p.crate_name == f).collect();
            if matched.is_empty() {
                return Err(format!(
                    "No plugin with crate name '{f}'. Available: {}",
                    config
                        .plugin
                        .iter()
                        .map(|p| p.crate_name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
                .into());
            }
            Ok(matched)
        }
        None => Ok(config.plugin.iter().collect()),
    }
}

#[cfg(test)]
mod fast_plan_tests {
    use super::*;

    fn set(items: &[Format]) -> HashSet<Format> {
        items.iter().copied().collect()
    }

    #[test]
    fn linux_fast_combines_clap_and_vst3_only() {
        assert_eq!(
            plan_linux_fast_mode("fast", false, "linux", &set(&[Format::Clap, Format::Vst3])),
            LinuxFastPlan::CombinedClapVst3Cdylib
        );
        assert_eq!(
            plan_linux_fast_mode(
                "fast",
                false,
                "linux",
                &set(&[Format::Clap, Format::Vst3, Format::Au2])
            ),
            LinuxFastPlan::CombinedClapVst3Cdylib
        );
        assert_eq!(
            plan_linux_fast_mode("fast", false, "linux", &set(&[Format::Clap])),
            LinuxFastPlan::SingleCdylib
        );
        assert_eq!(
            plan_linux_fast_mode("fast", false, "linux", &set(&[Format::Vst3])),
            LinuxFastPlan::SingleCdylib
        );
        assert_eq!(
            plan_linux_fast_mode("fast", false, "linux", &set(&[Format::Au2, Format::Aax])),
            LinuxFastPlan::Standard
        );
    }

    #[test]
    fn release_shell_and_non_linux_never_use_fast_combined_mode() {
        let both = set(&[Format::Clap, Format::Vst3]);
        assert_eq!(
            plan_linux_fast_mode("release", false, "linux", &both),
            LinuxFastPlan::Standard
        );
        assert_eq!(
            plan_linux_fast_mode("debug", false, "linux", &both),
            LinuxFastPlan::Standard
        );
        assert_eq!(
            plan_linux_fast_mode("fast", true, "linux", &both),
            LinuxFastPlan::Standard
        );
        assert_eq!(
            plan_linux_fast_mode("fast", false, "macos", &both),
            LinuxFastPlan::Standard
        );
        assert_eq!(
            plan_linux_fast_mode("fast", false, "windows", &both),
            LinuxFastPlan::Standard
        );
    }
}
