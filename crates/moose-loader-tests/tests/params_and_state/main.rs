//! Consolidated integration tests for parameter derivation, indexing, ranges,
//! sync, and state serialization/derivation.
//!
//! Kept separate from allocation-instrumented (`#[global_allocator]` /
//! `enable_rt_paranoid!()`) and `export_plugin!` (`#[no_mangle]`) test
//! binaries so each retains full process/symbol isolation.

mod dense_index_lookup;
mod derive_readiness_test;
mod dynamic_params_test;
mod local_params_test;
mod nested_params_test;
mod no_macro_fs_writes;
mod param_array_test;
mod param_enum_ids;
mod param_index_rows;
mod param_infos_static_test;
mod param_range_shapes_test;
mod param_sync_test;
mod state_derive_test;
mod validate_persist_detail_test;
mod value_list_and_state_v2;
