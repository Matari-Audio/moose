//! Vectorized transcendentals at `f32`; [`crate::math64`] mirrors them at
//! `f64`.
//!
//! Every function keeps a NaN input's payload bits, maps `±inf` and `±0` to
//! their exact limits and handles subnormals. Errors against the correctly
//! rounded result, measured over every tier by this crate's tests:
//!
//! | function             | bound   |
//! |----------------------|---------|
//! | `exp2_block`         | 1 ULP   |
//! | `log2_block`         | 3 ULP   |
//! | `db_to_linear_block` | 1 ULP   |
//! | `linear_to_db_block` | 3 ULP   |
//! | `tanh_block`         | 2 ULP   |
//! | `exp_block`          | 1 ULP   |
//! | `ln_block`           | 2 ULP   |
//! | `sin_cos_block`      | 2 ULP or `2^-24` absolute |
//! | `rsqrt_block`        | 1 ULP   |
//! | `softplus_block`     | 3 ULP   |
//!
//! `sin_cos_block` holds its bound for `|x| <= 6000`, whichever of the two is
//! larger: next to a zero of sin or cos the result is tiny, so a reduction
//! error far below `2^-24` is still many ULP. Inputs beyond `6400`
//! are clamped there, so they stay finite but lose phase.
//!
//! The `*_scalar` variants call `libm` one element at a time.

math_ops!(f32);
