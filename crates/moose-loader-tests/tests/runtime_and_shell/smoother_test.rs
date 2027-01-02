//! Regression tests: smoother snap discipline in the shells.
//! Bug: calling `snap_smoothers()` every block killed gradual smoothing,
//! causing zipper noise on param changes. Snapping belongs to `reset`
//! (and state loads), and it is the SHELL's job - user `reset` bodies
//! carry no params plumbing (`SmootherPlugin` below has no `reset` at
//! all; it relies on the trait's default no-op).

use moose::{Lifecycle, Plugin};
use moose_core::AudioConfig;
use moose_core::buffer::AudioBuffer;
use moose_core::events::{Event, EventBody, EventList, TransportInfo};
use moose_core::plugin::{
    PluginRuntime, PreparationConfig, PreparationError, PreparationFrameBound,
};
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::tasks::InitContext;
use moose_derive::Params;
use moose_params::{ParamSmoother, Params};
use std::sync::Arc;

#[derive(Params)]
pub struct SmootherParams {
    #[param(id = 0, name = "Gain", range = "linear(0, 1)", smooth = "exp(50)")]
    gain: moose_params::FloatParam,
}

struct SmootherPlugin;

#[derive(Default)]
struct SmootherDspState {
    gain: ParamSmoother,
    samples: Vec<f32>,
}

impl Plugin for SmootherPlugin {
    type Shared = SmootherParams;
    type MainThread = ();
    type Processor = SmootherDspState;

    fn main_thread(_shared: &Arc<SmootherParams>) {}

    fn activate(
        shared: &SmootherParams,
        config: &AudioConfig,
        _cx: &InitContext,
    ) -> Result<SmootherDspState, PreparationError> {
        let mut gain = ParamSmoother::default();
        gain.reset(&shared.gain, config.sample_rate);
        Ok(SmootherDspState {
            gain,
            samples: Vec::new(),
        })
    }

    fn process(
        state: &mut SmootherDspState,
        params: &SmootherParams,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        _ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        for i in 0..buffer.num_samples() {
            let g = state.gain.next(&params.gain);
            state.samples.push(g);
            let (inp, out) = buffer.io_pair(0, 0);
            out[i] = inp[i] * g;
        }
        ProcessStatus::Normal
    }

    fn editor(_params: Arc<SmootherParams>) -> Box<dyn moose::prelude::Editor> {
        // DSP-only test; the editor slot is never exercised. Return
        // a stub so the trait requirement is satisfied.
        Box::new(NoEditor)
    }
}

struct NoEditor;
impl moose::prelude::Editor for NoEditor {
    fn size(&self) -> (u32, u32) {
        (0, 0)
    }
    fn open(&mut self, _: moose_core::editor::RawWindowHandle, _: moose::prelude::PluginContext) {}
    fn close(&mut self) {}
    fn idle(&mut self) {}
}

#[test]
fn smoother_ramps_gradually() {
    let params = Arc::new(SmootherParams::new());
    let mut shell = moose_loader::static_shell::StaticShell::<
        SmootherParams,
        Lifecycle<SmootherPlugin>,
    >::from_parts(params, None, None);
    shell
        .prepare(&PreparationConfig::new(
            AudioConfig::new(44100.0, 64),
            PreparationFrameBound::ExplicitDriver,
        ))
        .unwrap();

    // Set gain to 0.0 initially.
    let mut events = EventList::default();
    events.push(Event::new(0, EventBody::ParamChange { id: 0, value: 0.0 }));

    let input = vec![1.0f32; 64];
    let mut output = vec![0.0f32; 64];
    let inputs: Vec<&[f32]> = vec![&input];
    let mut outputs: Vec<&mut [f32]> = vec![&mut output];
    // SAFETY: `from_slices` requires every slice to be valid for the buffer lifetime and at least
    // `num_samples` long, and no input to alias an output. These are distinct local `Vec`s/arrays
    // of exactly that length.
    let mut buffer = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 64) };

    let transport = TransportInfo::default();
    let mut output_events = EventList::default();
    let param_fn = |_: u32| 0.0;
    let meter_fn = |_: u32, _: f32| {};
    let mut ctx = ProcessContext::new(&transport, 44100.0, 64, &mut output_events)
        .with_params(&param_fn)
        .with_meters(&meter_fn);

    // Process first block to settle at gain=0.0.
    shell.process(&mut buffer, &events, &mut ctx);

    // Now jump to gain=1.0.
    events.clear();
    events.push(Event::new(0, EventBody::ParamChange { id: 0, value: 1.0 }));

    shell
        .state_ref_mut()
        .processor_mut()
        .unwrap()
        .samples
        .clear();

    let mut second_output = vec![0.0f32; 64];
    let mut outputs2: Vec<&mut [f32]> = vec![&mut second_output];
    // SAFETY: `from_slices` requires every slice to be valid for the buffer lifetime and at least
    // `num_samples` long, and no input to alias an output. These are distinct local `Vec`s/arrays
    // of exactly that length.
    let mut buffer2 = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs2, 64) };
    let mut output_events2 = EventList::default();
    let mut ctx2 = ProcessContext::new(&transport, 44100.0, 64, &mut output_events2)
        .with_params(&param_fn)
        .with_meters(&meter_fn);

    shell.process(&mut buffer2, &events, &mut ctx2);

    let samples = &shell.state_ref().processor().unwrap().samples;
    assert!(!samples.is_empty(), "should have recorded samples");

    // The first sample should NOT be 1.0 - it should be somewhere
    // between 0 and 1 (smoother hasn't reached target yet).
    let first = samples[0];
    let last = samples[samples.len() - 1];

    assert!(
        first < 0.9,
        "First sample {first} is too close to 1.0 - smoother was snapped instead of ramping"
    );
    assert!(
        last > first,
        "Smoother should be ramping up: first={first}, last={last}"
    );
}

/// `StaticShell::reset` owns the params plumbing: it must snap smoothers
/// so the first post-reset block starts at the target instead of ramping
/// from stale pre-reset state.
#[test]
fn static_shell_reset_snaps_smoothers() {
    let params = Arc::new(SmootherParams::new());
    let mut shell = moose_loader::static_shell::StaticShell::<
        SmootherParams,
        Lifecycle<SmootherPlugin>,
    >::from_parts(Arc::clone(&params), None, None);

    let mut smoother = ParamSmoother::default();
    smoother.reset(&params.gain, 44100.0);

    // Target away from both the default and the smoother's current
    // value, then reset.
    params.set_plain(0, 0.75);
    shell.reset(&AudioConfig::new(44100.0, 64));

    let g = smoother.next(&params.gain);
    assert!(
        (g - 0.75).abs() < 1e-3,
        "reset should snap the smoother to its target (0.75); got {g}"
    );
}

/// `HotShell` coverage - needs the fixture dylib, so it lives behind the
/// same `shell` feature as the other dylib-loading tests. Both tests
/// observe the shell's own `Arc<FxParams>` directly: the fixture's
/// `process` never reads the gain param, so any movement of the smoother
/// is the shell's doing.
#[cfg(feature = "shell")]
mod hot_shell {
    use std::path::PathBuf;
    use std::sync::Arc;

    use moose_core::AudioConfig;
    use moose_core::buffer::AudioBuffer;
    use moose_core::events::{Event, EventBody, EventList, TransportInfo};
    use moose_core::plugin::PluginRuntime;
    use moose_core::process::ProcessContext;
    use moose_loader::shell::HotShell;
    use moose_params::{ParamSmoother, Params};
    use reload_fixture_common::FxParams;

    fn dylib_path() -> PathBuf {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop(); // crates/
        path.pop(); // workspace root
        path.push("target");
        path.push("debug");

        #[cfg(target_os = "macos")]
        path.push("libreload_fixture_keep_a.dylib");
        #[cfg(target_os = "linux")]
        path.push("libreload_fixture_keep_a.so");
        #[cfg(target_os = "windows")]
        path.push("reload_fixture_keep_a.dll");

        path
    }

    fn shell_or_skip() -> Option<HotShell<FxParams>> {
        let path = dylib_path();
        if !path.exists() {
            eprintln!("skipping: fixture dylib not found at {}", path.display());
            eprintln!("build it first: cargo build --workspace");
            return None;
        }
        Some(HotShell::new(<FxParams as Params>::new_arc(), path))
    }

    /// Regression for the hot-shell variant of the every-block snap bug:
    /// a `ParamChange` event through `process` must set the smoother's
    /// TARGET and leave the ramp to run, not snap current to target.
    #[test]
    fn hot_shell_process_does_not_snap_smoothers() {
        let Some(mut shell) = shell_or_skip() else {
            return;
        };
        let params = Arc::clone(&shell.params);
        shell.reset(&AudioConfig::new(44100.0, 64));

        // Pin the smoother at 0.0, then jump the target to 1.0 via a
        // process-delivered event.
        params.set_plain(0, 0.0);
        params.snap_smoothers();
        let mut smoother = ParamSmoother::default();
        smoother.reset(&params.gain, 44100.0);

        let mut events = EventList::default();
        events.push(Event::new(0, EventBody::ParamChange { id: 0, value: 1.0 }));

        let input = vec![1.0f32; 64];
        let mut output = vec![0.0f32; 64];
        let inputs: Vec<&[f32]> = vec![&input];
        let mut outputs: Vec<&mut [f32]> = vec![&mut output];
        // SAFETY: `inputs` and `outputs` are disjoint slices of length 64 outliving `buffer`.
        let mut buffer = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 64) };

        let transport = TransportInfo::default();
        let mut output_events = EventList::default();
        let param_fn = |_: u32| 0.0;
        let meter_fn = |_: u32, _: f32| {};
        let mut ctx = ProcessContext::new(&transport, 44100.0, 64, &mut output_events)
            .with_params(&param_fn)
            .with_meters(&meter_fn);

        shell.process(&mut buffer, &events, &mut ctx);

        // One post-block read: a ramp from 0.0 with exp(50ms) at 44.1kHz
        // has barely moved; a snap would return exactly 1.0.
        let g = smoother.next(&params.gain);
        assert!(
            g < 0.9,
            "process snapped the smoother instead of ramping; got {g}"
        );
    }

    /// `HotShell::reset` owns the same params plumbing as the static
    /// shell: snap on reset, before the loader lock is even attempted.
    #[test]
    fn hot_shell_reset_snaps_smoothers() {
        let Some(mut shell) = shell_or_skip() else {
            return;
        };
        let params = Arc::clone(&shell.params);
        let mut smoother = ParamSmoother::default();
        smoother.reset(&params.gain, 44100.0);

        params.set_plain(0, 0.75);
        shell.reset(&AudioConfig::new(44100.0, 64));

        let g = smoother.next(&params.gain);
        assert!(
            (g - 0.75).abs() < 1e-3,
            "reset should snap the smoother to its target (0.75); got {g}"
        );
    }
}

mod extension_export {
    use super::*;
    use moose_core::export::{CustomClapExtension, PluginExport};
    type Sample = f32;

    struct ExtensionLogic;
    #[derive(Default)]
    struct ExtensionState(u32);
    static TABLE: u32 = 42;

    impl Plugin for ExtensionLogic {
        type Shared = SmootherParams;
        type MainThread = ();
        type Processor = ExtensionState;

        fn main_thread(_: &Arc<SmootherParams>) {}

        fn activate(
            _: &SmootherParams,
            _: &AudioConfig,
            _: &InitContext,
        ) -> Result<ExtensionState, PreparationError> {
            Ok(ExtensionState::default())
        }

        fn clap_extension(id: &std::ffi::CStr) -> Option<CustomClapExtension> {
            (id == c"test.extension").then(|| {
                // SAFETY: the test uses the static table's u32 ABI.
                unsafe { CustomClapExtension::from_static(&TABLE) }
            })
        }
        fn process(
            _: &mut ExtensionState,
            _: &SmootherParams,
            _: &mut AudioBuffer,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }
        fn editor(_: Arc<SmootherParams>) -> Box<dyn moose::prelude::Editor> {
            Box::new(NoEditor)
        }
    }
    moose_loader::export_static! {
        params: SmootherParams,
        info: unreachable!(),
        logic: Lifecycle<ExtensionLogic>,
    }

    #[test]
    fn generated_export_forwards_extension_and_state() {
        let mut instance = __HotShellWrapper::create();
        instance
            .prepare(&PreparationConfig::new(
                AudioConfig::new(44100.0, 64),
                PreparationFrameBound::ExplicitDriver,
            ))
            .unwrap();
        assert_eq!(
            __HotShellWrapper::clap_extension(c"test.extension")
                .unwrap()
                .as_ptr(),
            (&raw const TABLE).cast()
        );
        assert!(__HotShellWrapper::clap_extension(c"unknown").is_none());
        assert!(instance.with_dsp_state(&mut |state| {
            state
                .downcast_mut::<moose::ProcessorSlot<ExtensionState>>()
                .unwrap()
                .processor_mut()
                .unwrap()
                .0 = 7;
        }));
        assert!(instance.with_dsp_state(&mut |state| assert_eq!(
            state
                .downcast_ref::<moose::ProcessorSlot<ExtensionState>>()
                .unwrap()
                .processor()
                .unwrap()
                .0,
            7
        )));
    }
}

/// GAP-1/GAP-2 through a real export entry point: the wrapper's
/// `create_for` context reaches `Plugin::activate` via the static shell,
/// and `prepare`'s host overrides it (VST3 learns the name late).
mod host_identity_export {
    use super::*;
    use moose_core::export::PluginExport;
    use moose_core::info::{HostFormat, HostIdentity};
    use moose_core::main_thread::ProcessWaker;
    use moose_core::tasks::InstanceContext;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    type Sample = f32;

    static SEEN: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());
    static WAKES: AtomicU32 = AtomicU32::new(0);

    struct HostLogic;

    impl Plugin for HostLogic {
        type Shared = SmootherParams;
        type MainThread = ();
        type Processor = ();

        fn main_thread(_: &Arc<SmootherParams>) {}

        fn activate(
            _: &SmootherParams,
            _: &AudioConfig,
            cx: &InitContext,
        ) -> Result<(), PreparationError> {
            SEEN.lock()
                .unwrap()
                .push(cx.host().and_then(|h| h.name.as_deref().map(str::to_owned)));
            if let Some(waker) = cx.process_waker() {
                waker.wake();
            }
            Ok(())
        }

        fn process(
            (): &mut (),
            _: &SmootherParams,
            _: &mut AudioBuffer,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }
        fn editor(_: Arc<SmootherParams>) -> Box<dyn moose::prelude::Editor> {
            Box::new(NoEditor)
        }
    }
    moose_loader::export_static! {
        params: SmootherParams,
        info: unreachable!(),
        logic: Lifecycle<HostLogic>,
    }

    #[test]
    fn create_for_context_and_prepare_host_reach_activate() {
        let identity = HostIdentity::new(HostFormat::Clap).with_name("Probe Host");
        let mut instance = __HotShellWrapper::create_for(
            InstanceContext::new(identity.clone()).with_process_waker(ProcessWaker::new(|| {
                WAKES.fetch_add(1, Ordering::SeqCst);
            })),
        );
        let config = || {
            PreparationConfig::new(
                AudioConfig::new(48000.0, 64),
                PreparationFrameBound::ExplicitDriver,
            )
        };
        instance.prepare(&config()).unwrap();
        assert_eq!(*SEEN.lock().unwrap(), vec![Some("Probe Host".into())]);
        assert_eq!(
            WAKES.load(Ordering::SeqCst),
            1,
            "the context's waker reaches activate"
        );
        // A host learned only at prepare (VST3 names the host late) reaches
        // the activation it precedes.
        let mut late = __HotShellWrapper::create();
        late.prepare(
            &config().with_host(HostIdentity::new(HostFormat::Vst3).with_name("Late Name")),
        )
        .unwrap();
        assert_eq!(SEEN.lock().unwrap().last(), Some(&Some("Late Name".into())));
        // Without a wrapper context or a prepare host the shell stays hostless.
        let mut bare = __HotShellWrapper::create();
        bare.prepare(&config()).unwrap();
        assert_eq!(SEEN.lock().unwrap().last(), Some(&None));
    }
}
