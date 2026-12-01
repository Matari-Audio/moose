//! Merit-checked hostile FFI contract tests for `moose-aax`.
//!
//! Exercises null pointers, out-of-range indices/lengths, panicking author
//! callbacks across audio/param/state/editor/factory boundaries, `PanicLatch`
//! tripping + short-circuiting, recovery semantics on `cb_reset`, and hostile
//! re-entrancy.

use std::ffi::{CString, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use moose_core::buffer::AudioBuffer;
use moose_core::bus::BusLayout;
use moose_core::config::AudioConfig;
use moose_core::editor::{Editor, EditorBuilder, PluginContext, RawWindowHandle};
use moose_core::events::EventList;
use moose_core::export::PluginExport;
use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
use moose_core::meters::MeterStore;
use moose_core::plugin::{PluginRuntime, PreparationConfig, PreparationError};
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::snapshot::SnapshotSlot;
use moose_core::state::{ForeignState, MigratedState, StateLoadError};
use moose_derive::Params;
use moose_params::{
    FloatParam, ParamFlags, ParamInfo, ParamProjection, ParamRange, ParamUnit, ParamValueKind,
    ProjectedValue,
};

use crate::ffi::{
    MOOSE_AAX_EVENT_END, MOOSE_AAX_EVENT_INVALID, MOOSE_AAX_EVENT_QUEUE_FULL,
    MOOSE_AAX_NATIVE_EVENT_CAP, MOOSE_AAX_NATIVE_EVENT_MIDI1, MOOSE_AAX_NATIVE_EVENT_SYSEX,
    MOOSE_AAX_SYSEX_POOL_CAP, MOOSE_AAX_VIEW_NSVIEW, MooseAaxHostSink, MooseAaxNativeEvent,
    MooseAaxParamInfo,
};
use crate::instance::AaxInstance;
use crate::{MOOSE_AAX_ABI_VERSION, callbacks};

const PROJ_PARAM_ID: u32 = 0x0100_0001;

#[derive(Default)]
struct FaultControls {
    panic_param_get: AtomicBool,
    panic_param_set: AtomicBool,
    panic_param_format: AtomicBool,
    panic_param_parse: AtomicBool,
    panic_save_state: AtomicBool,
    panic_process: AtomicBool,
    panic_prepare: AtomicBool,
    fail_prepare: AtomicBool,
    panic_editor_idle: AtomicBool,
    panic_editor_close: AtomicBool,
    param_get_calls: AtomicU32,
    param_set_calls: AtomicU32,
    save_state_calls: AtomicU32,
    process_calls: AtomicU32,
    editor_idle_calls: AtomicU32,
    editor_close_calls: AtomicU32,
}

struct FaultProjection;

impl ParamProjection<FaultParams> for FaultProjection {
    fn param_infos() -> &'static [ParamInfo] {
        static INFOS: std::sync::LazyLock<Vec<ParamInfo>> = std::sync::LazyLock::new(|| {
            vec![ParamInfo {
                id: PROJ_PARAM_ID,
                name: "FaultProj",
                short_name: "Flt",
                group: "",
                unit: ParamUnit::None,
                kind: ParamValueKind::Float,
                range: ParamRange::Linear { min: 0.0, max: 1.0 },
                default_plain: 0.5,
                flags: ParamFlags::AUTOMATABLE,
                midi_map: None,
                midi_channel: None,
            }]
        });
        &INFOS
    }

    fn get_normalized(params: &FaultParams, id: u32) -> Option<f64> {
        Self::get_plain(params, id)
    }

    fn get_plain(params: &FaultParams, id: u32) -> Option<f64> {
        if id != PROJ_PARAM_ID {
            return None;
        }
        params.faults.param_get_calls.fetch_add(1, Ordering::SeqCst);
        assert!(
            !params.faults.panic_param_get.load(Ordering::SeqCst),
            "injected param_get panic"
        );
        Some(0.5)
    }

    fn set_normalized(params: &FaultParams, id: u32, value: f64) -> Option<ProjectedValue> {
        Self::set_plain(params, id, value)
    }

    fn set_plain(params: &FaultParams, id: u32, value: f64) -> Option<ProjectedValue> {
        if id != PROJ_PARAM_ID {
            return None;
        }
        params.faults.param_set_calls.fetch_add(1, Ordering::SeqCst);
        assert!(
            !params.faults.panic_param_set.load(Ordering::SeqCst),
            "injected param_set panic"
        );
        let clamped = value.clamp(0.0, 1.0);
        Some(ProjectedValue {
            plain: clamped,
            normalized: clamped,
        })
    }

    fn format_value(params: &FaultParams, id: u32, value: f64) -> Option<String> {
        if id != PROJ_PARAM_ID {
            return None;
        }
        assert!(
            !params.faults.panic_param_format.load(Ordering::SeqCst),
            "injected param_format panic"
        );
        Some(format!("{value:.2}"))
    }

    fn parse_value(params: &FaultParams, id: u32, text: &str) -> Option<f64> {
        if id != PROJ_PARAM_ID {
            return None;
        }
        assert!(
            !params.faults.panic_param_parse.load(Ordering::SeqCst),
            "injected param_parse panic"
        );
        text.parse::<f64>().ok()
    }
}

#[derive(Params)]
#[params(projection = "FaultProjection")]
struct FaultParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 2)", default = 1.0)]
    gain: FloatParam,

    #[skip]
    faults: Arc<FaultControls>,
}

struct FaultEditor {
    faults: Arc<FaultControls>,
    open: bool,
}

impl Editor for FaultEditor {
    fn size(&self) -> (u32, u32) {
        (320, 200)
    }

    fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
        self.open = true;
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn close(&mut self) {
        self.open = false;
        self.faults
            .editor_close_calls
            .fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.faults.panic_editor_close.load(Ordering::SeqCst),
            "injected editor_close panic"
        );
    }

    fn idle(&mut self) {
        self.faults.editor_idle_calls.fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.faults.panic_editor_idle.load(Ordering::SeqCst),
            "injected editor_idle panic"
        );
    }
}

struct FaultPlugin {
    params: Arc<FaultParams>,
    meters: Arc<MeterStore>,
    snapshot: Arc<SnapshotSlot>,
}

impl PluginRuntime for FaultPlugin {
    type Sample = f32;

    fn info() -> PluginInfo {
        PluginInfo {
            name: "AAX Fault Plugin",
            vendor: "Moose Test",
            url: "https://example.invalid",
            version: "1.0.0",
            category: PluginCategory::Effect,
            description: None,
            clap_manual_url: None,
            clap_support_url: None,
            clap_features: &[],
            accepts_midi_in: true,
            emits_midi: true,
            midi_input_dialect: MidiDialect::Midi1,
            midi_output_dialect: MidiDialect::Midi1,
            midi_input_ports: 1,
            midi_output_ports: 1,
            bundle_id: "aax-fault",
            vst3_id: "com.moose.aax-fault",
            clap_id: "com.moose.aax-fault",
            fourcc: *b"AaxF",
            au_type: *b"aumf",
            au_manufacturer: *b"Moos",
            vst3_subcategory: None,
            preset_user_dir: None,
            preset_extension: "preset",
            vst3_name: None,
            clap_name: None,
            au_name: None,
            au3_name: None,
            mute_preview_output: false,
            automation: Automation::DEFAULT,
            legacy_au_keys: &[],
            legacy_aax_chunks: &[],
        }
    }

    fn bus_layouts() -> Vec<BusLayout> {
        vec![BusLayout::stereo()]
    }

    fn prepare(&mut self, _config: &PreparationConfig) -> Result<(), PreparationError> {
        assert!(
            !self.params.faults.panic_prepare.load(Ordering::SeqCst),
            "injected prepare panic"
        );
        if self.params.faults.fail_prepare.load(Ordering::SeqCst) {
            return Err(PreparationError::NotReady);
        }
        Ok(())
    }

    fn reset(&mut self, _config: &AudioConfig) {}

    fn process(
        &mut self,
        buffer: &mut AudioBuffer<'_, f32>,
        _events: &EventList,
        _ctx: &mut ProcessContext<'_>,
    ) -> ProcessStatus {
        self.params
            .faults
            .process_calls
            .fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.params.faults.panic_process.load(Ordering::SeqCst),
            "injected process panic"
        );
        let frames = buffer.num_samples();
        for ch in 0..buffer.num_output_channels() {
            for s in 0..frames {
                buffer.output(ch)[s] = buffer.input(ch)[s] * 0.5;
            }
        }
        ProcessStatus::Normal
    }

    fn save_state(&self) -> Vec<u8> {
        self.params
            .faults
            .save_state_calls
            .fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.params.faults.panic_save_state.load(Ordering::SeqCst),
            "injected save_state panic"
        );
        vec![1, 2, 3, 4]
    }

    fn load_state(&mut self, _data: &[u8]) -> Result<(), StateLoadError> {
        Ok(())
    }

    fn migrate_state(_foreign: &ForeignState<'_>) -> Option<MigratedState> {
        None
    }
}

impl PluginExport for FaultPlugin {
    type Params = FaultParams;

    fn create() -> Self {
        Self {
            params: Arc::new(FaultParams::default()),
            meters: MeterStore::new(),
            snapshot: SnapshotSlot::new(),
        }
    }

    fn params(&self) -> &Self::Params {
        self.params.as_ref()
    }

    fn params_arc(&self) -> Arc<Self::Params> {
        Arc::clone(&self.params)
    }

    fn meter_store(&self) -> Arc<MeterStore> {
        Arc::clone(&self.meters)
    }

    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        Arc::clone(&self.snapshot)
    }

    fn editor_builder(&self) -> EditorBuilder<Self::Params> {
        Box::new(|params: Arc<FaultParams>| {
            Some(Box::new(FaultEditor {
                faults: Arc::clone(&params.faults),
                open: false,
            }) as Box<dyn Editor>)
        })
    }
}

/// Plugin whose `info()` panics, used to prove `export_aax!` catches factory panics.
struct PanickingDescriptorPlugin;

impl PluginRuntime for PanickingDescriptorPlugin {
    type Sample = f32;

    fn info() -> PluginInfo {
        panic!("injected descriptor info panic");
    }

    fn bus_layouts() -> Vec<BusLayout> {
        vec![BusLayout::stereo()]
    }

    fn prepare(&mut self, _config: &PreparationConfig) -> Result<(), PreparationError> {
        Ok(())
    }

    fn reset(&mut self, _config: &AudioConfig) {}

    fn process(
        &mut self,
        _buffer: &mut AudioBuffer<'_, f32>,
        _events: &EventList,
        _ctx: &mut ProcessContext<'_>,
    ) -> ProcessStatus {
        ProcessStatus::Normal
    }
}

impl PluginExport for PanickingDescriptorPlugin {
    type Params = FaultParams;

    fn create() -> Self {
        Self
    }

    fn params(&self) -> &Self::Params {
        panic!("unused")
    }

    fn params_arc(&self) -> Arc<Self::Params> {
        Arc::new(FaultParams::default())
    }

    fn meter_store(&self) -> Arc<MeterStore> {
        MeterStore::new()
    }

    fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
        SnapshotSlot::new()
    }
}

mod panicking_export_probe {
    use super::PanickingDescriptorPlugin;
    crate::export_aax!(PanickingDescriptorPlugin);
}

fn instance_faults(ctx: *mut c_void) -> Arc<FaultControls> {
    // SAFETY: Caller passes a live `FaultPlugin` instance created by `create_with_sink`.
    let inst = unsafe { &*ctx.cast::<AaxInstance<FaultPlugin>>() };
    Arc::clone(&inst.params_arc.faults)
}

fn is_latched(ctx: *mut c_void) -> bool {
    // SAFETY: Caller passes a live `FaultPlugin` instance created by `create_with_sink`.
    let inst = unsafe { &*ctx.cast::<AaxInstance<FaultPlugin>>() };
    inst.panic_latch.is_failed()
}

fn run_stereo_block(ctx: *mut c_void, frames: u32, in_val: f32) -> (u32, Vec<f32>, Vec<f32>) {
    let cbs = callbacks::<FaultPlugin>();
    let len = frames as usize;
    let in_l = vec![in_val; len];
    let in_r = vec![in_val; len];
    let mut out_l = vec![9.0f32; len];
    let mut out_r = vec![9.0f32; len];
    let inputs = [in_l.as_ptr(), in_r.as_ptr()];
    let mut outputs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
    // SAFETY: `ctx` is live; both channel arrays hold 2 channels of `frames` samples.
    let status = unsafe {
        (cbs.process_native)(
            ctx,
            inputs.as_ptr(),
            outputs.as_mut_ptr(),
            2,
            2,
            1,
            1,
            frames,
            ptr::null(),
            0,
            MOOSE_AAX_EVENT_END,
            ptr::null(),
        )
    };
    (status, out_l, out_r)
}

#[test]
fn export_aax_macro_firewalls_panicking_descriptor() {
    assert_eq!(
        panicking_export_probe::__moose_aax_exports::moose_aax_abi_version(),
        MOOSE_AAX_ABI_VERSION
    );
    let desc = panicking_export_probe::__moose_aax_exports::moose_aax_descriptor();
    assert!(
        desc.is_null(),
        "panicking P::info() must return null from moose_aax_descriptor instead of unwinding"
    );
    let cbs = panicking_export_probe::__moose_aax_exports::moose_aax_callbacks();
    assert!(!cbs.is_null());
}

#[test]
#[allow(clippy::too_many_lines)]
fn null_and_hostile_inputs_across_every_vtable_entrypoint() {
    let cbs = callbacks::<FaultPlugin>();

    // 1. Null `ctx` across every single vtable entrypoint.
    let mut out_ptr = ptr::dangling_mut::<u8>();
    let mut out_ev = MooseAaxNativeEvent::default();
    let mut out_info = MooseAaxParamInfo::default();
    let mut out_plain = -1.0f64;
    let mut w = 0u32;
    let mut h = 0u32;
    let mut buf = [0 as std::os::raw::c_char; 32];
    let mut ids = [0u32; 4];
    let text = CString::new("0.5").unwrap();

    // SAFETY: Every call passes null `ctx` specifically to verify null-pointer guards.
    unsafe {
        (cbs.destroy)(ptr::null_mut());
        (cbs.reset)(ptr::null_mut(), 48_000.0, 64);
        (cbs.set_render_mode)(ptr::null_mut(), 2);
        assert_eq!(
            (cbs.process_native)(
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                2,
                2,
                1,
                1,
                16,
                ptr::null(),
                0,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        (cbs.begin_output_events)(ptr::null_mut(), 16);
        assert_eq!(
            (cbs.next_output_event)(ptr::null_mut(), &raw mut out_ev),
            MOOSE_AAX_EVENT_INVALID
        );
        (cbs.finish_output_events)(ptr::null_mut(), MOOSE_AAX_EVENT_END);
        assert_eq!((cbs.param_count)(ptr::null_mut()), 0);
        assert_eq!((cbs.param_ids)(ptr::null_mut(), ids.as_mut_ptr(), 4), 0);
        assert_eq!(
            (cbs.param_info_by_id)(ptr::null_mut(), 1, &raw mut out_info),
            0
        );
        assert_eq!(
            (cbs.param_get)(ptr::null_mut(), 1).to_bits(),
            0.0f64.to_bits()
        );
        (cbs.param_set)(ptr::null_mut(), 1, 0.5);
        assert_eq!(
            (cbs.param_format)(ptr::null_mut(), 1, 0.5, buf.as_mut_ptr(), 32),
            0
        );
        assert_eq!(
            (cbs.param_parse)(ptr::null_mut(), 1, text.as_ptr(), &raw mut out_plain),
            0
        );
        assert_eq!(
            (cbs.param_normalize)(ptr::null_mut(), 1, 0.5).to_bits(),
            0.0f64.to_bits()
        );
        assert_eq!(
            (cbs.param_denormalize)(ptr::null_mut(), 1, 0.5).to_bits(),
            0.0f64.to_bits()
        );
        assert_eq!((cbs.state_save)(ptr::null_mut(), &raw mut out_ptr), 0);
        assert!(
            out_ptr.is_null(),
            "state_save must clear *out_data even when ctx is null"
        );
        assert_eq!((cbs.state_load)(ptr::null_mut(), b"abc".as_ptr(), 3), 0);
        assert_eq!(
            (cbs.state_load_foreign)(ptr::null_mut(), 0x4A75_6365, b"abc".as_ptr(), 3),
            0
        );
        (cbs.state_free)(ptr::null_mut(), 0);
        assert_eq!((cbs.latency_samples)(ptr::null_mut()), 0);
        assert_eq!((cbs.tail_samples)(ptr::null_mut()), 0);
        (cbs.drain_host_queue)(ptr::null_mut());
        assert_eq!((cbs.editor_has)(ptr::null_mut()), 0);
        assert_eq!(
            (cbs.editor_get_size)(ptr::null_mut(), &raw mut w, &raw mut h),
            0
        );
        assert_eq!(
            (cbs.editor_open)(ptr::null_mut(), ptr::dangling_mut(), MOOSE_AAX_VIEW_NSVIEW),
            0
        );
        (cbs.editor_close)(ptr::null_mut());
        (cbs.editor_idle)(ptr::null_mut());
    }

    // 2. Live instance with null secondary pointers, oversized lengths, and invalid indices.
    // SAFETY: Null sink is explicitly accepted.
    let ctx = unsafe { (cbs.create_with_sink)(ptr::null()) };
    assert!(!ctx.is_null());
    // SAFETY: `ctx` is live; hostile sample rate / max frames are sanitized.
    unsafe { (cbs.reset)(ctx, f64::NAN, 0) };
    // SAFETY: Re-reset to clean 48 kHz / 64 frames for audio tests.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };

    let in_l = [0.25f32; 16];
    let in_r = [0.25f32; 16];
    let mut out_l = [7.0f32; 16];
    let mut out_r = [7.0f32; 16];
    let inputs = [in_l.as_ptr(), in_r.as_ptr()];
    let mut outputs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];

    // SAFETY: Live `ctx`; each call exercises a specific null/bounds guard.
    unsafe {
        // Null output/input pointer arrays with non-zero channel counts.
        assert_eq!(
            (cbs.process_native)(
                ctx,
                ptr::null(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                ptr::null(),
                0,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                ptr::null_mut(),
                2,
                2,
                1,
                1,
                16,
                ptr::null(),
                0,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        // Absurd channel count rejected before indexing arrays.
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                u32::MAX,
                2,
                1,
                1,
                16,
                ptr::null(),
                0,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        // Hostile events: null pointer with non-zero count, count > cap, oversized SysEx data_len.
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                ptr::null(),
                1,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        let dummy_ev = MooseAaxNativeEvent::default();
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                &raw const dummy_ev,
                MOOSE_AAX_NATIVE_EVENT_CAP + 1,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_QUEUE_FULL
        );
        // Hostile SysEx with data_len > MOOSE_AAX_SYSEX_POOL_CAP must be rejected BEFORE
        // `slice::from_raw_parts` dereferences `sysex`.
        let sysex_byte = 0xF0u8;
        let huge_sysex = MooseAaxNativeEvent {
            sample_offset: 0,
            kind: MOOSE_AAX_NATIVE_EVENT_SYSEX,
            data_len: MOOSE_AAX_SYSEX_POOL_CAP + 1,
            midi: [0; 4],
            sysex: &raw const sysex_byte,
        };
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                &raw const huge_sysex,
                1,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_QUEUE_FULL
        );
        // Null SysEx pointer with non-zero bounded length.
        let null_sysex = MooseAaxNativeEvent {
            sample_offset: 0,
            kind: MOOSE_AAX_NATIVE_EVENT_SYSEX,
            data_len: 4,
            midi: [0; 4],
            sysex: ptr::null(),
        };
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                &raw const null_sysex,
                1,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        // Invalid MIDI1 length and out-of-range sample_offset.
        let bad_midi = MooseAaxNativeEvent {
            sample_offset: 0,
            kind: MOOSE_AAX_NATIVE_EVENT_MIDI1,
            data_len: 4,
            midi: [0x90, 60, 100, 0],
            sysex: ptr::null(),
        };
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                &raw const bad_midi,
                1,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
        let bad_offset = MooseAaxNativeEvent {
            sample_offset: 16,
            kind: MOOSE_AAX_NATIVE_EVENT_MIDI1,
            data_len: 3,
            midi: [0x90, 60, 100, 0],
            sysex: ptr::null(),
        };
        assert_eq!(
            (cbs.process_native)(
                ctx,
                inputs.as_ptr(),
                outputs.as_mut_ptr(),
                2,
                2,
                1,
                1,
                16,
                &raw const bad_offset,
                1,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );

        // Null secondary pointers on param/state/output/editor callbacks.
        assert_eq!(
            (cbs.next_output_event)(ctx, ptr::null_mut()),
            MOOSE_AAX_EVENT_INVALID
        );
        assert_eq!((cbs.param_ids)(ctx, ptr::null_mut(), 4), 2);
        assert_eq!((cbs.param_info_by_id)(ctx, 1, ptr::null_mut()), 0);
        assert_eq!(
            (cbs.param_info_by_id)(ctx, 0xDEAD_BEEF, &raw mut out_info),
            0
        );
        assert_eq!(
            (cbs.param_get)(ctx, 0xDEAD_BEEF).to_bits(),
            0.0f64.to_bits()
        );
        (cbs.param_set)(ctx, 1, f64::NAN);
        (cbs.param_set)(ctx, 1, f64::INFINITY);
        assert_eq!((cbs.param_format)(ctx, 1, 0.5, ptr::null_mut(), 32), 0);
        assert_eq!((cbs.param_format)(ctx, 1, 0.5, buf.as_mut_ptr(), 0), 0);
        assert_eq!(
            (cbs.param_parse)(ctx, 1, ptr::null(), &raw mut out_plain),
            0
        );
        assert_eq!((cbs.param_parse)(ctx, 1, text.as_ptr(), ptr::null_mut()), 0);
        assert_eq!(
            (cbs.param_normalize)(ctx, 1, f64::NAN).to_bits(),
            0.0f64.to_bits()
        );
        assert_eq!(
            (cbs.param_denormalize)(ctx, 1, f64::INFINITY).to_bits(),
            0.0f64.to_bits()
        );
        assert_eq!((cbs.state_save)(ctx, ptr::null_mut()), 0);
        assert_eq!((cbs.state_load)(ctx, ptr::null(), 16), 0);
        assert_eq!((cbs.state_load)(ctx, b"x".as_ptr(), 0), 0);
        // Oversized state_load length must be rejected before `slice::from_raw_parts`.
        assert_eq!((cbs.state_load)(ctx, b"x".as_ptr(), u32::MAX), 0);
        assert_eq!(
            (cbs.state_load_foreign)(ctx, 0x4A75_6365, b"x".as_ptr(), u32::MAX),
            0
        );
        assert_eq!((cbs.editor_get_size)(ctx, ptr::null_mut(), &raw mut h), 0);
        assert_eq!((cbs.editor_get_size)(ctx, &raw mut w, ptr::null_mut()), 0);
        assert_eq!(
            (cbs.editor_open)(ctx, ptr::null_mut(), MOOSE_AAX_VIEW_NSVIEW),
            0
        );
        assert_eq!((cbs.editor_open)(ctx, ptr::dangling_mut(), 999), 0);

        // None of the hostile inputs above should have tripped PanicLatch.
        assert!(!is_latched(ctx));
        (cbs.destroy)(ctx);
    }
}

#[test]
fn param_get_and_set_panics_trip_latch_and_short_circuit() {
    let cbs = callbacks::<FaultPlugin>();
    // SAFETY: Null sink is accepted.
    let ctx = unsafe { (cbs.create_with_sink)(ptr::null()) };
    assert!(!ctx.is_null());
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    let faults = instance_faults(ctx);

    // 1. Read-only `cb_param_get` panic is contained without tripping `PanicLatch`.
    faults.panic_param_get.store(true, Ordering::SeqCst);
    // SAFETY: Live instance.
    let got = unsafe { (cbs.param_get)(ctx, PROJ_PARAM_ID) };
    assert_eq!(got.to_bits(), 0.0f64.to_bits());
    assert!(
        !is_latched(ctx),
        "read-only cb_param_get panic must not trip PanicLatch"
    );
    assert_eq!(faults.param_get_calls.load(Ordering::SeqCst), 1);

    // Clear the fault flag: read-only `cb_param_get` works again.
    faults.panic_param_get.store(false, Ordering::SeqCst);
    // SAFETY: Live instance.
    assert!((unsafe { (cbs.param_get)(ctx, PROJ_PARAM_ID) } - 0.5).abs() < 1e-12);
    assert_eq!(faults.param_get_calls.load(Ordering::SeqCst), 2);

    // 2. Mutating `cb_param_set` panic DOES trip `PanicLatch`.
    faults.panic_param_set.store(true, Ordering::SeqCst);
    // SAFETY: Live instance.
    unsafe { (cbs.param_set)(ctx, PROJ_PARAM_ID, 0.75) };
    assert!(is_latched(ctx), "cb_param_set panic must trip PanicLatch");
    assert_eq!(faults.param_set_calls.load(Ordering::SeqCst), 1);

    // Clear the fault flag: mutating callbacks (`param_set`, `process_native`) MUST
    // short-circuit, while `cb_state_save` and read-only metadata (`param_count`,
    // `param_get`, `latency_samples`, `tail_samples`) MUST keep succeeding!
    faults.panic_param_set.store(false, Ordering::SeqCst);
    let mut out_ptr = ptr::null_mut::<u8>();
    // SAFETY: Live instance.
    unsafe {
        (cbs.param_set)(ctx, PROJ_PARAM_ID, 0.25);
        assert!((cbs.param_get)(ctx, PROJ_PARAM_ID) - 0.5 < 1e-12);
        assert_eq!((cbs.param_count)(ctx), 2);
        let saved_len = (cbs.state_save)(ctx, &raw mut out_ptr);
        assert!(
            saved_len > 0 && !out_ptr.is_null(),
            "cb_state_save must succeed while PanicLatch is tripped"
        );
        (cbs.state_free)(out_ptr, saved_len);
        // Even 0-frame process_native must report INVALID when latched.
        assert_eq!(
            (cbs.process_native)(
                ctx,
                ptr::null(),
                ptr::null_mut(),
                0,
                0,
                0,
                0,
                0,
                ptr::null(),
                0,
                MOOSE_AAX_EVENT_END,
                ptr::null(),
            ),
            MOOSE_AAX_EVENT_INVALID
        );
    }
    let (st, out_l, out_r) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_INVALID);
    assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
    assert_eq!(
        faults.param_set_calls.load(Ordering::SeqCst),
        1,
        "latched cb_param_set must short-circuit"
    );
    assert_eq!(faults.save_state_calls.load(Ordering::SeqCst), 1);
    assert_eq!(faults.process_calls.load(Ordering::SeqCst), 0);

    // Clean reset clears latch.
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    assert!(!is_latched(ctx), "clean cb_reset must clear PanicLatch");

    // SAFETY: Destroy once.
    unsafe { (cbs.destroy)(ctx) };
}

#[test]
fn state_save_and_drain_host_queue_panics_trip_latch() {
    let cbs = callbacks::<FaultPlugin>();
    // SAFETY: Null sink is accepted.
    let ctx = unsafe { (cbs.create_with_sink)(ptr::null()) };
    assert!(!ctx.is_null());
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    let faults = instance_faults(ctx);

    // 1. Panic in `cb_state_save` is contained cleanly without tripping `PanicLatch`.
    faults.panic_save_state.store(true, Ordering::SeqCst);
    let mut out_ptr = ptr::dangling_mut::<u8>();
    // SAFETY: Live instance; `out_ptr` is a local out slot.
    let len = unsafe { (cbs.state_save)(ctx, &raw mut out_ptr) };
    assert_eq!(len, 0);
    assert!(
        out_ptr.is_null(),
        "state_save must leave *out_data == null on panic"
    );
    assert!(
        !is_latched(ctx),
        "cb_state_save panic must not trip PanicLatch"
    );
    assert_eq!(faults.save_state_calls.load(Ordering::SeqCst), 1);

    faults.panic_save_state.store(false, Ordering::SeqCst);
    // Subsequent state_save & process still work cleanly.
    // SAFETY: Live instance.
    let saved_len = unsafe { (cbs.state_save)(ctx, &raw mut out_ptr) };
    assert!(saved_len > 0 && !out_ptr.is_null());
    // SAFETY: Buffer allocated by `state_save`.
    unsafe { (cbs.state_free)(out_ptr, saved_len) };
    let (st, _, _) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_END);
    assert_eq!(faults.save_state_calls.load(Ordering::SeqCst), 2);
    assert_eq!(faults.process_calls.load(Ordering::SeqCst), 1);

    // 2. Open editor, then panic inside `drain_host_queue` (`editor.idle`) -> trips latch.
    assert_eq!(
        // SAFETY: Live instance; fake non-null handle accepted by FaultEditor.
        unsafe { (cbs.editor_open)(ctx, ptr::dangling_mut(), MOOSE_AAX_VIEW_NSVIEW) },
        1
    );
    faults.panic_editor_idle.store(true, Ordering::SeqCst);
    // SAFETY: Live instance on UI thread.
    unsafe { (cbs.drain_host_queue)(ctx) };
    assert!(
        is_latched(ctx),
        "drain_host_queue panic must trip PanicLatch"
    );
    assert_eq!(faults.editor_idle_calls.load(Ordering::SeqCst), 1);

    faults.panic_editor_idle.store(false, Ordering::SeqCst);
    // SAFETY: Live instance; subsequent drain & editor_idle short-circuit,
    // while `cb_state_save` and `cb_param_count` STILL succeed!
    unsafe {
        (cbs.drain_host_queue)(ctx);
        (cbs.editor_idle)(ctx);
        assert_eq!((cbs.param_count)(ctx), 2);
        let mut buf_ptr = ptr::null_mut::<u8>();
        let n = (cbs.state_save)(ctx, &raw mut buf_ptr);
        assert!(n > 0 && !buf_ptr.is_null());
        (cbs.state_free)(buf_ptr, n);
    }
    assert_eq!(
        faults.editor_idle_calls.load(Ordering::SeqCst),
        1,
        "latched drain_host_queue/editor_idle must not invoke editor.idle()"
    );

    // SAFETY: Destroy once.
    unsafe { (cbs.destroy)(ctx) };
}

#[test]
fn process_panic_preserves_state_save_and_param_count() {
    let cbs = callbacks::<FaultPlugin>();
    // SAFETY: Null sink is accepted.
    let ctx = unsafe { (cbs.create_with_sink)(ptr::null()) };
    assert!(!ctx.is_null());
    // SAFETY: Live instance.
    unsafe {
        (cbs.reset)(ctx, 48_000.0, 64);
        (cbs.param_set)(ctx, 1, 1.75);
    }
    let faults = instance_faults(ctx);

    // Trip `PanicLatch` inside audio-thread `process_native`.
    faults.panic_process.store(true, Ordering::SeqCst);
    let (st, out_l, out_r) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_INVALID);
    assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
    assert!(is_latched(ctx));
    faults.panic_process.store(false, Ordering::SeqCst);

    // Read-only metadata & `cb_state_save` MUST succeed and preserve user state while latched!
    let mut out_ptr = ptr::null_mut::<u8>();
    // SAFETY: Live instance.
    unsafe {
        assert_eq!((cbs.param_count)(ctx), 2);
        assert!(((cbs.param_get)(ctx, 1) - 1.75).abs() < 1e-6);
        let len = (cbs.state_save)(ctx, &raw mut out_ptr);
        assert!(len > 0 && !out_ptr.is_null());
        let saved = std::slice::from_raw_parts(out_ptr, len as usize);
        let inst = &*ctx.cast::<AaxInstance<FaultPlugin>>();
        let deserialized =
            moose_core::state::deserialize_state(saved, inst.plugin_id_hash).unwrap();
        assert!(
            deserialized
                .params
                .iter()
                .any(|&(id, v)| id == 1 && (v - 1.75).abs() < 1e-6),
            "saved state must preserve live gain value: {:?}",
            deserialized.params
        );
        assert_eq!(
            deserialized.extra.as_deref(),
            Some(&[1u8, 2, 3, 4][..]),
            "saved state must preserve custom plugin state"
        );
        (cbs.state_free)(out_ptr, len);
        (cbs.destroy)(ctx);
    }
}

#[test]
fn process_and_reset_panic_latch_recovery_contract() {
    let cbs = callbacks::<FaultPlugin>();
    // SAFETY: Null sink is accepted.
    let ctx = unsafe { (cbs.create_with_sink)(ptr::null()) };
    assert!(!ctx.is_null());
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    let faults = instance_faults(ctx);

    // Sanity: clean process works.
    let (st, out_l, _) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_END);
    assert!((out_l[0] - 0.5).abs() < 1e-6);
    assert_eq!(faults.process_calls.load(Ordering::SeqCst), 1);

    // 1. Panic inside audio-thread `process`.
    faults.panic_process.store(true, Ordering::SeqCst);
    let (st, out_l, out_r) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_INVALID);
    assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
    assert!(is_latched(ctx));
    assert_eq!(faults.process_calls.load(Ordering::SeqCst), 2);

    // Subsequent process short-circuits even after clearing fault flag.
    faults.panic_process.store(false, Ordering::SeqCst);
    let (st, out_l, _) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_INVALID);
    assert!(out_l.iter().all(|&s| s == 0.0));
    assert_eq!(faults.process_calls.load(Ordering::SeqCst), 2);

    // 2. A panicking `cb_reset` MUST NOT clear PanicLatch or mark audio prepared.
    faults.panic_prepare.store(true, Ordering::SeqCst);
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    assert!(
        is_latched(ctx),
        "panicking cb_reset must keep PanicLatch tripped"
    );
    faults.panic_prepare.store(false, Ordering::SeqCst);

    // 3. A failing `Err` `cb_reset` MUST NOT clear PanicLatch either.
    faults.fail_prepare.store(true, Ordering::SeqCst);
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    assert!(
        is_latched(ctx),
        "failing cb_reset must keep PanicLatch tripped"
    );
    faults.fail_prepare.store(false, Ordering::SeqCst);

    // 4. Clean `cb_reset` clears PanicLatch and resumes audio processing.
    // SAFETY: Live instance.
    unsafe { (cbs.reset)(ctx, 48_000.0, 64) };
    assert!(!is_latched(ctx));
    let (st, out_l, _) = run_stereo_block(ctx, 16, 1.0);
    assert_eq!(st, MOOSE_AAX_EVENT_END);
    assert!((out_l[0] - 0.5).abs() < 1e-6);
    assert_eq!(faults.process_calls.load(Ordering::SeqCst), 3);

    // SAFETY: Destroy once.
    unsafe { (cbs.destroy)(ctx) };
}

#[test]
fn destroy_releases_host_sink_even_when_editor_close_panics() {
    unsafe extern "C" fn on_release(ud: *mut c_void) {
        // SAFETY: `ud` points to `released` which outlives the plugin instance.
        unsafe { &*ud.cast::<AtomicU32>() }.fetch_add(1, Ordering::SeqCst);
    }

    let released = Box::new(AtomicU32::new(0));
    let sink = MooseAaxHostSink {
        size: u32::try_from(std::mem::size_of::<MooseAaxHostSink>()).unwrap(),
        user_data: ptr::from_ref(released.as_ref()).cast_mut().cast(),
        release_user_data: Some(on_release),
        ..MooseAaxHostSink::default()
    };

    let cbs = callbacks::<FaultPlugin>();
    // SAFETY: `sink` and `released` outlive the instance.
    let ctx = unsafe { (cbs.create_with_sink)(&raw const sink) };
    assert!(!ctx.is_null());
    let faults = instance_faults(ctx);
    assert_eq!(
        // SAFETY: Live instance; opens FaultEditor.
        unsafe { (cbs.editor_open)(ctx, ptr::dangling_mut(), MOOSE_AAX_VIEW_NSVIEW) },
        1
    );
    faults.panic_editor_close.store(true, Ordering::SeqCst);

    // SAFETY: Destroy once; `editor.close()` panics internally, yet `Box::from_raw` and
    // `AaxHostSink::drop` must still run!
    unsafe { (cbs.destroy)(ctx) };

    assert_eq!(faults.editor_close_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        released.load(Ordering::SeqCst),
        1,
        "AaxHostSink::release_user_data must still run when editor.close() panics during destroy"
    );
}

#[test]
fn hostile_editor_reentrancy_rejected_cleanly() {
    let cbs = callbacks::<FaultPlugin>();
    // SAFETY: Null sink is accepted.
    let ctx = unsafe { (cbs.create_with_sink)(ptr::null()) };
    assert!(!ctx.is_null());
    // SAFETY: Live instance; shared reference only.
    let inst = unsafe { &*ctx.cast::<AaxInstance<FaultPlugin>>() };
    let held = inst.gui.enter();

    let mut w = 777u32;
    let mut h = 888u32;
    // SAFETY: Live instance; GUI cell is held to simulate hostile re-entry.
    unsafe {
        assert_eq!((cbs.editor_has)(ctx), 0);
        assert_eq!((cbs.editor_get_size)(ctx, &raw mut w, &raw mut h), 0);
        assert_eq!((w, h), (777, 888));
        assert_eq!(
            (cbs.editor_open)(ctx, ptr::dangling_mut(), MOOSE_AAX_VIEW_NSVIEW),
            0
        );
        (cbs.editor_idle)(ctx);
        (cbs.editor_close)(ctx);
    }

    drop(held);
    // SAFETY: Destroy once.
    unsafe { (cbs.destroy)(ctx) };
}
