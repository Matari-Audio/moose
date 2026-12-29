//! Link a plugin static archive into a macOS loadable bundle.
//!
//! Rust's `cdylib` link path produces `MH_DYLIB`, which `CFBundle`'s
//! loader (every JUCE-hosted VST3 host, pluginval, `DawDreamer`)
//! rejects. The cleanest fix is to skip the cdylib for macOS bundle
//! formats (VST3, CLAP) and instead link a Rust `staticlib`
//! through `clang -bundle` to produce a real `MH_BUNDLE`.
//!
//! AU v2 / Linux / Windows continue to use the cdylib path: AU's
//! component loader is happy with `MH_DYLIB`, and ELF / PE don't carry
//! the bundle vs dylib distinction.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::archive::dedupe_archive_members_with_ar;
use super::build::MacArch;

/// Symbols a CLAP bundle must export so the host can find the
/// descriptor table. The wrapper crate emits the symbol via
/// `#[no_mangle]`; clang `-bundle` would otherwise dead-strip it.
pub(crate) const CLAP_EXPORTS: &[&str] = &["_clap_entry"];

/// Symbols a macOS VST3 bundle must export. `GetPluginFactory` is the
/// factory entry; `BundleEntry`/`BundleExit` (plus the lower-cased
/// variants the SDK ships) get the dyld init/teardown callbacks. The
/// `ModuleEntry`/`ModuleExit` (Linux) and `InitDll`/`ExitDll` (Windows)
/// counterparts aren't defined on macOS in `moose-vst3`, so listing
/// them here would fail the link with "undefined exported symbol".
pub(crate) const VST3_EXPORTS: &[&str] = &[
    "_GetPluginFactory",
    "_BundleEntry",
    "_bundleEntry",
    "_BundleExit",
    "_bundleExit",
];

/// Single source of truth for the "no staticlib emitted" error.
///
/// Plugins scaffolded before 0.44.0 ship `crate-type = ["cdylib",
/// "rlib"]`. The 0.44.0 macOS bundle-link pipeline reads
/// `lib<stem>.a` (a Rust `staticlib` archive) and feeds it to
/// `clang -bundle` to produce an `MH_BUNDLE`, so the missing
/// staticlib makes the install / package step fail. We surface the
/// exact one-line `Cargo.toml` fix here so plugin authors don't
/// have to hunt for it in release notes.
pub(crate) fn missing_staticlib_error(staticlib_path: &Path) -> String {
    format!(
        "macOS bundle link needs a Rust staticlib at\n  \
           {path}\n\
         but cargo didn't emit one.\n\
         \n\
         Starting with truce 0.44.0, macOS bundle formats (CLAP / VST3) \
         are linked from `lib<stem>.a` via `clang -bundle`. Plugins scaffolded \
         before 0.44.0 only declared `[\"cdylib\", \"rlib\"]` and need to add \
         `\"staticlib\"` to the `crate-type` array in their plugin crate's \
         `Cargo.toml`.\n\
         \n\
         Exact change:\n\
         \n\
             # before\n\
             [lib]\n\
             crate-type = [\"cdylib\", \"rlib\"]\n\
         \n\
             # after\n\
             [lib]\n\
             crate-type = [\"cdylib\", \"staticlib\", \"rlib\"]\n\
         \n\
         Then re-run the failing command.",
        path = staticlib_path.display(),
    )
}

/// System frameworks the bundle needs at load time. Mirrors what the
/// equivalent cdylib build pulls in from `objc2-app-kit`,
/// `objc2-foundation`, `objc2-quartz-core`, `moose-gpu` (`Metal`),
/// `moose-au` shim (`AudioToolbox` / `AVFAudio` / `CoreAudio` /
/// `CoreMIDI`), and `core-graphics` deps.
///
/// Even though `-Wl,-undefined,dynamic_lookup` would let dyld resolve
/// these symbols when the host already has the frameworks mapped, a
/// non-DAW caller (e.g. `clap-validator`, a CLI) doesn't have `AppKit`
/// pre-loaded. Linking the frameworks here makes `LC_LOAD_DYLIB`
/// commands land in the bundle's Mach-O header, so dyld loads them
/// before symbol resolution kicks in - exactly what the cdylib path
/// does on its own.
const MACOS_PLUGIN_FRAMEWORKS: &[&str] = &[
    "AppKit",
    "Foundation",
    "CoreFoundation",
    "QuartzCore",
    "Metal",
    "AudioToolbox",
    "AVFAudio",
    "CoreAudio",
    "CoreMIDI",
    "CoreGraphics",
];

/// Link one or more per-arch Rust static archives into a single
/// macOS bundle binary at `out_bundle_bin`. Per-arch link via clang;
/// multi-arch is merged with `lipo`.
///
/// `exports` is the set of symbols clang must keep in the output
/// (e.g. [`CLAP_EXPORTS`] / [`VST3_EXPORTS`]). Everything else can be
/// dead-stripped. `-undefined dynamic_lookup` defers system framework
/// references (`CoreFoundation`, `AudioToolbox`, `AppKit`, ...) to the
/// host's dyld at load time; this is the standard pattern for macOS
/// audio plugins and avoids us re-declaring every framework the
/// staticlib's Rust deps would otherwise bring in via
/// `cargo:rustc-link-lib`.
pub(crate) fn link_macos_bundle(
    staticlibs: &[(MacArch, PathBuf)],
    exports: &[&str],
    deployment_target: &str,
    out_bundle_bin: &Path,
) -> crate::Res {
    if staticlibs.is_empty() {
        return Err("link_macos_bundle: no input static archives".into());
    }
    for (_, p) in staticlibs {
        if !p.exists() {
            return Err(
                format!("link_macos_bundle: missing static archive {}", p.display()).into(),
            );
        }
    }

    if let Some(parent) = out_bundle_bin.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if staticlibs.len() == 1 {
        let (arch, staticlib) = &staticlibs[0];
        return clang_bundle_single(*arch, staticlib, exports, deployment_target, out_bundle_bin);
    }

    // Multi-arch: link each slice next to the output, then `lipo` them.
    let mut per_arch_outputs: Vec<PathBuf> = Vec::with_capacity(staticlibs.len());
    for (arch, staticlib) in staticlibs {
        let slice_out = out_bundle_bin.with_extension(format!("{}-slice", arch.triple()));
        clang_bundle_single(*arch, staticlib, exports, deployment_target, &slice_out)?;
        per_arch_outputs.push(slice_out);
    }
    crate::lipo_into(&per_arch_outputs, out_bundle_bin)?;
    for slice in &per_arch_outputs {
        let _ = std::fs::remove_file(slice);
    }
    Ok(())
}

/// Normalize a Rust target triple into cc-rs's lowercase underscored form
/// (e.g. `aarch64-apple-darwin` -> `aarch64_apple_darwin`).
fn triple_env_lower(triple: &str) -> String {
    triple.replace(['-', '.'], "_")
}

/// Normalize a Rust target triple into Cargo's uppercase env-var segment
/// (e.g. `aarch64-apple-darwin` -> `AARCH64_APPLE_DARWIN`).
fn triple_env_upper(triple: &str) -> String {
    triple
        .chars()
        .map(|c| {
            if c == '-' || c == '.' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect()
}

/// True when `program` refers to bare `clang` (either `"clang"` or a path
/// ending in `/clang` / `\clang`), as opposed to a target-prefixed cross
/// compiler wrapper such as `aarch64-apple-darwin24.5-clang`.
fn is_bare_clang(program: &str) -> bool {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    base == "clang" || base == "clang.exe"
}

fn non_empty_env(env: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolve the Apple clang driver for `arch` along with whether to pass
/// `-arch <arch_flag>`.
///
/// Lookup order: `CC_<triple_underscored>` -> `CARGO_TARGET_<TRIPLE_UPPER>_LINKER`
/// -> `"clang"`.
///
/// Target-prefixed cross wrappers (e.g. `aarch64-apple-darwin24.5-clang`)
/// already encode the target architecture and reject an explicit `-arch`
/// flag (causing upstream clang to invoke the host `/usr/bin/ld` with
/// `-m llvm`). Only bare `clang` receives `-arch <arch_flag>`.
pub(crate) fn clang_for_arch(arch: MacArch) -> (String, bool) {
    clang_for_arch_with(arch, |key| std::env::var(key).ok())
}

fn clang_for_arch_with(arch: MacArch, env: impl Fn(&str) -> Option<String>) -> (String, bool) {
    let triple = arch.triple();
    let cc_var = format!("CC_{}", triple_env_lower(triple));
    let linker_var = format!("CARGO_TARGET_{}_LINKER", triple_env_upper(triple));
    let program = non_empty_env(&env, &cc_var)
        .or_else(|| non_empty_env(&env, &linker_var))
        .unwrap_or_else(|| "clang".to_string());
    let needs_arch_flag = is_bare_clang(&program);
    (program, needs_arch_flag)
}

/// Resolve the Apple `ar` archiver for `arch` (`AR_<triple_underscored>` ->
/// `CARGO_TARGET_<TRIPLE_UPPER>_AR`), or `None` to fall back to `"ar"`.
pub(crate) fn ar_for_arch(arch: MacArch) -> Option<String> {
    ar_for_arch_with(arch, |key| std::env::var(key).ok())
}

fn ar_for_arch_with(arch: MacArch, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let triple = arch.triple();
    let ar_var = format!("AR_{}", triple_env_lower(triple));
    let cargo_ar_var = format!("CARGO_TARGET_{}_AR", triple_env_upper(triple));
    non_empty_env(&env, &ar_var).or_else(|| non_empty_env(&env, &cargo_ar_var))
}

fn clang_bundle_single(
    arch: MacArch,
    staticlib: &Path,
    exports: &[&str],
    deployment_target: &str,
    out: &Path,
) -> crate::Res {
    let arch_flag = match arch {
        MacArch::Arm64 => "arm64",
        MacArch::X86_64 => "x86_64",
    };
    let (clang, needs_arch_flag) = clang_for_arch(arch);
    let ar = ar_for_arch(arch);
    // Some C-dep chains (notably skia-bindings, which carries a full
    // harfbuzz inside libskia.a) end up bundled into the rustc-emitted
    // staticlib *twice*: once via the depending rlib's embedded native
    // archive and once via the staticlib's own native-dep pass. The
    // duplicate members are byte-identical, but `-Wl,-all_load` below
    // pulls every member and clang errors on the resulting hundreds of
    // duplicate symbols before `-dead_strip` ever runs. Dedup the
    // archive ahead of time; the `_deduped` binding keeps the temp
    // dir alive for the clang invocation and the cleanup runs on its
    // `Drop`.
    let deduped = dedupe_archive_members_with_ar(staticlib, ar.as_deref())?;
    let staticlib = deduped.path();
    let mut cmd = Command::new(&clang);
    cmd.arg("-bundle");
    if needs_arch_flag {
        cmd.args(["-arch", arch_flag]);
    }
    cmd.args([
        // Clang spells the min-version flag as a single `=`-joined
        // token; the space-separated form gets parsed as `-m` + a
        // bare version string.
        &format!("-mmacosx-version-min={deployment_target}"),
        // Catch-all for any symbol we didn't explicitly link a
        // framework for (e.g. Rust deps that pull in obscure
        // CoreServices APIs). DAW hosts already have most system
        // frameworks mapped, so the deferred lookup succeeds at load
        // time. We still link the common framework set below so
        // non-DAW callers (`clap-validator`, headless test harnesses)
        // don't fail on `_NSFilenamesPboardType` and friends.
        "-Wl,-undefined,dynamic_lookup",
        // Pull every object from the archive so format-specific
        // entry points (declared with `#[no_mangle]` deep inside
        // moose-{clap,vst3}) aren't dead-stripped before we get
        // a chance to mark them exported below.
        "-Wl,-all_load",
    ]);
    for framework in MACOS_PLUGIN_FRAMEWORKS {
        cmd.args(["-framework", framework]);
    }
    // C++ runtime - moose-gpu pulls in wgpu/Metal which transitively
    // depends on libc++ symbols. libobjc + libSystem come implicitly
    // via clang's driver defaults; libc++ is the one extra runtime we
    // have to ask for by name.
    cmd.arg("-lc++");
    // Exact-match glob patterns retain the optional Moose introspection
    // exports under -dead_strip. Literal names would require older plugins
    // to define them too. Mach-O adds one underscore to the C symbol.
    for sym in ["___moose_control[s]", "___moose_param_inde[x]"] {
        cmd.arg(format!("-Wl,-exported_symbol,{sym}"));
    }
    for sym in exports {
        cmd.arg(format!("-Wl,-exported_symbol,{sym}"));
    }
    // `-all_load` pulls every staticlib object into the link, then
    // `-dead_strip` removes everything not reachable from the
    // `-exported_symbol` roots. Without this the bundle ships every
    // monomorphization and dep the staticlib brought in - roughly
    // double the size of the equivalent cdylib (AU2), whose
    // rustc-driven link gets `-dead_strip` for free on apple-darwin.
    cmd.arg("-Wl,-dead_strip");
    cmd.arg(staticlib);
    cmd.arg("-o").arg(out);

    let cross_hint = (!cfg!(target_os = "macos") && clang == "clang").then(|| {
        format!(
            "\nHint: set CC_{triple_lower} or CARGO_TARGET_{triple_upper}_LINKER to your \
             macOS cross clang toolchain.",
            triple_lower = triple_env_lower(arch.triple()),
            triple_upper = triple_env_upper(arch.triple()),
        )
    });
    let output = cmd.output().map_err(|e| -> crate::CargoMooseError {
        format!(
            "invoking `{clang}` for bundle link: {e}{}",
            cross_hint.as_deref().unwrap_or("")
        )
        .into()
    })?;
    if !output.status.success() {
        return Err(format!(
            "`{clang}` -bundle failed for {} ({arch_flag}):\n{}{}",
            staticlib.display(),
            String::from_utf8_lossy(&output.stderr),
            cross_hint.as_deref().unwrap_or(""),
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn clang_for_arch_defaults_to_bare_clang_with_arch_flag() {
        assert_eq!(
            clang_for_arch_with(MacArch::Arm64, lookup(&[])),
            ("clang".to_string(), true)
        );
        assert_eq!(
            clang_for_arch_with(MacArch::X86_64, lookup(&[])),
            ("clang".to_string(), true)
        );
    }

    #[test]
    fn clang_for_arch_passes_arch_flag_for_full_path_bare_clang() {
        let env = [("CC_aarch64_apple_darwin", "/usr/bin/clang")];
        assert_eq!(
            clang_for_arch_with(MacArch::Arm64, lookup(&env)),
            ("/usr/bin/clang".to_string(), true)
        );
    }

    #[test]
    fn clang_for_arch_omits_arch_flag_for_cross_triple_wrapper() {
        let env = [
            (
                "CC_aarch64_apple_darwin",
                "/opt/apple-cross/bin/aarch64-apple-darwin24.5-clang",
            ),
            (
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER",
                "/opt/apple-cross/bin/fallback-clang",
            ),
        ];
        assert_eq!(
            clang_for_arch_with(MacArch::Arm64, lookup(&env)),
            (
                "/opt/apple-cross/bin/aarch64-apple-darwin24.5-clang".to_string(),
                false
            )
        );

        let fallback_env = [
            ("CC_x86_64_apple_darwin", "   "),
            (
                "CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER",
                "x86_64-apple-darwin24.5-clang",
            ),
        ];
        assert_eq!(
            clang_for_arch_with(MacArch::X86_64, lookup(&fallback_env)),
            ("x86_64-apple-darwin24.5-clang".to_string(), false)
        );
    }

    #[test]
    fn ar_for_arch_prefers_ar_over_cargo_target_ar() {
        assert_eq!(ar_for_arch_with(MacArch::Arm64, lookup(&[])), None);

        let both = [
            ("AR_aarch64_apple_darwin", "/opt/cross/aarch64-ar"),
            (
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_AR",
                "/opt/cross/cargo-ar",
            ),
        ];
        assert_eq!(
            ar_for_arch_with(MacArch::Arm64, lookup(&both)),
            Some("/opt/cross/aarch64-ar".to_string())
        );

        let cargo_only = [
            ("AR_x86_64_apple_darwin", ""),
            (
                "CARGO_TARGET_X86_64_APPLE_DARWIN_AR",
                "/opt/cross/x86_64-apple-darwin24.5-ar",
            ),
        ];
        assert_eq!(
            ar_for_arch_with(MacArch::X86_64, lookup(&cargo_only)),
            Some("/opt/cross/x86_64-apple-darwin24.5-ar".to_string())
        );
    }
}
