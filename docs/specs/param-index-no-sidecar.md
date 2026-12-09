# Param index without a sidecar

Status: implemented (2026-12-03). The "Changes from the proposal" section says where the code
proved this note wrong.

## What

`cargo moose` gets the flattened param index (global id, field path, name, unit) from the
built plugin. No proc macro reads or writes a file.

## Why

Today two proc macros share state through the file system:

1. `derive(Params)` writes `target/param-index/{crate}/<Struct>.params.toml`
   (`moose-derive/src/param_index.rs`, `write_struct_sidecar`).
2. `__moose_param_index_root!` (called by `moose::plugin!`) reads those files, rebases the
   nested ids, and writes `param_index.toml` (`emit_root_impl`, `aggregate`).

This design is fragile:

- It depends on expansion order. The root macro must expand after every `derive(Params)`
  of the tree. The error text tells the user to move `moose::plugin!` below the struct.
- It depends on a shared folder. Cargo does not track the file. `cargo moose install` has a
  repair step for a missing file (`ensure_preset_sidecars`, which runs `cargo clean -p`).
- Cross-crate `#[nested]` types are not supported. The root macro only reads its own
  crate's folder.
- It copies the id rules. `aggregate` repeats the base and rebase logic of
  `param_infos_static` and `offset_ids`. Two copies can drift.
- It fails in any sandboxed macro host. blaze v2 runs proc macros in a WASI sandbox with a
  read-only file system: buffr and moose get `compile_error!("no param sidecar ...")`. rustc
  gives no guarantee that a proc macro can write files, or about the order of expansions.

## How

### 1. One source of truth: the `Params` trait

The runtime already has every value the index holds:

- `Params::param_infos_static()` gives `ParamInfo { id, name, unit, .. }` for the whole
  tree. The nested ids are already rebased, with the same rules as `aggregate`
  (`moose-derive/src/params.rs`, `nested_static_calls`: ordinal or hash base, explicit
  `#[nested(base = N)]`, `rebase_nested_param_id`, projections through
  `append_projected_infos`).
- `Params::param_string_ids(&self)` gives `(id, "osc1.cutoff")` paths.

Add to `moose-params`:

```rust
/// One row of the preset tooling's index.
pub struct ParamIndexRow { pub id: u32, pub field: String, pub name: String, pub unit: String }

/// The flattened index of `P`, from `param_infos_static` and the static string ids.
pub fn param_index<P: Params + Default>() -> Vec<ParamIndexRow>;
```

`param_string_ids` takes `&self`. Either build a `P::default()` once in `param_index`, or
let `derive(Params)` also emit `param_string_ids_static()`, the same way as
`param_infos_static`. The second option needs no instance, and is preferred.

The unit text is the one the sidecar writes today (`#[param(unit = "..")]`). If
`ParamInfo::unit` does not round-trip to that text, add the written text to the static row.

### 2. Delivery: an exported symbol, read by `cargo moose`

`moose::plugin!` emits one small C-ABI export beside `__moose_screenshot`:

```rust
#[unsafe(no_mangle)]
pub extern "C" fn __moose_param_index(
    write: extern "C" fn(ctx: *mut c_void, toml: *const u8, len: usize),
    ctx: *mut c_void,
) -> u32 // 0 = ok, 2 = panic caught (same firewall as `__moose_screenshot`)
```

It renders `param_index::<$params>()` as the current `param_index.toml` text and calls
`write`. `cargo moose` already loads a built cdylib and casts an exported symbol
(`cargo moose screenshot`). After the build, `install` and `preset` load the plugin binary,
call `__moose_param_index`, and write `target/param-index/{crate}/param_index.toml`
themselves. The file and its readers (`moose_build::presets::read_param_annotations`,
`examples/moose-example-synth/tests/presets.rs`) stay the same.

Unlike `__moose_screenshot`, this export is not dev-only: `cargo moose install` reads it from
the release format build. It reads only static metadata and starts no plugin instance.

### 3. Deletions

- `moose-derive/src/param_index.rs`: `write_struct_sidecar`, `emit_root_impl`, `aggregate`,
  `sidecar_dir`, `sidecar_dir_for`.
- The `__moose_param_index_root!` macro and its call in `moose/src/plugin_macro.rs`.
- The `Params` derive's call of `write_struct_sidecar`.
- `cargo-moose`'s `ensure_preset_sidecars` and its `cargo clean -p` step. The CLI writes the
  file after each build, so a stale or missing file cannot occur.
- The per-struct `*.params.toml` fallback in `read_param_annotations`. Only
  `param_index.toml` is left.

## Changes from the proposal

The implementation found three facts that the text above does not match:

- **The index is not the string ids.** A nested row's `field` is its leaf path (`cutoff`), with
  no slot prefix. It is the field path, never `#[param(key = "..")]`. `param_string_ids` gives
  `filter.cutoff` and the key. So `param_index` cannot come from `param_string_ids_static()`.
- **The unit is the written text.** `ParamUnit` does not round-trip to the
  `#[param(unit = "..")]` text. The row keeps the text.
- **Projected rows are not in the index.** `param_infos_static` holds them, the sidecar did not.

So `derive(Params)` emits one more static, `Params::param_index_static() -> Vec<ParamIndexRow>`
(default empty), with `&'static str` field, name and unit. The ids are single-sourced: the
derive computes one base expression per nested group and uses it in both `param_infos_static`
and `param_index_static`. `moose_params::param_index::<P>()` and `param_index_toml::<P>()` read
it. A test (`moose-loader-tests/tests/param_index_rows.rs`) checks each row's id and name
against a live instance's `param_infos()`.

Delivery details:

- `build_format_dylibs` (used by `cargo moose build` and `install`) writes the index after each
  host CLAP, VST3 or AU build. A cross-target build cannot be loaded, so it prints a note.
- The preset commands build a dev cdylib (no format feature, as for screenshots) when the file
  is missing.
- Linux export check: `__moose_param_index` is an allowed export beside the format entry points.
- `read_param_annotations` takes the `param_index.toml` path. The new `parse_param_annotations`
  reads the text, so tests can use `param_index_toml::<P>()` with no file.

Scope: no proc macro writes a file. `plugin_info!` still reads `moose.toml`. That is an input of
the build, not state shared between macro calls, and it is out of scope here.

## Steps

- ✅ `ParamIndexRow`, `Params::param_index_static`, `param_index`, `param_index_toml` in
  `moose-params`; emitted by `derive(Params)`.
- ✅ `__moose_param_index` export in `moose::plugin!`; `cargo moose` writes the file.
- ✅ Deleted: `moose-derive/src/param_index.rs`, `__moose_param_index_root!`,
  `ensure_preset_sidecars`, the `*.params.toml` fallback, moose-derive's `toml` dependency.
- ✅ Parity: gain, synth (nested, hash ids), kurv (nested, explicit bases, separate params
  crate) and buffr give byte-identical `param_index.toml` to main. Fixtures for gain and synth
  are checked in (`tests/fixtures/param_index.main.toml`).
- ✅ `moose-loader-tests/tests/no_macro_fs_writes.rs` fails on 28d1fe6e58 and passes now.

## Alternatives not taken

- **Const data in a link section.** Each derive emits `const` rows and the root places a
  `#[used] #[link_section]` static that `cargo moose` reads from the binary with no load.
  To flatten nested groups with ordinal bases in a `const fn` needs const generics over
  slice lengths or `generic_const_exprs`. This is more complex for no gain, because
  `cargo moose` can already load the binary.
- **A registry (`inventory`, `linkme`).** Not needed: the root type reaches every nested
  type through the type graph (`<Child as Params>::param_infos_static()`). A registry
  also adds a dependency and per-platform linker behavior.
- **File writes from the blaze sandbox.** Not taken: this keeps the order and staleness
  problems, and a macro host is not required to allow writes.

## What if

- **The plugin binary cannot load on this host** (cross-compile). `cargo moose` builds a
  host `cdylib` of the params crate with `--no-default-features` (as for screenshots) and
  loads that, or reports that the index needs a host build.
- **A params type uses `DynamicParams` or projections.** `param_infos_static` already holds
  the projected rows. Dynamic slots are runtime-only, which is the same as today, where the
  sidecar does not see them either.
- **Two nested groups use one type.** The type graph walks it twice with two bases, as
  `aggregate` does now. A cycle is a compile error (a recursive type has no `Default`, and
  the static walk is a recursion through types).

## Acceptance

- moose and buffr build with no file written by a proc macro.
- `cargo moose install` writes `param_index.toml` with the same rows, byte for byte, as
  today's sidecar output for `examples/moose-example-synth` and for buffr (a differential
  test: the old aggregator on a checked-in sidecar fixture against `param_index::<P>()`).
- A params tree with a cross-crate `#[nested]` type gets a complete index.
- `blaze-v2 check frameworks/moose` and `plugins/buffr` show no "param sidecar" error.
