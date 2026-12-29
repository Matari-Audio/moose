//! Write `param_index.toml` from a built plugin binary.
//!
//! `moose::plugin!` exports `__moose_param_index`, which renders the
//! plugin's flattened param index (`moose_params::param_index_toml`).
//! After a host build, `cargo moose` loads the binary, calls the export,
//! and writes `<target>/param-index/<params crate>/param_index.toml`.
//! No proc macro writes this file.

use std::ffi::{CStr, c_void};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::util::fs_ctx;
use crate::{PluginDef, Res};

/// `write(ctx, text, len)`: receives the index text, valid only during
/// the call.
type WriteFn = extern "C" fn(*mut c_void, *const u8, usize);

/// FFI signature of `__moose_param_index` in `moose::plugin!`. Keep both
/// sides in step.
type ParamIndexFn = unsafe extern "C" fn(WriteFn, *mut c_void) -> u32;

extern "C" fn collect(ctx: *mut c_void, text: *const u8, len: usize) {
    // SAFETY: `ctx` is the `&mut Vec<u8>` `read_param_index` passes, and
    // the export passes `len` readable bytes at `text` for this call.
    unsafe {
        let out = &mut *ctx.cast::<Vec<u8>>();
        out.extend_from_slice(std::slice::from_raw_parts(text, len));
    }
}

/// Load `lib` and return the text its `__moose_param_index` renders.
///
/// # Safety
/// `lib` must be a plugin binary built from `moose::plugin!`, so the
/// symbol has the [`ParamIndexFn`] signature. Loading it runs its
/// static initializers.
pub(crate) unsafe fn read_param_index(lib: &Path) -> Result<String, crate::CargoMooseError> {
    // SAFETY: same trusted plugin and callback contract as the caller.
    unsafe { read_export(lib, c"__moose_param_index") }
}

/// # Safety
/// The library must be a trusted native Moose plugin whose named export
/// has the `ParamIndexFn` callback ABI.
unsafe fn read_export(lib: &Path, symbol: &CStr) -> Result<String, crate::CargoMooseError> {
    let name = symbol.to_string_lossy();
    // SAFETY: the caller guarantees the ABI and origin. The library stays
    // live until the callback has copied all bytes to the local vector.
    unsafe {
        let library = libloading::Library::new(lib)
            .map_err(|e| format!("failed to load {}: {e}", lib.display()))?;
        let export: libloading::Symbol<ParamIndexFn> =
            library.get(symbol.to_bytes_with_nul()).map_err(|e| {
                format!(
                    "{}: {name} unavailable ({e}). Rebuild with the current Moose SDK.",
                    lib.display()
                )
            })?;
        let mut out = Vec::new();
        let rc = export(collect, (&raw mut out).cast::<c_void>());
        if rc != 0 {
            let reason = match rc {
                1 => String::from_utf8_lossy(&out),
                2 => "plugin panicked".into(),
                _ => "unknown plugin error".into(),
            };
            return Err(format!("{}: {name} failed (status {rc}): {reason}", lib.display()).into());
        }
        String::from_utf8(out)
            .map_err(|e| format!("{}: {name} returned invalid UTF-8: {e}", lib.display()).into())
    }
}

pub(crate) fn controls(args: &[String]) -> Res {
    const HELP: &str = "Usage: cargo moose controls <trusted-native-plugin-binary>
Print a fresh parameter store as JSON. Loading the binary runs its initializers.";
    let [path] = args else {
        return Err(HELP.into());
    };
    if matches!(path.as_str(), "--help" | "-h") {
        eprintln!("{HELP}");
        return Ok(());
    }
    let binary = std::fs::canonicalize(path)?;
    if !binary.is_file() {
        return Err("Pass the native library inside the bundle, not the bundle directory.".into());
    }
    // SAFETY: this command explicitly loads a user-selected Moose binary.
    // The macro defines the named export with the ParamIndexFn callback ABI.
    let json = unsafe { read_export(&binary, c"__moose_controls") }?;
    writeln!(std::io::stdout().lock(), "{json}")?;
    Ok(())
}

/// Where the preset tooling reads `p`'s param index.
pub(crate) fn param_index_path(root: &Path, p: &PluginDef) -> PathBuf {
    moose_build::param_index_dir(&moose_build::target_dir(root), p.params_crate_name())
        .join("param_index.toml")
}

/// Read the index from the host binary `lib` of `p` and write it to
/// [`param_index_path`].
pub(crate) fn write_param_index(root: &Path, p: &PluginDef, lib: &Path) -> Res {
    // SAFETY: callers pass a binary cargo-moose just built from `p`'s
    // `moose::plugin!` crate.
    let text = unsafe { read_param_index(lib)? };
    let path = param_index_path(root, p);
    if let Some(dir) = path.parent() {
        fs_ctx::create_dir_all(dir)?;
    }
    fs_ctx::write(&path, text)?;
    Ok(())
}

/// Make sure `p`'s param index exists for the preset commands. When it
/// is missing, build a dev cdylib with no format feature (as `cargo
/// moose screenshot` does) and write the index from it.
pub(crate) fn ensure_param_index(root: &Path, p: &PluginDef) -> Res {
    if param_index_path(root, p).is_file() {
        return Ok(());
    }
    crate::vprintln!("Building {} to read its param index...", p.crate_name);
    let mut args: Vec<&str> = vec!["-p", &p.crate_name, "--no-default-features", "--lib"];
    let defaults = crate::namespaced_nonformat_defaults(root, &[p.crate_name.as_str()]);
    let features = defaults.join(",");
    if !features.is_empty() {
        args.push("--features");
        args.push(&features);
    }
    crate::cargo_build_debug(&[], &args, &crate::deployment_target())?;
    let lib =
        moose_build::target_dir(root)
            .join("debug")
            .join(crate::util::shared_lib_name_for_os(
                &p.dylib_stem(),
                crate::target_os_of(moose_build::host_triple()),
            ));
    write_param_index(root, p, &lib)
}
