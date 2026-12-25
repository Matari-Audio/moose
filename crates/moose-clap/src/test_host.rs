//! Shared CLAP mock host, in-memory streams, event lists, and stereo buffer
//! fixtures used across `host_features_tests`, `hostile_ffi_tests`,
//! `lifecycle_tests`, `persist_notify_tests`, and inline unit tests.

#![allow(dead_code)]

use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::color::clap_color;
use clap_sys::events::{clap_event_header, clap_input_events, clap_output_events};
use clap_sys::ext::audio_ports::{CLAP_EXT_AUDIO_PORTS, clap_host_audio_ports};
use clap_sys::ext::context_menu::{
    CLAP_EXT_CONTEXT_MENU, clap_context_menu_target, clap_host_context_menu,
};
use clap_sys::ext::log::{CLAP_EXT_LOG, clap_host_log, clap_log_severity};
use clap_sys::ext::note_name::{CLAP_EXT_NOTE_NAME, clap_host_note_name};
use clap_sys::ext::params::{CLAP_EXT_PARAMS, clap_host_params};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::ext::track_info::{
    CLAP_EXT_TRACK_INFO, CLAP_TRACK_INFO_HAS_AUDIO_CHANNEL, CLAP_TRACK_INFO_HAS_TRACK_COLOR,
    CLAP_TRACK_INFO_HAS_TRACK_NAME, CLAP_TRACK_INFO_IS_FOR_BUS, clap_host_track_info,
    clap_track_info,
};
use clap_sys::ext::voice_info::{CLAP_EXT_VOICE_INFO, clap_host_voice_info};
use clap_sys::host::clap_host;
use clap_sys::id::clap_id;
use clap_sys::process::clap_process;
use clap_sys::stream::{clap_istream, clap_ostream};

use crate::{CLAP_VERSION, copy_str_to_buf};

// ---------------------------------------------------------------------------
// Minimal bare host helpers
// ---------------------------------------------------------------------------

/// `clap_host::get_extension` stub that exposes no host extensions.
pub(crate) unsafe extern "C" fn no_extension(
    _host: *const clap_host,
    _id: *const c_char,
) -> *const c_void {
    ptr::null()
}

/// Minimal valid `clap_host` with `CLAP_VERSION` and [`no_extension`].
pub(crate) fn bare_host() -> clap_host {
    // SAFETY: `clap_host` is a repr(C) POD struct whose callbacks are `Option`.
    let mut host: clap_host = unsafe { std::mem::zeroed() };
    host.clap_version = CLAP_VERSION;
    host.get_extension = Some(no_extension);
    host
}

// ---------------------------------------------------------------------------
// Configurable recording mock host
// ---------------------------------------------------------------------------

/// Which host extensions a [`MockHost`] advertises from `get_extension`.
#[derive(Default, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct HostExtensions {
    pub(crate) log: bool,
    pub(crate) thread_check: bool,
    pub(crate) state: bool,
    pub(crate) params: bool,
    pub(crate) track_info: bool,
    pub(crate) note_name: bool,
    pub(crate) voice_info: bool,
    pub(crate) audio_ports: bool,
    pub(crate) context_menu: bool,
}

impl HostExtensions {
    pub(crate) const fn feature_suite() -> Self {
        Self {
            log: false,
            thread_check: false,
            state: false,
            params: true,
            track_info: true,
            note_name: true,
            voice_info: true,
            audio_ports: true,
            context_menu: true,
        }
    }
}

/// Recorded callbacks and configurable behavior shared behind [`MockHost`].
pub(crate) struct HostState {
    pub(crate) extensions: HostExtensions,
    pub(crate) callbacks: AtomicU32,
    pub(crate) restarts: AtomicU32,
    pub(crate) process_requests: AtomicU32,
    pub(crate) dirty: AtomicU32,
    pub(crate) dirty_expected_thread: Option<ThreadId>,
    pub(crate) logs: Mutex<Vec<(clap_log_severity, String)>>,
    pub(crate) rescans: Mutex<Vec<u32>>,
    pub(crate) clears: Mutex<Vec<(u32, u32)>>,
    pub(crate) note_names_changed: AtomicU32,
    pub(crate) voice_info_changed: AtomicU32,
    pub(crate) port_rescans: Mutex<Vec<u32>>,
    pub(crate) popups: Mutex<Vec<(u32, clap_id, i32, i32)>>,
    pub(crate) can_popup: AtomicBool,
    pub(crate) on_main_thread: AtomicBool,
    pub(crate) on_audio_thread: AtomicBool,
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            extensions: HostExtensions::default(),
            callbacks: AtomicU32::new(0),
            restarts: AtomicU32::new(0),
            process_requests: AtomicU32::new(0),
            dirty: AtomicU32::new(0),
            dirty_expected_thread: None,
            logs: Mutex::new(Vec::new()),
            rescans: Mutex::new(Vec::new()),
            clears: Mutex::new(Vec::new()),
            note_names_changed: AtomicU32::new(0),
            voice_info_changed: AtomicU32::new(0),
            port_rescans: Mutex::new(Vec::new()),
            popups: Mutex::new(Vec::new()),
            can_popup: AtomicBool::new(true),
            on_main_thread: AtomicBool::new(true),
            on_audio_thread: AtomicBool::new(true),
        }
    }
}

impl HostState {
    pub(crate) fn take_rescans(&self) -> Vec<u32> {
        std::mem::take(&mut *self.rescans.lock().expect("rescans"))
    }

    pub(crate) fn take_clears(&self) -> Vec<(u32, u32)> {
        std::mem::take(&mut *self.clears.lock().expect("clears"))
    }
}

/// # Safety
/// `host` must be a live [`MockHost`] whose `host_data` points to its `HostState`.
unsafe fn host_state<'a>(host: *const clap_host) -> Option<&'a HostState> {
    if host.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `host` is readable.
    let ptr = unsafe { (*host).host_data.cast::<HostState>() };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `MockHost` keeps `HostState` alive behind `Arc` for the lifetime of `clap_host`.
    Some(unsafe { &*ptr })
}

unsafe extern "C" fn cb_request_callback(host: *const clap_host) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.callbacks.fetch_add(1, Ordering::SeqCst);
    }
}

unsafe extern "C" fn cb_request_restart(host: *const clap_host) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.restarts.fetch_add(1, Ordering::SeqCst);
    }
}

unsafe extern "C" fn cb_request_process(host: *const clap_host) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.process_requests.fetch_add(1, Ordering::SeqCst);
    }
}

unsafe extern "C" fn cb_log(
    host: *const clap_host,
    severity: clap_log_severity,
    msg: *const c_char,
) {
    if msg.is_null() {
        return;
    }
    // SAFETY: invoked by the plugin with a live `MockHost` and NUL-terminated `msg`.
    if let Some(st) = unsafe { host_state(host) } {
        // SAFETY: `msg` is a NUL-terminated C string from `HostHandle::log`.
        let text = unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned();
        st.logs.lock().expect("logs").push((severity, text));
    }
}

unsafe extern "C" fn cb_is_main_thread(host: *const clap_host) -> bool {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    unsafe { host_state(host) }.is_some_and(|st| st.on_main_thread.load(Ordering::Acquire))
}

unsafe extern "C" fn cb_is_audio_thread(host: *const clap_host) -> bool {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    unsafe { host_state(host) }.is_some_and(|st| st.on_audio_thread.load(Ordering::Acquire))
}

unsafe extern "C" fn cb_mark_dirty(host: *const clap_host) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        if let Some(expected) = st.dirty_expected_thread {
            assert_eq!(std::thread::current().id(), expected);
        }
        st.dirty.fetch_add(1, Ordering::SeqCst);
    }
}

unsafe extern "C" fn cb_params_rescan(host: *const clap_host, flags: u32) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.rescans.lock().expect("rescans").push(flags);
    }
}

unsafe extern "C" fn cb_params_clear(host: *const clap_host, id: clap_id, flags: u32) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.clears.lock().expect("clears").push((id, flags));
    }
}

unsafe extern "C" fn cb_note_names_changed(host: *const clap_host) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.note_names_changed.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn cb_voice_info_changed(host: *const clap_host) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.voice_info_changed.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn cb_audio_ports_rescan(host: *const clap_host, flags: u32) {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    if let Some(st) = unsafe { host_state(host) } {
        st.port_rescans.lock().expect("port rescans").push(flags);
    }
}

unsafe extern "C" fn cb_menu_can_popup(host: *const clap_host) -> bool {
    // SAFETY: invoked by the plugin with a live `MockHost`.
    unsafe { host_state(host) }.is_some_and(|st| st.can_popup.load(Ordering::Acquire))
}

unsafe extern "C" fn cb_menu_popup(
    host: *const clap_host,
    target: *const clap_context_menu_target,
    _screen: i32,
    x: i32,
    y: i32,
) -> bool {
    if target.is_null() {
        return false;
    }
    // SAFETY: invoked by the plugin with a live `MockHost` and readable `target`.
    let Some(st) = (unsafe { host_state(host) }) else {
        return false;
    };
    // SAFETY: `target` is non-null and readable for the call.
    let target = unsafe { &*target };
    st.popups
        .lock()
        .expect("popups")
        .push((target.kind, target.id, x, y));
    true
}

unsafe extern "C" fn cb_track_get(_host: *const clap_host, info: *mut clap_track_info) -> bool {
    if info.is_null() {
        return false;
    }
    // SAFETY: the plugin passes a writable `clap_track_info`.
    let info = unsafe { &mut *info };
    info.flags = CLAP_TRACK_INFO_HAS_TRACK_NAME
        | CLAP_TRACK_INFO_HAS_TRACK_COLOR
        | CLAP_TRACK_INFO_HAS_AUDIO_CHANNEL
        | CLAP_TRACK_INFO_IS_FOR_BUS;
    copy_str_to_buf(&mut info.name, "Drums");
    info.color = clap_color {
        alpha: 255,
        red: 10,
        green: 20,
        blue: 30,
    };
    info.audio_channel_count = 2;
    true
}

unsafe extern "C" fn cb_get_extension(host: *const clap_host, id: *const c_char) -> *const c_void {
    static LOG_EXT: clap_host_log = clap_host_log { log: Some(cb_log) };
    static TC_EXT: clap_host_thread_check = clap_host_thread_check {
        is_main_thread: Some(cb_is_main_thread),
        is_audio_thread: Some(cb_is_audio_thread),
    };
    static STATE_EXT: clap_host_state = clap_host_state {
        mark_dirty: Some(cb_mark_dirty),
    };
    static PARAMS_EXT: clap_host_params = clap_host_params {
        rescan: Some(cb_params_rescan),
        clear: Some(cb_params_clear),
        request_flush: None,
    };
    static TRACK_EXT: clap_host_track_info = clap_host_track_info {
        get: Some(cb_track_get),
    };
    static NOTE_NAME_EXT: clap_host_note_name = clap_host_note_name {
        changed: Some(cb_note_names_changed),
    };
    static VOICE_INFO_EXT: clap_host_voice_info = clap_host_voice_info {
        changed: Some(cb_voice_info_changed),
    };
    static AUDIO_PORTS_EXT: clap_host_audio_ports = clap_host_audio_ports {
        is_rescan_flag_supported: None,
        rescan: Some(cb_audio_ports_rescan),
    };
    static MENU_EXT: clap_host_context_menu = clap_host_context_menu {
        populate: None,
        perform: None,
        can_popup: Some(cb_menu_can_popup),
        popup: Some(cb_menu_popup),
    };

    if id.is_null() {
        return ptr::null();
    }
    // SAFETY: invoked by the plugin with a live `MockHost`.
    let Some(st) = (unsafe { host_state(host) }) else {
        return ptr::null();
    };
    // SAFETY: the plugin passes a NUL-terminated static extension ID.
    let id = unsafe { CStr::from_ptr(id) };
    let ext = st.extensions;
    if ext.log && id == CLAP_EXT_LOG {
        (&raw const LOG_EXT).cast()
    } else if ext.thread_check && id == CLAP_EXT_THREAD_CHECK {
        (&raw const TC_EXT).cast()
    } else if ext.state && id == CLAP_EXT_STATE {
        (&raw const STATE_EXT).cast()
    } else if ext.params && id == CLAP_EXT_PARAMS {
        (&raw const PARAMS_EXT).cast()
    } else if ext.track_info && id == CLAP_EXT_TRACK_INFO {
        (&raw const TRACK_EXT).cast()
    } else if ext.note_name && id == CLAP_EXT_NOTE_NAME {
        (&raw const NOTE_NAME_EXT).cast()
    } else if ext.voice_info && id == CLAP_EXT_VOICE_INFO {
        (&raw const VOICE_INFO_EXT).cast()
    } else if ext.audio_ports && id == CLAP_EXT_AUDIO_PORTS {
        (&raw const AUDIO_PORTS_EXT).cast()
    } else if ext.context_menu && id == CLAP_EXT_CONTEXT_MENU {
        (&raw const MENU_EXT).cast()
    } else {
        ptr::null()
    }
}

/// Owned, heap-pinned CLAP mock host whose `clap_host` pointer and `HostState`
/// stay at stable addresses for the lifetime of `MockHost`.
pub(crate) struct MockHost {
    raw: Box<clap_host>,
    state: Arc<HostState>,
}

impl MockHost {
    pub(crate) fn new(extensions: HostExtensions) -> Self {
        let state = Arc::new(HostState {
            extensions,
            ..HostState::default()
        });
        let mut raw = Box::new(bare_host());
        raw.host_data = Arc::as_ptr(&state).cast_mut().cast();
        raw.get_extension = Some(cb_get_extension);
        raw.request_callback = Some(cb_request_callback);
        raw.request_restart = Some(cb_request_restart);
        raw.request_process = Some(cb_request_process);
        Self { raw, state }
    }

    pub(crate) fn with_identity(
        mut self,
        name: &'static CStr,
        vendor: &'static CStr,
        version: &'static CStr,
    ) -> Self {
        self.raw.name = name.as_ptr();
        self.raw.vendor = vendor.as_ptr();
        self.raw.url = c"".as_ptr();
        self.raw.version = version.as_ptr();
        self
    }

    pub(crate) fn with_dirty_thread(mut self, thread: ThreadId) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("unique MockHost state during setup")
            .dirty_expected_thread = Some(thread);
        // Re-derive `host_data` after `Arc::get_mut` asserted unique access.
        self.raw.host_data = Arc::as_ptr(&self.state).cast_mut().cast();
        self
    }

    pub(crate) fn as_ptr(&self) -> *const clap_host {
        &raw const *self.raw
    }

    pub(crate) fn state(&self) -> &HostState {
        &self.state
    }

    pub(crate) fn state_arc(&self) -> &Arc<HostState> {
        &self.state
    }
}

// ---------------------------------------------------------------------------
// In-memory CLAP streams
// ---------------------------------------------------------------------------

/// In-memory byte buffer exposing `clap_ostream` and `clap_istream` views.
#[derive(Default)]
pub(crate) struct MemStream {
    pub(crate) bytes: Vec<u8>,
    pub(crate) offset: usize,
    pub(crate) max_read_chunk: Option<usize>,
    pub(crate) max_write_chunk: Option<usize>,
}

impl MemStream {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            offset: 0,
            max_read_chunk: None,
            max_write_chunk: None,
        }
    }

    pub(crate) fn with_max_read_chunk(mut self, chunk: usize) -> Self {
        self.max_read_chunk = Some(chunk);
        self
    }

    pub(crate) fn with_max_write_chunk(mut self, chunk: usize) -> Self {
        self.max_write_chunk = Some(chunk);
        self
    }

    pub(crate) fn as_ostream(&mut self) -> clap_ostream {
        clap_ostream {
            ctx: (&raw mut *self).cast(),
            write: Some(mem_stream_write),
        }
    }

    pub(crate) fn as_istream(&mut self) -> clap_istream {
        clap_istream {
            ctx: (&raw mut *self).cast(),
            read: Some(mem_stream_read),
        }
    }
}

unsafe extern "C" fn mem_stream_write(
    stream: *const clap_ostream,
    bytes: *const c_void,
    size: u64,
) -> i64 {
    if stream.is_null() || bytes.is_null() {
        return -1;
    }
    // SAFETY: `stream.ctx` points to a live `MemStream` for this call.
    let s = unsafe { &mut *(*stream).ctx.cast::<MemStream>() };
    let Ok(mut n) = usize::try_from(size) else {
        return -1;
    };
    if let Some(cap) = s.max_write_chunk {
        n = n.min(cap);
    }
    // SAFETY: `bytes` points to `size >= n` readable bytes from the plugin.
    s.bytes
        .extend_from_slice(unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), n) });
    i64::try_from(n).unwrap_or(-1)
}

unsafe extern "C" fn mem_stream_read(
    stream: *const clap_istream,
    dst: *mut c_void,
    size: u64,
) -> i64 {
    if stream.is_null() || dst.is_null() {
        return -1;
    }
    // SAFETY: `stream.ctx` points to a live `MemStream` for this call.
    let s = unsafe { &mut *(*stream).ctx.cast::<MemStream>() };
    let avail = s.bytes.len().saturating_sub(s.offset);
    let mut n = usize::try_from(size).unwrap_or(usize::MAX).min(avail);
    if let Some(cap) = s.max_read_chunk {
        n = n.min(cap);
    }
    if n > 0 {
        // SAFETY: `n <= avail` and `dst` is a plugin buffer of at least `size >= n` bytes.
        unsafe { std::ptr::copy_nonoverlapping(s.bytes.as_ptr().add(s.offset), dst.cast(), n) };
        s.offset += n;
    }
    i64::try_from(n).unwrap_or(-1)
}

// ---------------------------------------------------------------------------
// Input / output event lists
// ---------------------------------------------------------------------------

unsafe extern "C" fn empty_in_size(_list: *const clap_input_events) -> u32 {
    0
}

unsafe extern "C" fn empty_in_get(
    _list: *const clap_input_events,
    _index: u32,
) -> *const clap_event_header {
    ptr::null()
}

unsafe extern "C" fn sink_out_push(
    _list: *const clap_output_events,
    _event: *const clap_event_header,
) -> bool {
    true
}

/// Empty `clap_input_events` (0 events).
pub(crate) fn empty_input_events() -> clap_input_events {
    clap_input_events {
        ctx: ptr::null_mut(),
        size: Some(empty_in_size),
        get: Some(empty_in_get),
    }
}

/// Sink `clap_output_events` that accepts and discards all pushed events.
pub(crate) fn sink_output_events() -> clap_output_events {
    clap_output_events {
        ctx: ptr::null_mut(),
        try_push: Some(sink_out_push),
    }
}

// ---------------------------------------------------------------------------
// Stereo audio buffer fixture
// ---------------------------------------------------------------------------

/// Owned stereo 32-bit float audio buffers and empty event lists for driving
/// `clap_plugin_process` in tests.
pub(crate) struct StereoProcessFixture {
    pub(crate) in_l: Vec<f32>,
    pub(crate) in_r: Vec<f32>,
    pub(crate) out_l: Vec<f32>,
    pub(crate) out_r: Vec<f32>,
    in_ptrs: [*mut f32; 2],
    out_ptrs: [*mut f32; 2],
    in_buf: clap_audio_buffer,
    out_buf: clap_audio_buffer,
    in_events: clap_input_events,
    out_events: clap_output_events,
    frames: u32,
}

impl StereoProcessFixture {
    pub(crate) fn new(frames: u32, in_fill: f32, out_fill: f32) -> Box<Self> {
        let len = frames as usize;
        Box::new(Self {
            in_l: vec![in_fill; len],
            in_r: vec![in_fill; len],
            out_l: vec![out_fill; len],
            out_r: vec![out_fill; len],
            in_ptrs: [ptr::null_mut(); 2],
            out_ptrs: [ptr::null_mut(); 2],
            in_buf: clap_audio_buffer {
                data32: ptr::null_mut(),
                data64: ptr::null_mut(),
                channel_count: 2,
                latency: 0,
                constant_mask: 0,
            },
            out_buf: clap_audio_buffer {
                data32: ptr::null_mut(),
                data64: ptr::null_mut(),
                channel_count: 2,
                latency: 0,
                constant_mask: 0,
            },
            in_events: empty_input_events(),
            out_events: sink_output_events(),
            frames,
        })
    }

    pub(crate) fn as_process(&mut self) -> clap_process {
        self.in_ptrs = [self.in_l.as_mut_ptr(), self.in_r.as_mut_ptr()];
        self.out_ptrs = [self.out_l.as_mut_ptr(), self.out_r.as_mut_ptr()];
        self.in_buf.data32 = self.in_ptrs.as_mut_ptr();
        self.out_buf.data32 = self.out_ptrs.as_mut_ptr();
        clap_process {
            steady_time: 0,
            frames_count: self.frames,
            transport: ptr::null(),
            audio_inputs: &raw const self.in_buf,
            audio_outputs: &raw mut self.out_buf,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: &raw const self.in_events,
            out_events: &raw const self.out_events,
        }
    }
}
