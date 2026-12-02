//! No moose proc macro writes a file.
//!
//! `derive(Params)` used to write `<target>/param-index/<crate>/
//! <Struct>.params.toml` while it expanded. A macro that writes files
//! breaks sandboxed and hermetic builds (blaze v2 runs macros with a
//! read-only file system), and cargo does not track the output. The
//! struct below is expanded when this test compiles; at run time, the
//! file the old derive wrote for it must not exist. The struct name is
//! unique to this file, so no other crate or build can create that path.

use moose_derive::Params;
use moose_params::{FloatParam, Params};

#[derive(Params)]
struct NoFsWriteProbeParams {
    #[param(
        id = 0,
        name = "Gain",
        unit = "dB",
        range = "linear(0, 1)",
        default = 0.5
    )]
    gain: FloatParam,
}

#[test]
fn derive_params_writes_no_sidecar_file() {
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = moose_build::param_index_dir(
        &moose_build::target_dir(&workspace_root),
        env!("CARGO_PKG_NAME"),
    );
    let sidecar = dir.join("NoFsWriteProbeParams.params.toml");
    assert!(
        !sidecar.exists(),
        "derive(Params) wrote {} during expansion",
        sidecar.display()
    );
    // Keep the probe used, so it is expanded as a real Params type.
    assert_eq!(NoFsWriteProbeParams::param_infos_static().len(), 1);
}
