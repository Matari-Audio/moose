use super::host_value_fixture::{TestParams, TestPlugin};
use super::*;
use moose_core::buffer::AudioBuffer;
use moose_core::process::{ProcessContext, ProcessStatus};

struct Probe {
    inner: TestPlugin,
    resets: usize,
    pressed: bool,
    processed_frames: usize,
    custom: Vec<u8>,
}

impl PluginExport for Probe {
    type Params = TestParams;
    fn clap_extension(id: &CStr) -> Option<moose_core::export::CustomClapExtension> {
        if id == c"test.moose.diagnostics" || id == CLAP_EXT_PARAMS {
            // SAFETY: TABLE uses the test extension ABI and has static storage.
            Some(unsafe { moose_core::export::CustomClapExtension::from_static(&TABLE) })
        } else if id == CLAP_EXT_REMOTE_CONTROLS {
            // SAFETY: this immutable table has the declared remote-controls ABI.
            Some(unsafe { moose_core::export::CustomClapExtension::from_static(&REMOTE_TABLE) })
        } else {
            None
        }
    }
    fn with_dsp_state(&mut self, callback: &mut dyn FnMut(&mut dyn std::any::Any)) -> bool {
        callback(&mut self.resets);
        true
    }

    fn create() -> Self {
        Self {
            inner: TestPlugin::create(),
            resets: 0,
            pressed: false,
            processed_frames: 0,
            custom: Vec::new(),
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

impl PluginRuntime for Probe {
    type Sample = f32;
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.accepts_midi_in = true;
        info.emits_midi = true;
        info.midi_input_ports = 1;
        info.midi_output_ports = 1;
        info
    }
    fn reset(&mut self, _: &AudioConfig) {
        self.resets += 1;
        self.pressed = false;
        if ALLOC_IN_RESET.get() {
            std::hint::black_box(vec![0_u8; 64]);
        }
    }
    fn save_state(&self) -> Vec<u8> {
        self.custom.clone()
    }
    fn load_state(&mut self, data: &[u8]) -> Result<(), moose_core::state::StateLoadError> {
        if data == b"bad" {
            return Err(moose_core::state::StateLoadError::Other("rejected".into()));
        }
        self.custom = data.to_vec();
        Ok(())
    }
    fn validate_state(data: &[u8]) -> Result<(), moose_core::state::StateLoadError> {
        if data == b"invalid" {
            return Err(moose_core::state::StateLoadError::Other(
                "invalid framing".into(),
            ));
        }
        Ok(())
    }
    fn tail(&self) -> u32 {
        PROBE_TAIL.get()
    }
    fn process(
        &mut self,
        audio: &mut AudioBuffer,
        _: &EventList,
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        assert!(!PANIC_IN_PROCESS.get(), "probe panic");
        self.processed_frames += audio.num_samples();
        for channel in 0..audio.channels() {
            let (input, output) = audio.io(channel);
            output.copy_from_slice(input);
        }
        ProcessStatus::Normal
    }
}

#[cfg(feature = "rt-paranoid")]
#[global_allocator]
static TEST_ALLOC: moose_core::rt::RtCheckAlloc = moose_core::rt::RtCheckAlloc::new();

// Makes `Probe::reset` allocate, for the reset-is-real-time test.
// Thread-local so concurrent tests' resets never see it.
thread_local! {
    static PANIC_IN_PROCESS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ALLOC_IN_RESET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PROBE_TAIL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn with_probe(test: impl FnOnce(*const clap_plugin)) {
    // SAFETY: host and descriptor outlive the serial vtable calls and destruction.
    unsafe {
        let host = crate::test_host::bare_host();
        let descriptor = DescriptorHolder::new(&Probe::info());
        let plugin =
            create_plugin_instance::<Probe>(&raw const descriptor.descriptor, &raw const host);
        assert!(!plugin.is_null());
        assert!((*plugin).init.unwrap()(plugin));
        test(plugin);
        (*plugin).destroy.unwrap()(plugin);
    }
}

fn audited_process(plugin: *const clap_plugin, process: &clap_process) -> (i32, u32) {
    moose_core::rt::audit(|| {
        let _rt = RtSection::enter();
        // SAFETY: the caller owns the live plugin and all process buffers.
        unsafe { (*plugin).process.unwrap()(plugin, process) }
    })
}

#[test]
#[cfg(feature = "rt-paranoid")]
fn process_allocation_checker_detects_an_allocation() {
    let ((), allocations) = moose_core::rt::audit(|| {
        let _rt = RtSection::enter();
        std::hint::black_box(Box::new(std::hint::black_box(1_u32)));
    });
    assert!(
        allocations > 0,
        "the process allocation checker must be active"
    );
}

#[test]
#[cfg(feature = "rt-paranoid")]
fn larger_reactivation_processes_in_place_without_allocating() {
    for first_frames in [0, 64, 1024] {
        with_probe(|plugin| {
            // SAFETY: each block owns its sample buffers; lifecycle calls are serial.
            unsafe {
                let callbacks = &*plugin;
                let mut left = vec![0.25_f32; 2048];
                let mut right = vec![-0.5_f32; 2048];
                let mut channels = [left.as_mut_ptr(), right.as_mut_ptr()];
                let input = clap_audio_buffer {
                    data32: channels.as_mut_ptr(),
                    data64: ptr::null_mut(),
                    channel_count: 2,
                    latency: 0,
                    constant_mask: 0,
                };
                let mut output = input;
                let mut process = clap_process {
                    steady_time: 0,
                    frames_count: first_frames,
                    transport: ptr::null(),
                    audio_inputs: &raw const input,
                    audio_outputs: &raw mut output,
                    audio_inputs_count: 1,
                    audio_outputs_count: 1,
                    in_events: ptr::null(),
                    out_events: ptr::null(),
                };
                assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
                assert!(callbacks.start_processing.unwrap()(plugin));
                assert_eq!(
                    audited_process(plugin, &process),
                    (CLAP_PROCESS_CONTINUE, 0)
                );
                callbacks.stop_processing.unwrap()(plugin);
                callbacks.deactivate.unwrap()(plugin);
                assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 2048));
                assert!(callbacks.start_processing.unwrap()(plugin));
                process.frames_count = 2048;
                let (status, allocations) = audited_process(plugin, &process);
                assert_eq!(status, CLAP_PROCESS_CONTINUE);
                assert_eq!(allocations, 0, "first block had {first_frames} frames");
                assert!(
                    left.iter()
                        .all(|sample| sample.to_bits() == 0.25_f32.to_bits())
                );
                assert!(
                    right
                        .iter()
                        .all(|sample| sample.to_bits() == (-0.5_f32).to_bits())
                );
                assert_eq!(
                    enter_plugin(&data_from_plugin::<Probe>(plugin).plugin).processed_frames,
                    first_frames as usize + 2048
                );
                callbacks.stop_processing.unwrap()(plugin);
                callbacks.deactivate.unwrap()(plugin);
            }
        });
    }
}

#[test]
#[cfg(feature = "rt-paranoid")]
fn larger_reactivation_processes_disconnected_channels_without_allocating() {
    with_probe(|plugin| {
        // SAFETY: null data arrays represent disconnected buses with declared channels.
        unsafe {
            let callbacks = &*plugin;
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
            callbacks.deactivate.unwrap()(plugin);
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 2048));
            assert!(callbacks.start_processing.unwrap()(plugin));
            let input = clap_audio_buffer {
                data32: ptr::null_mut(),
                data64: ptr::null_mut(),
                channel_count: 2,
                latency: 0,
                constant_mask: 0,
            };
            let mut output = input;
            let process = clap_process {
                steady_time: 0,
                frames_count: 2048,
                transport: ptr::null(),
                audio_inputs: &raw const input,
                audio_outputs: &raw mut output,
                audio_inputs_count: 1,
                audio_outputs_count: 1,
                in_events: ptr::null(),
                out_events: ptr::null(),
            };
            assert_eq!(
                audited_process(plugin, &process),
                (CLAP_PROCESS_CONTINUE, 0)
            );
            callbacks.stop_processing.unwrap()(plugin);
            callbacks.deactivate.unwrap()(plugin);
        }
    });
}

#[test]
fn invalid_process_shape_is_rejected_before_plugin_or_buffer_access() {
    with_probe(|plugin| {
        // SAFETY: deliberately invalid counts use null arrays, which must not be read.
        unsafe {
            let callbacks = &*plugin;
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
            assert!(callbacks.start_processing.unwrap()(plugin));
            for (frames, inputs, outputs) in [(2048, 1, 1), (64, 2, 1), (64, 1, 2), (64, 0, 0)] {
                let process = clap_process {
                    steady_time: 0,
                    frames_count: frames,
                    transport: ptr::null(),
                    audio_inputs: ptr::null(),
                    audio_outputs: ptr::null_mut(),
                    audio_inputs_count: inputs,
                    audio_outputs_count: outputs,
                    in_events: ptr::null(),
                    out_events: ptr::null(),
                };
                assert_eq!(audited_process(plugin, &process), (CLAP_PROCESS_ERROR, 0));
            }
            for (inputs, outputs) in [(1, 2), (3, 2), (2, 1), (2, 3)] {
                let input = clap_audio_buffer {
                    data32: ptr::null_mut(),
                    data64: ptr::null_mut(),
                    channel_count: inputs,
                    latency: 0,
                    constant_mask: 0,
                };
                let mut output = clap_audio_buffer {
                    channel_count: outputs,
                    ..input
                };
                let process = clap_process {
                    steady_time: 0,
                    frames_count: 64,
                    transport: ptr::null(),
                    audio_inputs: &raw const input,
                    audio_outputs: &raw mut output,
                    audio_inputs_count: 1,
                    audio_outputs_count: 1,
                    in_events: ptr::null(),
                    out_events: ptr::null(),
                };
                assert_eq!(audited_process(plugin, &process), (CLAP_PROCESS_ERROR, 0));
            }
            assert_eq!(
                enter_plugin(&data_from_plugin::<Probe>(plugin).plugin).processed_frames,
                0
            );
            callbacks.stop_processing.unwrap()(plugin);
            callbacks.deactivate.unwrap()(plugin);
        }
    });
}

use crate::test_host::no_extension;

#[test]
fn active_latency_change_requests_restart_without_changed_callback() {
    unsafe extern "C" fn restart(host: *const clap_host) {
        // SAFETY: `host` is the test's `clap_host`, whose `host_data` points at the live `calls`
        // array.
        (unsafe { &*(*host).host_data.cast::<[AtomicU32; 2]>() })[0]
            .fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn changed(host: *const clap_host) {
        // SAFETY: `host` is the test's `clap_host`, whose `host_data` points at the live `calls`
        // array.
        (unsafe { &*(*host).host_data.cast::<[AtomicU32; 2]>() })[1]
            .fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn extension(_: *const clap_host, id: *const c_char) -> *const c_void {
        static LATENCY: clap_host_latency = clap_host_latency {
            changed: Some(changed),
        };
        // SAFETY: The plugin queries extensions with NUL-terminated static ids.
        if unsafe { CStr::from_ptr(id) } == CLAP_EXT_LATENCY {
            (&raw const LATENCY).cast()
        } else {
            ptr::null()
        }
    }
    // SAFETY: The zeroed `clap_host` is a valid all-null vtable (every callback is `Option`),
    // filled in below. The host, plugin and buffers are locals that outlive every call the plugin
    // makes through them.
    unsafe {
        let calls = [AtomicU32::new(0), AtomicU32::new(0)];
        let mut host: clap_host = std::mem::zeroed();
        host.clap_version = clap_sys::version::CLAP_VERSION;
        host.host_data = (&raw const calls).cast_mut().cast();
        host.get_extension = Some(extension);
        host.request_restart = Some(restart);
        let descriptor = DescriptorHolder::new(&Probe::info());
        let plugin =
            create_plugin_instance::<Probe>(&raw const descriptor.descriptor, &raw const host);
        let callbacks = &*plugin;
        assert!(callbacks.init.unwrap()(plugin));
        assert!(callbacks.activate.unwrap()(plugin, 48000., 1, 1024));
        let active_latency = latency_get::<Probe>(plugin);
        // A block saw the plugin's latency move: the restart is requested,
        // but the host keeps reading the active latency until then.
        let data = data_from_plugin::<Probe>(plugin);
        data.delay
            .observe_and_signal(active_latency + 64, 0, &data.host_queue);
        assert!(
            data.host_queue
                .pending()
                .contains(moose_core::host_queue::HostSignal::LATENCY)
        );
        callbacks.on_main_thread.unwrap()(plugin);
        assert_eq!(calls[0].load(Ordering::Relaxed), 1);
        assert_eq!(calls[1].load(Ordering::Relaxed), 0);
        assert_eq!(latency_get::<Probe>(plugin), active_latency);
        callbacks.deactivate.unwrap()(plugin);
        // CLAP 1.2 `clap_host_latency.changed` is `[main-thread & being-activated]`:
        // an inactive `on_main_thread` drain must NOT invoke `latency.changed`;
        // instead, `activate` emits it when the freshly prepared latency differs.
        data_from_plugin::<Probe>(plugin)
            .host_queue
            .signal(moose_core::host_queue::HostSignal::LATENCY);
        callbacks.on_main_thread.unwrap()(plugin);
        assert_eq!(calls[1].load(Ordering::Relaxed), 0);
        // Simulate a previously reported latency different from the freshly
        // prepared one so `activate` sees a real change and calls `changed`.
        data_from_plugin::<Probe>(plugin)
            .delay
            .publish(active_latency + 64, 0);
        assert!(callbacks.activate.unwrap()(plugin, 48000., 1, 1024));
        assert_eq!(calls[1].load(Ordering::Relaxed), 1);
        callbacks.deactivate.unwrap()(plugin);
        callbacks.destroy.unwrap()(plugin);
    }
}

#[test]
fn active_tail_change_notifies_clap_tail_without_requesting_restart() {
    use clap_sys::ext::tail::{CLAP_EXT_TAIL, clap_host_tail, clap_plugin_tail};
    unsafe extern "C" fn restart(host: *const clap_host) {
        // SAFETY: `host` is the test's `clap_host`, whose `host_data` points at the live `calls`
        // array.
        (unsafe { &*(*host).host_data.cast::<[AtomicU32; 2]>() })[0]
            .fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn tail_changed(host: *const clap_host) {
        // SAFETY: `host` is the test's `clap_host`, whose `host_data` points at the live `calls`
        // array.
        (unsafe { &*(*host).host_data.cast::<[AtomicU32; 2]>() })[1]
            .fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn extension(_: *const clap_host, id: *const c_char) -> *const c_void {
        static TAIL: clap_host_tail = clap_host_tail {
            changed: Some(tail_changed),
        };
        // SAFETY: The plugin queries extensions with NUL-terminated static ids.
        if unsafe { CStr::from_ptr(id) } == CLAP_EXT_TAIL {
            (&raw const TAIL).cast()
        } else {
            ptr::null()
        }
    }
    struct ResetTail;
    impl Drop for ResetTail {
        fn drop(&mut self) {
            PROBE_TAIL.set(0);
        }
    }
    let _reset = ResetTail;
    PROBE_TAIL.set(128);
    // SAFETY: The zeroed `clap_host` is a valid all-null vtable (every callback is `Option`),
    // filled in below. The host, plugin and buffers are locals that outlive every call the plugin
    // makes through them.
    unsafe {
        let calls = [AtomicU32::new(0), AtomicU32::new(0)];
        let mut host: clap_host = std::mem::zeroed();
        host.clap_version = clap_sys::version::CLAP_VERSION;
        host.host_data = (&raw const calls).cast_mut().cast();
        host.get_extension = Some(extension);
        host.request_restart = Some(restart);
        let descriptor = DescriptorHolder::new(&Probe::info());
        let plugin =
            create_plugin_instance::<Probe>(&raw const descriptor.descriptor, &raw const host);
        let callbacks = &*plugin;
        assert!(callbacks.init.unwrap()(plugin));
        assert!(callbacks.activate.unwrap()(plugin, 48000., 1, 1024));
        assert!(callbacks.start_processing.unwrap()(plugin));
        let tail_ext = &*callbacks.get_extension.unwrap()(plugin, CLAP_EXT_TAIL.as_ptr())
            .cast::<clap_plugin_tail>();
        assert_eq!(tail_ext.get.unwrap()(plugin), 128);

        // Change tail while active: `process` must publish atomically and call
        // `[audio-thread]` `clap_host_tail::changed` without requesting restart.
        PROBE_TAIL.set(1024);
        let mut in_l = [0.0f32; 4];
        let mut in_r = [0.0f32; 4];
        let mut out_l = [0.0f32; 4];
        let mut out_r = [0.0f32; 4];
        let mut in_ptrs = [in_l.as_mut_ptr(), in_r.as_mut_ptr()];
        let mut out_ptrs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
        let mut in_buf = clap_audio_buffer {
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
        let proc = clap_process {
            steady_time: 0,
            frames_count: 4,
            transport: ptr::null(),
            audio_inputs: &raw mut in_buf,
            audio_outputs: &raw mut out_buf,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: ptr::null(),
            out_events: ptr::null(),
        };
        assert_eq!(
            callbacks.process.unwrap()(plugin, &raw const proc),
            CLAP_PROCESS_CONTINUE
        );
        assert_eq!(tail_ext.get.unwrap()(plugin), 1024);
        assert_eq!(
            calls[1].load(Ordering::Relaxed),
            1,
            "clap.tail.changed must fire on audio thread"
        );
        assert_eq!(
            calls[0].load(Ordering::Relaxed),
            0,
            "tail-only change must not request restart"
        );
        assert!(
            !data_from_plugin::<Probe>(plugin)
                .host_queue
                .pending()
                .contains(moose_core::host_queue::HostSignal::LATENCY)
        );
        callbacks.on_main_thread.unwrap()(plugin);
        assert_eq!(
            calls[0].load(Ordering::Relaxed),
            0,
            "main-thread drain must not request restart"
        );

        // Second block at the same tail does not re-notify.
        assert_eq!(
            callbacks.process.unwrap()(plugin, &raw const proc),
            CLAP_PROCESS_CONTINUE
        );
        assert_eq!(calls[1].load(Ordering::Relaxed), 1);

        callbacks.stop_processing.unwrap()(plugin);
        callbacks.deactivate.unwrap()(plugin);
        callbacks.destroy.unwrap()(plugin);
    }
}

#[test]
fn note_ports_advertise_mpe_only_on_input_when_enabled() {
    // SAFETY: The zeroed `clap_host` is a valid all-null vtable (every callback is `Option`),
    // filled in below. The host, plugin and buffers are locals that outlive every call the plugin
    // makes through them.
    unsafe {
        let mut host: clap_host = std::mem::zeroed();
        host.clap_version = clap_sys::version::CLAP_VERSION;
        host.get_extension = Some(no_extension);
        let descriptor = DescriptorHolder::new(&Probe::info());
        let plugin =
            create_plugin_instance::<Probe>(&raw const descriptor.descriptor, &raw const host);
        let callbacks = &*plugin;
        assert!(callbacks.init.unwrap()(plugin));
        let ports = &*callbacks.get_extension.unwrap()(plugin, CLAP_EXT_NOTE_PORTS.as_ptr())
            .cast::<clap_plugin_note_ports>();
        for is_input in [false, true] {
            let mut info: clap_note_port_info = std::mem::zeroed();
            assert!(ports.get.unwrap()(plugin, 0, is_input, &raw mut info));
            assert_eq!(info.preferred_dialect, CLAP_NOTE_DIALECT_CLAP);
            let mpe = clap_sys::ext::note_ports::CLAP_NOTE_DIALECT_MIDI_MPE;
            assert_eq!(
                info.supported_dialects & mpe != 0,
                cfg!(feature = "mpe-input") && is_input
            );
        }
        callbacks.destroy.unwrap()(plugin);
    }
}

#[test]
fn zero_frame_process_applies_params_and_requests_presentation_refresh() {
    unsafe extern "C" fn count(_: *const clap_input_events) -> u32 {
        1
    }
    unsafe extern "C" fn get(events: *const clap_input_events, _: u32) -> *const clap_event_header {
        // SAFETY: `events` is the test's input list, whose `ctx` holds the single event header it
        // serves.
        unsafe { (*events).ctx.cast() }
    }
    unsafe extern "C" fn callback(host: *const clap_host) {
        // SAFETY: `host` is the test's `clap_host`, whose `host_data` points at the live `calls`
        // counter.
        unsafe { &*(*host).host_data.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: The zeroed `clap_host` is a valid all-null vtable (every callback is `Option`),
    // filled in below. The host, plugin and buffers are locals that outlive every call the plugin
    // makes through them.
    unsafe {
        let calls = AtomicU32::new(0);
        let mut host: clap_host = std::mem::zeroed();
        host.clap_version = clap_sys::version::CLAP_VERSION;
        host.host_data = (&raw const calls).cast_mut().cast();
        host.get_extension = Some(no_extension);
        host.request_callback = Some(callback);
        let descriptor = DescriptorHolder::new(&Probe::info());
        let plugin =
            create_plugin_instance::<Probe>(&raw const descriptor.descriptor, &raw const host);
        let callbacks = &*plugin;
        assert!(callbacks.init.unwrap()(plugin));
        assert!(callbacks.activate.unwrap()(plugin, 48000., 1, 1024));
        assert!(callbacks.start_processing.unwrap()(plugin));
        let params = data_from_plugin::<Probe>(plugin).params_arc.clone();
        params.structural_gain.store(true, Ordering::Relaxed);
        let value = clap_event_param_value {
            header: clap_event_header {
                size: size_of_u32::<clap_event_param_value>(),
                time: 0,
                space_id: CLAP_CORE_EVENT_SPACE_ID,
                type_: CLAP_EVENT_PARAM_VALUE,
                flags: 0,
            },
            param_id: 0,
            cookie: ptr::null_mut(),
            note_id: -1,
            port_index: -1,
            channel: -1,
            key: -1,
            value: -12.,
        };
        let events = clap_input_events {
            ctx: (&raw const value).cast_mut().cast(),
            size: Some(count),
            get: Some(get),
        };
        let process = clap_process {
            steady_time: 0,
            frames_count: 0,
            transport: ptr::null(),
            audio_inputs: ptr::null(),
            audio_outputs: ptr::null_mut(),
            audio_inputs_count: 0,
            audio_outputs_count: 0,
            in_events: &raw const events,
            out_events: ptr::null(),
        };
        assert_eq!(
            callbacks.process.unwrap()(plugin, &raw const process),
            CLAP_PROCESS_CONTINUE
        );
        assert_eq!(params.get_plain(0), Some(-12.));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        callbacks.stop_processing.unwrap()(plugin);
        callbacks.deactivate.unwrap()(plugin);
        callbacks.destroy.unwrap()(plugin);
    }
}

#[test]
fn deactivate_resets_plugin_and_sounding_notes() {
    // SAFETY: the test owns the host, descriptor and plugin through destruction;
    // callbacks run serially with processing stopped before deactivation.
    unsafe {
        let mut host: clap_host = std::mem::zeroed();
        host.clap_version = clap_sys::version::CLAP_VERSION;
        host.get_extension = Some(no_extension);
        let descriptor = DescriptorHolder::new(&Probe::info());
        let plugin =
            create_plugin_instance::<Probe>(&raw const descriptor.descriptor, &raw const host);
        let callbacks = &*plugin;
        assert!(callbacks.init.unwrap()(plugin));
        assert!(callbacks.activate.unwrap()(plugin, 48000., 1, 1024));
        let data = data_from_plugin::<Probe>(plugin);
        assert_eq!(enter_plugin(&data.plugin).resets, 1);
        assert!(callbacks.start_processing.unwrap()(plugin));
        enter_plugin(&data.plugin).pressed = true;
        data.audio.enter().sounding_notes.set(0, 0, 60);
        callbacks.stop_processing.unwrap()(plugin);
        callbacks.deactivate.unwrap()(plugin);
        {
            let instance = enter_plugin(&data.plugin);
            assert_eq!(instance.resets, 2, "deactivation must reset the plugin");
            assert!(!instance.pressed, "deactivation must release held notes");
        }
        let mut sounding = Vec::new();
        data.audio
            .enter()
            .sounding_notes
            .for_each_matching(0, None, None, |ch, key| sounding.push((ch, key)));
        assert!(
            sounding.is_empty(),
            "stale notes survived deactivation: {sounding:?}"
        );
        assert!(callbacks.activate.unwrap()(plugin, 96000., 1, 2048));
        assert!(
            !enter_plugin(&data.plugin).pressed,
            "reactivation resurrected a held note"
        );
        callbacks.deactivate.unwrap()(plugin);
        callbacks.destroy.unwrap()(plugin);
    }
}

#[repr(C)]
struct TestExtension {
    get: unsafe extern "C" fn(*const clap_plugin) -> usize,
}
unsafe extern "C" fn get_resets(plugin: *const clap_plugin) -> usize {
    // SAFETY: the test passes a live Probe and serializes lifecycle operations.
    unsafe { try_with_dsp_state::<Probe, usize, _>(plugin, |state| *state).unwrap_or(usize::MAX) }
}
static TABLE: TestExtension = TestExtension { get: get_resets };
unsafe extern "C" fn remote_count(_: *const clap_plugin) -> u32 {
    17
}
unsafe extern "C" fn remote_get(
    _: *const clap_plugin,
    _: u32,
    _: *mut clap_remote_controls_page,
) -> bool {
    false
}
static REMOTE_TABLE: clap_plugin_remote_controls = clap_plugin_remote_controls {
    count: Some(remote_count),
    get: Some(remote_get),
};

#[test]
fn custom_extension_queries_real_instances_and_rejects_busy() {
    with_probe(|first| {
        // SAFETY: `with_probe` hands the closure a live, initialised plugin instance that is
        // destroyed only after the closure returns. Every host pointer passed below is a local or
        // static that outlives its call.
        with_probe(|second| unsafe {
            let query = (*first).get_extension.unwrap();
            assert!(query(first, ptr::null()).is_null());
            assert!(query(first, c"unknown".as_ptr()).is_null());
            assert!(query(ptr::null(), c"unknown".as_ptr()).is_null());
            let ext = &*query(first, c"test.moose.diagnostics".as_ptr()).cast::<TestExtension>();
            let remote = query(first, CLAP_EXT_REMOTE_CONTROLS.as_ptr());
            assert_eq!(
                remote,
                query(first, CLAP_EXT_REMOTE_CONTROLS_COMPAT.as_ptr())
            );
            assert_eq!(
                (*remote.cast::<clap_plugin_remote_controls>())
                    .count
                    .unwrap()(first),
                17
            );
            assert_ne!(
                query(first, CLAP_EXT_PARAMS.as_ptr()),
                (&raw const TABLE).cast()
            );
            assert_eq!((ext.get)(first), 0);
            assert_eq!((ext.get)(second), 0);
            assert_eq!(
                try_with_dsp_state::<Probe, usize, _>(first, |n| {
                    *n = 5;
                    *n
                }),
                Some(5)
            );
            assert_eq!((ext.get)(first), 5);
            assert_eq!((ext.get)(second), 0);
            let guard = data_from_plugin::<Probe>(first).plugin.try_enter().unwrap();
            assert_eq!((ext.get)(first), usize::MAX);
            assert_eq!(
                try_with_stopped_dsp_state::<Probe, usize, _>(first, |_| 1),
                None
            );
            drop(guard);
            assert_eq!(try_with_dsp_state::<Probe, u8, _>(first, |_| 1), None);
            assert_eq!(
                try_with_dsp_state::<Probe, usize, ()>(first, |_| panic!("test panic")),
                None
            );
            assert_eq!((ext.get)(first), 5);
            assert!((*first).activate.unwrap()(first, 48_000.0, 1, 64));
            assert_eq!((ext.get)(first), usize::MAX);
            assert!(try_with_stopped_dsp_state::<Probe, usize, _>(first, |_| 1).is_some());
            assert!((*first).start_processing.unwrap()(first));
            assert_eq!(
                try_with_stopped_dsp_state::<Probe, usize, _>(first, |_| 1),
                None
            );
            assert_eq!(
                try_with_params::<Probe, _>(first, |params| params.param_infos().len()),
                Some(2)
            );
            assert_eq!(
                try_with_params::<Probe, ()>(first, |_| panic!("test params panic")),
                None
            );
            assert_eq!(try_with_params::<Probe, _>(ptr::null(), |_| 1), None);
            (*first).stop_processing.unwrap()(first);
            assert!(try_with_stopped_dsp_state::<Probe, usize, _>(first, |_| 1).is_some());
            assert_eq!((ext.get)(first), usize::MAX);
            (*first).deactivate.unwrap()(first);
            assert_ne!((ext.get)(first), usize::MAX);
        });
    });
}

/// Load-then-save in each state where the host thread owns the plugin:
/// inactive, and active between `stop_processing` and `start_processing`
/// (audit finding 1). The save must return the loaded custom state, with
/// no `process` call in between.
#[test]
fn load_then_save_while_not_processing_returns_loaded_custom_state() {
    for phase in ["inactive", "activated", "stopped"] {
        with_probe(|plugin| {
            // SAFETY: serial lifecycle calls on a live instance; the streams'
            // contexts outlive the calls that read them.
            unsafe {
                let callbacks = &*plugin;
                if phase != "inactive" {
                    assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
                }
                if phase == "stopped" {
                    assert!(callbacks.start_processing.unwrap()(plugin));
                    callbacks.stop_processing.unwrap()(plugin);
                }
                let state_ext = make_state_extension::<Probe>();
                let hash = data_from_plugin::<Probe>(plugin).plugin_id_hash;
                let blob = state::serialize_state(hash, &[], &[], &[7, 8, 9], &[]);
                let mut reader = crate::test_host::MemStream::from_bytes(blob);
                let input = reader.as_istream();
                assert!(state_ext.load.unwrap()(plugin, &raw const input), "{phase}");
                let mut writer = crate::test_host::MemStream::new();
                let output = writer.as_ostream();
                assert!(
                    state_ext.save.unwrap()(plugin, &raw const output),
                    "{phase}"
                );
                let restored = state::deserialize_state(&writer.bytes, hash).expect("own envelope");
                assert_eq!(restored.extra.as_deref(), Some(&[7, 8, 9][..]), "{phase}");
                if phase != "inactive" {
                    callbacks.deactivate.unwrap()(plugin);
                }
            }
        });
    }
}

#[test]
fn rejected_load_fails_and_keeps_the_previous_state() {
    use moose_params::Params;
    for phase in ["inactive", "stopped"] {
        with_probe(|plugin| {
            // SAFETY: serial lifecycle calls on a live instance; the streams'
            // contexts outlive the calls that read them.
            unsafe {
                let callbacks = &*plugin;
                if phase == "stopped" {
                    assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
                    assert!(callbacks.start_processing.unwrap()(plugin));
                    callbacks.stop_processing.unwrap()(plugin);
                }
                let state_ext = make_state_extension::<Probe>();
                let data = data_from_plugin::<Probe>(plugin);
                let hash = data.plugin_id_hash;
                let load = |gain: f64, extra: &[u8]| {
                    let blob = state::serialize_state(hash, &[0], &[gain], extra, &[]);
                    let mut reader = crate::test_host::MemStream::from_bytes(blob);
                    let input = reader.as_istream();
                    state_ext.load.unwrap()(plugin, &raw const input)
                };
                assert!(load(-12.0, &[1]), "{phase}");
                assert!(
                    !load(-30.0, b"bad"),
                    "{phase}: rejected load reports failure"
                );
                assert_eq!(
                    data.params_arc.get_plain(0),
                    Some(-12.0),
                    "{phase}: params kept"
                );
                let mut writer = crate::test_host::MemStream::new();
                let output = writer.as_ostream();
                assert!(
                    state_ext.save.unwrap()(plugin, &raw const output),
                    "{phase}"
                );
                let restored = state::deserialize_state(&writer.bytes, hash).expect("own envelope");
                assert_eq!(
                    restored.extra.as_deref(),
                    Some(&[1][..]),
                    "{phase}: custom kept"
                );
                if phase != "inactive" {
                    callbacks.deactivate.unwrap()(plugin);
                }
            }
        });
    }
}

/// A load queued for an audio thread that isn't running yet still fails
/// when the plugin's `validate_state` rejects it on the host thread, and
/// leaves params as they were (step 2's `validate` hook).
#[test]
fn validate_state_rejects_a_queued_load_up_front() {
    use moose_params::Params;
    with_probe(|plugin| {
        // SAFETY: serial lifecycle calls on a live instance; the stream's
        // context outlives the call that reads it.
        unsafe {
            let callbacks = &*plugin;
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
            // Processing, but the host sends no blocks: the load is queued.
            assert!(callbacks.start_processing.unwrap()(plugin));
            let state_ext = make_state_extension::<Probe>();
            let data = data_from_plugin::<Probe>(plugin);
            let before = data.params_arc.get_plain(0);
            let blob = state::serialize_state(data.plugin_id_hash, &[0], &[-30.0], b"invalid", &[]);
            let mut reader = crate::test_host::MemStream::from_bytes(blob);
            let input = reader.as_istream();
            // Without the hook this load would time out queued and report success.
            assert!(
                !state_ext.load.unwrap()(plugin, &raw const input),
                "invalid state reports failure"
            );
            assert_eq!(data.params_arc.get_plain(0), before, "params kept");
            callbacks.stop_processing.unwrap()(plugin);
            callbacks.deactivate.unwrap()(plugin);
        }
    });
}

/// CLAP `reset` is [audio-thread]: the author's `reset` runs in an
/// rt-paranoid section, so an allocation there is reported (finding 3).
#[test]
fn clap_reset_runs_in_the_real_time_section() {
    with_probe(|plugin| {
        // SAFETY: serial lifecycle calls on a live instance.
        unsafe {
            let callbacks = &*plugin;
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
            let reset = callbacks.reset.unwrap();
            let ((), clean) = moose_core::rt::audit(|| reset(plugin));
            assert_eq!(clean, 0);
            ALLOC_IN_RESET.set(true);
            let ((), dirty) = moose_core::rt::audit(|| reset(plugin));
            ALLOC_IN_RESET.set(false);
            assert_eq!(dirty > 0, moose_core::rt::is_active());
            callbacks.deactivate.unwrap()(plugin);
        }
    });
}

/// After a panic in `process` the plugin isn't re-entered: one error
/// status, then silence, until the next activate (finding 5). Not under
/// rt-paranoid: unwinding allocates inside the real-time section.
#[test]
#[cfg(not(feature = "rt-paranoid"))]
fn process_panic_latches_until_reactivation() {
    with_probe(|plugin| {
        // SAFETY: each block owns its sample buffers; lifecycle calls are serial.
        unsafe {
            let callbacks = &*plugin;
            let mut in_l = vec![0.5_f32; 64];
            let mut in_r = vec![0.5_f32; 64];
            let mut out_l = vec![0.0_f32; 64];
            let mut out_r = vec![0.0_f32; 64];
            let mut ins = [in_l.as_mut_ptr(), in_r.as_mut_ptr()];
            let mut outs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
            let input = clap_audio_buffer {
                data32: ins.as_mut_ptr(),
                data64: ptr::null_mut(),
                channel_count: 2,
                latency: 0,
                constant_mask: 0,
            };
            let mut output = clap_audio_buffer {
                data32: outs.as_mut_ptr(),
                ..input
            };
            let process = clap_process {
                steady_time: 0,
                frames_count: 64,
                transport: ptr::null(),
                audio_inputs: &raw const input,
                audio_outputs: &raw mut output,
                audio_inputs_count: 1,
                audio_outputs_count: 1,
                in_events: ptr::null(),
                out_events: ptr::null(),
            };
            let run = || callbacks.process.unwrap()(plugin, &raw const process);
            let frames =
                || enter_plugin(&data_from_plugin::<Probe>(plugin).plugin).processed_frames;
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
            assert!(callbacks.start_processing.unwrap()(plugin));
            PANIC_IN_PROCESS.set(true);
            assert_eq!(
                run(),
                CLAP_PROCESS_ERROR,
                "the panic block reports an error"
            );
            PANIC_IN_PROCESS.set(false);
            let before = frames();
            out_l.fill(1.0);
            assert_eq!(
                run(),
                clap_sys::process::CLAP_PROCESS_SLEEP,
                "latched: no second error"
            );
            assert_eq!(frames(), before, "latched: plugin not re-entered");
            assert!(out_l.iter().all(|s| *s == 0.0), "latched: silence");
            callbacks.stop_processing.unwrap()(plugin);
            callbacks.deactivate.unwrap()(plugin);
            assert!(callbacks.activate.unwrap()(plugin, 48_000., 1, 1024));
            assert!(callbacks.start_processing.unwrap()(plugin));
            assert_eq!(run(), CLAP_PROCESS_CONTINUE, "re-activate clears the latch");
            assert_eq!(frames(), before + 64);
            callbacks.stop_processing.unwrap()(plugin);
            callbacks.deactivate.unwrap()(plugin);
        }
    });
}

#[test]
fn configurable_ports_pick_a_declared_layout_and_activation_reaches_routing() {
    // SAFETY: `with_probe` hands the closure a live, initialised plugin instance that is destroyed
    // only after the closure returns. Every host pointer passed below is a local or static that
    // outlives its call.
    with_probe(|plugin| unsafe {
        let get = (*plugin).get_extension.unwrap();
        let ports = &*get(plugin, CLAP_EXT_CONFIGURABLE_AUDIO_PORTS.as_ptr())
            .cast::<clap_plugin_configurable_audio_ports>();
        let request = |is_input, port_index, channel_count| clap_audio_port_configuration_request {
            is_input,
            port_index,
            channel_count,
            port_type: std::ptr::null(),
            port_details: std::ptr::null(),
        };
        let mono = [request(true, 0, 1), request(false, 0, 1)];
        let quad = [request(false, 0, 4)];
        let missing = [request(true, 1, 2)];
        let mut untyped = request(false, 0, 2);
        untyped.port_type = c"".as_ptr();
        assert!(ports.can_apply_configuration.unwrap()(
            plugin,
            &raw const untyped,
            1
        ));
        let mut mapped = request(false, 0, 2);
        mapped.port_details = [1_u8, 0].as_ptr().cast();
        assert!(
            !ports.can_apply_configuration.unwrap()(plugin, &raw const mapped, 1),
            "stereo has no channel map"
        );
        let details = [1_u8, 0];
        for (port_type, channel_count) in [(CLAP_PORT_MONO, 1), (CLAP_PORT_STEREO, 2)] {
            let mut typed = request(false, 0, channel_count);
            typed.port_type = port_type.as_ptr();
            typed.port_details = details.as_ptr().cast();
            assert!(ports.can_apply_configuration.unwrap()(
                plugin,
                &raw const typed,
                1
            ));
            assert!(ports.apply_configuration.unwrap()(
                plugin,
                &raw const typed,
                1
            ));
        }
        assert!(!ports.can_apply_configuration.unwrap()(
            plugin,
            quad.as_ptr(),
            1
        ));
        assert!(!ports.can_apply_configuration.unwrap()(
            plugin,
            missing.as_ptr(),
            1
        ));
        assert!(ports.apply_configuration.unwrap()(plugin, mono.as_ptr(), 2));
        let data = data_from_plugin::<Probe>(plugin);
        assert_eq!(data.selected_config.load(Ordering::Relaxed), 1);

        let activation = &*get(plugin, CLAP_EXT_AUDIO_PORTS_ACTIVATION.as_ptr())
            .cast::<clap_plugin_audio_ports_activation>();
        let set_active = activation.set_active.unwrap();
        assert!(
            !set_active(plugin, true, 1, false, 32),
            "no second input port"
        );
        assert!(set_active(plugin, true, 0, false, 32));
        assert!((*plugin).activate.unwrap()(plugin, 48_000.0, 1, 64));
        let routing = data.audio.enter().bus_routing;
        assert_eq!(
            routing.input(0).unwrap().activation(),
            BusActivation::Inactive
        );
        assert_eq!(
            routing.output(0).unwrap().activation(),
            BusActivation::Active
        );
        assert!(
            !ports.apply_configuration.unwrap()(plugin, mono.as_ptr(), 2),
            "active"
        );
        (*plugin).deactivate.unwrap()(plugin);
    });
}

#[test]
fn two_byte_clap_midi_events_preserve_length_and_round_trip_exact_replay() {
    use crate::events::{ExactEmit, convert_input_events, emit_exact_clap};
    use clap_sys::events::{
        CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_MIDI, clap_event_header, clap_event_midi,
        clap_input_events, clap_output_events,
    };
    use moose_core::events::{ExactEventBody, LosslessEventRef};

    unsafe extern "C" fn in_size(list: *const clap_input_events) -> u32 {
        // SAFETY: `list` is the test's input list, whose `ctx` points at a live `[clap_event_midi;
        // 2]`.
        let slice = unsafe { &*(*list).ctx.cast::<[clap_event_midi; 2]>() };
        len_u32(slice.len())
    }
    unsafe extern "C" fn in_get(
        list: *const clap_input_events,
        index: u32,
    ) -> *const clap_event_header {
        // SAFETY: `list` is the test's input list, whose `ctx` points at a live `[clap_event_midi;
        // 2]`; the plugin asks only for `index < 2`.
        let slice = unsafe { &*(*list).ctx.cast::<[clap_event_midi; 2]>() };
        &raw const slice[index as usize].header
    }
    unsafe extern "C" fn out_push(
        list: *const clap_output_events,
        header: *const clap_event_header,
    ) -> bool {
        // SAFETY: `list` is the test's output list, whose `ctx` is the unique live `Vec`; nothing
        // else touches it during `process`.
        let pushed = unsafe { &mut *(*list).ctx.cast::<Vec<clap_event_midi>>() };
        // SAFETY: The plugin pushes a valid event header.
        assert_eq!(unsafe { (*header).type_ }, CLAP_EVENT_MIDI);
        // SAFETY: The type was just checked to be `CLAP_EVENT_MIDI`, so the header begins a
        // `clap_event_midi`.
        pushed.push(unsafe { *header.cast::<clap_event_midi>() });
        true
    }

    // SAFETY: `with_probe` hands the closure a live, initialised plugin instance that is destroyed
    // only after the closure returns. Every host pointer passed below is a local or static that
    // outlives its call.
    with_probe(|plugin| unsafe {
        let data = data_from_plugin::<Probe>(plugin);
        let mut audio = data.audio.enter();
        let packets = [
            clap_event_midi {
                header: clap_event_header {
                    size: size_of_u32::<clap_event_midi>(),
                    time: 3,
                    space_id: CLAP_CORE_EVENT_SPACE_ID,
                    type_: CLAP_EVENT_MIDI,
                    flags: 0,
                },
                port_index: 0,
                data: [0xC2, 42, 0x7F],
            },
            clap_event_midi {
                header: clap_event_header {
                    size: size_of_u32::<clap_event_midi>(),
                    time: 7,
                    space_id: CLAP_CORE_EVENT_SPACE_ID,
                    type_: CLAP_EVENT_MIDI,
                    flags: 0,
                },
                port_index: 0,
                data: [0xD5, 100, 0x7F],
            },
        ];
        let in_events = clap_input_events {
            ctx: (&raw const packets).cast_mut().cast(),
            size: Some(in_size),
            get: Some(in_get),
        };
        let info = Probe::info();
        convert_input_events(
            &mut audio,
            &info,
            &raw const in_events,
            false,
            false,
            Some(64),
        );

        let typed: Vec<_> = audio.event_list.iter().map(|e| e.body).collect();
        assert_eq!(
            typed,
            [
                EventBody::ProgramChange {
                    group: 0,
                    channel: 2,
                    program: 42,
                },
                EventBody::ChannelPressure {
                    group: 0,
                    channel: 5,
                    pressure: 100,
                },
            ]
        );

        let mut emitted = Vec::<clap_event_midi>::new();
        let out_events = clap_output_events {
            ctx: (&raw mut emitted).cast(),
            try_push: Some(out_push),
        };
        let exact_items: Vec<_> = audio
            .event_list
            .lossless_iter()
            .map(|item| match item {
                LosslessEventRef::Exact(exact) => exact,
                LosslessEventRef::Typed(_) => panic!("expected exact representation"),
            })
            .collect();
        assert_eq!(exact_items.len(), 2);
        for (exact, expected_bytes) in exact_items.into_iter().zip([&[0xC2, 42][..], &[0xD5, 100]])
        {
            match exact.body() {
                ExactEventBody::Midi1 { message, .. } => {
                    assert_eq!(message.bytes(), expected_bytes);
                }
                other => panic!("unexpected exact body: {other:?}"),
            }
            assert!(matches!(
                emit_exact_clap(&raw const out_events, out_push, exact, &info, 64),
                ExactEmit::Emitted
            ));
        }
        assert_eq!(emitted.len(), 2);
        assert_eq!(&emitted[0].data[..2], &[0xC2, 42]);
        assert_eq!(&emitted[1].data[..2], &[0xD5, 100]);
    });
}

#[derive(moose_derive::Params)]
#[params(presentation = "panic_pres")]
struct PanickingPresentationParams {
    #[param(id = 0, name = "Gain", range = "linear(-24.0, 24.0)", default = 0.0)]
    gain: moose_params::FloatParam,
    #[skip]
    armed: AtomicBool,
}

impl PanickingPresentationParams {
    fn panic_pres(&self, _id: u32) -> Option<moose_params::ParameterPresentation> {
        assert!(
            !self.armed.load(Ordering::Acquire),
            "simulated parameter_presentation panic"
        );
        None
    }
}

struct PanickingPresentationPlugin {
    params: Arc<PanickingPresentationParams>,
    meters: Arc<MeterStore>,
    snapshot: Arc<SnapshotSlot>,
}

impl PluginExport for PanickingPresentationPlugin {
    type Params = PanickingPresentationParams;
    fn create() -> Self {
        Self {
            params: Arc::new(PanickingPresentationParams::new()),
            meters: MeterStore::new(),
            snapshot: SnapshotSlot::new(),
        }
    }
    fn params(&self) -> &Self::Params {
        &self.params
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
}

impl PluginRuntime for PanickingPresentationPlugin {
    type Sample = f32;
    fn info() -> PluginInfo {
        TestPlugin::info()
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
fn params_get_info_catches_panic_in_parameter_presentation() {
    // SAFETY: The zeroed `clap_host` is a valid all-null vtable (every callback is `Option`),
    // filled in below. The host, plugin and buffers are locals that outlive every call the plugin
    // makes through them.
    unsafe {
        let mut host: clap_host = std::mem::zeroed();
        host.clap_version = clap_sys::version::CLAP_VERSION;
        host.get_extension = Some(no_extension);
        let descriptor = DescriptorHolder::new(&PanickingPresentationPlugin::info());
        let plugin = create_plugin_instance::<PanickingPresentationPlugin>(
            &raw const descriptor.descriptor,
            &raw const host,
        );
        assert!(!plugin.is_null());
        assert!((*plugin).init.unwrap()(plugin));
        data_from_plugin::<PanickingPresentationPlugin>(plugin)
            .params_arc
            .armed
            .store(true, Ordering::Release);
        let mut info: clap_param_info = std::mem::zeroed();
        assert!(
            !params_get_info::<PanickingPresentationPlugin>(plugin, 0, &raw mut info),
            "panic in parameter_presentation must be caught and return false"
        );
        (*plugin).destroy.unwrap()(plugin);
    }
}

#[test]
fn audio_ports_config_select_and_list_rescan_clear_cached_ports_inactive() {
    // SAFETY: `with_probe` hands the closure a live, initialised plugin instance that is destroyed
    // only after the closure returns. Every host pointer passed below is a local or static that
    // outlives its call.
    with_probe(|plugin| unsafe {
        let get = (*plugin).get_extension.unwrap();
        let activation = &*get(plugin, CLAP_EXT_AUDIO_PORTS_ACTIVATION.as_ptr())
            .cast::<clap_plugin_audio_ports_activation>();
        let set_active = activation.set_active.unwrap();
        let data = data_from_plugin::<Probe>(plugin);

        // 1. Deactivate input port 0, then select a valid audio_ports_config.
        assert!(set_active(plugin, true, 0, false, 32));
        assert_ne!(data.ports_inactive[0].load(Ordering::Relaxed), 0);
        assert!(
            !audio_ports_config_select::<Probe>(plugin, 99),
            "out-of-range config select fails and keeps activation mask"
        );
        assert_ne!(data.ports_inactive[0].load(Ordering::Relaxed), 0);

        assert!(audio_ports_config_select::<Probe>(plugin, 1));
        assert_eq!(data.ports_inactive[0].load(Ordering::Relaxed), 0);
        assert_eq!(data.ports_inactive[1].load(Ordering::Relaxed), 0);

        assert!((*plugin).activate.unwrap()(plugin, 48_000.0, 1, 64));
        assert_eq!(
            data.audio
                .enter()
                .bus_routing
                .input(0)
                .unwrap()
                .activation(),
            BusActivation::Active
        );
        (*plugin).deactivate.unwrap()(plugin);

        // 2. Deactivate input port 0 again, then trigger CLAP_AUDIO_PORTS_RESCAN_LIST.
        assert!(set_active(plugin, true, 0, false, 32));
        assert_ne!(data.ports_inactive[0].load(Ordering::Relaxed), 0);
        data.host_notifier
            .notify(moose_core::main_thread::HostNotice::AUDIO_PORTS);
        (*plugin).on_main_thread.unwrap()(plugin);
        assert_eq!(data.ports_inactive[0].load(Ordering::Relaxed), 0);
        assert_eq!(data.ports_inactive[1].load(Ordering::Relaxed), 0);

        // 3. Deactivate input port 0 again, then apply a configurable-audio-ports layout.
        assert!(set_active(plugin, true, 0, false, 32));
        assert_ne!(data.ports_inactive[0].load(Ordering::Relaxed), 0);
        let configurable = &*get(plugin, CLAP_EXT_CONFIGURABLE_AUDIO_PORTS.as_ptr())
            .cast::<clap_plugin_configurable_audio_ports>();
        let stereo = [
            clap_audio_port_configuration_request {
                is_input: true,
                port_index: 0,
                channel_count: 2,
                port_type: CLAP_PORT_STEREO.as_ptr(),
                port_details: ptr::null(),
            },
            clap_audio_port_configuration_request {
                is_input: false,
                port_index: 0,
                channel_count: 2,
                port_type: CLAP_PORT_STEREO.as_ptr(),
                port_details: ptr::null(),
            },
        ];
        assert!(configurable.apply_configuration.unwrap()(
            plugin,
            stereo.as_ptr(),
            2
        ));
        assert_eq!(data.ports_inactive[0].load(Ordering::Relaxed), 0);
        assert_eq!(data.ports_inactive[1].load(Ordering::Relaxed), 0);

        assert!((*plugin).activate.unwrap()(plugin, 48_000.0, 1, 64));
        assert_eq!(
            data.audio
                .enter()
                .bus_routing
                .input(0)
                .unwrap()
                .activation(),
            BusActivation::Active
        );
        (*plugin).deactivate.unwrap()(plugin);
    });
}

#[test]
fn preset_load_enforces_bounded_file_read_and_rejects_oversized_files() {
    use crate::state_ext::{
        MAX_PRESET_FILE_BYTES, preset_load_from_location, read_preset_file_bounded,
    };
    use clap_sys::factory::preset_discovery::CLAP_PRESET_DISCOVERY_LOCATION_FILE;
    use moose_params::Params;
    use std::ffi::CString;

    // SAFETY: `with_probe` hands the closure a live, initialised plugin instance that is destroyed
    // only after the closure returns. Every host pointer passed below is a local or static that
    // outlives its call.
    with_probe(|plugin| unsafe {
        let data = data_from_plugin::<Probe>(plugin);
        let dir =
            std::env::temp_dir().join(format!("moose_clap_preset_bound_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let valid_path = dir.join("valid.moosepreset");
        let blob = state::serialize_state(data.plugin_id_hash, &[0], &[-9.0], b"ok", &[]);
        let meta = b"name=Valid\n";
        let mut preset_bytes = Vec::new();
        preset_bytes.extend_from_slice(b"TRPS");
        preset_bytes.extend_from_slice(&1u32.to_le_bytes());
        preset_bytes.extend_from_slice(&len_u32(meta.len()).to_le_bytes());
        preset_bytes.extend_from_slice(meta);
        preset_bytes.extend_from_slice(&(blob.len() as u64).to_le_bytes());
        preset_bytes.extend_from_slice(&blob);
        std::fs::write(&valid_path, &preset_bytes).unwrap();

        // Direct bounded reader rejects when file exceeds a tight limit.
        assert!(read_preset_file_bounded(&valid_path, preset_bytes.len()).is_some());
        assert!(read_preset_file_bounded(&valid_path, preset_bytes.len() - 1).is_none());

        let valid_c = CString::new(valid_path.to_str().unwrap()).unwrap();
        assert!(preset_load_from_location::<Probe>(
            plugin,
            CLAP_PRESET_DISCOVERY_LOCATION_FILE,
            valid_c.as_ptr(),
            ptr::null(),
        ));
        assert_eq!(data.params_arc.get_plain(0), Some(-9.0));

        // Oversized valid TRPS preset file (> MAX_PRESET_FILE_BYTES) is rejected by the size cap.
        let oversized_path = dir.join("oversized.moosepreset");
        {
            use std::io::Write as _;
            let mut file = std::fs::File::create(&oversized_path).unwrap();
            let oversized_blob_len = (MAX_PRESET_FILE_BYTES + 1) as u64;
            file.write_all(b"TRPS").unwrap();
            file.write_all(&1u32.to_le_bytes()).unwrap();
            file.write_all(&len_u32(meta.len()).to_le_bytes()).unwrap();
            file.write_all(meta).unwrap();
            file.write_all(&oversized_blob_len.to_le_bytes()).unwrap();
            file.set_len(20 + meta.len() as u64 + oversized_blob_len)
                .unwrap();
        }
        let oversized_c = CString::new(oversized_path.to_str().unwrap()).unwrap();
        assert!(!preset_load_from_location::<Probe>(
            plugin,
            CLAP_PRESET_DISCOVERY_LOCATION_FILE,
            oversized_c.as_ptr(),
            ptr::null(),
        ));
        assert_eq!(
            data.params_arc.get_plain(0),
            Some(-9.0),
            "rejected oversized preset leaves existing state intact"
        );

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn process_is_wait_free_and_silences_when_plugin_cell_is_contended() {
    // SAFETY: `with_probe` hands the closure a live, initialised plugin instance that is destroyed
    // only after the closure returns. Every host pointer passed below is a local or static that
    // outlives its call.
    with_probe(|plugin| unsafe {
        assert!((*plugin).activate.unwrap()(plugin, 48_000.0, 1, 64));
        assert!((*plugin).start_processing.unwrap()(plugin));

        let data = data_from_plugin::<Probe>(plugin);
        let plugin_addr = plugin as usize;
        let held = data.plugin.enter();

        // Simulate a misbehaving host overlapping a main-thread lifecycle call
        // with audio processing on another thread: `process` must return
        // immediately (wait-free) with zeroed outputs instead of parking.
        let (status, out_l, out_r) = std::thread::spawn(move || {
            let plugin = plugin_addr as *const clap_plugin;
            let in_l = [0.5f32; 16];
            let in_r = [0.5f32; 16];
            let mut out_l = [1.0f32; 16];
            let mut out_r = [1.0f32; 16];
            let mut in_ptrs = [in_l.as_ptr().cast_mut(), in_r.as_ptr().cast_mut()];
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
            let proc = clap_process {
                steady_time: -1,
                frames_count: 16,
                transport: ptr::null(),
                audio_inputs: &raw const in_buf,
                audio_outputs: &raw mut out_buf,
                audio_inputs_count: 1,
                audio_outputs_count: 1,
                in_events: ptr::null(),
                out_events: ptr::null(),
            };
            let status = (*plugin).process.unwrap()(plugin, &raw const proc);
            (status, out_l, out_r)
        })
        .join()
        .expect("audio thread must not panic or park on overlap");

        assert_eq!(status, clap_sys::process::CLAP_PROCESS_CONTINUE);
        assert!(out_l.iter().all(|&s| s == 0.0));
        assert!(out_r.iter().all(|&s| s == 0.0));

        drop(held);
        (*plugin).stop_processing.unwrap()(plugin);
        (*plugin).deactivate.unwrap()(plugin);
    });
}

// GAP-1 / GAP-2: host identity and process waker reach `init` and `prepare`.
struct HostProbe {
    inner: TestPlugin,
    init_host: Option<moose_core::info::HostIdentity>,
    waker: Option<moose_core::main_thread::ProcessWaker>,
    prepared_host: Option<moose_core::info::HostIdentity>,
}

/// What `HostProbe::create_for` does with the waker it is handed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CreateMode {
    Normal,
    /// Wake during creation (CLAP forbids host calls here).
    WakeInCreate,
    /// Publish the waker, then panic: the factory returns null.
    EscapeThenPanic,
}

thread_local! {
    static CREATE_MODE: std::cell::Cell<CreateMode> = const { std::cell::Cell::new(CreateMode::Normal) };
    static ESCAPED: std::cell::RefCell<Option<moose_core::main_thread::ProcessWaker>> =
        const { std::cell::RefCell::new(None) };
}

impl PluginExport for HostProbe {
    type Params = TestParams;
    fn create() -> Self {
        unreachable!("wrappers call create_for")
    }
    fn create_for(instance: moose_core::tasks::InstanceContext) -> Self {
        // What the `plugin!` shells do before calling the author's `init`.
        let cx = moose_core::tasks::InitContext::new(None).with_instance(Some(instance));
        let waker = cx.process_waker();
        match CREATE_MODE.get() {
            CreateMode::Normal => {}
            CreateMode::WakeInCreate => waker.as_ref().expect("waker").wake(),
            CreateMode::EscapeThenPanic => {
                ESCAPED.with(|e| *e.borrow_mut() = waker.clone());
                panic!("create failed after publishing its waker");
            }
        }
        Self {
            inner: TestPlugin::create(),
            init_host: cx.host().cloned(),
            waker,
            prepared_host: None,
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

impl PluginRuntime for HostProbe {
    type Sample = f32;
    fn info() -> PluginInfo {
        TestPlugin::info()
    }
    fn reset(&mut self, _: &AudioConfig) {}
    fn prepare(
        &mut self,
        config: &moose_core::plugin::PreparationConfig,
    ) -> Result<(), moose_core::plugin::PreparationError> {
        self.prepared_host.clone_from(&config.host);
        Ok(())
    }
    fn process(
        &mut self,
        _: &mut AudioBuffer,
        _: &EventList,
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        ProcessStatus::Normal
    }
}

fn test_host() -> crate::test_host::MockHost {
    crate::test_host::MockHost::new(crate::test_host::HostExtensions::default()).with_identity(
        c"Test Host",
        c"",
        c"9.1",
    )
}

#[test]
fn host_identity_and_process_waker_reach_init_and_prepare() {
    use moose_core::info::HostFormat;
    CREATE_MODE.set(CreateMode::Normal);
    let host = test_host();
    // SAFETY: host and descriptor outlive the plugin; calls are serial.
    unsafe {
        let descriptor = DescriptorHolder::new(&HostProbe::info());
        let plugin =
            create_plugin_instance::<HostProbe>(&raw const descriptor.descriptor, host.as_ptr());
        assert!(!plugin.is_null());
        let waker = enter_plugin(&data_from_plugin::<HostProbe>(plugin).plugin)
            .waker
            .clone()
            .expect("CLAP provides a process waker");
        let before = host.state().process_requests.load(Ordering::SeqCst);
        waker.wake();
        assert_eq!(
            host.state().process_requests.load(Ordering::SeqCst),
            before,
            "inert before init"
        );
        assert!((*plugin).init.unwrap()(plugin));
        assert!((*plugin).activate.unwrap()(plugin, 48_000., 1, 512));
        let data = data_from_plugin::<HostProbe>(plugin);
        let (init_host, prepared_host) = {
            let probe = enter_plugin(&data.plugin);
            (probe.init_host.clone(), probe.prepared_host.clone())
        };
        let init_host = init_host.expect("init sees the host");
        assert_eq!(init_host.format, HostFormat::Clap);
        assert_eq!(init_host.name.as_deref(), Some("Test Host"));
        assert_eq!(init_host.version.as_deref(), Some("9.1"));
        assert_eq!(prepared_host, Some(init_host));

        waker.wake();
        assert_eq!(
            host.state().process_requests.load(Ordering::SeqCst),
            before + 1
        );
        (*plugin).deactivate.unwrap()(plugin);
        (*plugin).destroy.unwrap()(plugin);
        // A waker kept past `destroy` must not touch the host.
        waker.wake();
        assert_eq!(
            host.state().process_requests.load(Ordering::SeqCst),
            before + 1
        );
    }
}

#[test]
fn process_waker_never_calls_the_host_during_creation() {
    CREATE_MODE.set(CreateMode::WakeInCreate);
    let host = test_host();
    let before = host.state().process_requests.load(Ordering::SeqCst);
    // SAFETY: host and descriptor outlive the plugin; calls are serial.
    unsafe {
        let descriptor = DescriptorHolder::new(&HostProbe::info());
        let plugin =
            create_plugin_instance::<HostProbe>(&raw const descriptor.descriptor, host.as_ptr());
        CREATE_MODE.set(CreateMode::Normal);
        assert!(!plugin.is_null());
        assert_eq!(
            host.state().process_requests.load(Ordering::SeqCst),
            before,
            "no host call inside create"
        );
        (*plugin).destroy.unwrap()(plugin);
    }
}

#[test]
fn waker_escaped_from_failed_creation_stays_inert() {
    CREATE_MODE.set(CreateMode::EscapeThenPanic);
    // SAFETY: host and descriptor outlive the call; a null result has no
    // instance to destroy. The host is freed when the block ends, as a
    // host may do right after a failed `create_plugin`.
    let (plugin, state) = unsafe {
        let host = test_host();
        let state = Arc::clone(host.state_arc());
        let descriptor = DescriptorHolder::new(&HostProbe::info());
        let plugin =
            create_plugin_instance::<HostProbe>(&raw const descriptor.descriptor, host.as_ptr());
        (plugin, state)
    };
    let before = state.process_requests.load(Ordering::SeqCst);
    CREATE_MODE.set(CreateMode::Normal);
    assert!(plugin.is_null(), "a panicking create returns null");
    let escaped = ESCAPED
        .with(|e| e.borrow_mut().take())
        .expect("waker escaped");
    // No `destroy` will ever run for this instance; the waker must still
    // never reach the host.
    escaped.wake();
    assert_eq!(state.process_requests.load(Ordering::SeqCst), before);
}

static CLAP_SCAN_LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CLAP_SCAN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct DualLayoutClapProbe {
    inner: TestPlugin,
}

impl Drop for DualLayoutClapProbe {
    fn drop(&mut self) {
        CLAP_SCAN_LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

impl PluginExport for DualLayoutClapProbe {
    type Params = TestParams;
    fn create() -> Self {
        CLAP_SCAN_LIVE.fetch_add(1, Ordering::SeqCst);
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

impl PluginRuntime for DualLayoutClapProbe {
    type Sample = f32;
    fn info() -> PluginInfo {
        let mut info = TestPlugin::info();
        info.name = "CLAP Conformance Fixture";
        info.vendor = "Matari Test";
        info.url = "https://example.invalid";
        info.version = "1.2.3";
        info.clap_id = "com.example.clap-conformance";
        info.vst3_id = "com.example.clap-conformance";
        info.category = PluginCategory::Instrument;
        info.accepts_midi_in = true;
        info.midi_input_ports = 1;
        info
    }
    fn bus_layouts() -> Vec<moose_core::bus::BusLayout> {
        let build = |enabled_pairs: usize, name: &'static str| {
            let mut layout = moose_core::bus::BusLayout::new().with_name(name);
            for i in 0..16 {
                layout = layout.with_output(
                    if i == 0 { "Main" } else { "Aux" },
                    moose_core::bus::ChannelConfig::Stereo,
                );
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
        _: &mut ProcessContext,
    ) -> ProcessStatus {
        for ch in 0..buffer.num_output_channels().min(2) {
            buffer.output(ch).fill(0.35);
        }
        ProcessStatus::Normal
    }
}

#[test]
fn clap_scanner_probe_and_descriptor_metadata_stay_deterministic_without_activation() {
    use clap_sys::ext::audio_ports::{
        CLAP_EXT_AUDIO_PORTS, clap_audio_port_info, clap_plugin_audio_ports,
    };
    use clap_sys::ext::audio_ports_config::{
        CLAP_EXT_AUDIO_PORTS_CONFIG, clap_audio_ports_config, clap_plugin_audio_ports_config,
    };
    use clap_sys::ext::note_ports::{CLAP_EXT_NOTE_PORTS, clap_plugin_note_ports};
    use clap_sys::ext::params::{CLAP_EXT_PARAMS, clap_param_info, clap_plugin_params};

    let _scan_guard = CLAP_SCAN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let before = CLAP_SCAN_LIVE.load(Ordering::SeqCst);
    let host = test_host();

    for _ in 0..3 {
        let holder = DescriptorHolder::new(&DualLayoutClapProbe::info());
        // SAFETY: `holder` owns the NUL-terminated descriptor C strings and outlives the plugin.
        unsafe {
            assert_eq!(
                CStr::from_ptr(holder.descriptor.id),
                c"com.example.clap-conformance"
            );
            assert_eq!(
                CStr::from_ptr(holder.descriptor.name),
                c"CLAP Conformance Fixture"
            );
            assert_eq!(CStr::from_ptr(holder.descriptor.vendor), c"Matari Test");
            assert_eq!(CStr::from_ptr(holder.descriptor.version), c"1.2.3");

            let plugin = create_plugin_instance::<DualLayoutClapProbe>(
                &raw const holder.descriptor,
                host.as_ptr(),
            );
            assert!(!plugin.is_null());
            assert!((*plugin).init.unwrap()(plugin));

            let get_ext = (*plugin).get_extension.unwrap();
            let audio_ports =
                &*get_ext(plugin, CLAP_EXT_AUDIO_PORTS.as_ptr()).cast::<clap_plugin_audio_ports>();
            assert_eq!(audio_ports.count.unwrap()(plugin, true), 0);
            assert_eq!(audio_ports.count.unwrap()(plugin, false), 16);
            let mut port_info: clap_audio_port_info = std::mem::zeroed();
            assert!(audio_ports.get.unwrap()(
                plugin,
                0,
                false,
                &raw mut port_info
            ));
            assert_eq!(port_info.channel_count, 2);

            let configs = &*get_ext(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
            assert_eq!(configs.count.unwrap()(plugin), 2);
            let mut cfg: clap_audio_ports_config = std::mem::zeroed();
            assert!(configs.get.unwrap()(plugin, 1, &raw mut cfg));
            assert_eq!(cfg.output_port_count, 1);

            let note_ports =
                &*get_ext(plugin, CLAP_EXT_NOTE_PORTS.as_ptr()).cast::<clap_plugin_note_ports>();
            assert_eq!(note_ports.count.unwrap()(plugin, true), 1);

            let params = &*get_ext(plugin, CLAP_EXT_PARAMS.as_ptr()).cast::<clap_plugin_params>();
            let count = params.count.unwrap()(plugin);
            assert!(count > 0);
            let mut pinfo: clap_param_info = std::mem::zeroed();
            assert!(params.get_info.unwrap()(plugin, 0, &raw mut pinfo));

            // Destroy directly after probe without activate/start_processing.
            (*plugin).destroy.unwrap()(plugin);
        }
    }

    assert_eq!(
        CLAP_SCAN_LIVE.load(Ordering::SeqCst),
        before,
        "CLAP scanner probe must drop every probed instance cleanly"
    );
}

#[test]
fn clap_stereo_fallback_config_renders_audible_main_output() {
    use clap_sys::audio_buffer::clap_audio_buffer;
    use clap_sys::ext::audio_ports::{CLAP_EXT_AUDIO_PORTS, clap_plugin_audio_ports};
    use clap_sys::ext::audio_ports_config::{
        CLAP_EXT_AUDIO_PORTS_CONFIG, clap_plugin_audio_ports_config,
    };
    use clap_sys::process::{CLAP_PROCESS_CONTINUE, clap_process};

    let _scan_guard = CLAP_SCAN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let host = test_host();
    let holder = DescriptorHolder::new(&DualLayoutClapProbe::info());
    // SAFETY: `holder`, `host`, and local audio buffers outlive the plugin calls.
    unsafe {
        let plugin = create_plugin_instance::<DualLayoutClapProbe>(
            &raw const holder.descriptor,
            host.as_ptr(),
        );
        assert!(!plugin.is_null());
        assert!((*plugin).init.unwrap()(plugin));

        let get_ext = (*plugin).get_extension.unwrap();
        let configs = &*get_ext(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
            .cast::<clap_plugin_audio_ports_config>();
        assert!(configs.select.unwrap()(plugin, 1));

        let audio_ports =
            &*get_ext(plugin, CLAP_EXT_AUDIO_PORTS.as_ptr()).cast::<clap_plugin_audio_ports>();
        assert_eq!(audio_ports.count.unwrap()(plugin, false), 1);

        assert!((*plugin).activate.unwrap()(plugin, 48_000.0, 1, 32));
        assert!((*plugin).start_processing.unwrap()(plugin));

        let mut left = [0.0f32; 32];
        let mut right = [0.0f32; 32];
        let mut ptrs = [left.as_mut_ptr(), right.as_mut_ptr()];
        let mut out_buf = clap_audio_buffer {
            data32: ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let proc = clap_process {
            steady_time: 0,
            frames_count: 32,
            transport: ptr::null(),
            audio_inputs: ptr::null(),
            audio_outputs: &raw mut out_buf,
            audio_inputs_count: 0,
            audio_outputs_count: 1,
            in_events: ptr::null(),
            out_events: ptr::null(),
        };
        assert_eq!(
            (*plugin).process.unwrap()(plugin, &raw const proc),
            CLAP_PROCESS_CONTINUE
        );
        assert!(left.iter().all(|&s| (s - 0.35).abs() < 1e-6));
        assert!(right.iter().all(|&s| (s - 0.35).abs() < 1e-6));

        (*plugin).stop_processing.unwrap()(plugin);
        (*plugin).deactivate.unwrap()(plugin);
        (*plugin).destroy.unwrap()(plugin);
    }
}

#[test]
fn clap_inactive_and_stopped_lifecycle_leaves_no_stale_audio_process_sentinel() {
    use moose_core::diagnostics::{
        DiagnosticsReport, Milestone, ReportKind, SessionGuard, SessionInfo, flush_diagnostics,
        take_pending_crash_reports_in,
    };
    use moose_core::info::{HostFormat, HostIdentity};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);
    let tmp = std::env::temp_dir().join(format!(
        "moose-clap-audio-sentinel-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::create_dir_all(&tmp);

    let plugin_id = "com.example.clap.sentinel";
    let mut info = Probe::info();
    info.bundle_id = plugin_id;

    with_probe(|plugin| {
        // SAFETY: `plugin` is our live instance owned by `with_probe`.
        let sentinel = unsafe {
            let data = &mut *(*plugin)
                .plugin_data
                .cast::<crate::data::ClapPluginData<Probe>>();
            data.diagnostics = SessionGuard::begin_in(
                &tmp,
                SessionInfo::from_plugin_info(&info, &HostIdentity::new(HostFormat::Clap)),
            );
            data.panic_latch.bind_session(&data.diagnostics.handle());
            data.diagnostics.sentinel_path().to_path_buf()
        };

        // SAFETY: serial CLAP lifecycle callbacks on our live `plugin`.
        unsafe {
            let callbacks = &*plugin;

            // (a) Bare `activate -> deactivate` without `start_processing` must NOT arm
            // or leave behind an `AudioProcessEnter` sentinel.
            assert!(callbacks.activate.unwrap()(plugin, 48_000.0, 1, 512));
            assert!(flush_diagnostics());
            assert!(
                !sentinel.exists(),
                "bare CLAP activate without start_processing must not arm AudioProcessEnter sentinel"
            );
            callbacks.deactivate.unwrap()(plugin);
            assert!(flush_diagnostics());
            assert!(!sentinel.exists());

            // (b) `activate -> start_processing -> stop_processing` without `process()`
            // arms on start_processing and disarms cleanly on stop_processing.
            assert!(callbacks.activate.unwrap()(plugin, 48_000.0, 1, 512));
            assert!(callbacks.start_processing.unwrap()(plugin));
            assert!(flush_diagnostics());
            assert!(
                sentinel.exists(),
                "start_processing must arm AudioProcessEnter sentinel"
            );
            callbacks.stop_processing.unwrap()(plugin);
            assert!(flush_diagnostics());
            assert!(
                !sentinel.exists(),
                "stop_processing without process() must disarm AudioProcessEnter sentinel"
            );

            // (c) `start_processing -> deactivate` without `stop_processing` also disarms cleanly.
            assert!(callbacks.start_processing.unwrap()(plugin));
            assert!(flush_diagnostics());
            assert!(sentinel.exists());
            callbacks.deactivate.unwrap()(plugin);
            assert!(flush_diagnostics());
            assert!(
                !sentinel.exists(),
                "deactivate must disarm any pending AudioProcessEnter sentinel"
            );

            // (d) Genuine un-disarmed crash during active processing still fires
            // `freeze_or_crash (audio_process_enter)` on next launch.
            assert!(callbacks.activate.unwrap()(plugin, 48_000.0, 1, 512));
            assert!(callbacks.start_processing.unwrap()(plugin));
            assert!(flush_diagnostics());
            assert!(sentinel.exists());

            let raw = fs::read(&sentinel).expect("read armed sentinel");
            let mut orphaned = DiagnosticsReport::from_json(&raw).expect("parse armed sentinel");
            orphaned.process_start_id ^= 0xDEAD_BEEF;
            fs::write(&sentinel, orphaned.to_json()).expect("write orphaned sentinel");

            let pending = take_pending_crash_reports_in(&tmp, plugin_id);
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].report.kind, ReportKind::UncleanExit);
            assert!(pending[0].report.set_processing_count >= 1);
            assert_eq!(
                pending[0].report.last_milestone,
                Milestone::AudioProcessEnter.as_str()
            );

            callbacks.stop_processing.unwrap()(plugin);
            callbacks.deactivate.unwrap()(plugin);
        }
    });

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn clap_start_and_stop_processing_are_rt_allocation_free() {
    use moose_core::diagnostics::{SessionGuard, SessionInfo, flush_diagnostics};
    use moose_core::info::{HostFormat, HostIdentity};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);
    let tmp = std::env::temp_dir().join(format!(
        "moose-clap-rt-start-stop-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::create_dir_all(&tmp);

    let mut info = Probe::info();
    info.bundle_id = "com.example.clap.rt.startstop";

    with_probe(|plugin| {
        // SAFETY: `plugin` is our live instance owned by `with_probe`.
        let sentinel = unsafe {
            let data = &mut *(*plugin)
                .plugin_data
                .cast::<crate::data::ClapPluginData<Probe>>();
            data.diagnostics = SessionGuard::begin_in(
                &tmp,
                SessionInfo::from_plugin_info(&info, &HostIdentity::new(HostFormat::Clap)),
            );
            data.panic_latch.bind_session(&data.diagnostics.handle());
            data.diagnostics.sentinel_path().to_path_buf()
        };

        // SAFETY: serial CLAP lifecycle callbacks on our live `plugin`.
        unsafe {
            let callbacks = &*plugin;
            assert!(callbacks.activate.unwrap()(plugin, 48_000.0, 1, 512));

            let (started, start_allocs) = moose_core::rt::audit(|| {
                let _rt = RtSection::enter();
                callbacks.start_processing.unwrap()(plugin)
            });
            assert!(started);
            assert_eq!(
                start_allocs, 0,
                "clap start_processing must perform zero heap allocations on the audio thread"
            );
            assert!(flush_diagnostics());
            assert!(
                sentinel.exists(),
                "start_processing lock-free arm request must materialize sentinel on drain"
            );

            let ((), stop_allocs) = moose_core::rt::audit(|| {
                let _rt = RtSection::enter();
                callbacks.stop_processing.unwrap()(plugin);
            });
            assert_eq!(
                stop_allocs, 0,
                "clap stop_processing must perform zero heap allocations on the audio thread"
            );
            assert!(flush_diagnostics());
            assert!(
                !sentinel.exists(),
                "stop_processing lock-free disarm request must clear sentinel on drain"
            );

            callbacks.deactivate.unwrap()(plugin);
        }
    });

    let _ = fs::remove_dir_all(&tmp);
}
