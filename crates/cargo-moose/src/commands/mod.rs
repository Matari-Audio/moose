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

use self::build_dylibs::{BuildFormat, build_format_dylibs};
use crate::format::Format;
use crate::util::{TargetCpu, arg_value};
use crate::{CargoMooseError, Config, PluginDef, Res};

/// CLI options shared between `cargo moose build` and `cargo moose install`.
pub(crate) struct CommonBuildArgs {
    formats: HashSet<Format>,
    pub(crate) shell_mode: bool,
    pub(crate) debug: bool,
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
    pub(crate) fn build_dylibs(
        &self,
        plugins: &[&PluginDef],
        root: &Path,
        dt: &str,
        target: Option<&str>,
    ) -> Res {
        for (format, build_format) in [
            (Format::Clap, BuildFormat::Clap),
            (Format::Vst3, BuildFormat::Vst3),
            (Format::Au2, BuildFormat::Au2),
            (Format::Aax, BuildFormat::Aax),
        ] {
            if self.formats.contains(&format) {
                build_format_dylibs(
                    build_format,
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
            debug,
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
