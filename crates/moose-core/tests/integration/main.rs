//! Integration tests that share one test binary.
//!
//! `cold_start_jobs` and `cold_start_run_all` stay separate: each needs a process
//! whose task pool has never started. `mediation_repro` stays separate because
//! the Miri CI job runs it by name.

mod instance_aliasing_repro;
mod property_merit;
