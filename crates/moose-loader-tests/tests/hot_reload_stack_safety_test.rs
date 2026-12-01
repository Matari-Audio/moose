//! Integration test for Wave 4B hot-reload stack safety:
//! - `moose_init_state` routes through `PluginLogicCore::init_boxed` (never
//!   materializing large DSP states by value on the stack).
//! - `HotShell::new_with_tasks(Arc<P>, ...)` keeps `#[params(heap_init)]`
//!   stores on the heap without moving `P` by value onto the stack.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use moose::__reexport::moose_plugin::{PluginEditor, PluginLogicCore};
use moose::core::buffer::AudioBuffer;
use moose::core::config::AudioConfig;
use moose::core::events::EventList;
use moose::core::plugin::{PreparationConfig, PreparationError, PreparationFrameBound};
use moose::core::process::{ProcessContext, ProcessStatus};
use moose::prelude::*;

#[derive(Params)]
#[params(heap_init)]
struct BigHotParams {
    #[param(name = "Gain", range = "linear(0, 1)", default = 0.5)]
    gain: FloatParam,
    /// 256 KiB inline store — larger than the 192 KiB test thread stack, so
    /// moving `BigHotParams` by value onto the stack will overflow immediately.
    #[skip]
    _pad: [u8; 262_144],
}

#[derive(HeapInit)]
struct BigHotDspState {
    /// 512 KiB inline DSP buffer — larger than the 192 KiB test thread stack,
    /// so `Box::new(PluginLogicCore::init(...))` would overflow immediately.
    buf: [u8; 524_288],
    #[heap_init(with = 0x5A5A_1234)]
    magic: u32,
}

static INIT_BOXED_CALLS: AtomicUsize = AtomicUsize::new(0);

struct BigHotLogic;

impl PluginLogicCore<f32> for BigHotLogic {
    type Params = BigHotParams;
    type DspState = BigHotDspState;

    #[expect(
        clippy::large_stack_frames,
        reason = "unreached by-value trait method; init_boxed is verified instead"
    )]
    fn init(_params: &BigHotParams, _cx: &InitContext) -> BigHotDspState {
        panic!("moose_init_state must call init_boxed, not by-value init");
    }

    fn init_boxed(_params: &BigHotParams, _cx: &InitContext) -> Box<BigHotDspState> {
        INIT_BOXED_CALLS.fetch_add(1, Ordering::SeqCst);
        BigHotDspState::heap_init()
    }

    fn reset(_state: &mut BigHotDspState, _params: &BigHotParams, _config: &AudioConfig) {}

    fn process(
        state: &mut BigHotDspState,
        _params: &BigHotParams,
        _buffer: &mut AudioBuffer<f32>,
        _events: &EventList,
        _ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        state.buf[0] = state.buf[0].wrapping_add(1);
        ProcessStatus::Normal
    }

    fn latency(state: &BigHotDspState) -> u32 {
        state.magic
    }
}

impl PluginEditor<f32> for BigHotLogic {
    type Params = BigHotParams;

    fn editor(_params: Arc<BigHotParams>) -> Box<dyn Editor> {
        Box::new(NoEditor)
    }
}

mod big_hot_exports {
    use super::{BigHotLogic, BigHotParams};
    use moose::prelude::*;

    moose_loader::export_plugin!(BigHotLogic, BigHotParams);
}

#[derive(HeapInit)]
struct BigLifecycleProcessor {
    buf: [u8; 524_288],
    #[heap_init(with = 99)]
    tag: u32,
}

struct BigLifecyclePlugin;

impl Plugin<f32> for BigLifecyclePlugin {
    type Shared = BigHotParams;
    type MainThread = ();
    type Processor = BigLifecycleProcessor;

    fn main_thread(_shared: &Arc<BigHotParams>) {}

    #[expect(
        clippy::large_stack_frames,
        reason = "unreached by-value trait method; activate_boxed is verified instead"
    )]
    fn activate(
        _shared: &BigHotParams,
        _config: &AudioConfig,
        _cx: &InitContext,
    ) -> Result<BigLifecycleProcessor, PreparationError> {
        panic!("activate_boxed must be used for large HeapInit processors");
    }

    fn activate_boxed(
        _shared: &BigHotParams,
        _config: &AudioConfig,
        _cx: &InitContext,
    ) -> Result<Box<BigLifecycleProcessor>, PreparationError> {
        Ok(BigLifecycleProcessor::heap_init())
    }

    fn reset(_processor: &mut BigLifecycleProcessor, _shared: &BigHotParams) {}

    fn process(
        processor: &mut BigLifecycleProcessor,
        _shared: &BigHotParams,
        _buffer: &mut AudioBuffer<f32>,
        _events: &EventList,
        _ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        processor.buf[0] = processor.buf[0].wrapping_add(1);
        ProcessStatus::Normal
    }

    fn latency(processor: &BigLifecycleProcessor) -> u32 {
        processor.tag
    }
}

#[test]
fn hot_reload_init_boxed_and_arc_params_fit_in_192k_stack() {
    assert!(std::mem::size_of::<BigHotParams>() >= 256 * 1024);
    assert!(std::mem::size_of::<BigHotDspState>() >= 512 * 1024);
    assert!(std::mem::size_of::<BigLifecycleProcessor>() >= 512 * 1024);

    INIT_BOXED_CALLS.store(0, Ordering::SeqCst);

    let handle = std::thread::Builder::new()
        .name("hot-reload-heap-init-192k".into())
        .stack_size(192 * 1024)
        .spawn(|| {
            // 1. Direct `PluginLogicCore::init_boxed` path through `moose_init_state`.
            let params = <BigHotParams as Params>::new_arc();
            let params_ptr = Arc::as_ptr(&params).cast::<()>();
            let state = big_hot_exports::moose_init_state(params_ptr, None, None);
            assert!(
                !state.is_null(),
                "moose_init_state must succeed via init_boxed on a 192 KiB stack"
            );
            assert!(!big_hot_exports::moose_take_panic_flag_v1());
            assert_eq!(
                big_hot_exports::moose_latency(state.cast_const()),
                0x5A5A_1234
            );
            big_hot_exports::moose_drop_state(state);

            // 2. `Lifecycle<BigLifecyclePlugin>` path (`init_boxed` + `activate_boxed`).
            let cx = InitContext::new(None);
            let mut lc_state =
                <Lifecycle<BigLifecyclePlugin> as PluginLogicCore<f32>>::init_boxed(&params, &cx);
            let prep = PreparationConfig::new(
                AudioConfig::new(48_000.0, 64),
                PreparationFrameBound::ExplicitDriver,
            );
            assert!(
                <Lifecycle<BigLifecyclePlugin> as PluginLogicCore<f32>>::prepare(
                    &mut lc_state,
                    &params,
                    &prep,
                )
                .is_ok()
            );
            assert_eq!(
                <Lifecycle<BigLifecyclePlugin> as PluginLogicCore<f32>>::latency(&lc_state),
                99
            );
            drop(lc_state);

            // 3. `HotShell::new_with_tasks(Arc<BigHotParams>, ...)` must keep
            //    the 256 KiB params store on the heap (never moved by value).
            #[cfg(feature = "shell")]
            {
                let shell = moose_loader::shell::HotShell::<BigHotParams, f32>::new_with_tasks(
                    Arc::clone(&params),
                    std::path::PathBuf::from("/nonexistent/moose_heap_init_hot_shell.so"),
                    None,
                    None,
                );
                assert!(!shell.is_panicked());
                drop(shell);
            }
        })
        .expect("spawn 192 KiB thread");

    handle
        .join()
        .expect("192 KiB hot-reload stack-budget test succeeded");
    assert_eq!(
        INIT_BOXED_CALLS.load(Ordering::SeqCst),
        1,
        "moose_init_state must route through PluginLogicCore::init_boxed"
    );
}
