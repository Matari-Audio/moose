//! Consolidated integration tests for plugin lifecycle, smoother, background
//! tasks, chunked transport, static shell, README example, and `shell`-gated
//! dylib loader/reload transitions.
//!
//! Kept separate from allocation-instrumented (`#[global_allocator]` /
//! `enable_rt_paranoid!()`) and `export_plugin!` (`#[no_mangle]`) test
//! binaries so each retains full process/symbol isolation.

mod background_tasks_test;
mod chunked_transport_test;
mod clap_thread_pool_static_shell;
mod graceful_degradation;
mod lifecycle_test;
mod loader_test;
mod readme_example;
mod reload_shell_save_test;
mod reload_transition_test;
mod smoother_test;
