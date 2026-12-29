//! Test utilities for moose plugins.
//!
//! Two layers:
//!
//! - **Audio runs** - built on top of [`moose_driver::PluginDriver`].
//!   Re-exported here so plugin tests have one crate to depend on.
//!   Use the [`driver!`] macro for ergonomic builder construction
//!   (it wires `manifest_dir` from the calling crate's
//!   `CARGO_MANIFEST_DIR`, so `state_file` paths resolve correctly).
//!   Assertions live in [`assertions`].
//! - **Static plugin checks** - `assert_state_round_trip`,
//!   `assert_has_editor`, AU `FourCC`, bus config, param defaults, GUI
//!   lifecycle, etc. These don't render audio, just instantiate the
//!   plugin and inspect.
//!
//! # Usage
//!
//! Add to your plugin crate's `[dev-dependencies]`:
//! ```toml
//! [dev-dependencies]
//! moose-test = { workspace = true }
//! ```
//!
//! ```ignore
//! use moose_test::{assertions, driver, InputSource};
//! use std::time::Duration;
//!
//! #[test]
//! fn passthrough() {
//!     let result = driver!(MyPlugin)
//!         .duration(Duration::from_millis(100))
//!         .input(InputSource::Constant(0.5))
//!         .run();
//!     assertions::assert_nonzero(&result);
//!     assertions::assert_no_nans(&result);
//!     assertions::assert_peak_below(&result, 1.0);
//! }
//! ```

use moose_core::export::PluginExport;
use moose_core::rt;
use moose_core::state;
use moose_params::Params;

// ---------------------------------------------------------------------------
// Driver re-exports + ergonomic macro
// ---------------------------------------------------------------------------

pub use moose_driver::{
    CaptureSpec, DriverResult, InputSource, MeterCapture, MeterReadings, PluginDriver, Script,
    SetupContext, TransportSpec,
};

pub mod assertions;

pub mod block;
pub use block::{BlockOutput, BlockRunner, assert_reset_realtime};

pub mod bypass;
pub use bypass::{
    BypassContractConfig, assert_bypass_contract, assert_bypass_contract_with,
    assert_bypass_contract_with_config,
};

pub mod dsp;
pub use dsp::{NullReport, null_report};
pub mod temp;
pub use temp::TempDir;
pub mod wav;

/// Re-export of [`moose_core::editor::for_test_params`]
/// for plugin authors who want to drive snapshot tests directly
/// without the `assert_screenshot!` macro.
pub use moose_core::editor::for_test_params;

/// Construct a [`PluginDriver`] for the given plugin type, with
/// `manifest_dir` wired to the calling crate's `CARGO_MANIFEST_DIR`.
/// That lets `.state_file("test_states/foo.pluginstate")` resolve
/// against the crate's own directory regardless of where `cargo
/// test` was launched.
///
/// ```ignore
/// moose_test::driver!(MyPlugin)
///     .duration(Duration::from_millis(100))
///     .state_file("test_states/preset.pluginstate")
///     .run();
/// ```
#[macro_export]
macro_rules! driver {
    ($plugin:ty $(,)?) => {
        $crate::PluginDriver::<$plugin>::new().manifest_dir(env!("CARGO_MANIFEST_DIR"))
    };
}

// ---------------------------------------------------------------------------
// Static plugin checks (no audio render)
// ---------------------------------------------------------------------------

/// Assert legacy-state migration: route `foreign_bytes` through the
/// same parse-or-migrate path every format wrapper's state callback
/// uses, and verify the plugin's `migrate_state` hook translated them
/// into params that actually apply (and extra that `load_state`
/// accepts) on a fresh instance. Returns the migrated state for
/// further assertions.
///
/// # Panics
///
/// Panics if the bytes are refused (default `migrate_state`, or the
/// hook returned `None`), if a migrated param id isn't registered, if
/// an applied value differs from the migrated one by more than
/// `1e-4`, or if the migrated extra blob fails `load_state`.
#[must_use = "assertions run internally, but the returned state carries the migrated params/extra for further checks"]
pub fn assert_state_migration<P: PluginExport>(
    format: moose_core::state::PluginFormat,
    source_key: Option<&str>,
    foreign_bytes: &[u8],
) -> moose_core::state::DeserializedState {
    let info = P::info();
    let hash = state::shared_plugin_state_hash(&info);
    let Some(migrated) = state::parse_or_migrate::<P>(foreign_bytes, hash, format, source_key)
    else {
        panic!(
            "migrate_state refused the foreign bytes ({format:?}, key {source_key:?}) - \
             the wrapper would report load failure to the host"
        );
    };

    let mut plugin = P::create();
    state::apply_params(plugin.params(), &migrated);
    for (id, value) in &migrated.params {
        let applied = plugin
            .params()
            .get_plain(*id)
            .unwrap_or_else(|| panic!("migrated param id {id} is not registered on the plugin"));
        assert!(
            (applied - value).abs() < 1e-4,
            "migrated param {id} applied as {applied}, expected {value}"
        );
    }
    if let Some(extra) = &migrated.extra {
        plugin
            .load_state(extra)
            .expect("migrated extra blob failed load_state");
    }
    migrated
}

/// Rejection twin of [`assert_state_migration`]: route `foreign_bytes`
/// through the same parse-or-migrate path and assert the load is
/// refused (default `migrate_state`, or the hook declined) - the
/// wrapper would report failure to the host instead of resetting to
/// defaults or eating garbage.
///
/// # Panics
///
/// Panics if the bytes were accepted.
pub fn assert_state_migration_rejected<P: PluginExport>(
    format: moose_core::state::PluginFormat,
    source_key: Option<&str>,
    foreign_bytes: &[u8],
) {
    let info = P::info();
    let hash = state::shared_plugin_state_hash(&info);
    assert!(
        state::parse_or_migrate::<P>(foreign_bytes, hash, format, source_key).is_none(),
        "foreign bytes were accepted ({format:?}, key {source_key:?}) - expected the load to be \
         refused"
    );
}

/// Assert state save/load round-trips correctly.
///
/// Saves state, creates a new instance, loads state, and verifies
/// all parameter values match.
///
/// # Panics
///
/// Panics if `restore_plugin` fails, any parameter id is missing
/// after restore (renamed / renumbered between save and load), or
/// any restored value differs from the source by more than `1e-4`.
pub fn assert_state_round_trip<P: PluginExport>() {
    let plugin = P::create();
    let blob = state::snapshot_plugin(&plugin);

    let mut plugin2 = P::create();
    state::restore_plugin(&mut plugin2, &blob).expect("restore_plugin failed");

    let param_infos = plugin.params().param_infos();
    for pi in &param_infos {
        // `get_plain` returns `None` if the param id was dropped during
        // round-trip - for example, a plugin update that renumbered
        // params. We surface that as the assertion failure rather than
        // an `.unwrap()` panic that would point at the wrong line.
        let v1 = plugin.params().get_plain(pi.id).unwrap_or_else(|| {
            panic!(
                "param {} ({}) missing from source plugin after restore_plugin - \
                 the param id is no longer registered",
                pi.id, pi.name
            )
        });
        let v2 = plugin2.params().get_plain(pi.id).unwrap_or_else(|| {
            panic!(
                "param {} ({}) was lost during state round-trip - \
                 saved-state blob references an id that the freshly-built plugin \
                 doesn't expose. Either the param was renamed/renumbered or \
                 the deserializer is dropping it.",
                pi.id, pi.name
            )
        });
        assert!(
            (v1 - v2).abs() < 0.0001,
            "Param {} ({}) mismatch: {v1} vs {v2}",
            pi.id,
            pi.name
        );
    }
}

/// Default duration for [`assert_render_consistent`] renders (`250 ms`), long
/// enough to cover multiple 512- and 61-sample blocks while staying fast.
const CONSISTENCY_DURATION: std::time::Duration = std::time::Duration::from_millis(250);

/// Number of pre-generated deterministic excitation frames per channel
/// (1.0 s at 48 kHz / 0.25 s at 192 kHz).
const CONSISTENCY_EXCITATION_FRAMES: usize = 48_000;

/// Reference block size for the canary, partition, and restore stages.
const CONSISTENCY_REF_BLOCK_SIZE: usize = 512;

/// Prime block size for the partition (block-size invariance) stage.
const CONSISTENCY_PRIME_BLOCK_SIZE: usize = 61;

/// Maximum lag searched when generating a diagnostic [`NullReport`].
const CONSISTENCY_MAX_DIAGNOSTIC_LAG: usize = 512;

fn deterministic_excitation(channels: usize, frames: usize) -> Vec<Vec<f32>> {
    (0..channels)
        .map(|ch| {
            let mut rng = 0x9E37_79B9_7F4A_7C15_u64
                .wrapping_add((ch as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
            let impulse_frame = 16 + (ch % 2) * 7;
            let impulse_sign = if ch % 2 == 0 { 0.5_f32 } else { -0.5_f32 };
            #[allow(clippy::cast_precision_loss)]
            let f1 = 220.0_f64 + 37.0 * ch as f64;
            #[allow(clippy::cast_precision_loss)]
            let f2 = 1318.5_f64 + 113.0 * ch as f64;
            let mut buf = Vec::with_capacity(frames);
            for frame in 0..frames {
                rng ^= rng >> 12;
                rng ^= rng << 25;
                rng ^= rng >> 27;
                let bits = rng.wrapping_mul(0x2545_F491_4F6C_DD1D);
                #[allow(clippy::cast_precision_loss)]
                let noise = ((bits >> 40) as f32 / ((1_u32 << 24) as f32)) * 2.0 - 1.0;
                #[allow(clippy::cast_precision_loss)]
                let t = frame as f64 / 44_100.0;
                #[allow(clippy::cast_possible_truncation)]
                let tone = (0.22 * (std::f64::consts::TAU * f1 * t).sin()
                    + 0.14 * (std::f64::consts::TAU * f2 * t).sin())
                    as f32;
                let impulse = if frame == impulse_frame {
                    impulse_sign
                } else {
                    0.0
                };
                buf.push((tone + 0.12 * noise + impulse).clamp(-1.0, 1.0));
            }
            buf
        })
        .collect()
}

fn assert_outputs_consistent(
    stage: &str,
    reference: &[Vec<f32>],
    candidate: &[Vec<f32>],
    max_null_db: f64,
) {
    assert!(
        !reference.is_empty(),
        "assert_render_consistent: {stage} produced zero output channels"
    );
    assert_eq!(
        reference.len(),
        candidate.len(),
        "assert_render_consistent: {stage} output channel count mismatch ({} vs {})",
        reference.len(),
        candidate.len()
    );
    for (ch, (ref_ch, cand_ch)) in reference.iter().zip(candidate.iter()).enumerate() {
        assert!(
            !ref_ch.is_empty() && !cand_ch.is_empty(),
            "assert_render_consistent: {stage} produced empty audio on channel {ch} \
             (check `.duration(...)` in configure)"
        );
        let report = dsp::null_report(ref_ch, cand_ch, CONSISTENCY_MAX_DIAGNOSTIC_LAG);
        // CRITICAL: pass/fail is strictly judged on `raw_db`, never `aligned_db`,
        // so latency or scalar gain bugs are never masked.
        assert!(
            report.raw_db <= max_null_db,
            "assert_render_consistent: {stage} failed on channel {ch}: raw_db={:.2} dBFS > \
             max_null_db={max_null_db:.2} dBFS ({report})",
            report.raw_db
        );
    }
}

fn perturb_all_params<P: PluginExport>(plugin: &P) {
    let infos = plugin.params().param_infos();
    for pi in &infos {
        let current = plugin.params().get_normalized(pi.id).unwrap_or(0.5);
        let perturbed = if current < 0.5 { 1.0 } else { 0.0 };
        plugin.params().set_normalized(pi.id, perturbed);
    }
    plugin.params().snap_smoothers();
}

/// Assert three-stage render consistency for a plugin: determinism (canary),
/// block-size invariance (partition), and state round-trip invariance (restore).
///
/// The driver is pre-seeded with a deterministic stereo (or default-bus-width)
/// broadband + impulse + multi-tone excitation and a 250 ms duration before
/// invoking `configure`, so callers only need to specify plugin-specific
/// parameters, MIDI scripts, or sample rate overrides.
///
/// Stages:
///
/// 1. **Canary:** renders two fresh configured instances identically at block
///    size `512`. Any divergence fails with `"nondeterministic"` and the full
///    [`NullReport`].
/// 2. **Partition:** renders fresh configured instances at block size `512` vs
///    prime block size `61` over the same total frames and excitation.
/// 3. **Restore:** snapshots the configured state blob, perturbs every
///    parameter on a live instance, strictly restores the saved blob and
///    resets cleanly, and asserts its render matches both a fresh instance
///    loaded strictly with the same blob and the original configured render.
///
/// Pass/fail in every stage is judged strictly on [`NullReport::raw_db`]
/// (`<= max_null_db`), never [`NullReport::aligned_db`]; lag, gain, aligned
/// residual, and first diverging frame are reported as diagnostics only.
///
/// Note: scripted mid-render parameter automation (`.script(|s| s.set_param(...))`)
/// is not guaranteed invariant across `512` vs `61` block sizes unless the
/// plugin splits automation sample-accurately (`Automation::BlockSplit { min: 1 }`
/// on `CHUNKED` params, or per-sample ramping); `Automation::DEFAULT`
/// (`BlockSplit { min: 32 }`) coalesces points near block boundaries.
///
/// # Panics
///
/// Panics if `max_null_db` is `NaN`, if the rendered buffers are empty (e.g.,
/// `.duration(Duration::ZERO)` in `configure`), if state restoration fails, or
/// if any stage exceeds `max_null_db` (reporting the failing stage, channel,
/// and [`NullReport`]).
pub fn assert_render_consistent<P: PluginExport>(
    configure: impl Fn(PluginDriver<P>) -> PluginDriver<P>,
    max_null_db: f64,
) {
    assert!(
        !max_null_db.is_nan(),
        "assert_render_consistent: max_null_db must not be NaN"
    );

    let default_channels = P::bus_layouts()
        .first()
        .map_or(0, |l| l.total_output_channels() as usize);
    let default_channels = if default_channels > 0 {
        default_channels
    } else {
        2
    };
    let excitation = deterministic_excitation(default_channels, CONSISTENCY_EXCITATION_FRAMES);

    let make_driver = || {
        let base = PluginDriver::<P>::new()
            .duration(CONSISTENCY_DURATION)
            .input(InputSource::Buffer(excitation.clone()));
        configure(base).capture_audio(true)
    };

    // Stage 1: Canary (determinism).
    let canary_a = make_driver().block_size(CONSISTENCY_REF_BLOCK_SIZE).run();
    let canary_b = make_driver().block_size(CONSISTENCY_REF_BLOCK_SIZE).run();
    assert_outputs_consistent(
        "canary (nondeterministic)",
        &canary_a.output,
        &canary_b.output,
        max_null_db,
    );

    // Stage 2: Partition (block-size invariance: 512 vs prime 61).
    let partition_ref = make_driver().block_size(CONSISTENCY_REF_BLOCK_SIZE).run();
    let partition_prime = make_driver().block_size(CONSISTENCY_PRIME_BLOCK_SIZE).run();
    assert_outputs_consistent(
        "partition (block size 512 vs 61)",
        &partition_ref.output,
        &partition_prime.output,
        max_null_db,
    );

    // Stage 3: Restore (state round-trip invariance).
    // Capture the exact post-configure, pre-process state blob. Apply
    // `Duration::ZERO` and `clear_script()` *after* `configure` so a custom
    // `.duration(...)` or `.script(...)` inside `configure` cannot execute
    // audio/script events or emit spurious past-end script warnings before
    // snapshotting.
    let configured =
        configure(PluginDriver::<P>::new().input(InputSource::Buffer(excitation.clone())))
            .duration(std::time::Duration::ZERO)
            .clear_script()
            .block_size(CONSISTENCY_REF_BLOCK_SIZE)
            .capture_audio(false)
            .run();
    let saved_blob = state::snapshot_plugin(&configured.plugin);

    // Fresh instance loaded strictly with `saved_blob` (skipping `configure`'s
    // `setup` closure so custom state must come from the restored blob).
    let restored_fresh = make_driver()
        .block_size(CONSISTENCY_REF_BLOCK_SIZE)
        .state_blob(saved_blob.clone())
        .setup(|_, _| {})
        .run();

    // Live instance whose parameters are perturbed after `configure`'s
    // overrides, then strictly restored from `saved_blob` and cleanly reset.
    let blob_for_perturbed = saved_blob;
    let restored_perturbed = make_driver()
        .block_size(CONSISTENCY_REF_BLOCK_SIZE)
        .setup(move |plugin, ctx| {
            let audio_config =
                moose_core::config::AudioConfig::new(ctx.sample_rate, ctx.block_size);
            perturb_all_params(plugin);
            plugin.reset(&audio_config);
            state::restore_plugin(plugin, &blob_for_perturbed).unwrap_or_else(|e| {
                panic!(
                    "assert_render_consistent: restore stage failed to restore state on \
                     perturbed instance: {e}"
                );
            });
            plugin.params().snap_smoothers();
            plugin.reset(&audio_config);
        })
        .run();

    assert_outputs_consistent(
        "restore (fresh blob vs perturbed-and-restored)",
        &restored_fresh.output,
        &restored_perturbed.output,
        max_null_db,
    );
    assert_outputs_consistent(
        "restore (configured vs perturbed-and-restored)",
        &canary_a.output,
        &restored_perturbed.output,
        max_null_db,
    );
}

/// Assert the plugin has a working editor with valid dimensions.
///
/// # Panics
///
/// Panics if `Plugin::editor()` returns `None` or the editor's
/// reported size has a zero dimension.
pub fn assert_has_editor<P: PluginExport>() {
    let plugin = P::create();
    let editor = plugin.editor_builder()(plugin.params_arc());
    assert!(editor.is_some(), "Plugin::editor() returned None");
    let editor = editor.unwrap();
    let (w, h) = editor.size();
    assert!(w > 0 && h > 0, "Editor size is zero: {w}x{h}");
}

/// Assert that running `f` (typically `driver!(Plugin)...run()`) makes
/// no allocation on the audio thread inside `process`.
///
/// Meaningful only when the plugin crate installs the checker
/// (`moose::enable_rt_paranoid!()` plus the `rt-paranoid` feature); without
/// it the count can't be observed and this passes vacuously. Run the
/// alloc-check suite with `--features rt-paranoid`.
///
/// # Panics
///
/// Panics if any audio-thread allocation was observed inside `process`.
pub fn assert_no_audio_alloc<R>(f: impl FnOnce() -> R) -> R {
    let (r, n) = rt::audit(f);
    assert_eq!(
        n, 0,
        "expected no audio-thread allocation in process(), saw {n}"
    );
    r
}

/// Assert that running `f` makes no real-time contract violation on the
/// audio thread inside `process`: no allocation, no deallocation (free), and
/// no lock taken through `moose::rt::Mutex` / `moose::rt::RwLock`. The
/// superset of [`assert_no_audio_alloc`] - use it when a plugin should be
/// provably real-time-clean on every axis the checker covers. It enables
/// dealloc flagging for the duration and restores the prior setting.
///
/// Meaningful only when the plugin crate installs the checker
/// (`moose::enable_rt_paranoid!()` plus the `rt-paranoid` feature); without
/// it the count can't be observed and this passes vacuously.
///
/// # Panics
///
/// Panics if any such violation was observed inside `process`.
pub fn assert_realtime_clean<R>(f: impl FnOnce() -> R) -> R {
    let prev = rt::check_dealloc();
    rt::set_check_dealloc(true);
    let (r, n) = rt::audit(f);
    rt::set_check_dealloc(prev);
    assert_eq!(
        n, 0,
        "expected no real-time violation (alloc / free / lock) in process(), saw {n}"
    );
    r
}

/// **Internal use only.** Assert that running `f` *does* allocate on the
/// audio thread inside `process`. There is no reason for a plugin to want
/// this - it exists to pin the behavior of moose's own examples that
/// intentionally demonstrate a real-time violation (the fundsp reverb
/// rebuilding its graph on a parameter change). Real plugins want
/// [`assert_no_audio_alloc`].
///
/// Skips the assertion when the checker isn't compiled in, so it doesn't
/// fail an ordinary `cargo test`; run with `--features rt-paranoid` for it
/// to check.
///
/// # Panics
///
/// With the checker active, panics if no audio-thread allocation was
/// observed inside `process`.
#[doc(hidden)]
pub fn assert_audio_alloc<R>(f: impl FnOnce() -> R) -> R {
    let (r, n) = rt::audit(f);
    if rt::is_active() {
        assert!(
            n > 0,
            "expected an audio-thread allocation in process(), saw none"
        );
    }
    r
}

/// Assert that `P`'s full host lifecycle (`create` → `prepare`/`activate` →
/// `process` one block → `save`/`load` state → re-activate/deactivate → `drop`)
/// fits inside a `kib * 1024`-byte OS thread stack.
///
/// Spawns an isolated thread with `std::thread::Builder::new().stack_size(kib * 1024)`
/// so overflowing hits that thread's guard page immediately instead of hiding
/// behind the test runner's multi-megabyte stack. Run at `256` KiB (macOS
/// secondary/AU thread budget with margin) under both dev and `--release`.
///
/// # Panics
///
/// Panics if `kib == 0`, thread spawning fails, `prepare` or state round-trip
/// fails, or the lifecycle thread panics.
pub fn assert_lifecycle_fits<P: PluginExport>(kib: usize) {
    use moose_core::buffer::AudioBuffer;
    use moose_core::config::AudioConfig;
    use moose_core::events::{EventList, TransportInfo};
    use moose_core::plugin::{PreparationConfig, PreparationFrameBound};
    use moose_core::process::ProcessContext;

    assert!(kib > 0, "stack budget `kib` must be non-zero");
    let stack_bytes = kib
        .checked_mul(1024)
        .expect("stack budget kib * 1024 overflowed usize");

    let handle = std::thread::Builder::new()
        .name(format!("moose-stack-budget-{kib}k"))
        .stack_size(stack_bytes)
        .spawn(|| {
            const BLOCK: usize = 256;

            let mut plugin = P::create();
            plugin.init();

            let layout = P::bus_layouts().into_iter().next().unwrap_or_default();
            let in_ch = layout.total_input_channels().max(2) as usize;
            let out_ch = layout.total_output_channels().max(2) as usize;

            let config = AudioConfig::new(48_000.0, BLOCK);
            let prep = PreparationConfig::new(config, PreparationFrameBound::ExplicitDriver);
            plugin
                .prepare(&prep)
                .expect("assert_lifecycle_fits: prepare failed");

            let in_storage: Vec<Vec<P::Sample>> = (0..in_ch)
                .map(|_| vec![P::Sample::default(); BLOCK])
                .collect();
            let mut out_storage: Vec<Vec<P::Sample>> = (0..out_ch)
                .map(|_| vec![P::Sample::default(); BLOCK])
                .collect();
            let events = EventList::with_capacity(16);
            let mut out_events = EventList::with_capacity(16);
            let transport = TransportInfo::default();

            let run_one_block = |plugin: &mut P,
                                 out_storage: &mut [Vec<P::Sample>],
                                 out_events: &mut EventList| {
                out_events.clear();
                let in_refs: Vec<&[P::Sample]> = in_storage.iter().map(Vec::as_slice).collect();
                let mut out_refs: Vec<&mut [P::Sample]> =
                    out_storage.iter_mut().map(Vec::as_mut_slice).collect();
                // SAFETY: `in_refs` and `out_refs` borrow disjoint heap `Vec`s of length `BLOCK`.
                let mut buf = unsafe { AudioBuffer::from_slices(&in_refs, &mut out_refs, BLOCK) };
                let mut ctx =
                    ProcessContext::new(&transport, config.sample_rate, BLOCK, out_events);
                let _ = plugin.process(&mut buf, &events, &mut ctx);
            };

            run_one_block(&mut plugin, &mut out_storage, &mut out_events);

            // Save & restore state (covers host-thread serialize + deserialize +
            // `#[persist]` + `decode_persist_state` / `apply_decoded_persist`).
            let blob = state::snapshot_plugin(&plugin);
            state::restore_plugin(&mut plugin, &blob)
                .expect("assert_lifecycle_fits: restore_plugin failed");

            run_one_block(&mut plugin, &mut out_storage, &mut out_events);

            // Re-prepare at a different sample rate to exercise `deactivate_boxed`
            // + replacement `activate_boxed` + `transfer_state` inside the budget.
            let config2 = AudioConfig::new(96_000.0, BLOCK);
            let prep2 = PreparationConfig::new(config2, PreparationFrameBound::ExplicitDriver);
            plugin
                .prepare(&prep2)
                .expect("assert_lifecycle_fits: re-prepare failed");
            plugin.reset(&config2);
            drop(plugin);
        })
        .expect("assert_lifecycle_fits: failed to spawn stack-budget thread");

    if let Err(payload) = handle.join() {
        std::panic::resume_unwind(payload);
    }
}

/// Assert `plugin_info`!() returns valid metadata.
///
/// # Panics
///
/// Panics if any string field is empty, the preset extension is
/// empty / dotted, or any AU `FourCC` code is all zeros.
pub fn assert_valid_info<P: PluginExport>() {
    let info = P::info();
    assert!(!info.name.is_empty(), "Plugin name is empty");
    assert!(!info.vendor.is_empty(), "Vendor is empty");
    assert!(!info.version.is_empty(), "Version is empty");
    assert!(!info.clap_id.is_empty(), "CLAP ID is empty");
    assert!(!info.vst3_id.is_empty(), "VST3 ID is empty");
    assert!(
        !info.preset_extension.is_empty() && !info.preset_extension.contains('.'),
        "preset extension must be non-empty and dot-free"
    );
    assert!(info.au_type != [0; 4], "AU type is zero");
    assert!(info.fourcc != [0; 4], "FourCC is zero");
    assert!(info.au_manufacturer != [0; 4], "AU manufacturer is zero");
}

// ---------------------------------------------------------------------------
// AU metadata tests
// ---------------------------------------------------------------------------

/// Assert AU type codes are valid 4-char ASCII.
///
/// Catches the `FourCharCode` endianness bug (big-endian on ARM64).
///
/// # Panics
///
/// Panics if any byte of `au_type`, `fourcc`, or `au_manufacturer`
/// isn't a printable ASCII glyph.
pub fn assert_au_type_codes_ascii<P: PluginExport>() {
    let info = P::info();
    for (label, code) in [
        ("au_type", info.au_type),
        ("fourcc", info.fourcc),
        ("au_manufacturer", info.au_manufacturer),
    ] {
        for (i, &byte) in code.iter().enumerate() {
            assert!(
                byte.is_ascii_graphic(),
                "{label}[{i}] is not printable ASCII: 0x{byte:02x} (full: {:?})",
                std::str::from_utf8(&code).unwrap_or("??")
            );
        }
    }
}

/// Assert AU `FourCharCode` round-trips through big-endian u32.
///
/// This is the encoding used by `AudioComponentDescription` on macOS.
///
/// # Panics
///
/// Panics if the big-endian pack/unpack of any `FourCharCode`
/// doesn't reproduce the original byte sequence.
pub fn assert_fourcc_roundtrip<P: PluginExport>() {
    let info = P::info();
    for (label, code) in [
        ("au_type", info.au_type),
        ("fourcc", info.fourcc),
        ("au_manufacturer", info.au_manufacturer),
    ] {
        let packed = (u32::from(code[0]) << 24)
            | (u32::from(code[1]) << 16)
            | (u32::from(code[2]) << 8)
            | u32::from(code[3]);
        // Bit-extraction: each byte is a deliberate truncation of the
        // packed `u32` into one of its four bytes.
        #[allow(clippy::cast_possible_truncation)]
        let unpacked = [
            (packed >> 24) as u8,
            (packed >> 16) as u8,
            (packed >> 8) as u8,
            packed as u8,
        ];
        assert_eq!(code, unpacked, "{label} FourCharCode round-trip failed");
    }
}

/// Assert bus config is correct for an effect (has inputs and outputs).
///
/// # Panics
///
/// Panics if no bus layouts are defined, or the first layout
/// reports zero input or output channels.
pub fn assert_bus_config_effect<P: PluginExport>() {
    let layouts = P::bus_layouts();
    assert!(!layouts.is_empty(), "No bus layouts defined");
    let layout = &layouts[0];
    let inputs = layout.total_input_channels();
    let outputs = layout.total_output_channels();
    assert!(
        inputs > 0,
        "Effect should have input channels, got {inputs}"
    );
    assert!(
        outputs > 0,
        "Effect should have output channels, got {outputs}"
    );
}

/// Assert bus config is correct for an instrument (no inputs, has outputs).
///
/// Catches the `GarageBand` `SupportedNumChannels` bug - instruments must
/// report 0 input channels for AU hosts to show them.
///
/// # Panics
///
/// Panics if no bus layouts are defined, the first layout reports
/// any input channels, or it reports zero output channels.
pub fn assert_bus_config_instrument<P: PluginExport>() {
    let layouts = P::bus_layouts();
    assert!(!layouts.is_empty(), "No bus layouts defined");
    let layout = &layouts[0];
    let inputs = layout.total_input_channels();
    let outputs = layout.total_output_channels();
    assert_eq!(
        inputs, 0,
        "Instrument should have 0 input channels, got {inputs}"
    );
    assert!(
        outputs > 0,
        "Instrument should have output channels, got {outputs}"
    );
}

// ---------------------------------------------------------------------------
// GUI lifecycle tests
// ---------------------------------------------------------------------------

/// Assert editor can be created multiple times without issues.
///
/// Catches lifecycle bugs where create/drop leaves state dirty.
///
/// # Panics
///
/// Panics if `editor()` returns `None` on first or second creation,
/// the first editor reports a zero dimension, or the size differs
/// between consecutive `editor()` calls.
pub fn assert_editor_lifecycle<P: PluginExport>() {
    let plugin = P::create();

    // First creation
    let editor1 = plugin.editor_builder()(plugin.params_arc());
    assert!(editor1.is_some(), "First editor() returned None");
    let (w1, h1) = editor1.as_ref().unwrap().size();
    assert!(w1 > 0 && h1 > 0, "First editor size is zero: {w1}x{h1}");
    drop(editor1);

    // Second creation after drop
    let editor2 = plugin.editor_builder()(plugin.params_arc());
    assert!(
        editor2.is_some(),
        "Second editor() returned None after drop"
    );
    let (w2, h2) = editor2.as_ref().unwrap().size();
    assert_eq!(
        (w1, h1),
        (w2, h2),
        "Editor size changed between creates: ({w1},{h1}) vs ({w2},{h2})"
    );
}

/// Assert editor size is consistent across multiple calls.
///
/// # Panics
///
/// Panics if `editor()` returns `None` or the reported size differs
/// across three back-to-back `size()` calls.
pub fn assert_editor_size_consistent<P: PluginExport>() {
    let plugin = P::create();
    let editor = plugin.editor_builder()(plugin.params_arc());
    assert!(editor.is_some(), "editor() returned None");
    let editor = editor.unwrap();
    let (w1, h1) = editor.size();
    let (w2, h2) = editor.size();
    let (w3, h3) = editor.size();
    assert_eq!((w1, h1), (w2, h2), "Editor size inconsistent: call 1 vs 2");
    assert_eq!((w2, h2), (w3, h3), "Editor size inconsistent: call 2 vs 3");
}

// ---------------------------------------------------------------------------
// Parameter tests
// ---------------------------------------------------------------------------

/// Assert all parameter default values match their declared defaults.
///
/// # Panics
///
/// Panics if `get_plain` returns `None` for an id that has a
/// `ParamInfo` entry (derive-macro inconsistency), or if the current
/// plain value differs from `default_plain` by more than `1e-4`.
pub fn assert_param_defaults_match<P: PluginExport>() {
    let plugin = P::create();
    let infos = plugin.params().param_infos();
    for pi in &infos {
        let current = plugin.params().get_plain(pi.id).unwrap_or_else(|| {
            panic!(
                "param {} ({}) has a ParamInfo entry but get_plain returned None - \
                 derive macro inconsistency",
                pi.id, pi.name
            )
        });
        assert!(
            (current - pi.default_plain).abs() < 0.0001,
            "Param {} ({}) default mismatch: declared={}, actual={}",
            pi.id,
            pi.name,
            pi.default_plain,
            current
        );
    }
}

/// Assert normalized param values are clamped to [0, 1].
///
/// `set_plain` stores raw atomics (no clamping) but normalized
/// values should always round-trip within [0, 1].
///
/// # Panics
///
/// Panics if `get_normalized` returns `None` for an id that has a
/// `ParamInfo` entry, or if the read-back value escapes
/// `[-1e-4, 1+1e-4]` after writing 2.0 / -1.0.
pub fn assert_param_normalized_clamped<P: PluginExport>() {
    let plugin = P::create();
    let infos = plugin.params().param_infos();
    for pi in &infos {
        // Set above 1.0
        plugin.params().set_normalized(pi.id, 2.0);
        let val = plugin.params().get_normalized(pi.id).unwrap_or_else(|| {
            panic!(
                "param {} ({}) get_normalized returned None despite ParamInfo \
                 entry - derive macro inconsistency",
                pi.id, pi.name
            )
        });
        assert!(
            val <= 1.0001,
            "Param {} ({}) normalized not clamped above 1.0: set 2.0, got {}",
            pi.id,
            pi.name,
            val
        );

        // Set below 0.0
        plugin.params().set_normalized(pi.id, -1.0);
        let val = plugin.params().get_normalized(pi.id).unwrap_or_else(|| {
            panic!(
                "param {} ({}) get_normalized returned None despite ParamInfo \
                 entry - derive macro inconsistency",
                pi.id, pi.name
            )
        });
        assert!(
            val >= -0.0001,
            "Param {} ({}) normalized not clamped below 0.0: set -1.0, got {}",
            pi.id,
            pi.name,
            val
        );

        // Restore default
        plugin.params().set_plain(pi.id, pi.default_plain);
    }
}

/// Assert `set_normalized` → `get_normalized` round-trips for all params.
///
/// For discrete/bool/enum params, only tests boundary values (0.0, 1.0)
/// since intermediate values snap to the nearest discrete step.
///
/// # Panics
///
/// Panics if `get_normalized` returns `None` for an id with a
/// `ParamInfo` entry, or if the round-trip error exceeds the
/// per-param tolerance (half a step for discrete params, `1e-6` for
/// continuous).
pub fn assert_param_normalized_roundtrip<P: PluginExport>() {
    let plugin = P::create();
    let infos = plugin.params().param_infos();
    for pi in &infos {
        let (test_values, tolerance) = if let Some(steps) = pi.range.step_count() {
            // Discrete param: test exact step positions. Tolerance
            // sized for one-step quantization (half a step).
            let steps = steps.get();
            let v: Vec<f64> = (0..=steps)
                .map(|i| f64::from(i) / f64::from(steps))
                .collect();
            (v, (0.5 / f64::from(steps)).max(1e-6))
        } else {
            // Continuous param: tighter tolerance - round-trip should
            // be exact modulo `clamp(0, 1)` and float rounding.
            (vec![0.0, 0.25, 0.5, 0.75, 1.0], 1e-6)
        };
        for &norm in &test_values {
            plugin.params().set_normalized(pi.id, norm);
            let got = plugin.params().get_normalized(pi.id).unwrap_or_else(|| {
                panic!(
                    "param {} ({}) get_normalized returned None despite ParamInfo \
                     entry - derive macro inconsistency",
                    pi.id, pi.name
                )
            });
            assert!(
                (got - norm).abs() <= tolerance,
                "Param {} ({}) normalized round-trip: set {norm}, got {got} (tol {tolerance})",
                pi.id,
                pi.name
            );
        }
        // Restore default
        plugin.params().set_plain(pi.id, pi.default_plain);
    }
}

/// Assert param count matches `param_infos` length.
///
/// # Panics
///
/// Panics if `count()` disagrees with `param_infos().len()`.
pub fn assert_param_count_matches<P: PluginExport>() {
    let plugin = P::create();
    let count = plugin.params().count();
    let infos = plugin.params().param_infos();
    assert_eq!(
        count,
        infos.len(),
        "param count() = {count}, but param_infos().len() = {}",
        infos.len()
    );
}

/// Assert all parameter IDs are unique.
///
/// # Panics
///
/// Panics on the first duplicate `id` encountered while iterating
/// `param_infos`.
pub fn assert_no_duplicate_param_ids<P: PluginExport>() {
    let plugin = P::create();
    let infos = plugin.params().param_infos();
    let mut seen = std::collections::HashSet::new();
    for pi in &infos {
        assert!(
            seen.insert(pi.id),
            "Duplicate parameter ID {}: {} (already used by another param)",
            pi.id,
            pi.name
        );
    }
}

// ---------------------------------------------------------------------------
// State resilience tests
// ---------------------------------------------------------------------------

/// Assert corrupt state data doesn't crash.
///
/// Each blob in the corpus must either deserialize cleanly OR return
/// `None` - and `restore_values` on a successful parse must not panic.
/// The previous form passed trivially when `deserialize_state` returned
/// `None` for everything (which would happen if the implementation
/// regressed to "always reject"), so we now also exercise at least one
/// valid blob to prove the code path under test is reachable.
///
/// # Panics
///
/// Panics if `deserialize_state` rejects a blob produced by
/// `snapshot_plugin` (sanity check - without this the test passes
/// trivially when `deserialize_state` is hard-broken), or if any of
/// the corruption probes (`deserialize_state` / `restore_values`)
/// itself panics.
pub fn assert_corrupt_state_no_crash<P: PluginExport>() {
    let info = P::info();
    let hash = state::hash_plugin_id(info.clap_id);

    let garbage: Vec<Vec<u8>> = vec![
        vec![0xFF; 64],                     // random bytes
        b"OAST".to_vec(),                   // valid magic, truncated
        vec![0; 4096],                      // all zeros
        vec![0xFF, 0xFE, 0xFD, 0xFC, 0xFB], // short garbage
    ];

    let plugin = P::create();
    for blob in &garbage {
        let result = state::deserialize_state(blob, hash);
        // Should return None (not panic)
        if let Some(d) = result {
            // Even if it parses, loading shouldn't crash
            plugin.params().restore_values(&d.params);
        }
    }

    // Sanity check: a freshly-snapshotted state for *this* plugin must
    // round-trip. Without this, the loop above would silently pass
    // even if `deserialize_state` was hard-broken (always-`None`).
    let mut snapshot_plugin = P::create();
    snapshot_plugin.init();
    let blob = state::snapshot_plugin(&snapshot_plugin);
    assert!(
        state::deserialize_state(&blob, hash).is_some(),
        "deserialize_state rejected a blob produced by snapshot_plugin - \
         the corruption test would pass trivially under this regression"
    );
}

/// Assert empty state data doesn't crash.
///
/// # Panics
///
/// Panics if `deserialize_state` returns `Some` for a zero-byte or
/// single-byte input (both must be rejected).
pub fn assert_empty_state_no_crash<P: PluginExport>() {
    let info = P::info();
    let hash = state::hash_plugin_id(info.clap_id);

    let result = state::deserialize_state(&[], hash);
    assert!(result.is_none(), "Empty state should return None");

    let result = state::deserialize_state(&[0], hash);
    assert!(result.is_none(), "Single-byte state should return None");
}

// ---------------------------------------------------------------------------
// GUI screenshot tests
// ---------------------------------------------------------------------------

// Render + save are in `moose-core` so non-test contexts (like
// `cargo moose` tooling) can invoke them without pulling in dev-deps.
pub use moose_core::screenshot::save_png;

// ---------------------------------------------------------------------------
// ScreenshotTest builder
// ---------------------------------------------------------------------------

use std::path::PathBuf;

/// Boxed closure handed to [`ScreenshotTest::setup`]. Aliased so the
/// `setup` field type stays readable instead of tripping clippy's
/// `type_complexity` lint.
type SetupFn<P> = Box<dyn FnOnce(&mut P)>;

/// Builder for a screenshot regression test.
///
/// Construct via the [`screenshot!`] macro:
/// `screenshot!(Plugin, "screenshots/main.png")`. The path is the
/// committed reference PNG location - relative to the calling
/// crate's `Cargo.toml` directory, or absolute. There's no implicit
/// directory and no auto-derived filename; every test names its
/// own reference.
///
/// Lifecycle: `P::create()` -> `init()` -> optional `state_file` load
/// -> optional `set_param` shortcuts -> optional `setup` closure ->
/// render. Matches [`PluginDriver`]'s ordering so the same builder
/// vocabulary works for both audio and GUI tests.
///
/// # Examples
///
/// ```ignore
/// #[test]
/// fn screenshot() {
///     moose_test::screenshot!(Plugin, "screenshots/default.png").run();
/// }
///
/// // State-dependent: tweak params before rendering.
/// #[test]
/// fn screenshot_max_gain() {
///     moose_test::screenshot!(Plugin, "screenshots/max_gain.png")
///         .set_param(MyParamId::Gain, 1.0)
///         .run();
/// }
///
/// // Pre-saved state from the standalone host's Cmd+S.
/// #[test]
/// fn screenshot_evening() {
///     moose_test::screenshot!(Plugin, "screenshots/evening.png")
///         .state_file("test_states/evening.pluginstate")
///         .run();
/// }
/// ```
pub struct ScreenshotTest<P: PluginExport> {
    /// Reference PNG path, resolved at `new`-time. Absolute, or
    /// joined to `CARGO_MANIFEST_DIR` if the caller passed a
    /// relative path.
    ref_path: PathBuf,
    /// Manifest dir of the calling crate. Used to resolve the
    /// `state_file` path; not used after `ref_path` is built.
    manifest_dir: PathBuf,
    /// Max allowed differing-pixel count. `0` = strict.
    tolerance: usize,
    /// Per-pixel "different enough to count" threshold: a pixel only
    /// adds to `tolerance` if any RGBA channel differs from the
    /// reference by more than this. `0` = strict (any byte
    /// difference counts).
    pixel_threshold: u8,
    /// `.pluginstate` bytes loaded after init, before `set_param`
    /// shortcuts and `setup` closure.
    state_bytes: Option<Vec<u8>>,
    /// `.set_param(id, v)` shortcuts - applied after state load,
    /// before the `setup` closure.
    param_overrides: Vec<(u32, f64)>,
    /// Optional plugin mutation between `P::create()` and render.
    setup: Option<SetupFn<P>>,
    /// Render scale override. `None` uses
    /// [`moose_core::screenshot::DEFAULT_SCREENSHOT_SCALE`] so a
    /// test PNG baked on one host renders at identical dimensions on
    /// another.
    scale: Option<f64>,
}

impl<P: PluginExport> ScreenshotTest<P> {
    /// Internal constructor used by [`screenshot!`]. Plugin authors
    /// should not call this directly - the macro fills
    /// `manifest_dir` from the calling crate's compile-time
    /// `CARGO_MANIFEST_DIR`.
    #[doc(hidden)]
    pub fn __new(manifest_dir: &str, ref_path: impl Into<PathBuf>) -> Self {
        let manifest_dir = PathBuf::from(manifest_dir);
        let raw = ref_path.into();
        let ref_path = if raw.is_absolute() {
            raw
        } else {
            manifest_dir.join(raw)
        };
        Self {
            ref_path,
            manifest_dir,
            tolerance: 0,
            pixel_threshold: 0,
            state_bytes: None,
            param_overrides: Vec::new(),
            setup: None,
            scale: None,
        }
    }

    /// Mutate the plugin between `P::create()` / `init()` and the
    /// render. Use this to set custom (non-param) state, drive a
    /// `process()` block to populate meters, etc.
    ///
    /// Composes with [`Self::state_file`] (state loads first) and
    /// [`Self::set_param`] (shortcuts apply first); the closure runs
    /// last.
    #[must_use]
    pub fn setup<F: FnOnce(&mut P) + 'static>(mut self, f: F) -> Self {
        self.setup = Some(Box::new(f));
        self
    }

    /// Set a parameter to a normalized [0, 1] value before the
    /// render. Equivalent to a `setup(|p| p.params().set_normalized(id, v))`
    /// closure but written as one builder call. Multiple `.set_param`
    /// calls compose; they apply after `.state_file` (if any) and
    /// before `.setup`.
    #[must_use]
    pub fn set_param(mut self, id: impl Into<u32>, normalized: f64) -> Self {
        self.param_overrides.push((id.into(), normalized));
        self
    }

    /// Read a `.pluginstate` file (the standalone host's `Cmd+S`
    /// save format) and apply it via `plugin.load_state(&bytes)`
    /// after init and before any `set_param` overrides / `setup`
    /// closure. Path is resolved relative to the crate's manifest
    /// dir, or used as-is if absolute.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be read (missing path, permission
    /// error, etc.) - the test failure points at the resolved path so
    /// it's easy to fix the call site.
    #[must_use]
    pub fn state_file<S: Into<PathBuf>>(mut self, path: S) -> Self {
        let raw = path.into();
        let resolved = if raw.is_absolute() {
            raw
        } else {
            self.manifest_dir.join(&raw)
        };
        let bytes = std::fs::read(&resolved)
            .unwrap_or_else(|e| panic!("state_file: failed to read {}: {e}", resolved.display()));
        self.state_bytes = Some(bytes);
        self
    }

    /// Max allowed differing-pixel count. `0` is strict equality;
    /// bump for cross-machine antialiasing tolerance.
    ///
    /// Composes with [`Self::pixel_threshold`]: a pixel only counts
    /// toward this budget if its max channel delta exceeds the
    /// threshold, so sub-perceptual AA wobble doesn't have to inflate
    /// `tolerance` to numbers that would also hide real regressions.
    #[must_use]
    pub fn tolerance(mut self, t: usize) -> Self {
        self.tolerance = t;
        self
    }

    /// Per-pixel "different enough to count" threshold. A pixel
    /// only adds to the [`Self::tolerance`] budget if at least one
    /// of its R/G/B/A channels differs from the reference by more
    /// than this. `0` = strict (any byte difference counts).
    ///
    /// Practical values: `1`–`3` ignore tiny rasterizer / filter
    /// drift between machines without masking real visual changes;
    /// `8`+ starts to hide things a human would notice.
    #[must_use]
    pub fn pixel_threshold(mut self, d: u8) -> Self {
        self.pixel_threshold = d;
        self
    }

    /// Override the render scale used for the screenshot. Without
    /// this, [`moose_core::screenshot::DEFAULT_SCREENSHOT_SCALE`] is
    /// used so the reference PNG renders at the same physical
    /// dimensions on every host. Set this when you specifically want
    /// to bake a 1× / 3× / fractional reference; the same value must
    /// be passed to `cargo moose screenshot --scale` when (re)generating
    /// the baseline.
    #[must_use]
    pub fn scale(mut self, scale: f64) -> Self {
        self.scale = Some(scale);
        self
    }

    /// Build the plugin (with `state_file`/`set_param`/`setup`
    /// applied if present, in that order), render, and compare
    /// against the reference at the supplied path:
    ///
    /// - No reference → panic, pointing at
    ///   `cargo moose screenshot --out <ref_path>` to create one.
    /// - Match within tolerance → pass silently.
    /// - Mismatch → panic with both PNG paths and the `cp` command
    ///   to accept the new render as the baseline.
    ///
    /// # Panics
    ///
    /// Panics if restoring a supplied `state_file(...)` fails, if the
    /// reference PNG is missing, or if the rendered image diverges from the
    /// reference beyond the configured tolerance.
    pub fn run(self) {
        let ref_path = self.ref_path;
        let tolerance = self.tolerance;
        let pixel_threshold = self.pixel_threshold;
        let state_bytes = self.state_bytes;
        let param_overrides = self.param_overrides;
        let setup = self.setup;
        let scale = self
            .scale
            .unwrap_or(moose_core::screenshot::DEFAULT_SCREENSHOT_SCALE);

        let mut plugin = P::create();
        plugin.init();
        // `state_bytes` is a full `.pluginstate` envelope, not the bare
        // `save_state` extra blob. Restore through the envelope so
        // params + persist land; handing the raw bytes to `load_state`
        // would render defaults and reject the envelope as malformed.
        if let Some(bytes) = state_bytes.as_deref()
            && let Err(e) = state::restore_plugin(&mut plugin, bytes)
        {
            panic!("moose-test: state restore failed: {e}");
        }
        for (id, value) in &param_overrides {
            plugin.params().set_normalized(*id, *value);
        }
        plugin.params().snap_smoothers();
        if let Some(f) = setup {
            f(&mut plugin);
        }
        let (pixels, w, h) =
            moose_core::screenshot::render_pixels_for_at_scale::<P>(&mut plugin, scale);
        compare_against_reference(
            &pixels,
            w,
            h,
            &ref_path,
            tolerance,
            pixel_threshold,
            Some(&self.manifest_dir),
        );
    }
}

/// Construct a [`ScreenshotTest`] for the given plugin type, with
/// the reference-PNG path required as the second argument. The
/// path is anchored to the calling crate's `CARGO_MANIFEST_DIR`
/// when relative, or used as-is when absolute.
///
/// ```ignore
/// #[test]
/// fn screenshot() {
///     moose_test::screenshot!(Plugin, "screenshots/default.png").run();
/// }
/// ```
#[macro_export]
macro_rules! screenshot {
    ($plugin:ty, $path:expr $(,)?) => {
        $crate::ScreenshotTest::<$plugin>::__new(env!("CARGO_MANIFEST_DIR"), $path)
    };
}

/// Compare RGBA pixels against the reference PNG at `ref_path`.
/// Render gets saved to `<workspace>/target/screenshots/<basename>`
/// regardless of where the reference lives, so a failed comparison
/// always has a sibling artifact to inspect.
///
/// `manifest_dir_hint`, when given, is the calling crate's
/// `CARGO_MANIFEST_DIR` (captured at compile time by the
/// `screenshot!` macro). Walking up from there to the workspace root
/// is more reliable than walking up from CWD - the latter is
/// mis-anchored when tests run from a different directory or when
/// CWD is inside `target/`.
fn compare_against_reference(
    pixels: &[u8],
    width: u32,
    height: u32,
    ref_path: &std::path::Path,
    max_diff_pixels: usize,
    pixel_threshold: u8,
    manifest_dir_hint: Option<&std::path::Path>,
) {
    let render_dir = workspace_target_screenshots_dir(manifest_dir_hint);
    let render_path = render_dir.join(ref_path.file_name().map(std::path::Path::new).map_or_else(
        || PathBuf::from("screenshot.png"),
        std::path::Path::to_path_buf,
    ));

    if !ref_path.exists() {
        // No baseline - save the current render so the user can
        // inspect it before committing.
        std::fs::create_dir_all(&render_dir).ok();
        save_png(&render_path, pixels, width, height);
        panic!(
            "No screenshot baseline at {ref}. Just-rendered PNG saved at {rendered}.\n\
             Create the baseline with: cargo moose screenshot --out {ref}\n\
             then inspect the rendered PNG and commit it.",
            ref = ref_path.display(),
            rendered = render_path.display(),
        );
    }

    let (ref_pixels, ref_w, ref_h) = moose_core::screenshot::load_png(ref_path);
    if (width, height) != (ref_w, ref_h) {
        std::fs::create_dir_all(&render_dir).ok();
        save_png(&render_path, pixels, width, height);
        panic!(
            "GUI size changed: current {width}x{height}, reference {ref_w}x{ref_h}. \
             Just-rendered PNG saved at {rendered}.\n\
             Regenerate the baseline with: cargo moose screenshot --out {ref}\n\
             then inspect the rendered PNG and commit it.",
            rendered = render_path.display(),
            ref = ref_path.display(),
        );
    }

    // Walk pixel-by-pixel (4 bytes each), counting only pixels whose
    // max RGBA channel delta exceeds `pixel_threshold`. Threshold = 0
    // recovers strict byte-equality at pixel granularity.
    let mut diff_count = 0usize;
    let mut max_delta_seen: u8 = 0;
    for (cur, refp) in pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(ref_pixels.as_chunks::<4>().0)
    {
        let delta = cur
            .iter()
            .zip(refp.iter())
            .map(|(c, r)| c.abs_diff(*r))
            .max()
            .unwrap_or(0);
        if delta > pixel_threshold {
            diff_count += 1;
        }
        if delta > max_delta_seen {
            max_delta_seen = delta;
        }
    }

    if diff_count > max_diff_pixels {
        // Save the failing render only on failure - successful tests
        // no longer eat I/O writing artifacts they don't need.
        std::fs::create_dir_all(&render_dir).ok();
        save_png(&render_path, pixels, width, height);
        panic!(
            "GUI screenshot mismatch: {diff_count} pixels differ above threshold {pixel_threshold} \
             (max allowed: {max_diff_pixels}; largest channel delta seen: {max_delta_seen}).\n\
             Reference: {}\n\
             Current:   {}\n\
             Either fix the regression, or accept the new render with: cp '{}' '{}'",
            ref_path.display(),
            render_path.display(),
            render_path.display(),
            ref_path.display(),
        );
    }
}

/// `<cargo-target-dir>/screenshots/`. Walks up from CWD looking for
/// the topmost `Cargo.toml` (preferring one with `[workspace]`) to
/// anchor the resolution, then routes through `moose_build::target_dir`
/// so `CARGO_TARGET_DIR` and `<root>/.cargo/config.toml`'s
/// `[build].target-dir` both override the literal `target/`. Used
/// only for the failing-render artifact path - committed reference
/// paths come from the builder's manifest-dir-anchored resolution.
fn workspace_target_screenshots_dir(manifest_dir_hint: Option<&std::path::Path>) -> PathBuf {
    // Prefer the calling crate's `CARGO_MANIFEST_DIR` (captured at
    // compile time and threaded through the `screenshot!` macro). It's
    // a stable anchor regardless of where `cargo test` runs from. Fall
    // back to CWD only when no hint is available - old code paths or
    // direct calls into this function.
    let start = manifest_dir_hint.map_or_else(
        || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        std::path::Path::to_path_buf,
    );
    let mut dir = start.clone();
    let mut topmost_package: Option<PathBuf> = None;
    loop {
        let toml_path = dir.join("Cargo.toml");
        if toml_path.exists()
            && let Ok(s) = std::fs::read_to_string(&toml_path)
            && let Ok(doc) = s.parse::<toml::Table>()
        {
            // Workspace `Cargo.toml` is the strongest anchor we'll
            // see - short-circuit and take its enclosing dir as
            // the target-dir root.
            if doc.contains_key("workspace") {
                return moose_build::target_dir(&dir).join("screenshots");
            }
            // Otherwise we may be under a single-crate or workspace
            // member. Remember the topmost package and keep walking
            // - if we never find a workspace, the topmost package
            // is the right anchor.
            if doc.contains_key("package") {
                topmost_package = Some(dir.clone());
            }
        }
        if !dir.pop() {
            let anchor = topmost_package.unwrap_or(start);
            return moose_build::target_dir(&anchor).join("screenshots");
        }
    }
}

#[cfg(test)]
mod render_consistency_tests {
    use super::*;
    use moose_core::buffer::AudioBuffer;
    use moose_core::bus::BusLayout;
    use moose_core::config::AudioConfig;
    use moose_core::events::EventList;
    use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
    use moose_core::meters::MeterStore;
    use moose_core::plugin::PluginRuntime;
    use moose_core::process::{ProcessContext, ProcessStatus};
    use moose_core::snapshot::SnapshotSlot;
    use moose_params::{ParamFlags, ParamInfo, ParamRange, ParamUnit, ParamValueKind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    const GAIN_PARAM_ID: u32 = 1;

    struct TestGainParams {
        gain_bits: AtomicU64,
        drop_restore: bool,
    }

    impl TestGainParams {
        fn new(drop_restore: bool) -> Self {
            Self {
                gain_bits: AtomicU64::new(0.5_f64.to_bits()),
                drop_restore,
            }
        }

        fn gain(&self) -> f64 {
            f64::from_bits(self.gain_bits.load(Ordering::Relaxed))
        }
    }

    impl moose_params::__private::Sealed for TestGainParams {}

    impl Params for TestGainParams {
        fn param_infos(&self) -> Vec<ParamInfo> {
            vec![ParamInfo {
                id: GAIN_PARAM_ID,
                name: "Gain",
                short_name: "Gain",
                group: "",
                range: ParamRange::Linear { min: 0.0, max: 2.0 },
                default_plain: 0.5,
                flags: ParamFlags::CHUNKED,
                unit: ParamUnit::None,
                kind: ParamValueKind::Float,
                midi_map: None,
                midi_channel: None,
            }]
        }

        fn count(&self) -> usize {
            1
        }

        fn get_normalized(&self, id: u32) -> Option<f64> {
            (id == GAIN_PARAM_ID).then(|| (self.gain() / 2.0).clamp(0.0, 1.0))
        }

        fn set_normalized(&self, id: u32, value: f64) {
            if id == GAIN_PARAM_ID {
                self.gain_bits
                    .store((value.clamp(0.0, 1.0) * 2.0).to_bits(), Ordering::Relaxed);
            }
        }

        fn get_plain(&self, id: u32) -> Option<f64> {
            (id == GAIN_PARAM_ID).then(|| self.gain())
        }

        fn set_plain(&self, id: u32, value: f64) {
            if id == GAIN_PARAM_ID {
                self.gain_bits.store(value.to_bits(), Ordering::Relaxed);
            }
        }

        fn format_value(&self, id: u32, value: f64) -> Option<String> {
            (id == GAIN_PARAM_ID).then(|| format!("{value:.2}"))
        }

        fn parse_value(&self, id: u32, text: &str) -> Option<f64> {
            (id == GAIN_PARAM_ID)
                .then(|| text.parse::<f64>().ok())
                .flatten()
        }

        fn snap_smoothers(&self) {}

        fn set_sample_rate(&self, _sample_rate: f64) {}

        fn collect_values(&self) -> (Vec<u32>, Vec<f64>) {
            (vec![GAIN_PARAM_ID], vec![self.gain()])
        }

        fn restore_values(&self, values: &[(u32, f64)]) {
            if self.drop_restore {
                return;
            }
            for &(id, value) in values {
                self.set_plain(id, value);
            }
        }
    }

    fn test_plugin_info(name: &'static str, clap_id: &'static str) -> PluginInfo {
        PluginInfo {
            name,
            vendor: "moose-test",
            url: "https://example.invalid",
            version: "0.1.0",
            category: PluginCategory::Effect,
            description: None,
            clap_manual_url: None,
            clap_support_url: None,
            clap_features: &[],
            accepts_midi_in: false,
            emits_midi: false,
            midi_input_dialect: MidiDialect::default(),
            midi_output_dialect: MidiDialect::default(),
            midi_input_ports: 0,
            midi_output_ports: 0,
            bundle_id: clap_id,
            vst3_id: clap_id,
            clap_id,
            fourcc: *b"Mtst",
            au_type: *b"aufx",
            au_manufacturer: *b"Mtst",
            vst3_subcategory: None,
            preset_user_dir: None,
            preset_extension: "mtst",
            vst3_name: None,
            clap_name: None,
            au_name: None,
            au3_name: None,
            mute_preview_output: false,
            automation: Automation::BlockSplit { min: 1 },
            legacy_au_keys: &[],
            legacy_aax_chunks: &[],
        }
    }

    // Mode constants for synthetic test plugins:
    // 0 = clean deterministic stateful DSP (1-pole filter + saved custom scale)
    // 1 = nondeterministic (instance-dependent gain drift)
    // 2 = block-size-dependent (updates envelope once per process block)
    // 3 = rejects state restore (`load_state` returns `Err`)
    // 4 = drops restored parameters (`restore_values` is a no-op)
    // 5 = drops custom `load_state` (`extra` state lost on restore)
    // 6 = pure 1-sample latency bug on prime block size (proves `raw_db`, not `aligned_db`, gates pass/fail)
    static NONDET_COUNTER: AtomicU32 = AtomicU32::new(0);

    struct SyntheticPlugin<const MODE: u8> {
        params: Arc<TestGainParams>,
        meters: Arc<MeterStore>,
        snapshot: Arc<SnapshotSlot>,
        z1: [f32; 2],
        custom_scale: f32,
        instance_bias: f32,
        block_env: f32,
        delay_mem: [f32; 2],
        block_size: usize,
    }

    impl<const MODE: u8> PluginRuntime for SyntheticPlugin<MODE> {
        type Sample = f32;

        fn info() -> PluginInfo {
            test_plugin_info("synthetic-consistency-test", "dev.moose.synthetic-test")
        }

        fn bus_layouts() -> Vec<BusLayout> {
            vec![BusLayout::stereo()]
        }

        fn reset(&mut self, config: &AudioConfig) {
            self.z1 = [0.0; 2];
            self.block_env = 1.0;
            self.delay_mem = [0.0; 2];
            self.block_size = config.max_block_size;
        }

        fn process(
            &mut self,
            buffer: &mut AudioBuffer,
            _events: &EventList,
            _context: &mut ProcessContext,
        ) -> ProcessStatus {
            #[allow(clippy::cast_possible_truncation)]
            let gain = self.params.gain() as f32 * self.custom_scale;
            if MODE == 2 {
                // Bug: decays envelope once per block instead of per sample.
                self.block_env *= 0.92;
            }
            let frames = buffer.num_samples();
            let channels = buffer.num_output_channels().min(2);
            for ch in 0..channels {
                for i in 0..frames {
                    let x = buffer.input(ch)[i];
                    let y = 0.25 * x + 0.75 * self.z1[ch];
                    self.z1[ch] = y;
                    let factor = if MODE == 2 { self.block_env } else { 1.0 };
                    let sample = y * gain * factor + self.instance_bias;
                    if MODE == 6 && self.block_size == CONSISTENCY_PRIME_BLOCK_SIZE {
                        // Bug: introduces a pure 1-sample delay at block size 61
                        // (so `aligned_db` is `-inf`, while `raw_db` fails).
                        let delayed = self.delay_mem[ch];
                        self.delay_mem[ch] = sample;
                        buffer.output(ch)[i] = delayed;
                    } else {
                        buffer.output(ch)[i] = sample;
                    }
                }
            }
            ProcessStatus::Normal
        }

        fn save_state(&self) -> Vec<u8> {
            self.custom_scale.to_le_bytes().to_vec()
        }

        fn load_state(&mut self, data: &[u8]) -> Result<(), state::StateLoadError> {
            if MODE == 3 {
                return Err(state::StateLoadError::Malformed(
                    "synthetic restore refusal",
                ));
            }
            if MODE == 5 {
                // Bug: silently ignores saved extra state.
                return Ok(());
            }
            if data.len() == 4 {
                let bytes: [u8; 4] = [data[0], data[1], data[2], data[3]];
                self.custom_scale = f32::from_le_bytes(bytes);
            }
            Ok(())
        }
    }

    impl<const MODE: u8> PluginExport for SyntheticPlugin<MODE> {
        type Params = TestGainParams;

        fn create() -> Self {
            let instance_bias = if MODE == 1 {
                let id = NONDET_COUNTER.fetch_add(1, Ordering::Relaxed);
                #[allow(clippy::cast_precision_loss)]
                {
                    0.05 * ((id % 4) as f32 + 1.0)
                }
            } else {
                0.0
            };
            Self {
                params: Arc::new(TestGainParams::new(MODE == 4)),
                meters: MeterStore::new(),
                snapshot: SnapshotSlot::new(),
                z1: [0.0; 2],
                custom_scale: 1.0,
                instance_bias,
                block_env: 1.0,
                delay_mem: [0.0; 2],
                block_size: 512,
            }
        }

        fn meter_store(&self) -> Arc<MeterStore> {
            Arc::clone(&self.meters)
        }

        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            Arc::clone(&self.snapshot)
        }

        fn params(&self) -> &TestGainParams {
            &self.params
        }

        fn params_arc(&self) -> Arc<TestGainParams> {
            Arc::clone(&self.params)
        }
    }

    #[test]
    fn clean_deterministic_plugin_passes_consistency() {
        assert_render_consistent::<SyntheticPlugin<0>>(
            |d| {
                d.set_param(GAIN_PARAM_ID, 0.75).setup(|p, _| {
                    p.custom_scale = 0.8;
                })
            },
            -120.0,
        );
    }

    #[test]
    #[should_panic(expected = "nondeterministic")]
    fn nondeterministic_plugin_fails_canary_stage() {
        assert_render_consistent::<SyntheticPlugin<1>>(|d| d, -90.0);
    }

    #[test]
    #[should_panic(expected = "partition")]
    fn block_size_dependent_plugin_fails_partition_stage() {
        assert_render_consistent::<SyntheticPlugin<2>>(|d| d, -90.0);
    }

    #[test]
    #[should_panic(expected = "state restore failed")]
    fn rejecting_restore_plugin_fails_restore_stage() {
        assert_render_consistent::<SyntheticPlugin<3>>(|d| d, -90.0);
    }

    #[test]
    #[should_panic(expected = "restore")]
    fn broken_param_restore_plugin_fails_restore_stage() {
        assert_render_consistent::<SyntheticPlugin<4>>(|d| d.set_param(GAIN_PARAM_ID, 0.75), -90.0);
    }

    #[test]
    #[should_panic(expected = "restore")]
    fn broken_custom_state_restore_plugin_fails_restore_stage() {
        assert_render_consistent::<SyntheticPlugin<5>>(
            |d| {
                d.setup(|p, _| {
                    p.custom_scale = 0.35;
                })
            },
            -90.0,
        );
    }

    #[test]
    fn custom_duration_with_mid_render_param_change_snapshots_pre_process_state() {
        assert_render_consistent::<SyntheticPlugin<0>>(
            |d| {
                d.duration(std::time::Duration::from_millis(100))
                    .set_param(GAIN_PARAM_ID, 0.75)
                    .script(|s| {
                        s.wait_ms(50);
                        s.set_param_plain(GAIN_PARAM_ID, 0.25);
                    })
            },
            -120.0,
        );
    }

    #[test]
    #[should_panic(expected = "empty audio")]
    fn zero_duration_configure_cannot_silently_pass() {
        assert_render_consistent::<SyntheticPlugin<2>>(
            |d| d.duration(std::time::Duration::ZERO),
            -90.0,
        );
    }

    #[test]
    #[should_panic(expected = "lag: 1")]
    fn pure_latency_bug_is_not_masked_by_aligned_db() {
        assert_render_consistent::<SyntheticPlugin<6>>(|d| d, -90.0);
    }
}
