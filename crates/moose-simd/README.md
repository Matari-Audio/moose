# moose-simd

Runtime-dispatched SIMD block ops and transcendentals for moose plugins.
Stable Rust, no dependencies.

## Overview

One CPU tier is selected per process and every op runs that tier's
kernel:

| Tier       | `x86_64`                     | `aarch64` | other  |
|------------|------------------------------|-----------|--------|
| `Baseline` | SSE2                         | NEON + FMA | scalar |
| `Sse42`    | SSE4.1 + SSE4.2 (x86-64-v2)  | -         | -      |
| `Avx2`     | AVX2 + FMA                   | -         | -      |
| `Avx512`   | AVX-512 F/VL/DQ/BW + AVX2/FMA | -        | -      |

```rust
moose_simd::initialize(); // plugin construction, before audio starts

// In `process()`:
use moose_simd::{math, ops};
ops::scale_block(out, src, gain);           // out = src * gain
ops::mac_block(out, src, gain);             // out += src * gain (FMA)
ops::mix_block(out, a, gain_a, b, gain_b);  // dry/wet
let peak = ops::abs_max_block(out);         // NaN if any sample is NaN
math::tanh_block(out, src);                 // soft clip
math::db_to_linear_block(out, src);         // dB -> gain
```

`f64` plugins get the same surface in `ops64` / `math64`.

- **Tier selection.** `initialize()` honours `MOOSE_SIMD=baseline|sse|neon|v2|sse42|avx2|avx512`
  as a ceiling and caps Skylake-X / Cascade Lake at AVX2 (their AVX-512
  clock drop slows the whole audio thread). Without it, `tier()` detects
  the CPU on first use with `cpuid` only: no allocation, lock or
  environment access, so it is audio-thread safe.
- **Accuracy.** Every transcendental keeps NaN payloads, gives exact
  `±inf`/`±0` limits and handles subnormals. Worst error on every tier:
  `exp2` 1 ULP, `log2` 3, `db_to_linear` 1 (f32) / 2 (f64),
  `linear_to_db` 3 (f32) / 4 (f64), `tanh` 2, `exp` 1, `ln` 2, `sin_cos` 2 (over
  ±6000 at f32, ±1e6 at f64), `rsqrt` 1, `softplus` 3, with
  `tanh(x) = x` exactly for tiny `x`.
- **Short blocks.** Gain/scale/mul/mac/mix/clamp on blocks under
  `DISPATCH_MIN_CHEAP` (128) samples run as plain loops: a dispatched call
  costs more than it saves at DAW event-split sizes. `abs_max_block`
  always dispatches; it wins from 16 samples up.
- **Layout helpers.** `interleave_stereo` / `deinterleave_stereo`,
  `transpose_4x4` and `clamp_finite_block` (NaN to 0, ±inf and overs to
  ±limit, subnormals to 0).
- **Your own kernels.** `vectorize(work)` runs a `Vectorize` value once
  under the current tier's target features, so plain lane loops in its
  `#[inline(always)] fn run` compile to that tier's vectors.

## Features

- `portable-simd` (nightly): `portable` module with `core::simd` lane
  types, `MulAdd` and the `dispatch!` macro, which compiles a kernel once
  per tier over the same `Tier`.
- `test-support`: `with_tier`, to run code at each tier this CPU supports.

All ops are pure math: no allocation, locks or parameter reads. They are
the inner loop under a `moose_params::ParamSmoother::next_into(&param, &mut buf)` /
`moose_core::AudioBuffer::chunks_mut::<N>()` driver. See the
[block-gain example](https://github.com/Matari-Audio/moose/tree/main/examples/moose-example-block-gain)
for the canonical fast-path / slow-path shape.

Part of [moose](https://github.com/Matari-Audio/moose).
