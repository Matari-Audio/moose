//! `export_plugin!` must expand where the caller imports only `Sample`.
//!
//! `Sample` is the one name the macro takes from the caller on purpose: it
//! is the caller's prelude precision alias, guarded by the ABI canary.
//! The macro used to name `Arc` unqualified too, so it compiled only where
//! the caller happened to import `std::sync::Arc` (for example through
//! `moose::prelude::*`). buffr's no-format hot-reload build had no such
//! import and failed. This file is the oracle: if it compiles, every other
//! path the macro emits is fully qualified.

mod bare_scope {
    use moose::prelude::Sample;

    moose_loader::export_plugin!(
        reload_fixture_common::ResetLogic,
        reload_fixture_common::FxParams
    );
}

#[test]
fn export_plugin_expands_with_no_caller_imports() {
    // The exports are `#[no_mangle]` functions; taking one's address proves
    // the module was emitted, not just parsed.
    let build_tasks: fn(*const ()) -> Option<_> = bare_scope::moose_build_tasks;
    assert!(
        build_tasks(core::ptr::null()).is_none(),
        "a null params pointer builds no task lanes"
    );
}
