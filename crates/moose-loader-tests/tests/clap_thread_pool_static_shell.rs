//! End to end: a CLAP host's `clap.thread-pool` reaches a `plugin!`-style
//! `StaticShell` plugin's `ctx.parallel_for`. The shell reborrows the host
//! `ProcessContext`; if it dropped `thread_pool`, `parallel_for` would fall
//! back to running every task inline on the audio thread and this fails.

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::ext::thread_pool::{
    CLAP_EXT_THREAD_POOL, clap_host_thread_pool, clap_plugin_thread_pool,
};
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
use moose::{Lifecycle, Plugin};
use moose_clap::DescriptorHolder;
use moose_core::AudioConfig;
use moose_core::buffer::AudioBuffer;
use moose_core::events::EventList;
use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
use moose_core::plugin::{PluginRuntime, PreparationError};
use moose_core::process::{ProcessContext, ProcessStatus};
use moose_core::tasks::InitContext;
use moose_derive::Params;

type Sample = f32;

const TASKS: u32 = 4;

/// Tasks that ran at all, and tasks that ran on a host pool worker.
static RAN: AtomicU32 = AtomicU32::new(0);
static ON_POOL: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static IN_HOST_POOL: Cell<bool> = const { Cell::new(false) };
}

#[derive(Params)]
pub struct PoolParams {
    #[param(id = 0, name = "Gain", range = "linear(0, 1)")]
    gain: moose_params::FloatParam,
}

pub struct PoolPlugin;

impl Plugin for PoolPlugin {
    type Shared = PoolParams;
    type MainThread = ();
    type Processor = ();

    fn main_thread(_shared: &Arc<PoolParams>) {}

    fn activate(
        _shared: &PoolParams,
        _config: &AudioConfig,
        _cx: &InitContext,
    ) -> Result<(), PreparationError> {
        Ok(())
    }

    fn process(
        _state: &mut (),
        _params: &PoolParams,
        _buffer: &mut AudioBuffer,
        _events: &EventList,
        ctx: &mut ProcessContext,
    ) -> ProcessStatus {
        ctx.parallel_for(TASKS, |_| {
            RAN.fetch_add(1, Ordering::Relaxed);
            if IN_HOST_POOL.with(Cell::get) {
                ON_POOL.fetch_add(1, Ordering::Relaxed);
            }
        });
        ProcessStatus::Normal
    }

    fn editor(_params: Arc<PoolParams>) -> Box<dyn moose::prelude::Editor> {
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

const CLAP_ID: &str = "com.moose.test.static-pool";

moose_loader::export_static! {
    params: PoolParams,
    info: PluginInfo {
        name: "StaticPool",
        vendor: "moose",
        url: "https://example.com",
        version: "1.0.0",
        category: PluginCategory::Effect,
        description: None,
        clap_manual_url: None,
        clap_support_url: None,
        clap_features: &[],
        accepts_midi_in: false,
        emits_midi: false,
        midi_input_dialect: MidiDialect::Midi1,
        midi_output_dialect: MidiDialect::Midi1,
        midi_input_ports: 0,
        midi_output_ports: 0,
        bundle_id: "static-pool",
        vst3_id: CLAP_ID,
        clap_id: CLAP_ID,
        fourcc: *b"SPol",
        au_type: *b"aufx",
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
    },
    logic: Lifecycle<PoolPlugin>,
}

struct HostState {
    plugin: *const clap_plugin,
    plugin_pool: *const clap_plugin_thread_pool,
    requests: AtomicU32,
}

unsafe extern "C" fn host_request_exec(host: *const clap_host, num_tasks: u32) -> bool {
    // SAFETY: `host_data` points at the test's live `HostState`.
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    state.requests.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `plugin_pool` is the plugin's live thread-pool extension.
    let exec = unsafe { (*state.plugin_pool).exec.unwrap() };
    let plugin = state.plugin as usize;
    std::thread::scope(|s| {
        for i in 0..num_tasks {
            s.spawn(move || {
                IN_HOST_POOL.with(|flag| flag.set(true));
                // SAFETY: the plugin is live for the whole `request_exec` call.
                unsafe { exec(plugin as *const clap_plugin, i) };
            });
        }
    });
    true
}

static HOST_POOL: clap_host_thread_pool = clap_host_thread_pool {
    request_exec: Some(host_request_exec),
};

unsafe extern "C" fn host_get_ext(_: *const clap_host, id: *const c_char) -> *const c_void {
    // SAFETY: the plugin queries with NUL-terminated ids.
    if unsafe { CStr::from_ptr(id) } == CLAP_EXT_THREAD_POOL {
        (&raw const HOST_POOL).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn nop(_: *const clap_host) {}

#[test]
fn host_thread_pool_reaches_static_shell_parallel_for() {
    let mut state = HostState {
        plugin: ptr::null(),
        plugin_pool: ptr::null(),
        requests: AtomicU32::new(0),
    };
    let host = clap_host {
        clap_version: clap_sys::version::CLAP_VERSION,
        host_data: (&raw mut state).cast(),
        name: c"PoolHost".as_ptr(),
        vendor: c"".as_ptr(),
        url: c"".as_ptr(),
        version: c"".as_ptr(),
        get_extension: Some(host_get_ext),
        request_restart: Some(nop),
        request_process: Some(nop),
        request_callback: Some(nop),
    };
    let descriptor = DescriptorHolder::new(&__HotShellWrapper::info());

    // SAFETY: `descriptor`, `host` and `state` outlive the instance, destroyed below.
    unsafe {
        let plugin = moose_clap::create_plugin_instance::<__HotShellWrapper>(
            &raw const descriptor.descriptor,
            &raw const host,
        );
        assert!(!plugin.is_null());
        let vt = &*plugin;
        assert!(vt.init.unwrap()(plugin));
        let pool = vt.get_extension.unwrap()(plugin, CLAP_EXT_THREAD_POOL.as_ptr())
            .cast::<clap_plugin_thread_pool>();
        assert!(!pool.is_null());
        state.plugin = plugin;
        state.plugin_pool = pool;

        assert!(vt.activate.unwrap()(plugin, 48_000.0, 1, 64));
        assert!(vt.start_processing.unwrap()(plugin));

        let mut l = [0.0f32; 16];
        let mut r = [0.0f32; 16];
        let mut ol = [0.0f32; 16];
        let mut or = [0.0f32; 16];
        let mut ins = [l.as_mut_ptr(), r.as_mut_ptr()];
        let mut outs = [ol.as_mut_ptr(), or.as_mut_ptr()];
        let in_bus = clap_audio_buffer {
            data32: ins.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let mut out_bus = clap_audio_buffer {
            data32: outs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let process = clap_process {
            steady_time: 0,
            frames_count: 16,
            transport: ptr::null(),
            audio_inputs: &raw const in_bus,
            audio_outputs: &raw mut out_bus,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: ptr::null(),
            out_events: ptr::null(),
        };
        assert_ne!(
            vt.process.unwrap()(plugin, &raw const process),
            CLAP_PROCESS_ERROR
        );

        assert_eq!(
            state.requests.load(Ordering::Relaxed),
            1,
            "one request_exec"
        );
        assert_eq!(RAN.load(Ordering::Relaxed), TASKS, "every task ran once");
        assert_eq!(
            ON_POOL.load(Ordering::Relaxed),
            TASKS,
            "every task ran on a host pool worker, not inline"
        );

        vt.stop_processing.unwrap()(plugin);
        vt.deactivate.unwrap()(plugin);
        vt.destroy.unwrap()(plugin);
    }
}
