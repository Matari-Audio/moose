//! Deterministic live-DAW VST3 protocol conformance tests.
//!
//! Exercises the real `Vst3Instance<P>` + `Component` + `Factory` stack across
//! four real-world host behaviors:
//! 1. Strict stereo-only / prefix-arrangement hosts loading multi-out and
//!    optional-sidechain plugins (`setBusArrangements`, `getBusArrangement`,
//!    `activateBus`, and `process` with omitted aux bus buffers).
//! 2. Repeated factory / metadata / CID queries with `IPluginCompatibility`
//!    (ensuring deterministic class IDs and zero cross-query state drift).
//! 3. DAW scanner probes (`initialize` -> query buses/params/units ->
//!    `terminate` -> drop without `setupProcessing` or `setActive`).
//! 4. Instrument and effect audio rendering across `silenceFlags`, skipped
//!    `setProcessing(true)`, and deactivate/reactivate reconfiguration cycles.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use moose_core::buffer::AudioBuffer;
use moose_core::bus::{BusLayout, ChannelConfig};
use moose_core::bus_routing::{BusActivation, BusRouting};
use moose_core::config::AudioConfig;
use moose_core::events::{EventBody, EventList};
use moose_core::export::PluginExport;
use moose_core::info::{HostIdentity, PluginCategory, PluginInfo};
use moose_core::meters::MeterStore;
use moose_core::plugin::PluginRuntime;
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::snapshot::SnapshotSlot;
use moose_core::state::resolve_vst3_cid;
use moose_params::sample::Float;
use moose_test_fixtures::host_value_fixture::{TestParams, TestPlugin};
use vst3::Steinberg::Vst::BusDirections_::{kInput, kOutput};
use vst3::Steinberg::Vst::BusInfo_::BusFlags_::kDefaultActive;
use vst3::Steinberg::Vst::BusTypes_::{kAux, kMain};
use vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOnEvent;
use vst3::Steinberg::Vst::MediaTypes_::{kAudio, kEvent};
use vst3::Steinberg::Vst::SymbolicSampleSizes_::{kSample32, kSample64};
use vst3::Steinberg::Vst::{
    AudioBusBuffers, BusInfo, Event, IAudioProcessor, IAudioProcessorTrait, IComponent,
    IComponentTrait, IEditController, IEditControllerTrait, IEventList, IEventListTrait,
    IHostApplication, IHostApplicationTrait, IUnitInfo, IUnitInfoTrait, NoteOnEvent, ParameterInfo,
    ProcessData, ProcessSetup, SpeakerArrangement, String128, UnitInfo,
};
use vst3::Steinberg::{
    FUnknown, IBStream, IBStreamTrait, IPluginBase, IPluginBaseTrait, IPluginCompatibility,
    IPluginCompatibilityTrait, IPluginFactory2, IPluginFactory2Trait, IPluginFactory3,
    IPluginFactory3Trait, IPluginFactoryTrait, PClassInfo, PClassInfo2, PClassInfoW, PFactoryInfo,
    int32, int64, kInvalidArgument, kNotImplemented, kResultFalse, kResultOk, tresult,
};
use vst3::com_scrape_types::Interface;
use vst3::{Class, ComPtr, ComWrapper};

use super::component::{Component, Host};
use super::factory::{compatibility_cid, new_test_factory};
use super::{FACTORY_LATCH, Registration, utf16_from, utf16_into};
use crate::backend::{ParamDescriptor, PluginDescriptor, Vst3Backend, Vst3FactoryBackend};
use crate::instance::Vst3Instance;
use crate::lifecycle::{
    descriptor_bus_kinds, layout_bus_channels, match_bus_layout_perbus, vst3_topology_consistent,
};
use crate::registration::max_layout_channels;

const K_MONO: SpeakerArrangement = 1 << 19;
const K_STEREO: SpeakerArrangement = 0b11;

struct RealFactory<P: PluginExport>(PhantomData<fn() -> P>);

impl<P: PluginExport> Vst3FactoryBackend for RealFactory<P> {
    fn create(&self, host: &HostIdentity) -> Option<Box<dyn Vst3Backend>> {
        Vst3Instance::<P>::create(host.clone()).map(|inst| Box::new(inst) as Box<dyn Vst3Backend>)
    }

    fn layout_bus_channels(&self, layout_index: u32, is_output: bool, bus_index: u32) -> u32 {
        layout_bus_channels::<P>(layout_index, is_output, bus_index)
    }

    fn match_bus_layout_perbus(&self, in_channels: &[u32], out_channels: &[u32]) -> Option<u32> {
        match_bus_layout_perbus::<P>(in_channels, out_channels)
    }
}

fn registration_for<P: PluginExport>() -> &'static Registration {
    let layouts = P::bus_layouts();
    assert!(
        vst3_topology_consistent(&layouts),
        "test plugin bus layouts must pass VST3 topology validation"
    );
    let info = P::info();
    let (input_bus_kinds, output_bus_kinds) = descriptor_bus_kinds::<P>();
    let (max_inputs, max_outputs) = max_layout_channels(&layouts);
    let num_inputs = layouts.first().map_or(0, BusLayout::total_input_channels);
    let num_outputs = layouts.first().map_or(0, BusLayout::total_output_channels);
    let params = P::param_infos_static()
        .iter()
        .map(|pi| ParamDescriptor {
            id: pi.id,
            name: pi.name.to_owned(),
            short_name: pi.short_name.to_owned(),
            units: pi.unit.as_str().to_owned(),
            default_normalized: pi.range.normalize(pi.default_plain),
            step_count: pi.range.step_count().map_or(0, |n| n.get() as i32),
            flags: 1,
            group: pi.group.to_owned(),
        })
        .collect();
    let desc = PluginDescriptor {
        name: info.name.to_owned(),
        vendor: info.vendor.to_owned(),
        url: info.url.to_owned(),
        email: String::new(),
        version: info.version.to_owned(),
        cid: resolve_vst3_cid(P::vst3_class_id(), info.vst3_id),
        category: String::from("Audio Module Class"),
        subcategories: match info.category {
            PluginCategory::Instrument => String::from("Instrument|Synth"),
            _ => String::from("Fx"),
        },
        num_inputs,
        num_outputs,
        input_bus_kinds,
        output_bus_kinds,
        midi_output_ports: i32::from(info.midi_output_ports),
        midi_input_ports: i32::from(info.midi_input_ports),
        supports_f64: <P as PluginRuntime>::Sample::IS_F64,
        max_inputs,
        max_outputs,
        compatibility_json: P::vst3_compatibility_json().map(str::to_owned),
    };
    Box::leak(Box::new(Registration {
        desc,
        factory: Box::new(RealFactory::<P>(PhantomData)),
        params,
    }))
}

fn component_for<P: PluginExport>() -> ComWrapper<Component> {
    let reg = registration_for::<P>();
    ComWrapper::new(Component {
        host: Host::new(reg, None, Some("ConformanceHost")).expect("create component"),
    })
}

struct HostApp(&'static str);

impl Class for HostApp {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApp {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        // SAFETY: `name` is the caller's writable `String128` out-buffer.
        if let Some(dst) = unsafe { name.as_mut() } {
            utf16_into(dst, self.0);
            kResultOk
        } else {
            kInvalidArgument
        }
    }

    unsafe fn createInstance(
        &self,
        _cid: *mut [i8; 16],
        _iid: *mut [i8; 16],
        _obj: *mut *mut c_void,
    ) -> tresult {
        kNotImplemented
    }
}

struct CaptureStream(Mutex<Vec<u8>>);

impl Class for CaptureStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for CaptureStream {
    unsafe fn read(&self, _buf: *mut c_void, _n: int32, _read: *mut int32) -> tresult {
        kNotImplemented
    }

    unsafe fn write(&self, buf: *mut c_void, n: int32, written: *mut int32) -> tresult {
        if buf.is_null() || n < 0 {
            return kInvalidArgument;
        }
        // SAFETY: `buf` is non-null and readable for `n` bytes per `IBStream::write`.
        let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), n as usize) };
        self.0.lock().unwrap().extend_from_slice(bytes);
        if !written.is_null() {
            // SAFETY: `written` is non-null and writable per `IBStream::write`.
            unsafe { *written = n };
        }
        kResultOk
    }

    unsafe fn seek(&self, _pos: int64, _mode: int32, _result: *mut int64) -> tresult {
        kNotImplemented
    }

    unsafe fn tell(&self, _pos: *mut int64) -> tresult {
        kNotImplemented
    }
}

struct HostEventList(Vec<Event>);

impl Class for HostEventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for HostEventList {
    unsafe fn getEventCount(&self) -> int32 {
        self.0.len() as int32
    }

    unsafe fn getEvent(&self, index: int32, out: *mut Event) -> tresult {
        match self.0.get(index as usize) {
            Some(ev) if !out.is_null() => {
                // SAFETY: `out` is non-null and writable per `IEventList::getEvent`.
                unsafe { out.write(*ev) };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn addEvent(&self, _e: *mut Event) -> tresult {
        kResultFalse
    }
}

// ---------------------------------------------------------------------------
// 1. Strict stereo-only / prefix-arrangement multi-out & sidechain conformance
// ---------------------------------------------------------------------------

static LAST_MULTI_OUT_ROUTING: Mutex<Option<BusRouting>> = Mutex::new(None);
static LAST_MULTI_OUT_CHANNELS: AtomicUsize = AtomicUsize::new(0);

/// 16-bus stereo multi-out instrument declaring both a 16-out and a stereo-only
/// enabled-mask layout (matching real multi-out sampler topology).
struct MultiOutSampler {
    inner: TestPlugin,
}

impl PluginExport for MultiOutSampler {
    type Params = TestParams;
    fn create() -> Self {
        Self {
            inner: TestPlugin::create(),
        }
    }
    fn params(&self) -> &TestParams {
        self.inner.params()
    }
    fn params_arc(&self) -> Arc<TestParams> {
        self.inner.params_arc()
    }
    fn meter_store(&self) -> Arc<MeterStore> {
        self.inner.meter_store()
    }
    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        self.inner.snapshot_slot()
    }
}

impl PluginRuntime for MultiOutSampler {
    type Sample = f32;
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.name = "Multi-Out Sampler Fixture";
        info.vendor = "Matari Test";
        info.url = "https://example.invalid";
        info.version = "1.0.0";
        info.clap_id = "com.example.multi-out-sampler";
        info.vst3_id = "com.example.multi-out-sampler";
        info.category = PluginCategory::Instrument;
        info.accepts_midi_in = true;
        info.midi_input_ports = 1;
        info
    }
    fn bus_layouts() -> Vec<BusLayout> {
        let build = |enabled_pairs: usize, name: &'static str| {
            let mut layout = BusLayout::new().with_name(name);
            for i in 0..16 {
                layout =
                    layout.with_output(if i == 0 { "Main" } else { "Aux" }, ChannelConfig::Stereo);
            }
            for (i, bus) in layout.outputs.iter_mut().enumerate() {
                bus.enabled = i < enabled_pairs;
            }
            layout
        };
        vec![build(16, "Multi-Out (16 Stereo)"), build(1, "Stereo")]
    }
    fn reset(&mut self, _: &AudioConfig) {}
    fn process(
        &mut self,
        buffer: &mut AudioBuffer,
        _: &EventList,
        ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        *LAST_MULTI_OUT_ROUTING.lock().unwrap() = Some(ctx.bus_routing);
        LAST_MULTI_OUT_CHANNELS.store(buffer.num_output_channels(), Ordering::SeqCst);
        // Deliberately write across EVERY declared output channel (including
        // inactive aux buses) to verify inactive aux slots land in discard
        // scratch with zero panics or OOB writes while main bus reaches host.
        for ch in 0..buffer.num_output_channels() {
            let value = if ch < 2 { 0.35 } else { 0.99 };
            buffer.output(ch).fill(value);
        }
        ProcessStatus::Normal
    }
}

#[test]
fn strict_stereo_host_runs_16_bus_multi_out_plugin_with_only_main_bus() {
    let com = component_for::<MultiOutSampler>();
    // SAFETY: `com` is live and owned by this test.
    unsafe {
        assert_eq!(com.initialize(std::ptr::null_mut()), kResultOk);
        assert_eq!(com.getBusCount(kAudio as i32, kInput as i32), 0);
        assert_eq!(com.getBusCount(kAudio as i32, kOutput as i32), 16);

        // Bus 0 is Main + kDefaultActive; buses 1..16 are Aux + inactive by default.
        for b in 0..16 {
            let mut info: BusInfo = std::mem::zeroed();
            assert_eq!(
                com.getBusInfo(kAudio as i32, kOutput as i32, b, &raw mut info),
                kResultOk
            );
            assert_eq!(info.channelCount, 2);
            if b == 0 {
                assert_eq!(info.busType, kMain as i32);
                assert_eq!(info.flags, kDefaultActive as u32);
            } else {
                assert_eq!(info.busType, kAux as i32);
                assert_eq!(info.flags, 0);
            }
        }

        // First activate aux bus 1, then negotiate a stereo-only main arrangement
        // (simulating a strict host that only passes `[kStereo]` with `num_outs == 1`).
        assert_eq!(
            com.activateBus(kAudio as i32, kOutput as i32, 1, 1),
            kResultOk
        );
        let mut stereo_only = [K_STEREO];
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, stereo_only.as_mut_ptr(), 1),
            kResultOk,
            "strict stereo-only host must be accepted when omitted buses are optional kAux"
        );

        // Also accept explicit `kEmpty` (0) on aux buses 1..15.
        let mut main_plus_empty = [0u64; 16];
        main_plus_empty[0] = K_STEREO;
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, main_plus_empty.as_mut_ptr(), 16),
            kResultOk
        );

        // Strict validation still rejects omitting Main, empty Main, invalid width,
        // non-canonical mask, excess bus counts, or invalid direction on getBusArrangement.
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, std::ptr::null_mut(), 0),
            kResultFalse
        );
        let mut empty_main = [0u64];
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, empty_main.as_mut_ptr(), 1),
            kResultFalse
        );
        let mut mono = [K_MONO];
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, mono.as_mut_ptr(), 1),
            kResultFalse
        );
        let mut too_many = [K_STEREO; 17];
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, too_many.as_mut_ptr(), 17),
            kResultFalse
        );
        let mut non_canonical = [0xFFu64];
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, non_canonical.as_mut_ptr(), 1),
            kResultFalse
        );

        // `getBusArrangement` stays valid for every declared bus 0..16 (`vst3-validator`).
        for b in 0..16 {
            let mut arr: SpeakerArrangement = 0;
            assert_eq!(
                com.getBusArrangement(kOutput as i32, b, &raw mut arr),
                kResultOk
            );
            assert_eq!(arr, K_STEREO);
        }
        let mut arr: SpeakerArrangement = 0;
        assert_eq!(com.getBusArrangement(99, 0, &raw mut arr), kInvalidArgument);
        assert_eq!(
            com.getBusArrangement(kOutput as i32, 16, &raw mut arr),
            kInvalidArgument
        );

        // Activate and render with ONLY 1 output bus (`data.numOutputs == 1`).
        let mut setup = ProcessSetup {
            processMode: 0,
            symbolicSampleSize: kSample32 as i32,
            maxSamplesPerBlock: 32,
            sampleRate: 48_000.0,
        };
        assert_eq!(com.setupProcessing(&raw mut setup), kResultOk);
        assert_eq!(com.setActive(1), kResultOk);
        assert_eq!(com.setProcessing(1), kResultOk);

        let mut left = [0.0f32; 32];
        let mut right = [0.0f32; 32];
        let mut ptrs = [left.as_mut_ptr(), right.as_mut_ptr()];
        let mut out_bus: AudioBusBuffers = std::mem::zeroed();
        out_bus.numChannels = 2;
        out_bus.silenceFlags = 0b11;
        out_bus.__field0.channelBuffers32 = ptrs.as_mut_ptr();

        let mut data: ProcessData = std::mem::zeroed();
        data.symbolicSampleSize = kSample32 as i32;
        data.numSamples = 32;
        data.numOutputs = 1;
        data.outputs = &raw mut out_bus;

        assert_eq!(com.process(&raw mut data), kResultOk);
        assert_eq!(out_bus.silenceFlags, 0, "main output silence flag cleared");
        assert!(left.iter().all(|&s| (s - 0.35).abs() < 1e-6));
        assert!(right.iter().all(|&s| (s - 0.35).abs() < 1e-6));
        assert_eq!(LAST_MULTI_OUT_CHANNELS.load(Ordering::SeqCst), 32);

        let routing = LAST_MULTI_OUT_ROUTING
            .lock()
            .unwrap()
            .expect("routing recorded");
        assert_eq!(
            routing.output(0).unwrap().activation(),
            BusActivation::Active
        );
        for b in 1..16 {
            assert_eq!(
                routing.output(b).unwrap().activation(),
                BusActivation::Inactive,
                "omitted aux output {b} must be inactive"
            );
        }

        assert_eq!(com.setProcessing(0), kResultOk);
        assert_eq!(com.setActive(0), kResultOk);
        assert_eq!(com.terminate(), kResultOk);
    }
}

/// Multi-layout plugin declaring both 16-out stereo and shorter 1-out stereo /
/// 1-out mono fallback layouts (differing trailing aux bus counts).
struct MixedCountMultiOut {
    inner: TestPlugin,
}

impl PluginExport for MixedCountMultiOut {
    type Params = TestParams;
    fn create() -> Self {
        Self {
            inner: TestPlugin::create(),
        }
    }
    fn params(&self) -> &TestParams {
        self.inner.params()
    }
    fn params_arc(&self) -> Arc<TestParams> {
        self.inner.params_arc()
    }
    fn meter_store(&self) -> Arc<MeterStore> {
        self.inner.meter_store()
    }
    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        self.inner.snapshot_slot()
    }
}

impl PluginRuntime for MixedCountMultiOut {
    type Sample = f32;
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.name = "Mixed-Count Multi-Out Fixture";
        info.vendor = "Matari Test";
        info.url = "https://example.invalid";
        info.version = "1.0.0";
        info.clap_id = "com.example.mixed-count-multi-out";
        info.vst3_id = "com.example.mixed-count-multi-out";
        info.category = PluginCategory::Instrument;
        info
    }
    fn bus_layouts() -> Vec<BusLayout> {
        let mut full = BusLayout::new().with_name("16 Stereo");
        for i in 0..16 {
            full = full.with_output(if i == 0 { "Main" } else { "Aux" }, ChannelConfig::Stereo);
        }
        vec![
            full,
            BusLayout::new()
                .with_name("Stereo")
                .with_output("Main", ChannelConfig::Stereo),
            BusLayout::new()
                .with_name("Mono")
                .with_output("Main", ChannelConfig::Mono),
        ]
    }
    fn reset(&mut self, _: &AudioConfig) {}
    fn process(
        &mut self,
        buffer: &mut AudioBuffer,
        _: &EventList,
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        buffer.output(0).fill(0.5);
        ProcessStatus::Normal
    }
}

#[test]
fn mixed_aux_count_layouts_negotiate_mono_fallback_and_preserve_aux_arrangements() {
    let com = component_for::<MixedCountMultiOut>();
    // SAFETY: `com` is live and owned by this test.
    unsafe {
        assert_eq!(com.initialize(std::ptr::null_mut()), kResultOk);
        assert_eq!(com.getBusCount(kAudio as i32, kOutput as i32), 16);

        let mut mono = [K_MONO];
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, mono.as_mut_ptr(), 1),
            kResultOk
        );
        // Main bus reports mono; aux buses still report valid canonical stereo
        // so VST3 validator BusConsistencyTest never sees channelCount == 0.
        let mut arr: SpeakerArrangement = 0;
        assert_eq!(
            com.getBusArrangement(kOutput as i32, 0, &raw mut arr),
            kResultOk
        );
        assert_eq!(arr, K_MONO);
        assert_eq!(
            com.getBusArrangement(kOutput as i32, 1, &raw mut arr),
            kResultOk
        );
        assert_eq!(arr, K_STEREO);

        let mut setup = ProcessSetup {
            processMode: 0,
            symbolicSampleSize: kSample32 as i32,
            maxSamplesPerBlock: 16,
            sampleRate: 48_000.0,
        };
        assert_eq!(com.setupProcessing(&raw mut setup), kResultOk);
        assert_eq!(com.setActive(1), kResultOk);

        let mut ch0 = [0.0f32; 16];
        let mut ptrs = [ch0.as_mut_ptr()];
        let mut out_bus: AudioBusBuffers = std::mem::zeroed();
        out_bus.numChannels = 1;
        out_bus.silenceFlags = 1;
        out_bus.__field0.channelBuffers32 = ptrs.as_mut_ptr();
        let mut data: ProcessData = std::mem::zeroed();
        data.symbolicSampleSize = kSample32 as i32;
        data.numSamples = 16;
        data.numOutputs = 1;
        data.outputs = &raw mut out_bus;

        assert_eq!(com.process(&raw mut data), kResultOk);
        assert_eq!(out_bus.silenceFlags, 0);
        assert!(ch0.iter().all(|&s| (s - 0.5).abs() < 1e-6));

        assert_eq!(com.setActive(0), kResultOk);
        assert_eq!(com.terminate(), kResultOk);
    }
}

/// Effect with an optional stereo sidechain input bus.
struct SidechainEffect {
    inner: TestPlugin,
}

impl PluginExport for SidechainEffect {
    type Params = TestParams;
    fn create() -> Self {
        Self {
            inner: TestPlugin::create(),
        }
    }
    fn params(&self) -> &TestParams {
        self.inner.params()
    }
    fn params_arc(&self) -> Arc<TestParams> {
        self.inner.params_arc()
    }
    fn meter_store(&self) -> Arc<MeterStore> {
        self.inner.meter_store()
    }
    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        self.inner.snapshot_slot()
    }
}

impl PluginRuntime for SidechainEffect {
    type Sample = f32;
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.name = "Sidechain Effect Fixture";
        info.vendor = "Matari Test";
        info.url = "https://example.invalid";
        info.version = "1.0.0";
        info.clap_id = "com.example.sidechain-effect";
        info.vst3_id = "com.example.sidechain-effect";
        info.category = PluginCategory::Effect;
        info
    }
    fn bus_layouts() -> Vec<BusLayout> {
        vec![
            BusLayout::stereo().with_optional_sidechain_input(
                "Sidechain",
                ChannelConfig::Stereo,
                false,
            ),
            BusLayout::mono().with_optional_sidechain_input(
                "Sidechain",
                ChannelConfig::Stereo,
                false,
            ),
        ]
    }
    fn reset(&mut self, _: &AudioConfig) {}
    fn process(
        &mut self,
        buffer: &mut AudioBuffer,
        _: &EventList,
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        for ch in 0..buffer.num_output_channels() {
            let (inp, out) = buffer.io(ch);
            for (dst, &src) in out.iter_mut().zip(inp) {
                *dst = src * 0.5;
            }
        }
        ProcessStatus::Normal
    }
}

#[test]
fn sidechain_effect_accepts_main_only_and_empty_sidechain_arrangements() {
    let com = component_for::<SidechainEffect>();
    // SAFETY: `com` is live and owned by this test.
    unsafe {
        assert_eq!(com.initialize(std::ptr::null_mut()), kResultOk);
        assert_eq!(com.getBusCount(kAudio as i32, kInput as i32), 2);
        assert_eq!(com.getBusCount(kAudio as i32, kOutput as i32), 1);

        let mut main_in = [K_STEREO];
        let mut main_out = [K_STEREO];
        assert_eq!(
            com.setBusArrangements(main_in.as_mut_ptr(), 1, main_out.as_mut_ptr(), 1),
            kResultOk
        );

        let mut empty_sc = [K_STEREO, 0];
        assert_eq!(
            com.setBusArrangements(empty_sc.as_mut_ptr(), 2, main_out.as_mut_ptr(), 1),
            kResultOk
        );

        // Omitting the Main input bus is still rejected.
        assert_eq!(
            com.setBusArrangements(std::ptr::null_mut(), 0, main_out.as_mut_ptr(), 1),
            kResultFalse
        );

        assert_eq!(com.terminate(), kResultOk);
    }
}

// ---------------------------------------------------------------------------
// 2 & 3. Dual-format CID/factory determinism & DAW scanner probe conformance
// ---------------------------------------------------------------------------

static PROBE_LIVE_INSTANCES: AtomicUsize = AtomicUsize::new(0);

struct ScannerProbePlugin {
    inner: TestPlugin,
}

impl Drop for ScannerProbePlugin {
    fn drop(&mut self) {
        PROBE_LIVE_INSTANCES.fetch_sub(1, Ordering::SeqCst);
    }
}

impl PluginExport for ScannerProbePlugin {
    type Params = TestParams;
    fn create() -> Self {
        PROBE_LIVE_INSTANCES.fetch_add(1, Ordering::SeqCst);
        Self {
            inner: TestPlugin::create(),
        }
    }
    fn params(&self) -> &TestParams {
        self.inner.params()
    }
    fn params_arc(&self) -> Arc<TestParams> {
        self.inner.params_arc()
    }
    fn meter_store(&self) -> Arc<MeterStore> {
        self.inner.meter_store()
    }
    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        self.inner.snapshot_slot()
    }
    fn vst3_compatibility_json() -> Option<&'static str> {
        Some(r#"[{"New":"4D6F6F73655363616E50726F62653031","Old":[]}]"#)
    }
}

impl PluginRuntime for ScannerProbePlugin {
    type Sample = f32;
    fn vst3_class_id() -> Option<[u8; 16]> {
        Some(*b"MooseScanProbe01")
    }
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.name = "Scanner Probe Fixture";
        info.vendor = "Matari Test";
        info.url = "https://example.invalid";
        info.version = "2.3.4";
        info.clap_id = "com.example.scanner-probe";
        info.vst3_id = "com.example.scanner-probe";
        info.category = PluginCategory::Effect;
        info.accepts_midi_in = true;
        info.midi_input_ports = 1;
        info
    }
    fn bus_layouts() -> Vec<BusLayout> {
        vec![
            BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo),
            BusLayout::mono().with_sidechain_input("Sidechain", ChannelConfig::Stereo),
        ]
    }
    fn reset(&mut self, _: &AudioConfig) {}
    fn process(
        &mut self,
        _: &mut AudioBuffer,
        _: &EventList,
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        ProcessStatus::Normal
    }
}

#[test]
fn factory_cid_and_metadata_stay_deterministic_across_repeated_scans() {
    let reg = registration_for::<ScannerProbePlugin>();
    let expected_cid = resolve_vst3_cid(Some(*b"MooseScanProbe01"), "com.example.scanner-probe");
    assert_eq!(expected_cid, *b"MooseScanProbe01");
    let expected_compat_cid = compatibility_cid(expected_cid);
    assert_ne!(expected_cid, expected_compat_cid);

    let mut seen_cids = Vec::new();
    for _ in 0..3 {
        let factory = new_test_factory(reg);
        let f1 = factory.as_com_ref::<IPluginFactory2>().unwrap();
        let f3 = factory.as_com_ref::<IPluginFactory3>().unwrap();
        // SAFETY: `f1` and `f3` are live test factory interfaces; all out structs are local.
        unsafe {
            let mut fi: PFactoryInfo = std::mem::zeroed();
            assert_eq!(f1.getFactoryInfo(&raw mut fi), kResultOk);
            assert_eq!(f1.countClasses(), 2);

            let mut c0: PClassInfo = std::mem::zeroed();
            let mut c0_2: PClassInfo2 = std::mem::zeroed();
            let mut c0_w: PClassInfoW = std::mem::zeroed();
            assert_eq!(f1.getClassInfo(0, &raw mut c0), kResultOk);
            assert_eq!(f1.getClassInfo2(0, &raw mut c0_2), kResultOk);
            assert_eq!(f3.getClassInfoUnicode(0, &raw mut c0_w), kResultOk);
            let cid0 = c0.cid.map(|b| b as u8);
            assert_eq!(cid0, expected_cid);
            assert_eq!(c0_2.cid.map(|b| b as u8), expected_cid);
            assert_eq!(c0_w.cid.map(|b| b as u8), expected_cid);
            assert_eq!(
                utf16_from(c0_w.name.as_ptr(), c0_w.name.len()),
                "Scanner Probe Fixture"
            );
            seen_cids.push(cid0);

            // Class 1 is the non-colliding `IPluginCompatibility` sibling.
            let mut c1: PClassInfo2 = std::mem::zeroed();
            assert_eq!(f1.getClassInfo2(1, &raw mut c1), kResultOk);
            assert_eq!(c1.cid.map(|b| b as u8), expected_compat_cid);
            let mut raw_compat: *mut c_void = std::ptr::null_mut();
            assert_eq!(
                f1.createInstance(
                    c1.cid.as_ptr(),
                    IPluginCompatibility::IID.as_ptr().cast(),
                    &raw mut raw_compat,
                ),
                kResultOk
            );
            let compat = ComPtr::<IPluginCompatibility>::from_raw(raw_compat.cast()).unwrap();
            let stream = ComWrapper::new(CaptureStream(Mutex::new(Vec::new())));
            assert_eq!(
                compat.getCompatibilityJSON(stream.as_com_ref::<IBStream>().unwrap().as_ptr()),
                kResultOk
            );
            assert_eq!(
                String::from_utf8(stream.0.lock().unwrap().clone()).unwrap(),
                ScannerProbePlugin::vst3_compatibility_json().unwrap()
            );
        }
    }
    assert!(seen_cids.iter().all(|&cid| cid == expected_cid));
    assert!(!FACTORY_LATCH.is_failed());
}

#[test]
fn daw_scanner_probe_without_setup_or_activation_tears_down_cleanly() {
    let reg = registration_for::<ScannerProbePlugin>();
    let before = PROBE_LIVE_INSTANCES.load(Ordering::SeqCst);

    for cycle in 0..3 {
        let factory = new_test_factory(reg);
        let f3 = factory.as_com_ref::<IPluginFactory3>().unwrap();
        let app = ComWrapper::new(HostApp("ScannerHost"));
        // SAFETY: All COM interfaces and local out-slots are live for this cycle.
        unsafe {
            if cycle > 0 {
                assert_eq!(
                    f3.setHostContext(app.as_com_ref::<FUnknown>().unwrap().as_ptr()),
                    kResultOk
                );
            }
            let mut c0: PClassInfo2 = std::mem::zeroed();
            assert_eq!(f3.getClassInfo2(0, &raw mut c0), kResultOk);

            let mut obj: *mut c_void = std::ptr::null_mut();
            assert_eq!(
                f3.createInstance(
                    c0.cid.as_ptr(),
                    IComponent::IID.as_ptr().cast(),
                    &raw mut obj,
                ),
                kResultOk
            );
            let comp = ComPtr::<IComponent>::from_raw(obj.cast()).expect("IComponent");
            let base = comp.cast::<IPluginBase>().expect("IPluginBase");
            let proc = comp.cast::<IAudioProcessor>().expect("IAudioProcessor");
            let ctrl = comp.cast::<IEditController>().expect("IEditController");
            let units = comp.cast::<IUnitInfo>().expect("IUnitInfo");

            // Host scanner initializes (with null on cycle 0, HostApp on cycles 1..3),
            // queries buses, arrangements, parameters, and units, then terminates
            // without ever calling setupProcessing / setActive / setProcessing.
            let ctx = if cycle == 0 {
                std::ptr::null_mut()
            } else {
                app.as_com_ref::<FUnknown>().unwrap().as_ptr()
            };
            assert_eq!(base.initialize(ctx), kResultOk);

            let mut ctrl_cid = [0i8; 16];
            assert_eq!(
                comp.getControllerClassId(&raw mut ctrl_cid),
                kNotImplemented
            );

            for (media, dir) in [
                (kAudio as i32, kInput as i32),
                (kAudio as i32, kOutput as i32),
                (kEvent as i32, kInput as i32),
                (kEvent as i32, kOutput as i32),
            ] {
                let count = comp.getBusCount(media, dir);
                for idx in 0..count {
                    let mut info: BusInfo = std::mem::zeroed();
                    assert_eq!(comp.getBusInfo(media, dir, idx, &raw mut info), kResultOk);
                    if media == kAudio as i32 {
                        let mut arr: SpeakerArrangement = 0;
                        assert_eq!(proc.getBusArrangement(dir, idx, &raw mut arr), kResultOk);
                        assert_ne!(arr, 0);
                    }
                }
            }

            let param_count = ctrl.getParameterCount();
            assert!(param_count > 0);
            for idx in 0..param_count {
                let mut pi: ParameterInfo = std::mem::zeroed();
                assert_eq!(ctrl.getParameterInfo(idx, &raw mut pi), kResultOk);
                let norm = ctrl.getParamNormalized(pi.id);
                assert!(norm.is_finite());
            }

            let unit_count = units.getUnitCount();
            assert!(unit_count >= 1);
            for idx in 0..unit_count {
                let mut ui: UnitInfo = std::mem::zeroed();
                assert_eq!(units.getUnitInfo(idx, &raw mut ui), kResultOk);
            }
            assert!(units.getProgramListCount() >= 0);

            // Some scanners also probe stereo main-only bus negotiation during scan.
            let mut stereo = [K_STEREO];
            assert_eq!(
                proc.setBusArrangements(stereo.as_mut_ptr(), 1, stereo.as_mut_ptr(), 1),
                kResultOk
            );

            assert_eq!(base.terminate(), kResultOk);
        }
    }

    assert_eq!(
        PROBE_LIVE_INSTANCES.load(Ordering::SeqCst),
        before,
        "every scanned plugin instance must drop cleanly without leaking"
    );
    assert!(!FACTORY_LATCH.is_failed());
}

// ---------------------------------------------------------------------------
// 4. VST3 audio output / silence-flag / activation conformance (synth + effect)
// ---------------------------------------------------------------------------

static SYNTH_SAW_NOTE_ON: AtomicBool = AtomicBool::new(false);

/// Minimal 0-in / 2-out instrument that emits constant non-zero audio once a
/// MIDI/VST3 `NoteOn` arrives (covering both typed and exact note lanes).
struct ConformanceSynth {
    inner: TestPlugin,
    sounding: bool,
}

impl PluginExport for ConformanceSynth {
    type Params = TestParams;
    fn create() -> Self {
        Self {
            inner: TestPlugin::create(),
            sounding: false,
        }
    }
    fn params(&self) -> &TestParams {
        self.inner.params()
    }
    fn params_arc(&self) -> Arc<TestParams> {
        self.inner.params_arc()
    }
    fn meter_store(&self) -> Arc<MeterStore> {
        self.inner.meter_store()
    }
    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        self.inner.snapshot_slot()
    }
}

impl PluginRuntime for ConformanceSynth {
    type Sample = f64;
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.name = "Conformance Synth Fixture";
        info.vendor = "Matari Test";
        info.url = "https://example.invalid";
        info.version = "1.0.0";
        info.clap_id = "com.example.conformance-synth";
        info.vst3_id = "com.example.conformance-synth";
        info.category = PluginCategory::Instrument;
        info.accepts_midi_in = true;
        info.midi_input_ports = 1;
        info
    }
    fn bus_layouts() -> Vec<BusLayout> {
        BusLayout::stereo_and_mono_output()
    }
    fn reset(&mut self, _: &AudioConfig) {
        self.sounding = false;
    }
    fn process(
        &mut self,
        buffer: &mut AudioBuffer<f64>,
        events: &EventList,
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        for ev in events.iter() {
            if matches!(ev.body, EventBody::NoteOn { .. }) {
                self.sounding = true;
                SYNTH_SAW_NOTE_ON.store(true, Ordering::SeqCst);
            }
        }
        for ex in events.exact_iter() {
            if matches!(
                ex.body(),
                moose_core::events::ExactEventBody::DetailedNote {
                    kind: moose_core::events::ExactNoteKind::On,
                    ..
                }
            ) {
                self.sounding = true;
                SYNTH_SAW_NOTE_ON.store(true, Ordering::SeqCst);
            }
        }
        let sample = if self.sounding { 0.42 } else { 0.0 };
        for ch in 0..buffer.num_output_channels() {
            buffer.output(ch).fill(sample);
        }
        ProcessStatus::Normal
    }
}

#[test]
fn vst3_synth_and_effect_produce_audible_output_across_silence_flags_and_lifecycle_paths() {
    SYNTH_SAW_NOTE_ON.store(false, Ordering::SeqCst);

    // Part A: Instrument in both f32 and f64 with pre-set silenceFlags and
    // host-assigned positive noteId (real-DAW NoteOn event).
    let synth = component_for::<ConformanceSynth>();
    // SAFETY: `synth` is live and all local buffers outlive each COM call.
    unsafe {
        assert_eq!(synth.initialize(std::ptr::null_mut()), kResultOk);
        let mut stereo = [K_STEREO];
        assert_eq!(
            synth.setBusArrangements(std::ptr::null_mut(), 0, stereo.as_mut_ptr(), 1),
            kResultOk
        );

        let mut note_on: Event = std::mem::zeroed();
        note_on.sampleOffset = 0;
        note_on.r#type = kNoteOnEvent as u16;
        note_on.__field0.noteOn = NoteOnEvent {
            channel: 0,
            pitch: 60,
            tuning: 0.0,
            velocity: 0.8,
            length: 480,
            noteId: 101,
        };
        let events = ComWrapper::new(HostEventList(vec![note_on]));

        // 32-bit host wire (widening to plugin's f64 Sample) without setProcessing(1).
        let mut setup32 = ProcessSetup {
            processMode: 0,
            symbolicSampleSize: kSample32 as i32,
            maxSamplesPerBlock: 32,
            sampleRate: 48_000.0,
        };
        assert_eq!(synth.setupProcessing(&raw mut setup32), kResultOk);
        assert_eq!(synth.setActive(1), kResultOk);

        let mut l32 = [0.0f32; 32];
        let mut r32 = [0.0f32; 32];
        let mut ptrs32 = [l32.as_mut_ptr(), r32.as_mut_ptr()];
        let mut out32: AudioBusBuffers = std::mem::zeroed();
        out32.numChannels = 2;
        out32.silenceFlags = 0b11;
        out32.__field0.channelBuffers32 = ptrs32.as_mut_ptr();
        let mut data32: ProcessData = std::mem::zeroed();
        data32.symbolicSampleSize = kSample32 as i32;
        data32.numSamples = 32;
        data32.numOutputs = 1;
        data32.outputs = &raw mut out32;
        data32.inputEvents = events.as_com_ref::<IEventList>().unwrap().as_ptr();

        assert_eq!(synth.process(&raw mut data32), kResultOk);
        assert!(SYNTH_SAW_NOTE_ON.load(Ordering::SeqCst));
        assert_eq!(out32.silenceFlags, 0);
        assert!(l32.iter().all(|&s| (s - 0.42).abs() < 1e-5));
        assert!(r32.iter().all(|&s| (s - 0.42).abs() < 1e-5));

        // Deactivate -> reconfigure to 64-bit at 96 kHz -> reactivate -> process.
        assert_eq!(synth.setActive(0), kResultOk);
        let mut setup64 = ProcessSetup {
            processMode: 0,
            symbolicSampleSize: kSample64 as i32,
            maxSamplesPerBlock: 32,
            sampleRate: 96_000.0,
        };
        assert_eq!(synth.setupProcessing(&raw mut setup64), kResultOk);
        assert_eq!(synth.setActive(1), kResultOk);
        assert_eq!(synth.setProcessing(1), kResultOk);

        let mut l64 = [0.0f64; 32];
        let mut r64 = [0.0f64; 32];
        let mut ptrs64 = [l64.as_mut_ptr(), r64.as_mut_ptr()];
        let mut out64: AudioBusBuffers = std::mem::zeroed();
        out64.numChannels = 2;
        out64.silenceFlags = 0b11;
        out64.__field0.channelBuffers64 = ptrs64.as_mut_ptr();
        let mut data64: ProcessData = std::mem::zeroed();
        data64.symbolicSampleSize = kSample64 as i32;
        data64.numSamples = 32;
        data64.numOutputs = 1;
        data64.outputs = &raw mut out64;
        data64.inputEvents = events.as_com_ref::<IEventList>().unwrap().as_ptr();

        assert_eq!(synth.process(&raw mut data64), kResultOk);
        assert_eq!(out64.silenceFlags, 0);
        assert!(l64.iter().all(|&s| (s - 0.42).abs() < 1e-9));
        assert!(r64.iter().all(|&s| (s - 0.42).abs() < 1e-9));

        assert_eq!(synth.setProcessing(0), kResultOk);
        assert_eq!(synth.setActive(0), kResultOk);
        assert_eq!(synth.terminate(), kResultOk);
    }

    // Part B: Stereo effect with optional sidechain omitted by host, skipped
    // setProcessing(1), and pre-set silenceFlags on the output bus.
    let fx = component_for::<SidechainEffect>();
    // SAFETY: `fx` is live and all local buffers outlive each COM call.
    unsafe {
        assert_eq!(fx.initialize(std::ptr::null_mut()), kResultOk);
        let mut stereo = [K_STEREO];
        assert_eq!(
            fx.setBusArrangements(stereo.as_mut_ptr(), 1, stereo.as_mut_ptr(), 1),
            kResultOk
        );
        let mut setup = ProcessSetup {
            processMode: 0,
            symbolicSampleSize: kSample32 as i32,
            maxSamplesPerBlock: 16,
            sampleRate: 48_000.0,
        };
        assert_eq!(fx.setupProcessing(&raw mut setup), kResultOk);
        assert_eq!(fx.setActive(1), kResultOk);

        let mut in_l = [0.8f32; 16];
        let mut in_r = [-0.6f32; 16];
        let mut out_l = [0.0f32; 16];
        let mut out_r = [0.0f32; 16];
        let mut in_ptrs = [in_l.as_mut_ptr(), in_r.as_mut_ptr()];
        let mut out_ptrs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
        let mut in_bus: AudioBusBuffers = std::mem::zeroed();
        in_bus.numChannels = 2;
        in_bus.__field0.channelBuffers32 = in_ptrs.as_mut_ptr();
        let mut out_bus: AudioBusBuffers = std::mem::zeroed();
        out_bus.numChannels = 2;
        out_bus.silenceFlags = 0b11;
        out_bus.__field0.channelBuffers32 = out_ptrs.as_mut_ptr();

        let mut data: ProcessData = std::mem::zeroed();
        data.symbolicSampleSize = kSample32 as i32;
        data.numSamples = 16;
        data.numInputs = 1;
        data.inputs = &raw mut in_bus;
        data.numOutputs = 1;
        data.outputs = &raw mut out_bus;

        assert_eq!(fx.process(&raw mut data), kResultOk);
        assert_eq!(out_bus.silenceFlags, 0);
        assert!(out_l.iter().all(|&s| (s - 0.4).abs() < 1e-6));
        assert!(out_r.iter().all(|&s| (s + 0.3).abs() < 1e-6));

        assert_eq!(fx.setActive(0), kResultOk);
        assert_eq!(fx.terminate(), kResultOk);
    }
}
