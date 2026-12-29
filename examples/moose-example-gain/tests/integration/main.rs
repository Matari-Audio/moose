//! Integration tests that share one test binary.
//!
//! `clap_gui_scale` stays separate: its own `moose::plugin!` exports the same
//! unmangled symbols as the `moose_example_gain` library linked here.

mod mediation_soak;
mod param_index_parity;
mod standalone_loopback;
