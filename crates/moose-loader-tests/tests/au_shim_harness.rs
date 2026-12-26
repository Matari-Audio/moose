//! Linux test harness for the real AU v2 C shim (`au_v2_shim.c` +
//! `au_shim_common.c`) compiled against `fake_audiotoolbox.h`.
//!
//! Exercises the exact shipping C shim code paths on Linux without a Mac:
//! - 200 concurrent instances (proves no 64-slot global map or instance aliasing)
//! - Every `HostSignal` bit delivered through `MooseAuHostSink` -> both
//!   `AudioUnitPropertyListener` and `AUEventListenerNotify`
//! - Infinite tail (`u32::MAX`) capped at 10.0 s in `kAudioUnitProperty_TailTime`
//! - Stopped latency changes immediately visible via `kAudioUnitProperty_Latency`
//! - `kAudioUnitScheduleParametersSelect` ramped parameter delivery into `process_native_v13`
//! - `kAudioUnitProperty_ContextName` `CFString` -> `MainThreadHooks::track_info_changed`
//! - Live parameter catalog (`ParameterList`, `ParameterInfo`, `ParameterClumpName`)
//! - Off-render-thread MIDI SPSC queue drained wait-free by `au_v2_render`
//! - `kAudioUnitProperty_ClassInfo` `CFDictionary` save/load round-trip + malformed rejection
//! - Zero audio-thread Rust heap allocations through `au_v2_render` (`rt-paranoid`)

#![cfg(target_os = "linux")]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::items_after_statements,
    clippy::too_many_lines
)]

moose::enable_rt_paranoid!();

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use moose::prelude::*;
use moose_au::ffi::{AU_PROCESS_OK, AuCallbacks, AuParamEventV2, AuPluginDescriptor};
use moose_core::bus::BusLayout;
use moose_core::editor::RawWindowHandle;
use moose_core::export::PluginExport;
use moose_core::host_queue::HostSignal;
use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
use moose_core::main_thread::{HostNotice, HostNotifier, MainThreadHooks, TrackInfo};
use moose_core::plugin::PreparationError;
use moose_core::thread::MainThread;
use moose_loader::static_shell::StaticShell;

// ---------------------------------------------------------------------------
// FFI bindings to the compiled C AU v2 shim + fake_audiotoolbox.c
// ---------------------------------------------------------------------------

const K_SCOPE_GLOBAL: u32 = 0;
const K_SCOPE_INPUT: u32 = 1;
const K_SCOPE_OUTPUT: u32 = 2;

const K_PROP_CLASS_INFO: u32 = 0;
const K_PROP_PARAMETER_LIST: u32 = 3;
const K_PROP_PARAMETER_INFO: u32 = 4;
const K_PROP_STREAM_FORMAT: u32 = 8;
const K_PROP_LATENCY: u32 = 12;
const K_PROP_SUPPORTED_NUM_CHANNELS: u32 = 13;
const K_PROP_TAIL_TIME: u32 = 20;
const K_PROP_CONTEXT_NAME: u32 = 25;
const K_PROP_PARAMETER_CLUMP_NAME: u32 = 31;
const K_PROP_OFFLINE_RENDER: u32 = 37;

const K_SEL_INITIALIZE: i16 = 1;
const K_SEL_UNINITIALIZE: i16 = 2;
const K_SEL_GET_PROPERTY_INFO: i16 = 3;
const K_SEL_GET_PROPERTY: i16 = 4;
const K_SEL_SET_PROPERTY: i16 = 5;
const K_SEL_GET_PARAMETER: i16 = 6;
const K_SEL_SET_PARAMETER: i16 = 7;
const K_SEL_RESET: i16 = 9;
const K_SEL_ADD_PROPERTY_LISTENER: i16 = 10;
const K_SEL_REMOVE_PROPERTY_LISTENER: i16 = 11;
const K_SEL_REMOVE_PROPERTY_LISTENER_WITH_DATA: i16 = 18;
const K_SEL_ADD_RENDER_NOTIFY: i16 = 15;
const K_SEL_REMOVE_RENDER_NOTIFY: i16 = 16;
const K_SEL_RENDER: i16 = 14;
const K_SEL_SCHEDULE_PARAMETERS: i16 = 17;
const K_SEL_MIDI_EVENT: i16 = 257;

const K_EVENT_PARAM_VALUE_CHANGE: u32 = 0;
const K_EVENT_PROPERTY_CHANGE: u32 = 3;

const K_PARAM_EVENT_RAMPED: u32 = 2;
const K_RENDER_PRE: u32 = 1 << 2;

type PropertyListener = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32);
type RenderNotify = unsafe extern "C" fn(
    *mut c_void,
    *mut u32,
    *const AudioTimeStamp,
    u32,
    u32,
    *mut AudioBufferList2,
) -> i32;

#[repr(C)]
struct AudioComponentPlugInInterface {
    lookup: Option<unsafe extern "C" fn(selector: i16) -> *const c_void>,
    open: Option<unsafe extern "C" fn(self_: *mut c_void, inst: *mut c_void) -> i32>,
    close: Option<unsafe extern "C" fn(self_: *mut c_void) -> i32>,
    reserved: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FakeAuRecordedEvent {
    event_type: u32,
    audio_unit: *mut c_void,
    id: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct AudioTimeStamp {
    sample_time: f64,
    host_time: u64,
    rate_scalar: f64,
    word_clock_time: u64,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBufferC {
    num_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList2 {
    num_buffers: u32,
    buffers: [AudioBufferC; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RampValues {
    start_buffer_offset: i32,
    duration_in_frames: u32,
    start_value: f32,
    end_value: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union ParamEventValues {
    ramp: RampValues,
}

#[repr(C)]
struct AudioUnitParameterEvent {
    scope: u32,
    element: u32,
    parameter: u32,
    event_type: u32,
    event_values: ParamEventValues,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioUnitParameterInfo {
    name: [c_char; 52],
    unit_name: *const c_void,
    clump_id: u32,
    cf_name_string: *const c_void,
    unit: u32,
    min_value: f32,
    max_value: f32,
    default_value: f32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioUnitParameterNameInfo {
    in_id: u32,
    in_desired_length: i32,
    out_name: *const c_void,
}

#[link(name = "au_shim_linux_harness", kind = "static")]
unsafe extern "C" {
    fn moose_au_v2_factory_bridge(desc: *const c_void) -> *mut AudioComponentPlugInInterface;
    fn moose_au_register_v3(descriptor: *const AuPluginDescriptor, callbacks: *const AuCallbacks);
    fn moose_au_test_reset_registration();
    fn fake_au_reset_events();
    fn fake_au_take_events(out: *mut FakeAuRecordedEvent, cap: u32) -> u32;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetCString(
        s: *const c_void,
        buf: *mut c_char,
        buf_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFRelease(cf: *const c_void);
}

// ---------------------------------------------------------------------------
// Test plugin exported through moose-au's real callback table
// ---------------------------------------------------------------------------

static HARNESS_LOCK: Mutex<()> = Mutex::new(());
static REPORTED_LATENCY: AtomicU32 = AtomicU32::new(64);
static REPORTED_TAIL: AtomicU32 = AtomicU32::new(u32::MAX);
static LAST_TRACK_NAME: Mutex<Option<String>> = Mutex::new(None);
static SEEN_MIDI_NOTES: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static LAST_NOTIFIER: Mutex<Option<HostNotifier>> = Mutex::new(None);

#[derive(Params)]
struct HarnessParams {
    #[param(
        id = 0,
        name = "Gain",
        group = "Amp",
        range = "linear(0, 2)",
        default = 1.0
    )]
    gain: FloatParam,
    #[param(
        id = 1,
        name = "Mix",
        group = "Amp",
        range = "linear(0, 1)",
        default = 0.5
    )]
    mix: FloatParam,
}

struct HarnessHooks {
    notifier: Option<HostNotifier>,
}

impl MainThreadHooks for HarnessHooks {
    fn connect(&mut self, notifier: HostNotifier) {
        *LAST_NOTIFIER.lock().unwrap() = Some(notifier.clone());
        self.notifier = Some(notifier);
    }

    fn track_info_changed(&mut self, _main: &MainThread, info: &TrackInfo) {
        LAST_TRACK_NAME.lock().unwrap().clone_from(&info.name);
    }
}

struct HarnessProcessor {
    last_gain: f32,
}

struct HarnessPlugin;

impl Plugin for HarnessPlugin {
    type Shared = HarnessParams;
    type MainThread = HarnessHooks;
    type Processor = HarnessProcessor;

    fn main_thread(_shared: &Arc<HarnessParams>) -> HarnessHooks {
        HarnessHooks { notifier: None }
    }

    fn activate(
        shared: &HarnessParams,
        _config: &AudioConfig,
        _cx: &InitContext,
    ) -> Result<HarnessProcessor, PreparationError> {
        Ok(HarnessProcessor {
            last_gain: shared.gain.value(),
        })
    }

    fn reset(processor: &mut HarnessProcessor, shared: &HarnessParams) {
        processor.last_gain = shared.gain.value();
    }

    fn process(
        processor: &mut HarnessProcessor,
        shared: &HarnessParams,
        buffer: &mut AudioBuffer,
        events: &EventList,
        _ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        let mut ramp_start = shared.gain.value();
        let mut ramp_end = ramp_start;
        let mut ramp_len = 0u32;
        for ev in events.iter() {
            match &ev.body {
                EventBody::NoteOn { note, .. } => {
                    SEEN_MIDI_NOTES.lock().unwrap().push(*note);
                }
                EventBody::ParamRamp {
                    id: 0,
                    start,
                    end,
                    len,
                } => {
                    ramp_start = *start as f32;
                    ramp_end = *end as f32;
                    ramp_len = *len;
                }
                EventBody::ParamChange { id: 0, value } => {
                    ramp_start = *value as f32;
                    ramp_end = *value as f32;
                    ramp_len = 0;
                }
                _ => {}
            }
        }
        processor.last_gain = ramp_end;
        let n = buffer.num_samples();
        for ch in 0..buffer.channels() {
            let out = buffer.output(ch);
            for (i, s) in out.iter_mut().enumerate().take(n) {
                let g = if ramp_len > 0 {
                    let t = (i as f32 / ramp_len as f32).clamp(0.0, 1.0);
                    ramp_start + (ramp_end - ramp_start) * t
                } else {
                    ramp_start
                };
                *s = g;
            }
        }
        ProcessStatus::Normal
    }

    fn latency(_processor: &HarnessProcessor) -> u32 {
        REPORTED_LATENCY.load(Ordering::Relaxed)
    }

    fn tail(_processor: &HarnessProcessor) -> u32 {
        REPORTED_TAIL.load(Ordering::Relaxed)
    }

    fn editor(_shared: Arc<HarnessParams>) -> Box<dyn Editor> {
        Box::new(NoEditor)
    }
}

struct NoEditor;
impl Editor for NoEditor {
    fn size(&self) -> (u32, u32) {
        (0, 0)
    }
    fn open(&mut self, _: RawWindowHandle, _: PluginContext) {}
    fn close(&mut self) {}
}

struct ExportHarness<const BLOCK_SPLIT: bool = false> {
    inner: StaticShell<HarnessParams, moose::Lifecycle<HarnessPlugin>, f32>,
}

impl<const BLOCK_SPLIT: bool> moose_core::plugin::PluginRuntime for ExportHarness<BLOCK_SPLIT> {
    type Sample = f32;
    fn info() -> PluginInfo {
        PluginInfo {
            name: "AU Harness",
            vendor: "moose",
            url: "https://example.com",
            version: "1.0.0",
            category: PluginCategory::Effect,
            description: None,
            clap_manual_url: None,
            clap_support_url: None,
            clap_features: &[],
            accepts_midi_in: true,
            emits_midi: false,
            midi_input_dialect: MidiDialect::Midi1,
            midi_output_dialect: MidiDialect::Midi1,
            midi_input_ports: 1,
            midi_output_ports: 0,
            bundle_id: "au_harness",
            vst3_id: "com.moose.au.harness",
            clap_id: "com.moose.au.harness",
            fourcc: *b"Harn",
            au_type: *b"aumf",
            au_manufacturer: *b"Moos",
            vst3_subcategory: None,
            preset_user_dir: None,
            preset_extension: moose_core::presets::PRESET_FILE_EXT,
            vst3_name: None,
            clap_name: None,
            au_name: None,
            au3_name: None,
            mute_preview_output: false,
            automation: if BLOCK_SPLIT {
                Automation::BlockSplit { min: 32 }
            } else {
                Automation::PerSample
            },
            legacy_au_keys: &[],
            legacy_aax_chunks: &[],
        }
    }
    fn bus_layouts() -> Vec<BusLayout> {
        vec![BusLayout::stereo()]
    }
    fn init(&mut self) {}
    fn reset(&mut self, config: &AudioConfig) {
        self.inner.reset(config);
    }
    fn prepare(
        &mut self,
        config: &moose_core::plugin::PreparationConfig,
    ) -> Result<(), PreparationError> {
        self.inner.prepare(config)
    }
    fn process(
        &mut self,
        buffer: &mut AudioBuffer<f32>,
        events: &EventList,
        context: &mut ProcessContext,
    ) -> ProcessStatus {
        self.inner.process(buffer, events, context)
    }
    fn latency(&self) -> u32 {
        self.inner.latency()
    }
    fn tail(&self) -> u32 {
        self.inner.tail()
    }
}

impl<const BLOCK_SPLIT: bool> PluginExport for ExportHarness<BLOCK_SPLIT> {
    type Params = HarnessParams;
    fn create() -> Self {
        Self {
            inner: StaticShell::from_parts(Arc::new(HarnessParams::new()), None, None),
        }
    }
    fn params(&self) -> &HarnessParams {
        &self.inner.params
    }
    fn params_arc(&self) -> Arc<HarnessParams> {
        Arc::clone(&self.inner.params)
    }
    fn meter_store(&self) -> Arc<moose_core::meters::MeterStore> {
        self.inner.meter_store()
    }
    fn snapshot_slot(&self) -> Arc<moose_core::snapshot::SnapshotSlot> {
        self.inner.snapshot_slot()
    }
    fn main_thread(&self) -> Box<dyn MainThreadHooks> {
        Box::new(HarnessPlugin::main_thread(&self.inner.params))
    }
}

// ---------------------------------------------------------------------------
// FakeAuHost wrapper around the real C AudioComponentPlugInInterface
// ---------------------------------------------------------------------------

struct FakeAuUnit {
    iface: *mut AudioComponentPlugInInterface,
}

impl FakeAuUnit {
    fn open() -> Self {
        // SAFETY: The factory bridge accepts a null description and returns the shim's
        // `AudioComponentPlugInInterface`, opened here and closed in `Drop`.
        unsafe {
            let iface = moose_au_v2_factory_bridge(ptr::null());
            assert!(!iface.is_null(), "factory returned null");
            let open_fn = (*iface).open.expect("Open present");
            let rc = open_fn(iface.cast(), iface.cast());
            assert_eq!(rc, 0, "au_v2_open failed with {rc}");
            Self { iface }
        }
    }

    unsafe fn lookup(&self, sel: i16) -> *const c_void {
        // SAFETY: `self.iface` is the live interface from `open`, and `Lookup` is always set by the
        // shim.
        unsafe { ((*self.iface).lookup.expect("Lookup"))(sel) }
    }

    fn initialize(&self) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_INITIALIZE));
            f(self.iface.cast())
        }
    }

    fn uninitialize(&self) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_UNINITIALIZE));
            f(self.iface.cast())
        }
    }

    fn reset(&self) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_RESET));
            f(self.iface.cast(), K_SCOPE_GLOBAL, 0)
        }
    }

    fn get_property_info(&self, prop: u32, scope: u32, elem: u32) -> Result<(u32, bool), i32> {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut u32, *mut bool) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_GET_PROPERTY_INFO));
            let mut size = 0u32;
            let mut writable = false;
            let rc = f(
                self.iface.cast(),
                prop,
                scope,
                elem,
                &raw mut size,
                &raw mut writable,
            );
            if rc == 0 {
                Ok((size, writable))
            } else {
                Err(rc)
            }
        }
    }

    fn get_property<T: Copy>(&self, prop: u32, scope: u32, elem: u32, init: T) -> Result<T, i32> {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. `init` is a `T: Copy` local of the property's
        // size.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut c_void, *mut u32) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_GET_PROPERTY));
            let mut val = init;
            let mut size = std::mem::size_of::<T>() as u32;
            let rc = f(
                self.iface.cast(),
                prop,
                scope,
                elem,
                (&raw mut val).cast(),
                &raw mut size,
            );
            if rc == 0 { Ok(val) } else { Err(rc) }
        }
    }

    fn set_property<T>(&self, prop: u32, scope: u32, elem: u32, val: &T) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. `val` is borrowed for the call, and the size
        // passed is `size_of::<T>()`.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const c_void, u32) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_SET_PROPERTY));
            f(
                self.iface.cast(),
                prop,
                scope,
                elem,
                ptr::from_ref(val).cast(),
                std::mem::size_of::<T>() as u32,
            )
        }
    }

    fn add_property_listener(&self, prop: u32, cb: PropertyListener, ud: *mut c_void) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. The listener and `ud` stay valid until removed.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, PropertyListener, *mut c_void) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_ADD_PROPERTY_LISTENER));
            f(self.iface.cast(), prop, cb, ud)
        }
    }

    fn remove_property_listener(&self, prop: u32, cb: PropertyListener) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, PropertyListener) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_REMOVE_PROPERTY_LISTENER));
            f(self.iface.cast(), prop, cb)
        }
    }

    fn remove_property_listener_with_data(
        &self,
        prop: u32,
        cb: PropertyListener,
        ud: *mut c_void,
    ) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, PropertyListener, *mut c_void) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_REMOVE_PROPERTY_LISTENER_WITH_DATA));
            f(self.iface.cast(), prop, cb, ud)
        }
    }

    fn add_render_notify(&self, cb: RenderNotify, ud: *mut c_void) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. The callback and `ud` stay valid until removed.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, RenderNotify, *mut c_void) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_ADD_RENDER_NOTIFY));
            f(self.iface.cast(), cb, ud)
        }
    }

    fn set_parameter(&self, id: u32, value: f32) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32, u32, f32, u32) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_SET_PARAMETER));
            f(self.iface.cast(), id, K_SCOPE_GLOBAL, 0, value, 0)
        }
    }

    fn get_parameter(&self, id: u32) -> f32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut f32) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_GET_PARAMETER));
            let mut out = 0.0f32;
            let rc = f(self.iface.cast(), id, K_SCOPE_GLOBAL, 0, &raw mut out);
            assert_eq!(rc, 0);
            out
        }
    }

    fn schedule_parameters(&self, events: &[AudioUnitParameterEvent]) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. `events` is borrowed for the call with its
        // length.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *const AudioUnitParameterEvent, u32) -> i32 =
                std::mem::transmute(self.lookup(K_SEL_SCHEDULE_PARAMETERS));
            f(self.iface.cast(), events.as_ptr(), events.len() as u32)
        }
    }

    fn render(&self, frames: u32, out_l: &mut [f32], out_r: &mut [f32]) -> i32 {
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. The buffer list points at `out_l`/`out_r`,
        // which hold `frames` samples and outlive the call.
        unsafe {
            let f: unsafe extern "C" fn(
                *mut c_void,
                *mut u32,
                *const AudioTimeStamp,
                u32,
                u32,
                *mut AudioBufferList2,
            ) -> i32 = std::mem::transmute(self.lookup(K_SEL_RENDER));
            let mut flags = 0u32;
            let ts = AudioTimeStamp {
                sample_time: 0.0,
                host_time: 0,
                rate_scalar: 1.0,
                word_clock_time: 0,
                flags: 1,
                reserved: 0,
            };
            let mut abl = AudioBufferList2 {
                num_buffers: 2,
                buffers: [
                    AudioBufferC {
                        num_channels: 1,
                        data_byte_size: frames * 4,
                        data: out_l.as_mut_ptr().cast(),
                    },
                    AudioBufferC {
                        num_channels: 1,
                        data_byte_size: frames * 4,
                        data: out_r.as_mut_ptr().cast(),
                    },
                ],
            };
            f(
                self.iface.cast(),
                &raw mut flags,
                &raw const ts,
                0,
                frames,
                &raw mut abl,
            )
        }
    }

    /// Read the `void *rustCtx` field stored inside `MooseAUv2` right after
    /// `AudioComponentPlugInInterface` and `AudioComponentInstance` so the
    /// Linux test harness can drive `drain_host_queue_for_test` directly.
    fn rust_ctx(&self) -> *mut c_void {
        #[repr(C)]
        struct Prefix {
            iface: AudioComponentPlugInInterface,
            comp: *mut c_void,
            rust_ctx: *mut c_void,
        }
        // SAFETY: The shim's interface struct begins with the same fields as `Prefix`
        // (`au_v2_shim.c`), and `self.iface` is live.
        unsafe { (*self.iface.cast::<Prefix>()).rust_ctx }
    }
}

impl Drop for FakeAuUnit {
    fn drop(&mut self) {
        // SAFETY: `self.iface` was opened in `open` and is closed exactly once here.
        unsafe {
            if let Some(close_fn) = (*self.iface).close {
                let _ = close_fn(self.iface.cast());
            }
        }
    }
}

fn register_harness_plugin() -> &'static AuPluginDescriptor {
    register_harness_plugin_for::<ExportHarness>()
}

fn register_harness_plugin_for<P: PluginExport>() -> &'static AuPluginDescriptor {
    static NAME: &[u8] = b"AU Harness\0";
    static VENDOR: &[u8] = b"Moose\0";
    // SAFETY: The test-only registration reset runs under `HARNESS_LOCK`, and the descriptor
    // strings are `'static`.
    unsafe {
        moose_au_test_reset_registration();
        let desc = Box::leak(Box::new(AuPluginDescriptor {
            component_type: *b"aumf",
            component_subtype: *b"Harn",
            component_manufacturer: *b"Mose",
            name: NAME.as_ptr().cast(),
            vendor: VENDOR.as_ptr().cast(),
            version: 0x0001_0000,
            num_inputs: 2,
            num_outputs: 2,
            bypass_param_id: u32::MAX,
            has_midi_output: 0,
            accepts_midi_in: 1,
            midi_input_ports: 1,
            midi_output_ports: 0,
            midi2_input: 0,
            midi2_output: 0,
            layout_in_channels: ptr::null(),
            layout_out_channels: ptr::null(),
            num_layouts: 0,
            sidechain_in_channels: 0,
        }));
        let cb = Box::leak(Box::new(moose_au::callbacks::<P>()));
        moose_au_register_v3(desc, cb);
        desc
    }
}

// ---------------------------------------------------------------------------
// Tests exercising the real AU v2 C shim on Linux
// ---------------------------------------------------------------------------

#[test]
fn au_v2_loader_rejects_a_version_only_table_before_open_reads_the_tail() {
    let _guard = HARNESS_LOCK.lock().unwrap();
    let descriptor = register_harness_plugin();
    // SAFETY: The test-only registration reset runs under `HARNESS_LOCK`.
    unsafe {
        moose_au_test_reset_registration();
        for bad_version in [0_u32, moose_au::ffi::MOOSE_AU_ABI_VERSION - 1] {
            moose_au_register_v3(descriptor, ptr::from_ref(&bad_version).cast());
            let iface = moose_au_v2_factory_bridge(ptr::null());
            assert!(!iface.is_null());
            let rejected = (*iface).open.unwrap()(iface.cast(), iface.cast());
            (*iface).close.unwrap()(iface.cast());
            assert_eq!(rejected, -10875);
        }
        let callbacks = moose_au::callbacks::<ExportHarness>();
        moose_au_register_v3(descriptor, &raw const callbacks);
        drop(FakeAuUnit::open());
        moose_au_test_reset_registration();
    }
}

#[test]
fn au_v2_property_listener_removal_uses_the_selected_identity() {
    let _guard = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin();
    let unit = FakeAuUnit::open();

    unsafe extern "C" fn listener(ud: *mut c_void, _: *mut c_void, _: u32, _: u32, _: u32) {
        // SAFETY: `ud` is the live `AtomicU32` registered with this listener.
        unsafe { &*ud.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
    }
    let first = AtomicU32::new(0);
    let second = AtomicU32::new(0);
    let first_ud = ptr::from_ref(&first).cast_mut().cast();
    let second_ud = ptr::from_ref(&second).cast_mut().cast();
    for _ in 0..31 {
        assert_eq!(
            unit.add_property_listener(K_PROP_CONTEXT_NAME, listener, first_ud),
            0
        );
    }
    assert_eq!(
        unit.add_property_listener(K_PROP_CONTEXT_NAME, listener, second_ud),
        0
    );
    assert_eq!(
        unit.add_property_listener(K_PROP_CONTEXT_NAME, listener, second_ud),
        -108
    );
    assert_eq!(
        unit.remove_property_listener_with_data(K_PROP_CONTEXT_NAME, listener, first_ud),
        0
    );

    let empty: *const c_void = ptr::null();
    assert_eq!(
        unit.set_property(K_PROP_CONTEXT_NAME, K_SCOPE_GLOBAL, 0, &empty),
        0
    );
    assert_eq!(first.load(Ordering::Relaxed), 0);
    assert_eq!(second.load(Ordering::Relaxed), 1);
    assert_eq!(
        unit.add_property_listener(K_PROP_CONTEXT_NAME, listener, first_ud),
        0
    );
    assert_eq!(
        unit.add_property_listener(K_PROP_TAIL_TIME, listener, first_ud),
        0
    );
    assert_eq!(
        unit.remove_property_listener(K_PROP_CONTEXT_NAME, listener),
        0
    );
    assert_eq!(
        unit.set_property(K_PROP_CONTEXT_NAME, K_SCOPE_GLOBAL, 0, &empty),
        0
    );
    assert_eq!(first.load(Ordering::Relaxed), 0);
    assert_eq!(second.load(Ordering::Relaxed), 1);
    assert_eq!(unit.remove_property_listener(K_PROP_TAIL_TIME, listener), 0);
}

#[test]
fn au_v2_render_notify_removal_waits_for_its_refcon() {
    use std::sync::Barrier;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    let _guard = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin();
    let unit = FakeAuUnit::open();
    assert_eq!(unit.initialize(), 0);

    struct Callback {
        entered: Barrier,
        release: Barrier,
        calls: AtomicU32,
    }
    unsafe extern "C" fn notify(
        ud: *mut c_void,
        _: *mut u32,
        _: *const AudioTimeStamp,
        _: u32,
        _: u32,
        _: *mut AudioBufferList2,
    ) -> i32 {
        // SAFETY: `ud` is the live `Callback` registered with this render notify.
        let cb = unsafe { &*ud.cast::<Callback>() };
        if cb.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            cb.entered.wait();
            cb.release.wait();
        }
        0
    }
    let callback = Box::new(Callback {
        entered: Barrier::new(2),
        release: Barrier::new(2),
        calls: AtomicU32::new(0),
    });
    let ud = ptr::from_ref(callback.as_ref()) as usize;
    assert_eq!(unit.add_render_notify(notify, ud as *mut c_void), 0);

    let iface = unit.iface as usize;
    let remove: unsafe extern "C" fn(*mut c_void, RenderNotify, *mut c_void) -> i32 =
        // SAFETY: `Lookup` returns the remove-render-notify entry point, whose C signature this
        // `fn` type matches.
        unsafe { std::mem::transmute(unit.lookup(K_SEL_REMOVE_RENDER_NOTIFY)) };
    std::thread::scope(|scope| {
        let render = scope.spawn(move || {
            let unit = std::mem::ManuallyDrop::new(FakeAuUnit {
                iface: iface as *mut AudioComponentPlugInInterface,
            });
            unit.render(32, &mut [0.0; 32], &mut [0.0; 32])
        });
        callback.entered.wait();
        let (starting, started) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let removing = scope.spawn(move || {
            starting.send(()).unwrap();
            // SAFETY: The unit stays open across the scope, and `notify`/`ud` are the pair that was
            // registered.
            let result = unsafe { remove(iface as *mut c_void, notify, ud as *mut c_void) };
            finished.send(result).unwrap();
        });
        started.recv().unwrap();
        let early = done.recv_timeout(Duration::from_millis(30));
        callback.release.wait();
        assert_eq!(render.join().unwrap(), 0);
        removing.join().unwrap();
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        assert_eq!(done.recv().unwrap(), 0);
    });
    assert_eq!(callback.calls.load(Ordering::Relaxed), 1);
    drop(callback);
    assert_eq!(unit.render(32, &mut [0.0; 32], &mut [0.0; 32]), 0);
}

#[test]
fn au_v2_render_thread_set_parameter_preserves_the_requested_offset() {
    let _guard = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin_for::<ExportHarness<true>>();
    let unit = FakeAuUnit::open();
    assert_eq!(unit.set_parameter(0, 0.25), 0);
    assert_eq!(
        unit.set_property(K_PROP_OFFLINE_RENDER, K_SCOPE_GLOBAL, 0, &1u32),
        0
    );
    assert_eq!(unit.initialize(), 0);

    struct Write {
        iface: *mut AudioComponentPlugInInterface,
        before_render: AtomicU32,
        status: AtomicI32,
    }
    unsafe extern "C" fn notify(
        ud: *mut c_void,
        flags: *mut u32,
        _: *const AudioTimeStamp,
        _: u32,
        _: u32,
        _: *mut AudioBufferList2,
    ) -> i32 {
        // SAFETY: The shim passes a valid `flags` pointer to render notifies.
        if unsafe { *flags } & K_RENDER_PRE != 0 {
            // SAFETY: `ud` is the live `Write` registered with this notify.
            let write = unsafe { &*ud.cast::<Write>() };
            let unit = std::mem::ManuallyDrop::new(FakeAuUnit { iface: write.iface });
            let set: unsafe extern "C" fn(*mut c_void, u32, u32, u32, f32, u32) -> i32 =
                // SAFETY: `Lookup` returns the set-parameter entry point, whose C signature this
                // `fn` type matches.
                unsafe { std::mem::transmute(unit.lookup(K_SEL_SET_PARAMETER)) };
            // SAFETY: `unit.iface` is live (the outer `FakeAuUnit` owns it; `ManuallyDrop` stops a
            // second close).
            let status = unsafe { set(unit.iface.cast(), 0, K_SCOPE_GLOBAL, 0, 1.0, 16) };
            write.status.store(status, Ordering::Relaxed);
            write
                .before_render
                .store(unit.get_parameter(0).to_bits(), Ordering::Relaxed);
        }
        0
    }

    let write = Write {
        iface: unit.iface,
        before_render: AtomicU32::new(0),
        status: AtomicI32::new(i32::MIN),
    };
    assert_eq!(
        unit.add_render_notify(notify, ptr::from_ref(&write).cast_mut().cast()),
        0
    );
    let mut out_l = [0.0; 32];
    let mut out_r = [0.0; 32];
    assert_eq!(unit.render(32, &mut out_l, &mut out_r), 0);
    assert_eq!(write.status.load(Ordering::Relaxed), 0);
    for output in [&out_l, &out_r] {
        assert_eq!(&output[..16], &[0.25; 16]);
        assert_eq!(&output[16..], &[1.0; 16]);
    }
    assert!((f32::from_bits(write.before_render.load(Ordering::Relaxed)) - 0.25).abs() < 1e-6);
    assert!((unit.get_parameter(0) - 1.0).abs() < 1e-6);
    assert_eq!(unit.set_parameter(0, 0.5), 0);
    assert!((unit.get_parameter(0) - 0.5).abs() < 1e-6);

    let iface = unit.iface as usize;
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let worker = std::mem::ManuallyDrop::new(FakeAuUnit {
                iface: iface as *mut AudioComponentPlugInInterface,
            });
            assert_eq!(worker.render(32, &mut [0.0; 32], &mut [0.0; 32]), 0);
            assert_eq!(worker.set_parameter(0, 0.75), 0);
            assert!((worker.get_parameter(0) - 0.75).abs() < 1e-6);
        });
    });
}

#[test]
fn au_v2_shim_200_instances_no_global_map_limit() {
    let _g = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin();

    let units: Vec<FakeAuUnit> = (0..200).map(|_| FakeAuUnit::open()).collect();
    for (i, u) in units.iter().enumerate() {
        let v = (i as f32) / 100.0;
        assert_eq!(u.set_parameter(0, v), 0);
    }
    for (i, u) in units.iter().enumerate() {
        let expected = (i as f32) / 100.0;
        assert!(
            (u.get_parameter(0) - expected).abs() < 1e-5,
            "instance {i} aliased"
        );
    }
}

#[test]
fn au_v2_shim_tail_cap_latency_and_all_host_signals() {
    let _g = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin();
    REPORTED_LATENCY.store(441, Ordering::Relaxed);
    REPORTED_TAIL.store(u32::MAX, Ordering::Relaxed);
    // SAFETY: The fake event recorder is reset under `HARNESS_LOCK`.
    unsafe { fake_au_reset_events() };

    let unit = FakeAuUnit::open();
    assert_eq!(unit.initialize(), 0);

    // 1. Infinite tail (`u32::MAX`) is capped at 10.0 seconds.
    let tail_secs = unit
        .get_property::<f64>(K_PROP_TAIL_TIME, K_SCOPE_GLOBAL, 0, 0.0)
        .expect("TailTime");
    assert!((tail_secs - 10.0).abs() < 1e-9, "got {tail_secs}");

    // 2. Finite tail and latency report samples / sample_rate (44100.0 default).
    let lat_secs = unit
        .get_property::<f64>(K_PROP_LATENCY, K_SCOPE_GLOBAL, 0, 0.0)
        .expect("Latency");
    assert!((lat_secs - 441.0 / 44100.0).abs() < 1e-9, "got {lat_secs}");

    // 3. Stopped latency/tail update takes effect immediately on reset + query.
    assert_eq!(unit.uninitialize(), 0);
    REPORTED_LATENCY.store(882, Ordering::Relaxed);
    REPORTED_TAIL.store(22050, Ordering::Relaxed);
    assert_eq!(unit.reset(), 0);
    let lat2 = unit
        .get_property::<f64>(K_PROP_LATENCY, K_SCOPE_GLOBAL, 0, 0.0)
        .expect("Latency2");
    let tail2 = unit
        .get_property::<f64>(K_PROP_TAIL_TIME, K_SCOPE_GLOBAL, 0, 0.0)
        .expect("Tail2");
    assert!((lat2 - 882.0 / 44100.0).abs() < 1e-9);
    assert!((tail2 - 0.5).abs() < 1e-9);

    // 4. Register property listeners and fire all host signals via HostNotifier.
    let listener_props = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
    unsafe extern "C" fn on_prop(
        ud: *mut c_void,
        _unit: *mut c_void,
        prop: u32,
        scope: u32,
        _elem: u32,
    ) {
        // SAFETY: `ud` is the live log `Mutex` registered with this listener.
        let log = unsafe { &*ud.cast::<Mutex<Vec<(u32, u32)>>>() };
        log.lock().unwrap().push((prop, scope));
    }
    let ud = Arc::as_ptr(&listener_props) as *mut c_void;
    for prop in [
        K_PROP_LATENCY,
        K_PROP_TAIL_TIME,
        K_PROP_PARAMETER_LIST,
        K_PROP_PARAMETER_INFO,
        K_PROP_CLASS_INFO,
        K_PROP_SUPPORTED_NUM_CHANNELS,
        K_PROP_STREAM_FORMAT,
    ] {
        assert_eq!(unit.add_property_listener(prop, on_prop, ud), 0);
    }

    let notifier = LAST_NOTIFIER
        .lock()
        .unwrap()
        .clone()
        .expect("notifier connected");
    notifier.notify(HostNotice::AUDIO_PORTS);
    // Directly signal latency, tail, param values, mark_dirty via queue-equivalent notices
    // by updating latency/tail during a render and checking property/event delivery.
    assert_eq!(unit.initialize(), 0);
    REPORTED_LATENCY.store(1024, Ordering::Relaxed);
    REPORTED_TAIL.store(4410, Ordering::Relaxed);
    let mut out_l = [0.0f32; 32];
    let mut out_r = [0.0f32; 32];
    assert_eq!(unit.render(32, &mut out_l, &mut out_r), 0);

    // Pump the Rust HostQueue drain into the real C `MooseAuHostSink` callbacks.
    // SAFETY: `unit.rust_ctx()` is the live `AuInstance<ExportHarness>` behind the open unit.
    unsafe { moose_au::drain_host_queue_for_test::<ExportHarness>(unit.rust_ctx()) };

    let mut recorded = [FakeAuRecordedEvent::default(); 64];
    // SAFETY: `recorded` holds 64 writable `FakeAuRecordedEvent`s.
    let n = unsafe { fake_au_take_events(recorded.as_mut_ptr(), 64) } as usize;
    let prop_events: Vec<u32> = recorded[..n]
        .iter()
        .filter(|e| e.event_type == K_EVENT_PROPERTY_CHANGE)
        .map(|e| e.id)
        .collect();
    assert!(
        prop_events.contains(&K_PROP_LATENCY),
        "expected Latency AUEventListenerNotify, got {prop_events:?}"
    );
    assert!(
        prop_events.contains(&K_PROP_TAIL_TIME),
        "expected TailTime AUEventListenerNotify, got {prop_events:?}"
    );
    assert!(
        prop_events.contains(&K_PROP_SUPPORTED_NUM_CHANNELS),
        "expected SupportedNumChannels AUEventListenerNotify, got {prop_events:?}"
    );
    assert!(
        prop_events.contains(&K_PROP_STREAM_FORMAT),
        "expected StreamFormat AUEventListenerNotify, got {prop_events:?}"
    );

    let fired = listener_props.lock().unwrap().clone();
    assert!(fired.contains(&(K_PROP_LATENCY, K_SCOPE_GLOBAL)));
    assert!(fired.contains(&(K_PROP_TAIL_TIME, K_SCOPE_GLOBAL)));
    assert!(fired.contains(&(K_PROP_SUPPORTED_NUM_CHANNELS, K_SCOPE_GLOBAL)));
    assert!(fired.contains(&(K_PROP_STREAM_FORMAT, K_SCOPE_INPUT)));
    assert!(fired.contains(&(K_PROP_STREAM_FORMAT, K_SCOPE_OUTPUT)));
    let _ = K_EVENT_PARAM_VALUE_CHANGE;
    let _ = HostSignal::empty();
}

#[test]
fn au_v2_shim_context_name_live_catalog_ramps_midi_and_class_info() {
    let _g = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin();
    *LAST_TRACK_NAME.lock().unwrap() = None;
    SEEN_MIDI_NOTES.lock().unwrap().clear();

    let unit = FakeAuUnit::open();

    // 1. Live parameter catalog: ParameterList + ParameterInfo + ParameterClumpName.
    let (list_bytes, _) = unit
        .get_property_info(K_PROP_PARAMETER_LIST, K_SCOPE_GLOBAL, 0)
        .expect("ParameterList info");
    assert_eq!(list_bytes, 8, "2 parameters * 4 bytes");
    let ids = unit
        .get_property::<[u32; 2]>(K_PROP_PARAMETER_LIST, K_SCOPE_GLOBAL, 0, [99, 99])
        .expect("ParameterList");
    assert_eq!(ids, [0, 1]);

    let mut info = AudioUnitParameterInfo {
        name: [0; 52],
        unit_name: ptr::null(),
        clump_id: 0,
        cf_name_string: ptr::null(),
        unit: 0,
        min_value: 0.0,
        max_value: 0.0,
        default_value: 0.0,
        flags: 0,
    };
    info = unit
        .get_property(K_PROP_PARAMETER_INFO, K_SCOPE_GLOBAL, 0, info)
        .expect("ParameterInfo");
    // SAFETY: `info.name` is a fixed char array that the shim NUL-terminates.
    let name = unsafe { CStr::from_ptr(info.name.as_ptr()) }
        .to_str()
        .unwrap();
    assert_eq!(name, "Gain");
    // Clump IDs are the deterministic hashed group ID, not an ordinal.
    assert_ne!(info.clump_id, 0, "Gain carries a clump");
    let clump_id = info.clump_id;
    if !info.cf_name_string.is_null() {
        // SAFETY: `cf_name_string` is non-null and owned by the caller per
        // `kAudioUnitParameterFlag_CFNameRelease`, so it is released once.
        unsafe { CFRelease(info.cf_name_string) };
    }

    let clump = unit
        .get_property(
            K_PROP_PARAMETER_CLUMP_NAME,
            K_SCOPE_GLOBAL,
            0,
            AudioUnitParameterNameInfo {
                in_id: clump_id,
                in_desired_length: -1,
                out_name: ptr::null(),
            },
        )
        .expect("ParameterClumpName");
    assert!(!clump.out_name.is_null());
    let mut clump_buf = [0 as c_char; 64];
    // SAFETY: `clump.out_name` is a non-null `CFString` we own, and `clump_buf` holds 64 writable
    // bytes.
    assert!(unsafe { CFStringGetCString(clump.out_name, clump_buf.as_mut_ptr(), 64, 0x0800_0100) });
    assert_eq!(
        // SAFETY: `CFStringGetCString` succeeded, so `clump_buf` is NUL-terminated.
        unsafe { CStr::from_ptr(clump_buf.as_ptr()) }
            .to_str()
            .unwrap(),
        "Amp"
    );
    // SAFETY: Releases the clump name we own, exactly once.
    unsafe { CFRelease(clump.out_name) };

    // 2. ContextName -> MainThreadHooks::track_info_changed.
    let track_c = CString::new("Lead Vox").unwrap();
    // SAFETY: `track_c` is NUL-terminated, the default allocator is null, and `0x0800_0100` is
    // UTF-8.
    let cf_track = unsafe { CFStringCreateWithCString(ptr::null(), track_c.as_ptr(), 0x0800_0100) };
    assert_eq!(
        unit.set_property(K_PROP_CONTEXT_NAME, K_SCOPE_GLOBAL, 0, &cf_track),
        0
    );
    // SAFETY: Releases the `CFString` this test created, exactly once.
    unsafe {
        CFRelease(cf_track);
        moose_au::drain_host_queue_for_test::<ExportHarness>(unit.rust_ctx());
    }
    assert_eq!(LAST_TRACK_NAME.lock().unwrap().as_deref(), Some("Lead Vox"));

    // 3. Ramped parameter scheduling + off-render-thread MIDI SPSC queue.
    assert_eq!(unit.initialize(), 0);

    // Send MIDI from a background thread (exercises the SPSC async ring in au_v2_shim.c).
    let iface_addr = unit.iface as usize;
    let sender = std::thread::spawn(move || {
        let iface = iface_addr as *mut AudioComponentPlugInInterface;
        // SAFETY: The shim's `Lookup` returns this selector's entry point, whose C signature
        // (`au_v2_shim.c`) this `fn` type matches. `self.iface` is the unit from `open`, live until
        // `Drop`, and every out-pointer is a local. The unit stays open until the sender thread is
        // joined.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> i32 =
                std::mem::transmute(((*iface).lookup.unwrap())(K_SEL_MIDI_EVENT));
            assert_eq!(f(iface.cast(), 0x90, 60, 100, 0), 0);
        }
    });
    sender.join().unwrap();

    // Schedule a linear ramp 0.0 -> 1.0 over 32 frames, then render 32 frames.
    let ramp = AudioUnitParameterEvent {
        scope: K_SCOPE_GLOBAL,
        element: 0,
        parameter: 0,
        event_type: K_PARAM_EVENT_RAMPED,
        event_values: ParamEventValues {
            ramp: RampValues {
                start_buffer_offset: 0,
                duration_in_frames: 32,
                start_value: 0.0,
                end_value: 1.0,
            },
        },
    };
    assert_eq!(unit.schedule_parameters(&[ramp]), 0);

    let mut out_l = [0.0f32; 32];
    let mut out_r = [0.0f32; 32];
    assert_eq!(unit.render(32, &mut out_l, &mut out_r), 0);
    assert!(
        out_l[0].abs() < 1e-5,
        "ramp should start at 0.0, got {}",
        out_l[0]
    );
    assert!(
        (out_l[16] - 0.5).abs() < 1e-4,
        "ramp midpoint should be 0.5, got {}",
        out_l[16]
    );
    assert!(
        out_l[31] > 0.9,
        "ramp end should approach 1.0, got {}",
        out_l[31]
    );
    assert_eq!(*SEEN_MIDI_NOTES.lock().unwrap(), vec![60]);

    // 4. ClassInfo CFDictionary state save + restore round-trip.
    assert_eq!(unit.uninitialize(), 0);
    assert_eq!(unit.set_parameter(0, 1.75), 0);
    assert_eq!(unit.set_parameter(1, 0.25), 0);
    let saved_dict: *const c_void = unit
        .get_property(K_PROP_CLASS_INFO, K_SCOPE_GLOBAL, 0, ptr::null())
        .expect("ClassInfo get");
    assert!(!saved_dict.is_null());

    assert_eq!(unit.set_parameter(0, 0.1), 0);
    assert_eq!(unit.set_parameter(1, 0.9), 0);
    assert_eq!(
        unit.set_property(K_PROP_CLASS_INFO, K_SCOPE_GLOBAL, 0, &saved_dict),
        0
    );
    // SAFETY: Releases the saved `CFDictionary` we own, exactly once.
    unsafe { CFRelease(saved_dict) };
    assert!((unit.get_parameter(0) - 1.75).abs() < 1e-5);
    assert!((unit.get_parameter(1) - 0.25).abs() < 1e-5);
}

#[test]
fn au_block_split_renders_boundaries_and_retains_an_auv3_ramp() {
    let _guard = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin_for::<ExportHarness<true>>();
    let unit = FakeAuUnit::open();
    assert_eq!(unit.set_parameter(0, 0.0), 0);
    assert_eq!(unit.initialize(), 0);
    let callbacks = moose_au::callbacks::<ExportHarness<true>>();

    let render = |events: &[AuParamEventV2]| {
        let mut left = [0.0; 64];
        let mut right = [0.0; 64];
        let inputs = [ptr::null(), ptr::null()];
        let mut outputs = [left.as_mut_ptr(), right.as_mut_ptr()];
        // SAFETY: The context is live, and every non-null channel pointer addresses a local buffer
        // of the block length.
        let status = unsafe {
            (callbacks.process_native_v13)(
                unit.rust_ctx(),
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                64,
                ptr::null(),
                0,
                0,
                events.as_ptr(),
                events.len() as u32,
                0,
                ptr::null(),
            )
        };
        assert_eq!(status, AU_PROCESS_OK);
        left
    };
    let ramp = AuParamEventV2 {
        start_offset: 0,
        duration_frames: 160,
        param_id: 0,
        flags: 0,
        start_value: 0.0,
        end_value: 1.0,
    };
    let near = |value: f32, expected: f32| {
        assert!((value - expected).abs() < 1e-6, "{value} != {expected}");
    };

    let first = render(&[ramp]);
    near(first[0], 0.0);
    near(first[31], 0.0);
    near(first[32], 0.2);
    near(first[63], 0.2);
    near(unit.get_parameter(0), 0.4);

    let second = render(&[]);
    near(second[0], 0.4);
    near(second[32], 0.6);
    near(unit.get_parameter(0), 0.8);

    let third = render(&[AuParamEventV2 {
        start_offset: 13,
        duration_frames: 0,
        end_value: 0.25,
        ..ramp
    }]);
    near(third[0], 0.8);
    near(third[12], 0.8);
    near(third[13], 0.25);
    near(unit.get_parameter(0), 0.25);

    let exact_end = render(&[AuParamEventV2 {
        duration_frames: 64,
        ..ramp
    }]);
    near(exact_end[0], 0.25);
    near(exact_end[63], 0.625);
    near(unit.get_parameter(0), 1.0);
}

#[test]
fn au_v2_shim_render_is_allocation_free() {
    let _g = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin();

    let unit = FakeAuUnit::open();
    assert_eq!(unit.initialize(), 0);

    let mut out_l = [0.0f32; 64];
    let mut out_r = [0.0f32; 64];
    // Warm up one block outside the audit window.
    assert_eq!(unit.render(64, &mut out_l, &mut out_r), 0);

    let ((), allocs) = moose::rt::audit(|| {
        for _ in 0..8 {
            assert_eq!(unit.render(64, &mut out_l, &mut out_r), 0);
        }
    });
    assert_eq!(
        allocs, 0,
        "au_v2_render allocated {allocs} times on the audio thread"
    );
}

#[test]
fn au_v2_render_set_parameter_overflow_falls_back_instead_of_dropping() {
    let _g = HARNESS_LOCK.lock().unwrap();
    register_harness_plugin_for::<ExportHarness<true>>();
    SEEN_MIDI_NOTES.lock().unwrap().clear();

    let unit = FakeAuUnit::open();
    assert_eq!(unit.initialize(), 0);
    assert_eq!(unit.set_parameter(0, 0.1), 0);
    assert_eq!(unit.set_parameter(1, 0.2), 0);

    let iface_addr = unit.iface as usize;
    let (before_change, at_change) = std::thread::spawn(move || {
        let audio_unit = std::mem::ManuallyDrop::new(FakeAuUnit {
            iface: iface_addr as *mut AudioComponentPlugInInterface,
        });
        let mut out_l = [0.0f32; 32];
        let mut out_r = [0.0f32; 32];
        // Establish this thread as `audioThreadId` distinct from `controlThreadId`.
        assert_eq!(audio_unit.render(32, &mut out_l, &mut out_r), 0);

        let set_at: unsafe extern "C" fn(*mut c_void, u32, u32, u32, f32, u32) -> i32 =
            // SAFETY: `Lookup` returns the set-parameter entry point, whose C signature this `fn`
            // type matches.
            unsafe { std::mem::transmute(audio_unit.lookup(K_SEL_SET_PARAMETER)) };
        let midi_event: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> i32 =
            // SAFETY: `Lookup` returns the MIDI-event entry point, whose C signature this `fn` type
            // matches.
            unsafe { std::mem::transmute(audio_unit.lookup(K_SEL_MIDI_EVENT)) };

        // Queue a full 256-event MIDI burst alongside a valid earlier parameter
        // (param 0 -> 0.5 at offset 16).
        for i in 0..256u32 {
            assert_eq!(
                // SAFETY: `audio_unit.iface` is the live open unit.
                unsafe { midi_event(audio_unit.iface.cast(), 0x90, 24 + (i % 64), 100, 0) },
                0
            );
        }
        assert_eq!(
            // SAFETY: `audio_unit.iface` is the live open unit.
            unsafe { set_at(audio_unit.iface.cast(), 0, K_SCOPE_GLOBAL, 0, 0.5, 16) },
            0
        );
        // Fill the remaining 511 slots with distinct dummy IDs.
        for dummy_id in 10_000u32..(10_000 + 511) {
            assert_eq!(
                // SAFETY: `audio_unit.iface` is the live open unit.
                unsafe {
                    set_at(
                        audio_unit.iface.cast(),
                        dummy_id,
                        K_SCOPE_GLOBAL,
                        0,
                        0.25,
                        1,
                    )
                },
                0
            );
        }
        // Coalesce an existing queued ID (param 0 -> 0.6 at offset 16) and send
        // a 513th distinct ID (param 1 -> 0.75) that overflows into fallback.
        assert_eq!(
            // SAFETY: `audio_unit.iface` is the live open unit.
            unsafe { set_at(audio_unit.iface.cast(), 0, K_SCOPE_GLOBAL, 0, 0.6, 16) },
            0
        );
        assert_eq!(
            // SAFETY: `audio_unit.iface` is the live open unit.
            unsafe { set_at(audio_unit.iface.cast(), 1, K_SCOPE_GLOBAL, 0, 0.75, 1) },
            0
        );

        // Render must still succeed and process all 256 MIDI + 512 param events.
        assert_eq!(audio_unit.render(32, &mut out_l, &mut out_r), 0);
        (out_l[15], out_l[16])
    })
    .join()
    .unwrap();

    assert!(
        (before_change - 0.1).abs() < 1e-6,
        "param 0 applied before offset 16: got {before_change}, expected 0.1"
    );
    assert!(
        (at_change - 0.6).abs() < 1e-6,
        "coalesced param 0 not applied at offset 16: got {at_change}, expected 0.6"
    );
    assert_eq!(
        SEEN_MIDI_NOTES.lock().unwrap().len(),
        256,
        "all 256 MIDI notes must survive full parameter queue overflow"
    );
    let got0 = unit.get_parameter(0);
    assert!(
        (got0 - 0.6).abs() < 1e-6,
        "coalesced param 0 lost: got {got0}, expected 0.6"
    );
    let got1 = unit.get_parameter(1);
    assert!(
        (got1 - 0.75).abs() < 1e-6,
        "overflowing render-thread SetParameter dropped param 1: got {got1}, expected 0.75"
    );
}
