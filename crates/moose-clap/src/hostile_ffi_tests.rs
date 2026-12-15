//! Merit-checked hostile FFI contract tests for `moose-clap`.
//!
//! Exercises:
//! - Null `plugin`, null `plugin_data`, null output/input/stream/event/buffer/descriptor pointers
//!   across every guarded `extern "C"` entrypoint (core, params, all 15 `ports.rs` callbacks,
//!   remote controls, state, GUI, latency/tail/render, `note_name`, `voice_info`, `track_info`,
//!   `param_indication`, `context_menu`, presets, and `clap-draft` / `wayland_nested`).
//! - `export_clap!` macro factory & entry panic firewalls.
//! - Panicking author callbacks on BOTH main thread (`on_main_thread`, `params_get_value`,
//!   `params_flush`, `state_save`, `remote_controls_count`, `note_name_count`, `activate`) and
//!   audio thread (`process`, `reset`), proving panics are contained, `PanicLatch` is tripped,
//!   subsequent calls short-circuit without invoking plugin code, and clean `activate` recovers.
//! - Out-of-range parameter/bus/port/config indices, invalid sample rate / frame bounds,
//!   state-transition guards (`audio_ports_config_select` while active,
//!   `ports_activation_set_active` while processing), and hostile re-entrancy.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_PARAM_VALUE, clap_event_header, clap_event_param_value,
    clap_input_events, clap_output_events,
};
use clap_sys::ext::ambisonic::clap_ambisonic_config;
use clap_sys::ext::audio_ports::clap_audio_port_info;
use clap_sys::ext::audio_ports_config::clap_audio_ports_config;
use clap_sys::ext::configurable_audio_ports::clap_audio_port_configuration_request;
use clap_sys::ext::context_menu::{
    CLAP_CONTEXT_MENU_TARGET_KIND_GLOBAL, CLAP_EXT_CONTEXT_MENU, clap_context_menu_builder,
    clap_context_menu_target, clap_plugin_context_menu,
};
use clap_sys::ext::gui::{clap_gui_resize_hints, clap_window};
use clap_sys::ext::note_name::{CLAP_EXT_NOTE_NAME, clap_note_name, clap_plugin_note_name};
use clap_sys::ext::note_ports::clap_note_port_info;
use clap_sys::ext::param_indication::{CLAP_EXT_PARAM_INDICATION, clap_plugin_param_indication};
use clap_sys::ext::params::clap_param_info;
use clap_sys::ext::remote_controls::clap_remote_controls_page;
use clap_sys::ext::state_context::CLAP_STATE_CONTEXT_FOR_PRESET;
use clap_sys::ext::thread_pool::{CLAP_EXT_THREAD_POOL, clap_plugin_thread_pool};
use clap_sys::ext::track_info::{CLAP_EXT_TRACK_INFO, clap_plugin_track_info};
use clap_sys::ext::voice_info::{CLAP_EXT_VOICE_INFO, clap_plugin_voice_info, clap_voice_info};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::factory::preset_discovery::CLAP_PRESET_DISCOVERY_LOCATION_FILE;
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
#[cfg(not(feature = "rt-paranoid"))]
use clap_sys::process::CLAP_PROCESS_SLEEP;
use clap_sys::process::{CLAP_PROCESS_CONTINUE, CLAP_PROCESS_ERROR, clap_process};
use clap_sys::stream::clap_ostream;
use moose_core::buffer::AudioBuffer;
use moose_core::bus::BusLayout;
use moose_core::config::AudioConfig;
use moose_core::editor::{Editor, EditorBuilder, PluginContext, RawWindowHandle};
use moose_core::events::EventList;
use moose_core::export::PluginExport;
use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
use moose_core::main_thread::{MainThreadHooks, NoteName, VoiceInfo};
use moose_core::meters::MeterStore;
use moose_core::plugin::{PluginRuntime, PreparationConfig, PreparationError};
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::snapshot::SnapshotSlot;
use moose_core::thread::MainThread;
use moose_params::{
    FloatParam, ParamFlags, ParamInfo, ParamProjection, ParamRange, ParamUnit, ParamValueKind,
    ParameterPresentation, ProjectedValue,
};

use crate::data::ClapPluginData;
use crate::gui::{
    clap_plugin_get_extension, gui_adjust_size, gui_can_resize, gui_create, gui_destroy,
    gui_get_preferred_api, gui_get_resize_hints, gui_get_size, gui_hide, gui_is_api_supported,
    gui_set_parent, gui_set_scale, gui_set_size, gui_set_transient, gui_show, gui_suggest_title,
    latency_get, render_has_hard_realtime, render_set, tail_get,
};
use crate::params_ext::{
    params_count, params_flush, params_get_info, params_get_value, params_text_to_value,
    params_value_to_text,
};
use crate::plugin::{
    clap_plugin_activate, clap_plugin_deactivate, clap_plugin_destroy, clap_plugin_init,
    clap_plugin_on_main_thread, clap_plugin_reset, clap_plugin_start_processing,
    clap_plugin_stop_processing,
};
use crate::ports::{
    ambisonic_get_config, ambisonic_is_config_supported, audio_ports_config_count,
    audio_ports_config_get, audio_ports_config_select, audio_ports_count, audio_ports_get,
    configurable_ports_apply, configurable_ports_can_apply, note_ports_count, note_ports_get,
    ports_activation_set_active, ports_activation_while_processing, surround_map, surround_mask,
};
use crate::presets::discovery_factory;
use crate::process::clap_plugin_process;
use crate::remote_controls::{remote_controls_count, remote_controls_get};
use crate::state_ext::{
    preset_load_from_location, state_context_load, state_context_save, state_load, state_save,
};
use crate::{CLAP_VERSION, DescriptorHolder, create_plugin_instance, data_from_plugin};

const PROJ_PARAM_ID: u32 = 0x0100_0001;

#[derive(Default)]
struct FaultControls {
    panic_param_get: AtomicBool,
    panic_param_set: AtomicBool,
    panic_presentation: AtomicBool,
    panic_save_state: AtomicBool,
    panic_note_names: AtomicBool,
    panic_prepare: AtomicBool,
    panic_reset: AtomicBool,
    panic_process: AtomicBool,
    presentation_rev: AtomicU64,
    param_get_calls: AtomicU32,
    param_set_calls: AtomicU32,
    presentation_calls: AtomicU32,
    save_state_calls: AtomicU32,
    note_names_calls: AtomicU32,
    process_calls: AtomicU32,
    reset_calls: AtomicU32,
    host_callback_requests: AtomicU32,
    host_restart_requests: AtomicU32,
    host_logs: Mutex<Vec<String>>,
    loaded_states: Mutex<Vec<Vec<u8>>>,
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
            "injected clap param_get panic"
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
            "injected clap param_set panic"
        );
        let clamped = value.clamp(0.0, 1.0);
        Some(ProjectedValue {
            plain: clamped,
            normalized: clamped,
        })
    }
}

#[derive(moose_derive::Params)]
#[params(
    projection = "FaultProjection",
    presentation = "check_presentation",
    presentation_revision = "check_presentation_revision"
)]
struct FaultParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 2)", default = 1.0)]
    gain: FloatParam,

    #[skip]
    faults: Arc<FaultControls>,
}

impl FaultParams {
    fn check_presentation(&self, _id: u32) -> Option<ParameterPresentation> {
        self.faults
            .presentation_calls
            .fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.faults.panic_presentation.load(Ordering::SeqCst),
            "injected clap presentation panic"
        );
        None
    }

    fn check_presentation_revision(&self) -> u64 {
        self.faults.presentation_rev.load(Ordering::SeqCst)
    }
}

struct FaultHooks {
    faults: Arc<FaultControls>,
}

impl MainThreadHooks for FaultHooks {
    fn note_names(&self, _cx: &MainThread) -> Vec<NoteName> {
        self.faults.note_names_calls.fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.faults.panic_note_names.load(Ordering::SeqCst),
            "injected clap note_names panic"
        );
        vec![NoteName {
            name: "Kick".into(),
            port: None,
            key: Some(36),
            channel: None,
        }]
    }

    fn voice_info(&self, _cx: &MainThread) -> Option<VoiceInfo> {
        Some(VoiceInfo {
            count: 1,
            capacity: 8,
            overlapping_notes: false,
        })
    }
}

struct DummyEditor;

impl Editor for DummyEditor {
    fn size(&self) -> (u32, u32) {
        (400, 300)
    }

    fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}

    fn close(&mut self) {}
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
            name: "CLAP Fault Plugin",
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
            bundle_id: "clap-fault",
            vst3_id: "com.moose.clap-fault",
            clap_id: "com.moose.clap-fault",
            fourcc: *b"ClpF",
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
        vec![BusLayout::stereo(), BusLayout::mono()]
    }

    fn prepare(&mut self, _config: &PreparationConfig) -> Result<(), PreparationError> {
        assert!(
            !self.params.faults.panic_prepare.load(Ordering::SeqCst),
            "injected clap prepare panic"
        );
        Ok(())
    }

    fn reset(&mut self, _config: &AudioConfig) {
        self.params
            .faults
            .reset_calls
            .fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.params.faults.panic_reset.load(Ordering::SeqCst),
            "injected clap reset panic"
        );
    }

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
            "injected clap process panic"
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
            "injected clap save_state panic"
        );
        vec![1, 2, 3, 4]
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), moose_core::state::StateLoadError> {
        self.params
            .faults
            .loaded_states
            .lock()
            .unwrap()
            .push(data.to_vec());
        Ok(())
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

    fn main_thread(&self) -> Box<dyn MainThreadHooks> {
        Box::new(FaultHooks {
            faults: Arc::clone(&self.params.faults),
        })
    }

    fn editor_builder(&self) -> EditorBuilder<Self::Params> {
        Box::new(|_params: Arc<FaultParams>| Some(Box::new(DummyEditor) as Box<dyn Editor>))
    }
}

struct PanickingInfoPlugin;

impl PluginRuntime for PanickingInfoPlugin {
    type Sample = f32;

    fn info() -> PluginInfo {
        panic!("injected clap P::info() panic");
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

impl PluginExport for PanickingInfoPlugin {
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

mod panicking_clap_export {
    use super::PanickingInfoPlugin;
    crate::export_clap!(PanickingInfoPlugin);
    pub fn clap_entry() -> &'static clap_sys::entry::clap_plugin_entry {
        &_clap_entry::clap_entry
    }
}

unsafe extern "C" fn host_request_callback(host: *const clap_host) {
    if !host.is_null() {
        // SAFETY: `host.host_data` is either null or points to `FaultControls`.
        let hd = unsafe { (*host).host_data };
        if !hd.is_null() {
            // SAFETY: `hd` points to the test's `FaultControls` which outlives the plugin.
            unsafe { &*hd.cast::<FaultControls>() }
                .host_callback_requests
                .fetch_add(1, Ordering::SeqCst);
        }
    }
}

unsafe extern "C" fn host_request_restart(host: *const clap_host) {
    if !host.is_null() {
        // SAFETY: `host.host_data` is either null or points to `FaultControls`.
        let hd = unsafe { (*host).host_data };
        if !hd.is_null() {
            // SAFETY: `hd` points to the test's `FaultControls` which outlives the plugin.
            unsafe { &*hd.cast::<FaultControls>() }
                .host_restart_requests
                .fetch_add(1, Ordering::SeqCst);
        }
    }
}

unsafe extern "C" fn host_log_cb(
    host: *const clap_host,
    _severity: clap_sys::ext::log::clap_log_severity,
    msg: *const c_char,
) {
    if !host.is_null() && !msg.is_null() {
        // SAFETY: `host.host_data` is either null or points to `FaultControls`.
        let hd = unsafe { (*host).host_data };
        if !hd.is_null() {
            // SAFETY: `msg` is a NUL-terminated C string from `HostHandle::log`.
            let text = unsafe { CStr::from_ptr(msg) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `hd` points to the test's `FaultControls` which outlives the plugin.
            unsafe { &*hd.cast::<FaultControls>() }
                .host_logs
                .lock()
                .unwrap()
                .push(text);
        }
    }
}

unsafe extern "C" fn host_get_extension(
    _host: *const clap_host,
    id: *const c_char,
) -> *const c_void {
    static LOG_EXT: clap_sys::ext::log::clap_host_log = clap_sys::ext::log::clap_host_log {
        log: Some(host_log_cb),
    };
    if id.is_null() {
        return ptr::null();
    }
    // SAFETY: `id` is a static CLAP extension C string.
    if unsafe { CStr::from_ptr(id) } == clap_sys::ext::log::CLAP_EXT_LOG {
        (&raw const LOG_EXT).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn dummy_in_size(_list: *const clap_input_events) -> u32 {
    0
}

unsafe extern "C" fn dummy_in_get(
    _list: *const clap_input_events,
    _index: u32,
) -> *const clap_event_header {
    ptr::null()
}

unsafe extern "C" fn dummy_out_push(
    _list: *const clap_output_events,
    _event: *const clap_event_header,
) -> bool {
    true
}

unsafe extern "C" fn vec_write(s: *const clap_ostream, bytes: *const c_void, size: u64) -> i64 {
    if s.is_null() || bytes.is_null() {
        return -1;
    }
    // SAFETY: `s.ctx` points to our local `Vec<u8>` outliving the call.
    let buf = unsafe { &mut *(*s).ctx.cast::<Vec<u8>>() };
    let n = usize::try_from(size).unwrap_or(0);
    // SAFETY: `bytes` points to `n` readable bytes from the plugin.
    buf.extend_from_slice(unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), n) });
    i64::try_from(n).unwrap_or(-1)
}

struct LiveFault {
    _descriptor: Box<DescriptorHolder>,
    _host: Box<clap_host>,
    plugin: *const clap_plugin,
    faults: Arc<FaultControls>,
}

impl LiveFault {
    fn new() -> Self {
        let descriptor = Box::new(DescriptorHolder::new(&FaultPlugin::info()));
        // SAFETY: `clap_host` is a repr(C) POD struct whose callbacks are `Option`.
        let mut host: Box<clap_host> = Box::new(unsafe { std::mem::zeroed() });
        host.clap_version = CLAP_VERSION;
        host.request_callback = Some(host_request_callback);
        host.request_restart = Some(host_request_restart);
        host.get_extension = Some(host_get_extension);

        // SAFETY: Both `descriptor` and `host` live in `Box`es owned by `LiveFault` and outlive
        // `plugin` (which is destroyed in `Drop`).
        let plugin = unsafe {
            create_plugin_instance::<FaultPlugin>(
                &raw const descriptor.descriptor,
                &raw const *host,
            )
        };
        assert!(!plugin.is_null());
        // SAFETY: `plugin` was just created above.
        assert!(unsafe { clap_plugin_init::<FaultPlugin>(plugin) });
        // SAFETY: `plugin` is live.
        let faults = Arc::clone(
            &unsafe { data_from_plugin::<FaultPlugin>(plugin) }
                .params_arc
                .faults,
        );
        host.host_data = Arc::as_ptr(&faults).cast_mut().cast();
        Self {
            _descriptor: descriptor,
            _host: host,
            plugin,
            faults,
        }
    }

    fn data(&self) -> &ClapPluginData<FaultPlugin> {
        // SAFETY: `self.plugin` is live until `Drop`.
        unsafe { data_from_plugin::<FaultPlugin>(self.plugin) }
    }

    fn run_stereo_process(&self, frames: u32, in_val: f32) -> (i32, Vec<f32>, Vec<f32>) {
        let len = frames as usize;
        let mut in_l = vec![in_val; len];
        let mut in_r = vec![in_val; len];
        let mut out_l = vec![9.0f32; len];
        let mut out_r = vec![9.0f32; len];
        let mut in_ptrs = [in_l.as_mut_ptr(), in_r.as_mut_ptr()];
        let mut out_ptrs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
        let in_buf = clap_audio_buffer {
            data32: in_ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let mut out_buf = clap_audio_buffer {
            data32: out_ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let in_events = clap_input_events {
            ctx: ptr::null_mut(),
            size: Some(dummy_in_size),
            get: Some(dummy_in_get),
        };
        let out_events = clap_output_events {
            ctx: ptr::null_mut(),
            try_push: Some(dummy_out_push),
        };
        let proc = clap_process {
            steady_time: 0,
            frames_count: frames,
            transport: ptr::null(),
            audio_inputs: &raw const in_buf,
            audio_outputs: &raw mut out_buf,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: &raw const in_events,
            out_events: &raw const out_events,
        };
        // SAFETY: `self.plugin` is live and `proc` references valid stack buffers for this call.
        let status = unsafe { clap_plugin_process::<FaultPlugin>(self.plugin, &raw const proc) };
        (status, out_l, out_r)
    }
}

impl Drop for LiveFault {
    fn drop(&mut self) {
        // SAFETY: `self.plugin` was created in `LiveFault::new` and is destroyed once here before
        // `_host` and `_descriptor` drop.
        unsafe { clap_plugin_destroy::<FaultPlugin>(self.plugin) };
    }
}

#[test]
fn export_clap_macro_firewalls_panicking_entry_and_factory() {
    let entry: &clap_plugin_entry = panicking_clap_export::clap_entry();
    // SAFETY: `entry.init` accepts null path and must catch `P::info()` panic cleanly.
    assert!(!unsafe { entry.init.unwrap()(ptr::null()) });
    // SAFETY: `entry.get_factory` null-checks `factory_id`.
    assert!(unsafe { entry.get_factory.unwrap()(ptr::null()) }.is_null());

    // SAFETY: `CLAP_PLUGIN_FACTORY_ID` is a static CStr.
    let factory_ptr = unsafe { entry.get_factory.unwrap()(CLAP_PLUGIN_FACTORY_ID.as_ptr()) }
        .cast::<clap_plugin_factory>();
    assert!(!factory_ptr.is_null());
    // SAFETY: `factory_ptr` points to the static `FACTORY` inside `export_clap!`.
    let factory = unsafe { &*factory_ptr };

    // SAFETY: Panicking `P::info()` inside `get_plugin_descriptor` must return null, not unwind.
    assert!(unsafe { factory.get_plugin_descriptor.unwrap()(factory_ptr, 0) }.is_null());
    // SAFETY: Out-of-range index returns null.
    assert!(unsafe { factory.get_plugin_descriptor.unwrap()(factory_ptr, 1) }.is_null());

    assert!(
        // SAFETY: Null host/id return null cleanly.
        unsafe { factory.create_plugin.unwrap()(factory_ptr, ptr::null(), ptr::null()) }.is_null()
    );

    // SAFETY: Zeroed POD `clap_host` with compatible CLAP version; `P::info()` panics and must
    // return null instead of unwinding.
    let mut host: clap_host = unsafe { std::mem::zeroed() };
    host.clap_version = CLAP_VERSION;
    assert!(
        // SAFETY: `factory_ptr` and `host` are live and id is a valid CStr.
        unsafe { factory.create_plugin.unwrap()(factory_ptr, &raw const host, c"any.id".as_ptr()) }
            .is_null()
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn null_pointers_and_null_plugin_data_across_every_entrypoint() {
    // SAFETY: Zeroed POD `clap_plugin` has `plugin_data == null_mut()`.
    let null_data_plugin: clap_plugin = unsafe { std::mem::zeroed() };
    let bad_plugins = [ptr::null::<clap_plugin>(), &raw const null_data_plugin];

    // `create_plugin_instance` rejects null descriptor cleanly.
    // SAFETY: Testing explicit null-descriptor guard.
    unsafe {
        assert!(create_plugin_instance::<FaultPlugin>(ptr::null(), ptr::null()).is_null());
        let host: clap_host = std::mem::zeroed();
        assert!(create_plugin_instance::<FaultPlugin>(ptr::null(), &raw const host).is_null());
    }

    let mut param_info: clap_param_info =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut val = 0.0f64;
    let mut text_buf = [0 as c_char; 32];
    let text = CString::new("0.5").unwrap();
    let mut audio_port: clap_audio_port_info =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut note_port: clap_note_port_info =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut port_cfg: clap_audio_ports_config =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut ambi_cfg: clap_ambisonic_config =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut map_buf = [0u8; 8];
    let mut rc_page: clap_remote_controls_page =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut gui_w = 0u32;
    let mut gui_h = 0u32;
    let mut hints: clap_gui_resize_hints =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };
    let mut api_out: *const c_char = ptr::null();
    let mut is_floating = false;
    let win: clap_window =
        // SAFETY: repr(C) POD.
        unsafe { std::mem::zeroed() };

    // 1. Sweep null `plugin` AND non-null `plugin` with null `plugin_data`.
    for &p in &bad_plugins {
        // SAFETY: Every call exercises explicit null-plugin / null-plugin_data guards.
        unsafe {
            assert!(!clap_plugin_init::<FaultPlugin>(p));
            clap_plugin_destroy::<FaultPlugin>(p);
            assert!(!clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
            clap_plugin_deactivate::<FaultPlugin>(p);
            assert!(!clap_plugin_start_processing::<FaultPlugin>(p));
            clap_plugin_stop_processing::<FaultPlugin>(p);
            clap_plugin_reset::<FaultPlugin>(p);
            clap_plugin_on_main_thread::<FaultPlugin>(p);
            assert!(clap_plugin_get_extension::<FaultPlugin>(p, c"clap.params".as_ptr()).is_null());
            assert_eq!(
                clap_plugin_process::<FaultPlugin>(p, ptr::null()),
                CLAP_PROCESS_ERROR
            );

            assert_eq!(params_count::<FaultPlugin>(p), 0);
            assert!(!params_get_info::<FaultPlugin>(p, 0, &raw mut param_info));
            assert!(!params_get_value::<FaultPlugin>(p, 1, &raw mut val));
            assert!(!params_value_to_text::<FaultPlugin>(
                p,
                1,
                0.5,
                text_buf.as_mut_ptr(),
                32
            ));
            assert!(!params_text_to_value::<FaultPlugin>(
                p,
                1,
                text.as_ptr(),
                &raw mut val
            ));
            params_flush::<FaultPlugin>(p, ptr::null(), ptr::null());

            // All 15 `ports.rs` callbacks.
            assert_eq!(audio_ports_count::<FaultPlugin>(p, true), 0);
            assert!(!audio_ports_get::<FaultPlugin>(
                p,
                0,
                true,
                &raw mut audio_port
            ));
            assert!(!surround_mask::<FaultPlugin>(p, 0));
            assert_eq!(
                surround_map::<FaultPlugin>(p, true, 0, map_buf.as_mut_ptr(), 8),
                0
            );
            assert!(!ambisonic_is_config_supported::<FaultPlugin>(
                p,
                &raw const ambi_cfg
            ));
            assert!(!ambisonic_get_config::<FaultPlugin>(
                p,
                true,
                0,
                &raw mut ambi_cfg
            ));
            assert_eq!(audio_ports_config_count::<FaultPlugin>(p), 0);
            assert!(!audio_ports_config_get::<FaultPlugin>(
                p,
                0,
                &raw mut port_cfg
            ));
            assert!(!audio_ports_config_select::<FaultPlugin>(p, 0));
            assert!(!configurable_ports_can_apply::<FaultPlugin>(
                p,
                ptr::null(),
                1
            ));
            assert!(!configurable_ports_apply::<FaultPlugin>(p, ptr::null(), 1));
            assert!(!ports_activation_while_processing(p));
            assert!(!ports_activation_set_active::<FaultPlugin>(
                p, true, 0, true, 0
            ));
            assert_eq!(note_ports_count::<FaultPlugin>(p, true), 0);
            assert!(!note_ports_get::<FaultPlugin>(
                p,
                0,
                true,
                &raw mut note_port
            ));

            assert_eq!(remote_controls_count::<FaultPlugin>(p), 0);
            assert!(!remote_controls_get::<FaultPlugin>(p, 0, &raw mut rc_page));

            assert!(!state_save::<FaultPlugin>(p, ptr::null()));
            assert!(!state_load::<FaultPlugin>(p, ptr::null()));
            assert!(!state_context_save::<FaultPlugin>(
                p,
                ptr::null(),
                CLAP_STATE_CONTEXT_FOR_PRESET
            ));
            assert!(!state_context_load::<FaultPlugin>(
                p,
                ptr::null(),
                CLAP_STATE_CONTEXT_FOR_PRESET
            ));
            assert!(!preset_load_from_location::<FaultPlugin>(
                p,
                CLAP_PRESET_DISCOVERY_LOCATION_FILE,
                ptr::null(),
                ptr::null()
            ));

            assert!(!gui_is_api_supported::<FaultPlugin>(p, ptr::null(), false));
            assert!(!gui_get_preferred_api::<FaultPlugin>(
                p,
                &raw mut api_out,
                &raw mut is_floating
            ));
            assert!(!gui_create::<FaultPlugin>(p, ptr::null(), false));
            gui_destroy::<FaultPlugin>(p);
            assert!(!gui_set_scale::<FaultPlugin>(p, 1.0));
            assert!(!gui_get_size::<FaultPlugin>(
                p,
                &raw mut gui_w,
                &raw mut gui_h
            ));
            assert!(!gui_can_resize::<FaultPlugin>(p));
            assert!(!gui_set_parent::<FaultPlugin>(p, &raw const win));
            assert!(!gui_show::<FaultPlugin>(p));
            assert!(!gui_hide::<FaultPlugin>(p));
            assert!(!gui_get_resize_hints::<FaultPlugin>(p, &raw mut hints));
            assert!(!gui_set_transient::<FaultPlugin>(p, &raw const win));
            gui_suggest_title::<FaultPlugin>(p, ptr::null());
            assert!(!gui_set_size::<FaultPlugin>(p, 400, 300));
            assert!(!gui_adjust_size::<FaultPlugin>(
                p,
                &raw mut gui_w,
                &raw mut gui_h
            ));
            assert_eq!(latency_get::<FaultPlugin>(p), 0);
            assert_eq!(tail_get::<FaultPlugin>(p), 0);
            assert!(!render_has_hard_realtime::<FaultPlugin>(p));
            assert!(!render_set::<FaultPlugin>(p, 0));
        }
    }

    // 2. Live instance: null secondary pointers, out-of-range indices, and extension tables.
    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: `p` is a live instance; every call tests null secondary args or OOB indices.
    unsafe {
        assert!(!clap_plugin_activate::<FaultPlugin>(p, f64::NAN, 1, 64));
        assert!(!clap_plugin_activate::<FaultPlugin>(p, 0.0, 1, 64));
        assert!(!clap_plugin_activate::<FaultPlugin>(p, -48_000.0, 1, 64));
        assert!(!clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 0, 0));
        // Unactivated `process` must fail cleanly.
        assert_eq!(live.run_stereo_process(16, 1.0).0, CLAP_PROCESS_ERROR);
        assert_eq!(
            clap_plugin_process::<FaultPlugin>(p, ptr::null()),
            CLAP_PROCESS_ERROR
        );

        // Null outputs & OOB indices on params / ports / remote controls / state / GUI.
        assert!(!params_get_info::<FaultPlugin>(p, 0, ptr::null_mut()));
        assert!(!params_get_info::<FaultPlugin>(p, 999, &raw mut param_info));
        assert!(!params_get_value::<FaultPlugin>(p, 1, ptr::null_mut()));
        assert!(!params_get_value::<FaultPlugin>(
            p,
            0xDEAD_BEEF,
            &raw mut val
        ));
        assert!(!params_value_to_text::<FaultPlugin>(
            p,
            1,
            0.5,
            ptr::null_mut(),
            32
        ));
        assert!(!params_value_to_text::<FaultPlugin>(
            p,
            1,
            0.5,
            text_buf.as_mut_ptr(),
            0
        ));
        assert!(!params_text_to_value::<FaultPlugin>(
            p,
            1,
            ptr::null(),
            &raw mut val
        ));
        assert!(!params_text_to_value::<FaultPlugin>(
            p,
            1,
            text.as_ptr(),
            ptr::null_mut()
        ));

        assert!(!audio_ports_get::<FaultPlugin>(p, 0, true, ptr::null_mut()));
        assert!(!audio_ports_get::<FaultPlugin>(
            p,
            99,
            true,
            &raw mut audio_port
        ));
        assert_eq!(
            surround_map::<FaultPlugin>(p, true, 0, ptr::null_mut(), 8),
            0
        );
        assert_eq!(
            surround_map::<FaultPlugin>(p, true, 0, map_buf.as_mut_ptr(), 0),
            0
        );
        assert!(!ambisonic_is_config_supported::<FaultPlugin>(
            p,
            ptr::null()
        ));
        assert!(!ambisonic_get_config::<FaultPlugin>(
            p,
            true,
            0,
            ptr::null_mut()
        ));
        assert!(!audio_ports_config_get::<FaultPlugin>(
            p,
            0,
            ptr::null_mut()
        ));
        assert!(!audio_ports_config_get::<FaultPlugin>(
            p,
            99,
            &raw mut port_cfg
        ));
        assert!(!audio_ports_config_select::<FaultPlugin>(p, 99));
        let dummy_req: clap_audio_port_configuration_request = std::mem::zeroed();
        assert!(!configurable_ports_can_apply::<FaultPlugin>(
            p,
            &raw const dummy_req,
            u32::MAX
        ));
        assert!(!configurable_ports_apply::<FaultPlugin>(p, ptr::null(), 1));
        assert!(!ports_activation_set_active::<FaultPlugin>(
            p, true, 99, true, 0
        ));
        assert!(!note_ports_get::<FaultPlugin>(p, 0, true, ptr::null_mut()));
        assert!(!note_ports_get::<FaultPlugin>(
            p,
            99,
            true,
            &raw mut note_port
        ));

        assert!(!remote_controls_get::<FaultPlugin>(p, 0, ptr::null_mut()));
        assert!(!remote_controls_get::<FaultPlugin>(p, 99, &raw mut rc_page));
        assert!(!state_save::<FaultPlugin>(p, ptr::null()));
        assert!(!state_load::<FaultPlugin>(p, ptr::null()));
        assert!(!preset_load_from_location::<FaultPlugin>(
            p,
            CLAP_PRESET_DISCOVERY_LOCATION_FILE,
            ptr::null(),
            ptr::null()
        ));

        assert!(!gui_get_preferred_api::<FaultPlugin>(
            p,
            ptr::null_mut(),
            &raw mut is_floating
        ));
        assert!(!gui_get_preferred_api::<FaultPlugin>(
            p,
            &raw mut api_out,
            ptr::null_mut()
        ));
        assert!(!gui_get_size::<FaultPlugin>(
            p,
            ptr::null_mut(),
            &raw mut gui_h
        ));
        assert!(!gui_get_size::<FaultPlugin>(
            p,
            &raw mut gui_w,
            ptr::null_mut()
        ));
        assert!(!gui_get_resize_hints::<FaultPlugin>(p, ptr::null_mut()));
        assert!(!gui_set_parent::<FaultPlugin>(p, ptr::null()));
        assert!(!gui_set_transient::<FaultPlugin>(p, ptr::null()));
        assert!(!gui_adjust_size::<FaultPlugin>(
            p,
            ptr::null_mut(),
            &raw mut gui_h
        ));
        gui_suggest_title::<FaultPlugin>(p, ptr::null());

        // Extension tables: note_name, voice_info, track_info, param_indication, context_menu,
        // thread_pool, and presets discovery factory.
        let nn_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_NOTE_NAME.as_ptr())
            .cast::<clap_plugin_note_name>();
        assert!(!nn_ext.is_null());
        let mut nn: clap_note_name = std::mem::zeroed();
        assert_eq!((*nn_ext).count.unwrap()(ptr::null()), 0);
        assert!(!(*nn_ext).get.unwrap()(p, 0, ptr::null_mut()));
        assert!(!(*nn_ext).get.unwrap()(p, 99, &raw mut nn));

        let vi_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_VOICE_INFO.as_ptr())
            .cast::<clap_plugin_voice_info>();
        assert!(!vi_ext.is_null());
        let mut vi: clap_voice_info = std::mem::zeroed();
        assert!(!(*vi_ext).get.unwrap()(ptr::null(), &raw mut vi));
        assert!(!(*vi_ext).get.unwrap()(p, ptr::null_mut()));

        let ti_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_TRACK_INFO.as_ptr())
            .cast::<clap_plugin_track_info>();
        assert!(!ti_ext.is_null());
        (*ti_ext).changed.unwrap()(ptr::null());
        (*ti_ext).changed.unwrap()(&raw const null_data_plugin);

        let pi_ext =
            clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_PARAM_INDICATION.as_ptr())
                .cast::<clap_plugin_param_indication>();
        assert!(!pi_ext.is_null());
        (*pi_ext).set_mapping.unwrap()(
            ptr::null(),
            1,
            false,
            ptr::null(),
            ptr::null(),
            ptr::null(),
        );
        (*pi_ext).set_automation.unwrap()(ptr::null(), 1, 0, ptr::null());

        let cm_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_CONTEXT_MENU.as_ptr())
            .cast::<clap_plugin_context_menu>();
        assert!(!cm_ext.is_null());
        let target = clap_context_menu_target {
            kind: CLAP_CONTEXT_MENU_TARGET_KIND_GLOBAL,
            id: 0,
        };
        let builder: clap_context_menu_builder = std::mem::zeroed();
        assert!(!(*cm_ext).populate.unwrap()(
            ptr::null(),
            &raw const target,
            &raw const builder
        ));
        assert!(!(*cm_ext).populate.unwrap()(p, ptr::null(), ptr::null()));
        assert!(!(*cm_ext).perform.unwrap()(
            ptr::null(),
            &raw const target,
            0
        ));

        let pool_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_THREAD_POOL.as_ptr())
            .cast::<clap_plugin_thread_pool>();
        assert!(!pool_ext.is_null());
        (*pool_ext).exec.unwrap()(ptr::null(), 0);
        (*pool_ext).exec.unwrap()(&raw const null_data_plugin, 0);
        (*pool_ext).exec.unwrap()(p, 999);

        // Preset discovery factory null/OOB guards.
        let pf = discovery_factory::<FaultPlugin>();
        assert!(!pf.is_null());
        assert_eq!((*pf).count.unwrap()(pf), 1);
        assert!((*pf).get_descriptor.unwrap()(pf, 99).is_null());
        assert!((*pf).create.unwrap()(pf, ptr::null(), ptr::null()).is_null());

        // Sanity: none of the hostile inputs above tripped PanicLatch.
        assert!(!live.data().panic_latch.is_failed());
    }
}

#[test]
fn main_thread_and_extension_panics_trip_latch_and_short_circuit() {
    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Live instance; activate cleanly first.
    assert!(unsafe { clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64) });

    // 1. Trigger panic inside `clap_plugin_on_main_thread` via `parameter_presentation`.
    // Deactivate first so `publish_list` runs immediately on `on_main_thread`,
    // then advance presentation_rev and arm `panic_presentation`.
    // SAFETY: Live instance on main thread.
    unsafe { clap_plugin_deactivate::<FaultPlugin>(p) };
    live.faults.presentation_rev.store(1, Ordering::SeqCst);
    live.faults.panic_presentation.store(true, Ordering::SeqCst);
    // SAFETY: Live instance on main thread.
    unsafe { clap_plugin_on_main_thread::<FaultPlugin>(p) };
    assert!(
        live.data().panic_latch.is_failed(),
        "on_main_thread panic must trip PanicLatch"
    );
    assert!(
        live.faults.host_restart_requests.load(Ordering::SeqCst) >= 1,
        "main-thread panic must call host.request_restart() for recovery"
    );
    {
        let logs = live.faults.host_logs.lock().unwrap();
        assert!(
            logs.iter()
                .any(|msg| msg.contains("panic in on_main_thread")),
            "expected exact callback name in latch log, got: {logs:?}"
        );
    }
    let pres_calls_after = live.faults.presentation_calls.load(Ordering::SeqCst);
    assert!(pres_calls_after >= 1);

    // Clear fault flag and advance revision again: mutating `on_main_thread` MUST
    // short-circuit, while `state_save` and read-only metadata (`params_count`,
    // `params_get_value`, `audio_ports_count`, `remote_controls_count`) MUST
    // keep succeeding so hosts never lose user state or see 0 params/ports!
    live.faults
        .panic_presentation
        .store(false, Ordering::SeqCst);
    live.faults.presentation_rev.store(2, Ordering::SeqCst);
    let mut val = -1.0f64;
    let mut saved = Vec::<u8>::new();
    let ostream = clap_ostream {
        ctx: (&raw mut saved).cast(),
        write: Some(vec_write),
    };
    // SAFETY: Live instance; mutating callbacks short-circuit while read-only
    // metadata and `state_save` remain functional.
    unsafe {
        clap_plugin_on_main_thread::<FaultPlugin>(p);
        assert_eq!(params_count::<FaultPlugin>(p), 2);
        assert!(params_get_value::<FaultPlugin>(
            p,
            PROJ_PARAM_ID,
            &raw mut val
        ));
        assert!((val - 0.5).abs() < 1e-12);
        assert_eq!(audio_ports_count::<FaultPlugin>(p, true), 1);
        assert_eq!(audio_ports_count::<FaultPlugin>(p, false), 1);
        assert_eq!(remote_controls_count::<FaultPlugin>(p), 0);
        assert!(state_save::<FaultPlugin>(p, &raw const ostream));
    }
    assert!(
        !saved.is_empty(),
        "state_save must preserve user state while latched"
    );
    assert_eq!(
        live.faults.presentation_calls.load(Ordering::SeqCst),
        pres_calls_after,
        "latched on_main_thread must not re-enter parameter_presentation"
    );
    assert_eq!(live.faults.param_get_calls.load(Ordering::SeqCst), 1);
    assert_eq!(live.faults.save_state_calls.load(Ordering::SeqCst), 1);

    // 2. A panicking `activate` MUST NOT clear PanicLatch or mark active!
    live.faults.panic_prepare.store(true, Ordering::SeqCst);
    // SAFETY: Live instance.
    assert!(!unsafe { clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64) });
    assert!(
        live.data().panic_latch.is_failed(),
        "panicking activate must keep PanicLatch tripped"
    );
    assert!(!live.data().active.load(Ordering::Acquire));
    live.faults.panic_prepare.store(false, Ordering::SeqCst);

    // 3. Clean `activate` clears PanicLatch and restores normal calls!
    // SAFETY: Live instance.
    assert!(unsafe { clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64) });
    assert!(!live.data().panic_latch.is_failed());
    // SAFETY: Live instance.
    assert_eq!(unsafe { params_count::<FaultPlugin>(p) }, 2);

    // 4. Panic in read-only `note_name.count` is contained without tripping `panic_latch`.
    // SAFETY: Live instance.
    let nn_ext = unsafe {
        clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_NOTE_NAME.as_ptr())
            .cast::<clap_plugin_note_name>()
    };
    live.faults.panic_note_names.store(true, Ordering::SeqCst);
    // SAFETY: Live instance and non-null extension table.
    assert_eq!(unsafe { (*nn_ext).count.unwrap()(p) }, 0);
    assert!(
        !live.data().panic_latch.is_failed(),
        "read-only note_name.count panic must not trip PanicLatch"
    );
    assert_eq!(live.faults.note_names_calls.load(Ordering::SeqCst), 1);
    live.faults.panic_note_names.store(false, Ordering::SeqCst);
    // SAFETY: Live instance; read-only note_name.count works again once fault clears.
    assert_eq!(unsafe { (*nn_ext).count.unwrap()(p) }, 1);
    assert_eq!(live.faults.note_names_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn params_get_value_flush_and_state_save_panics_trip_latch() {
    unsafe extern "C" fn one_event_size(_list: *const clap_input_events) -> u32 {
        1
    }
    unsafe extern "C" fn one_event_get(
        list: *const clap_input_events,
        index: u32,
    ) -> *const clap_event_header {
        if index == 0 && !list.is_null() {
            // SAFETY: `ctx` points to our local `clap_event_param_value`.
            unsafe { (*list).ctx.cast::<clap_event_header>() }
        } else {
            ptr::null()
        }
    }

    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Live instance.
    assert!(unsafe { clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64) });

    // 1. Read-only `params_get_value` panic is contained without tripping `PanicLatch`.
    live.faults.panic_param_get.store(true, Ordering::SeqCst);
    let mut val = -1.0f64;
    // SAFETY: Live instance.
    assert!(!unsafe { params_get_value::<FaultPlugin>(p, PROJ_PARAM_ID, &raw mut val) });
    assert!(!live.data().panic_latch.is_failed());
    assert_eq!(live.faults.param_get_calls.load(Ordering::SeqCst), 1);
    live.faults.panic_param_get.store(false, Ordering::SeqCst);
    // Subsequent `params_get_value` succeeds again.
    // SAFETY: Live instance.
    assert!(unsafe { params_get_value::<FaultPlugin>(p, PROJ_PARAM_ID, &raw mut val) });
    assert!((val - 0.5).abs() < 1e-12);
    assert_eq!(live.faults.param_get_calls.load(Ordering::SeqCst), 2);

    // 2. Mutating `params_flush` panic (via input CLAP_EVENT_PARAM_VALUE) DOES trip latch.
    let mut ev = clap_event_param_value {
        header: clap_event_header {
            size: u32::try_from(std::mem::size_of::<clap_event_param_value>()).unwrap(),
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_: CLAP_EVENT_PARAM_VALUE,
            flags: 0,
        },
        param_id: PROJ_PARAM_ID,
        cookie: ptr::null_mut(),
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value: 0.75,
    };
    let in_events = clap_input_events {
        ctx: (&raw mut ev).cast(),
        size: Some(one_event_size),
        get: Some(one_event_get),
    };
    let out_events = clap_output_events {
        ctx: ptr::null_mut(),
        try_push: Some(dummy_out_push),
    };
    live.faults.panic_param_set.store(true, Ordering::SeqCst);
    // SAFETY: Live instance with valid local event lists.
    unsafe { params_flush::<FaultPlugin>(p, &raw const in_events, &raw const out_events) };
    assert!(
        live.data().panic_latch.is_failed(),
        "params_flush panic must trip PanicLatch"
    );
    assert_eq!(live.faults.param_set_calls.load(Ordering::SeqCst), 1);
    live.faults.panic_param_set.store(false, Ordering::SeqCst);
    // Subsequent `params_flush` short-circuits!
    // SAFETY: Live instance.
    unsafe { params_flush::<FaultPlugin>(p, &raw const in_events, &raw const out_events) };
    assert_eq!(live.faults.param_set_calls.load(Ordering::SeqCst), 1);

    // Recover via clean deactivate + activate.
    // SAFETY: Live instance.
    unsafe {
        clap_plugin_deactivate::<FaultPlugin>(p);
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
    }

    // 3. `state_save` panic is contained without tripping `PanicLatch` or killing `process`.
    live.faults.panic_save_state.store(true, Ordering::SeqCst);
    let mut saved = Vec::<u8>::new();
    let ostream = clap_ostream {
        ctx: (&raw mut saved).cast(),
        write: Some(vec_write),
    };
    // SAFETY: Live instance.
    assert!(!unsafe { state_save::<FaultPlugin>(p, &raw const ostream) });
    assert!(!live.data().panic_latch.is_failed());
    assert_eq!(live.faults.save_state_calls.load(Ordering::SeqCst), 1);
    live.faults.panic_save_state.store(false, Ordering::SeqCst);
    // SAFETY: Live instance; subsequent `state_save` and `process` succeed.
    assert!(unsafe { state_save::<FaultPlugin>(p, &raw const ostream) });
    assert_ne!(saved.len(), 0);
    let (status, out_l, _) = live.run_stereo_process(16, 1.0);
    assert_ne!(status, CLAP_PROCESS_ERROR);
    assert!((out_l[0] - 0.5).abs() < 1e-6);
    assert_eq!(live.faults.save_state_calls.load(Ordering::SeqCst), 2);
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 1);
}

#[test]
#[cfg(not(feature = "rt-paranoid"))]
fn audio_process_and_reset_panics_trip_latch_and_recover_on_activate() {
    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Live instance.
    unsafe {
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        assert!(clap_plugin_start_processing::<FaultPlugin>(p));
    }

    // Sanity: clean process succeeds.
    let (status, out_l, _) = live.run_stereo_process(16, 1.0);
    assert_ne!(status, CLAP_PROCESS_ERROR);
    assert!((out_l[0] - 0.5).abs() < 1e-6);
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 1);

    // 1. Panic inside `process` silences outputs, returns `CLAP_PROCESS_ERROR` on the faulting
    // block, trips PanicLatch, and requests a main-thread callback.
    live.faults.panic_process.store(true, Ordering::SeqCst);
    let (status, out_l, out_r) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_ERROR);
    assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
    assert!(live.data().panic_latch.is_failed());
    assert!(live.faults.host_callback_requests.load(Ordering::SeqCst) >= 1);
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 2);

    // Subsequent latched calls (both 16-frame AND 0-frame!) short-circuit with `CLAP_PROCESS_SLEEP`
    // without calling plugin.
    live.faults.panic_process.store(false, Ordering::SeqCst);
    let (status, out_l, _) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_SLEEP);
    assert!(out_l.iter().all(|&s| s == 0.0));
    let (zero_status, _, _) = live.run_stereo_process(0, 1.0);
    assert_eq!(zero_status, CLAP_PROCESS_SLEEP);
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 2);

    // 2. Recover cleanly via stop -> deactivate -> activate -> start_processing.
    // SAFETY: Live instance.
    unsafe {
        clap_plugin_stop_processing::<FaultPlugin>(p);
        clap_plugin_deactivate::<FaultPlugin>(p);
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        assert!(clap_plugin_start_processing::<FaultPlugin>(p));
    }
    assert!(!live.data().panic_latch.is_failed());

    // 3. Panic inside `clap_plugin_reset` trips PanicLatch and short-circuits subsequent calls.
    live.faults.panic_reset.store(true, Ordering::SeqCst);
    // SAFETY: Live instance.
    unsafe { clap_plugin_reset::<FaultPlugin>(p) };
    assert!(live.data().panic_latch.is_failed());
    let resets_after = live.faults.reset_calls.load(Ordering::SeqCst);
    assert!(resets_after >= 1);
    live.faults.panic_reset.store(false, Ordering::SeqCst);
    // SAFETY: Live instance; latched reset must short-circuit.
    unsafe { clap_plugin_reset::<FaultPlugin>(p) };
    assert_eq!(live.faults.reset_calls.load(Ordering::SeqCst), resets_after);
    let (status, _, _) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_SLEEP);
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn hostile_reentrancy_and_lifecycle_state_guards() {
    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Live instance; activate and start processing.
    unsafe {
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        // `audio_ports_config_select` MUST reject while active.
        assert!(!audio_ports_config_select::<FaultPlugin>(p, 1));
        assert!(clap_plugin_start_processing::<FaultPlugin>(p));
        // `ports_activation_set_active` MUST reject while processing.
        assert!(!ports_activation_set_active::<FaultPlugin>(
            p, true, 0, false, 0
        ));
    }

    // 1. Hold `data.plugin` cell: `clap_plugin_process` must be wait-free, zero outputs, and
    // return `CLAP_PROCESS_CONTINUE` so the host graph stays alive.
    let held_plugin = live.data().plugin.enter();
    let (status, out_l, out_r) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_CONTINUE);
    assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 0);
    drop(held_plugin);

    // 1b. Hold `data.audio` cell (simulating lifecycle overlap): `clap_plugin_process` must be
    // wait-free and return `CLAP_PROCESS_ERROR`.
    let held_audio = live.data().audio.enter();
    let (status, _, _) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_ERROR);
    assert_eq!(live.faults.process_calls.load(Ordering::SeqCst), 0);
    drop(held_audio);

    // 2. Hold `data.gui` cell: GUI callbacks must never block or panic on re-entry.
    // `gui_set_size` stashes a re-entrant resize in `pending_resize` (returning `true`), while
    // `gui_adjust_size`, `gui_show`, and `gui_hide` return `false`.
    let held_gui = live.data().gui.enter();
    let mut w = 111u32;
    let mut h = 222u32;
    // SAFETY: Live instance; GUI cell is held to simulate hostile re-entry.
    unsafe {
        assert!(!gui_get_size::<FaultPlugin>(p, &raw mut w, &raw mut h));
        assert_eq!((w, h), (111, 222));
        assert!(!gui_adjust_size::<FaultPlugin>(p, &raw mut w, &raw mut h));
        assert!(!gui_show::<FaultPlugin>(p));
        assert!(!gui_hide::<FaultPlugin>(p));
        assert!(gui_set_size::<FaultPlugin>(p, 500, 400));
        assert!(gui_get_size::<FaultPlugin>(p, &raw mut w, &raw mut h));
        assert_eq!((w, h), (500, 400));
    }
    drop(held_gui);

    // 3. `audio_ports_config_select` succeeds once deactivated.
    // SAFETY: Live instance.
    unsafe {
        clap_plugin_stop_processing::<FaultPlugin>(p);
        clap_plugin_deactivate::<FaultPlugin>(p);
        assert!(audio_ports_config_select::<FaultPlugin>(p, 1));
    }
}

#[cfg(feature = "clap-draft")]
#[test]
fn draft_ext_null_and_panic_latch_guards() {
    use crate::draft::{
        CLAP_EXT_PARAMS_ORIGIN, CLAP_EXT_UNDO_CONTEXT, clap_plugin_params_origin,
        clap_plugin_undo_context,
    };

    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Zeroed POD with null `plugin_data`.
    let null_data_plugin: clap_plugin = unsafe { std::mem::zeroed() };

    // SAFETY: Live instance; query draft extension tables.
    unsafe {
        let po_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_PARAMS_ORIGIN.as_ptr())
            .cast::<clap_plugin_params_origin>();
        assert!(!po_ext.is_null());
        let mut origin = 0.0f64;
        assert!(!(*po_ext).get.unwrap()(ptr::null(), 1, &raw mut origin));
        assert!(!(*po_ext).get.unwrap()(
            &raw const null_data_plugin,
            1,
            &raw mut origin
        ));
        assert!(!(*po_ext).get.unwrap()(p, 1, ptr::null_mut()));

        let uc_ext = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_UNDO_CONTEXT.as_ptr())
            .cast::<clap_plugin_undo_context>();
        assert!(!uc_ext.is_null());
        (*uc_ext).set_can_undo.unwrap()(ptr::null(), true);
        (*uc_ext).set_can_undo.unwrap()(&raw const null_data_plugin, true);
        (*uc_ext).set_can_redo.unwrap()(ptr::null(), true);
        (*uc_ext).set_undo_name.unwrap()(ptr::null(), ptr::null());
        (*uc_ext).set_undo_name.unwrap()(p, ptr::null());
        (*uc_ext).set_redo_name.unwrap()(ptr::null(), ptr::null());
        (*uc_ext).set_redo_name.unwrap()(p, ptr::null());

        // Trip PanicLatch via a mutating callback (`clap_plugin_reset`) and verify
        // `undo_context` short-circuits while read-only `params_origin.get` still runs cleanly.
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        live.faults.panic_reset.store(true, Ordering::SeqCst);
        clap_plugin_reset::<FaultPlugin>(p);
        assert!(live.data().panic_latch.is_failed());
        (*uc_ext).set_can_undo.unwrap()(p, true);
        assert!(!live.data().undo_context.lock().unwrap().can_undo);
        // `FaultParams` has no explicit origin, so `get` returns false cleanly without panicking.
        assert!(!(*po_ext).get.unwrap()(p, 1, &raw mut origin));
    }
}

#[test]
#[cfg(not(feature = "rt-paranoid"))]
fn process_panic_preserves_state_save_and_readonly_metadata() {
    use moose_params::Params as _;

    let live = LiveFault::new();
    let p = live.plugin;
    // Set a non-default parameter value before activating.
    live.data().params_arc.set_plain(1, 1.75);
    // SAFETY: Live instance.
    unsafe {
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        assert!(clap_plugin_start_processing::<FaultPlugin>(p));
    }

    // Trigger an audio-thread `process()` panic to trip `panic_latch`.
    live.faults.panic_process.store(true, Ordering::SeqCst);
    let (status, out_l, out_r) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_ERROR);
    assert!(out_l.iter().all(|&s| s == 0.0) && out_r.iter().all(|&s| s == 0.0));
    assert!(live.data().panic_latch.is_failed());
    live.faults.panic_process.store(false, Ordering::SeqCst);

    // Stop processing so the host can save the project after the crash.
    // SAFETY: Live instance.
    unsafe { clap_plugin_stop_processing::<FaultPlugin>(p) };

    // Read-only metadata queries MUST stay accurate while latched.
    let mut gain_val = 0.0f64;
    // SAFETY: Live instance.
    unsafe {
        assert_eq!(params_count::<FaultPlugin>(p), 2);
        assert!(params_get_value::<FaultPlugin>(p, 1, &raw mut gain_val));
        assert!((gain_val - 1.75).abs() < 1e-6);
        assert_eq!(audio_ports_count::<FaultPlugin>(p, true), 1);
        assert_eq!(audio_ports_count::<FaultPlugin>(p, false), 1);
        assert_eq!(note_ports_count::<FaultPlugin>(p, true), 1);
        assert_eq!(note_ports_count::<FaultPlugin>(p, false), 1);
    }

    // `state_save` MUST succeed while latched and preserve both params and custom state!
    let mut saved = Vec::<u8>::new();
    let ostream = clap_ostream {
        ctx: (&raw mut saved).cast(),
        write: Some(vec_write),
    };
    // SAFETY: Live instance and writable local stream.
    assert!(unsafe { state_save::<FaultPlugin>(p, &raw const ostream) });
    let deserialized =
        moose_core::state::deserialize_state(&saved, live.data().plugin_id_hash).unwrap();
    assert!(
        deserialized
            .params
            .iter()
            .any(|&(id, v)| id == 1 && (v - 1.75).abs() < 1e-6),
        "saved state must preserve live gain parameter value: {:?}",
        deserialized.params
    );
    assert_eq!(
        deserialized.extra.as_deref(),
        Some(&[1u8, 2, 3, 4][..]),
        "saved state must preserve custom plugin state"
    );
}

#[test]
#[cfg(not(feature = "rt-paranoid"))]
fn deactivate_discards_pending_state_when_latched_so_reactivate_never_resurrects_it() {
    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Live instance.
    unsafe {
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        assert!(clap_plugin_start_processing::<FaultPlugin>(p));
    }

    // Trip `panic_latch` in `process()`.
    live.faults.panic_process.store(true, Ordering::SeqCst);
    let (status, _, _) = live.run_stereo_process(16, 1.0);
    assert_eq!(status, CLAP_PROCESS_ERROR);
    assert!(live.data().panic_latch.is_failed());
    live.faults.panic_process.store(false, Ordering::SeqCst);

    // Queue a stale state blob while latched (e.g. an editor `set_state` or
    // in-flight load stranded before deactivate).
    live.data()
        .pending_state
        .force_push(moose_core::state::DeserializedState {
            extra: Some(b"STALE_BEFORE_PANIC".to_vec()),
            ..Default::default()
        });
    assert!(live.data().pending_state.unapplied().is_some());

    // Deactivate while latched MUST drain & discard `pending_state` without
    // invoking `load_state`, so reactivating and running `process` never
    // resurrects the stale blob!
    // SAFETY: Live instance.
    unsafe {
        clap_plugin_stop_processing::<FaultPlugin>(p);
        clap_plugin_deactivate::<FaultPlugin>(p);
    }
    assert!(
        live.data().pending_state.unapplied().is_none(),
        "deactivate must discard stranded pending_state even while latched"
    );
    assert!(
        live.faults.loaded_states.lock().unwrap().is_empty(),
        "latched deactivate must not invoke author load_state"
    );

    // Clean re-activate clears latch; next process block must NOT resurrect the stale state!
    // SAFETY: Live instance.
    unsafe {
        assert!(clap_plugin_activate::<FaultPlugin>(p, 48_000.0, 1, 64));
        assert!(clap_plugin_start_processing::<FaultPlugin>(p));
    }
    assert!(!live.data().panic_latch.is_failed());
    let (status, out_l, _) = live.run_stereo_process(16, 1.0);
    assert_ne!(status, CLAP_PROCESS_ERROR);
    assert!((out_l[0] - 0.5).abs() < 1e-6);
    assert!(
        live.faults.loaded_states.lock().unwrap().is_empty(),
        "reactivated process() must never resurrect stale pending_state from before panic"
    );
}

#[cfg(all(target_os = "linux", feature = "clap-draft"))]
#[test]
fn wayland_nested_null_and_panic_latch_guards() {
    use clap_sys::ext::posix_fd_support::{
        CLAP_EXT_POSIX_FD_SUPPORT, clap_plugin_posix_fd_support,
    };
    use clap_sys::ext::timer_support::{CLAP_EXT_TIMER_SUPPORT, clap_plugin_timer_support};

    #[repr(C)]
    struct PluginNestedCompositor {
        set_parent: Option<unsafe extern "C" fn(*const clap_plugin, *const c_char) -> bool>,
    }
    #[repr(C)]
    struct PluginXdgForeignV2 {
        set_transient: Option<unsafe extern "C" fn(*const clap_plugin, *const c_char) -> bool>,
    }
    #[repr(C)]
    struct PluginXdgActivationV1 {
        activate: Option<unsafe extern "C" fn(*const clap_plugin, *const c_char) -> bool>,
    }

    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: Zeroed POD with null `plugin_data`.
    let null_data_plugin: clap_plugin = unsafe { std::mem::zeroed() };

    // SAFETY: Live instance; query Linux draft wayland/xdg/fd/timer extension tables.
    unsafe {
        let wl = clap_plugin_get_extension::<FaultPlugin>(
            p,
            c"clap.gui-wayland-nested-compositor/1".as_ptr(),
        )
        .cast::<PluginNestedCompositor>();
        if !wl.is_null() {
            assert!(!(*wl).set_parent.unwrap()(ptr::null(), ptr::null()));
            assert!(!(*wl).set_parent.unwrap()(
                &raw const null_data_plugin,
                ptr::null()
            ));
            assert!(!(*wl).set_parent.unwrap()(p, ptr::null()));
        }

        let xf = clap_plugin_get_extension::<FaultPlugin>(p, c"clap.gui-xdg-foreign-v2/1".as_ptr())
            .cast::<PluginXdgForeignV2>();
        if !xf.is_null() {
            assert!(!(*xf).set_transient.unwrap()(ptr::null(), ptr::null()));
            assert!(!(*xf).set_transient.unwrap()(
                &raw const null_data_plugin,
                ptr::null()
            ));
            assert!(!(*xf).set_transient.unwrap()(p, ptr::null()));
        }

        let xa =
            clap_plugin_get_extension::<FaultPlugin>(p, c"clap.gui-xdg-activation-v1/1".as_ptr())
                .cast::<PluginXdgActivationV1>();
        if !xa.is_null() {
            assert!(!(*xa).activate.unwrap()(ptr::null(), ptr::null()));
            assert!(!(*xa).activate.unwrap()(
                &raw const null_data_plugin,
                ptr::null()
            ));
            assert!(!(*xa).activate.unwrap()(p, ptr::null()));
        }

        let fd = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_POSIX_FD_SUPPORT.as_ptr())
            .cast::<clap_plugin_posix_fd_support>();
        if !fd.is_null() {
            (*fd).on_fd.unwrap()(ptr::null(), -1, 0);
            (*fd).on_fd.unwrap()(&raw const null_data_plugin, -1, 0);
            (*fd).on_fd.unwrap()(p, -1, 0);
        }

        let tm = clap_plugin_get_extension::<FaultPlugin>(p, CLAP_EXT_TIMER_SUPPORT.as_ptr())
            .cast::<clap_plugin_timer_support>();
        if !tm.is_null() {
            (*tm).on_timer.unwrap()(ptr::null(), 0);
            (*tm).on_timer.unwrap()(&raw const null_data_plugin, 0);
            (*tm).on_timer.unwrap()(p, 0);
        }
    }
}

#[test]
fn clap_gui_can_resize_survives_same_thread_reentry_without_latching() {
    struct ResizableEditor;
    impl Editor for ResizableEditor {
        fn size(&self) -> (u32, u32) {
            (640, 480)
        }
        fn can_resize(&self) -> bool {
            true
        }
        fn open(&mut self, _: RawWindowHandle, _: PluginContext) {}
        fn close(&mut self) {}
    }

    let live = LiveFault::new();
    let p = live.plugin;
    // SAFETY: `p` is a live `FaultPlugin` instance created by `LiveFault::new`.
    unsafe {
        let data = crate::try_data_from_plugin::<FaultPlugin>(p).expect("live data");
        data.gui.enter().editor = Some(Box::new(ResizableEditor));
        assert!(gui_can_resize::<FaultPlugin>(p));

        // Simulate a host (e.g. PreSonus Studio Pro on Windows) synchronously
        // re-entering `gui_can_resize` while `gui_set_parent` or `on_timer` holds `data.gui`.
        let _held = data.gui.enter();
        assert!(
            gui_can_resize::<FaultPlugin>(p),
            "re-entrant gui_can_resize must return cached true without panicking"
        );
        assert!(
            !data.panic_latch.is_failed(),
            "re-entrant gui_can_resize must never trip the panic latch"
        );
    }
}
