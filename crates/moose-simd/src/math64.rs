//! Vectorized transcendentals at `f64`; the same contracts as
//! [`crate::math`]. Errors against `libm`, measured over every tier by this
//! crate's tests:
//!
//! | function             | bound   |
//! |----------------------|---------|
//! | `exp2_block`         | 1 ULP   |
//! | `log2_block`         | 2 ULP   |
//! | `db_to_linear_block` | 2 ULP   |
//! | `linear_to_db_block` | 3 ULP   |
//! | `tanh_block`         | 2 ULP   |
//! | `exp_block`          | 1 ULP   |
//! | `ln_block`           | 2 ULP   |
//! | `sin_cos_block`      | 2 ULP   |
//! | `rsqrt_block`        | 1 ULP   |
//! | `softplus_block`     | 3 ULP   |
//!
//! `sin_cos_block` holds its bound for `|x| <= 1e6`; inputs beyond `1.6e6`
//! are clamped there.

math_ops!(f64);
