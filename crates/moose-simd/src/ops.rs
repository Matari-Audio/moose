//! Block-rate audio ops at `f32`; [`crate::ops64`] mirrors them at `f64`.
//!
//! Each `*_block` op runs the selected [`crate::Tier`]'s kernel; the
//! `*_scalar` variants are the one-element-at-a-time references the
//! benches and tests compare against.

block_ops!(f32);
