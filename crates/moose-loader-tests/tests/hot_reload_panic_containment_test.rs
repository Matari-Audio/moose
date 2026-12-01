//! Integration tests for dylib-side panic containment (`export_plugin!`'s
//! `moose_take_panic_flag_v1`) and real fixture cdylib panic latching through
//! `HotShell`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use moose::__reexport::moose_plugin::{PluginEditor, PluginLogicCore};
use moose::core::buffer::AudioBuffer;
use moose::core::config::AudioConfig;
use moose::core::events::{EventList, TransportInfo};
use moose::core::plugin::{PreparationConfig, PreparationError, PreparationFrameBound};
use moose::core::process::{ProcessContext, ProcessStatus};
use moose::core::state::StateLoadError;
use moose::prelude::*;

static PANIC_IN_INIT: AtomicBool = AtomicBool::new(false);
static PANIC_IN_PREPARE: AtomicBool = AtomicBool::new(false);
static PANIC_IN_PROCESS: AtomicBool = AtomicBool::new(false);
static PANIC_IN_SAVE: AtomicBool = AtomicBool::new(false);
static PANIC_IN_LOAD: AtomicBool = AtomicBool::new(false);
static PANIC_IN_DROP: AtomicBool = AtomicBool::new(false);

struct PanickingState;

impl Drop for PanickingState {
    fn drop(&mut self) {
        assert!(!PANIC_IN_DROP.load(Ordering::SeqCst), "drop panic");
    }
}

struct PanickingLogic;

impl PluginLogicCore<f32> for PanickingLogic {
    type Params = reload_fixture_common::FxParams;
    type DspState = PanickingState;

    fn init(_params: &Self::Params, _cx: &InitContext) -> PanickingState {
        assert!(!PANIC_IN_INIT.load(Ordering::SeqCst), "init panic");
        PanickingState
    }

    fn prepare(
        _state: &mut PanickingState,
        _params: &Self::Params,
        _config: &PreparationConfig,
    ) -> Result<(), PreparationError> {
        assert!(!PANIC_IN_PREPARE.load(Ordering::SeqCst), "prepare panic");
        Ok(())
    }

    fn reset(_state: &mut PanickingState, _params: &Self::Params, _config: &AudioConfig) {}

    fn process(
        _state: &mut PanickingState,
        _params: &Self::Params,
        buffer: &mut AudioBuffer<f32>,
        _events: &EventList,
        _ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        buffer.output(0).fill(0.88);
        assert!(!PANIC_IN_PROCESS.load(Ordering::SeqCst), "process panic");
        ProcessStatus::Normal
    }

    fn save_state(_state: &PanickingState) -> Vec<u8> {
        assert!(!PANIC_IN_SAVE.load(Ordering::SeqCst), "save panic");
        vec![1, 2, 3]
    }

    fn load_state(_state: &mut PanickingState, _data: &[u8]) -> Result<(), StateLoadError> {
        assert!(!PANIC_IN_LOAD.load(Ordering::SeqCst), "load panic");
        Ok(())
    }
}

impl PluginEditor<f32> for PanickingLogic {
    type Params = reload_fixture_common::FxParams;

    fn editor(_params: Arc<Self::Params>) -> Box<dyn Editor> {
        Box::new(NoEditor)
    }
}

mod panicking_exports {
    use super::PanickingLogic;
    use moose::prelude::*;
    use reload_fixture_common::FxParams;

    moose_loader::export_plugin!(PanickingLogic, FxParams);
}

#[test]
fn export_plugin_contains_panics_and_reports_via_take_panic_flag() {
    PANIC_IN_INIT.store(false, Ordering::SeqCst);
    PANIC_IN_PREPARE.store(false, Ordering::SeqCst);
    PANIC_IN_PROCESS.store(false, Ordering::SeqCst);
    PANIC_IN_SAVE.store(false, Ordering::SeqCst);
    PANIC_IN_LOAD.store(false, Ordering::SeqCst);
    PANIC_IN_DROP.store(false, Ordering::SeqCst);
    let _ = panicking_exports::moose_take_panic_flag_v1();

    let params = <reload_fixture_common::FxParams as Params>::new_arc();
    let params_ptr = Arc::as_ptr(&params).cast::<()>();

    // Panic in `moose_init_state` -> returns null + trips flag.
    PANIC_IN_INIT.store(true, Ordering::SeqCst);
    let failed_state = panicking_exports::moose_init_state(params_ptr, None, None);
    assert!(failed_state.is_null());
    assert!(panicking_exports::moose_take_panic_flag_v1());
    assert!(
        !panicking_exports::moose_take_panic_flag_v1(),
        "moose_take_panic_flag_v1 must clear on read"
    );
    PANIC_IN_INIT.store(false, Ordering::SeqCst);

    // Allocate live state for remaining symbol checks.
    let state = panicking_exports::moose_init_state(params_ptr, None, None);
    assert!(!state.is_null());
    assert!(!panicking_exports::moose_take_panic_flag_v1());

    // Panic in `moose_prepare_v2` -> returns false + trips flag.
    PANIC_IN_PREPARE.store(true, Ordering::SeqCst);
    let prep = PreparationConfig::new(
        AudioConfig::new(48_000.0, 16),
        PreparationFrameBound::ExplicitDriver,
    );
    assert!(!panicking_exports::moose_prepare_v2(
        state, params_ptr, &prep
    ));
    assert!(panicking_exports::moose_take_panic_flag_v1());
    PANIC_IN_PREPARE.store(false, Ordering::SeqCst);

    // Panic in `moose_process` -> contained, silences output, trips flag.
    PANIC_IN_PROCESS.store(true, Ordering::SeqCst);
    let input = vec![0.5f32; 16];
    let mut output = vec![0.75f32; 16];
    let inputs: Vec<&[f32]> = vec![&input];
    let mut outputs: Vec<&mut [f32]> = vec![&mut output];
    // SAFETY: `inputs` and `outputs` are valid slices of length 16.
    let mut buf = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 16) };
    let events = EventList::default();
    let transport = TransportInfo::default();
    let mut out_events = EventList::default();
    let mut ctx = ProcessContext::new(&transport, 48_000.0, 16, &mut out_events);
    let _ = panicking_exports::moose_process(state, params_ptr, &mut buf, &events, &mut ctx);
    assert!(buf.output(0).iter().all(|&s| s == 0.0));
    assert!(panicking_exports::moose_take_panic_flag_v1());
    PANIC_IN_PROCESS.store(false, Ordering::SeqCst);

    // Panic in `moose_save_state` and `moose_load_state` -> contained + trips flag.
    PANIC_IN_SAVE.store(true, Ordering::SeqCst);
    assert_eq!(
        panicking_exports::moose_save_state(state.cast_const()),
        [] as [u8; 0]
    );
    assert!(panicking_exports::moose_take_panic_flag_v1());
    PANIC_IN_SAVE.store(false, Ordering::SeqCst);

    PANIC_IN_LOAD.store(true, Ordering::SeqCst);
    assert!(panicking_exports::moose_load_state(state, &[1, 2, 3]).is_err());
    assert!(panicking_exports::moose_take_panic_flag_v1());
    PANIC_IN_LOAD.store(false, Ordering::SeqCst);

    // Panic in `moose_drop_state` -> contained + trips flag.
    PANIC_IN_DROP.store(true, Ordering::SeqCst);
    panicking_exports::moose_drop_state(state);
    assert!(panicking_exports::moose_take_panic_flag_v1());
    PANIC_IN_DROP.store(false, Ordering::SeqCst);
}

#[cfg(feature = "shell")]
mod real_fixture_panic_containment {
    use std::path::PathBuf;

    use moose_core::AudioConfig;
    use moose_core::buffer::AudioBuffer;
    use moose_core::events::{EventList, TransportInfo};
    use moose_core::plugin::{PluginRuntime, PreparationConfig, PreparationFrameBound};
    use moose_core::process::ProcessContext;
    use moose_loader::shell::HotShell;
    use moose_params::Params;
    use reload_fixture_common::{FxParams, TEST_PANIC_SENTINEL};

    fn fixture_dylib() -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        let file = "libreload_fixture_keep_a.dylib";
        #[cfg(target_os = "linux")]
        let file = "libreload_fixture_keep_a.so";
        #[cfg(target_os = "windows")]
        let file = "reload_fixture_keep_a.dll";

        // Check ancestors of the test executable first so redirected target
        // directories (e.g. `CARGO_TARGET_DIR` / `build-slot`) find the real
        // built cdylib without skipping.
        if let Ok(exe) = std::env::current_exe() {
            for ancestor in exe.ancestors().skip(1) {
                let candidate = ancestor.join(file);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop(); // crates/
        path.pop(); // workspace root
        path.push("target");
        path.push("debug");
        path.push(file);
        path.is_file().then_some(path)
    }

    #[test]
    fn real_fixture_dylib_panic_is_contained_and_latches_hot_shell() {
        let Some(path) = fixture_dylib() else {
            // silent-skip-ok: requires prebuilt reload_fixture_keep_a cdylib from workspace build
            eprintln!("skipping real-fixture cdylib panic test: reload_fixture_keep_a not built");
            return;
        };

        let mut shell = HotShell::new(<FxParams as Params>::new_arc(), path);
        let prep = PreparationConfig::new(
            AudioConfig::new(48_000.0, 32),
            PreparationFrameBound::ExplicitDriver,
        );
        assert_eq!(shell.prepare(&prep), Ok(()));
        assert!(!shell.is_panicked());

        // Trigger a real panic inside `reload_fixture_keep_a`'s `load_state`.
        // Must NOT SIGABRT across the cdylib boundary; instead `export_plugin!`
        // catches it, sets `moose_take_panic_flag_v1`, and `HotShell` latches.
        let err = shell.load_state(TEST_PANIC_SENTINEL);
        assert!(err.is_err());
        assert!(
            shell.is_panicked(),
            "HotShell must latch when a real cdylib fixture panics inside load_state"
        );

        // Latched shell silences outputs without invoking dylib process.
        let input = vec![0.5f32; 32];
        let mut output = vec![0.75f32; 32];
        let inputs: Vec<&[f32]> = vec![&input];
        let mut outputs: Vec<&mut [f32]> = vec![&mut output];
        // SAFETY: `inputs` and `outputs` are valid slices of length 32.
        let mut buf = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 32) };
        let events = EventList::default();
        let transport = TransportInfo::default();
        let mut out_events = EventList::default();
        let mut ctx = ProcessContext::new(&transport, 48_000.0, 32, &mut out_events);
        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert!(buf.output(0).iter().all(|&s| s == 0.0));

        // Fresh `prepare` clears the latch and restores normal passthrough.
        assert_eq!(shell.prepare(&prep), Ok(()));
        assert!(!shell.is_panicked());
        let _ = shell.process(&mut buf, &events, &mut ctx);
        assert!(
            buf.output(0)
                .iter()
                .all(|&s| (s - 0.5).abs() < f32::EPSILON)
        );
    }
}
