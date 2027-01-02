use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::info::HostFormat;

use super::veh::{
    STATUS_ACCESS_VIOLATION, STATUS_HEAP_CORRUPTION, STATUS_ILLEGAL_INSTRUCTION,
    STATUS_STACK_OVERFLOW, VehMetadataSnapshot, belongs_to_own_module, compute_rva,
    exception_code_name, format_veh_json_into, is_fatal_exception_code,
};
use super::{
    Breadcrumb, DiagnosticsReport, MAX_BREADCRUMBS, MAX_PENDING_REPORTS, Milestone, ReportKind,
    SCHEMA_VERSION, SessionGuard, SessionInfo, capture_panic_boundary,
    dispatch_pending_crash_reports_in, install_report_handler, record_display_info,
    record_gpu_details, record_gpu_failure, record_gpu_info, record_milestone, record_pacer_mode,
    record_software_render, take_pending_crash_reports_in, with_active_session,
};

use super::transport::Delivery;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

/// Serializes tests that mutate process-global diagnostics state (`REPORT_HANDLER` or
/// `AUTO_UPLOAD_STATE`) against parallel tests that read it under `cargo test`.
fn global_state_lock() -> &'static RwLock<()> {
    static LOCK: OnceLock<RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(()))
}

fn read_global_state() -> RwLockReadGuard<'static, ()> {
    global_state_lock()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_global_state() -> RwLockWriteGuard<'static, ()> {
    global_state_lock()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct ClearHandlerGuard;

impl Drop for ClearHandlerGuard {
    fn drop(&mut self) {
        *super::REPORT_HANDLER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "moose-diag-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_info(plugin_id: &str) -> SessionInfo {
    SessionInfo {
        plugin_id: plugin_id.to_owned(),
        plugin_name: "DemoSynth".to_owned(),
        plugin_version: "1.2.3".to_owned(),
        git_sha: "abc1234def".to_owned(),
        format: HostFormat::Clap,
        host_name: "Bitwig Studio".to_owned(),
    }
}

fn sample_report(plugin_id: &str) -> DiagnosticsReport {
    DiagnosticsReport {
        schema_version: SCHEMA_VERSION,
        kind: ReportKind::FreezeOrCrash,
        report_id: "active-1-1".to_owned(),
        plugin_id: plugin_id.to_owned(),
        plugin_name: "DemoSynth".to_owned(),
        plugin_version: "1.2.3".to_owned(),
        git_sha: "abc1234def".to_owned(),
        monorepo_sha: String::new(),
        format: "CLAP".to_owned(),
        host_name: "Bitwig Studio".to_owned(),
        host_process: "bitwig".to_owned(),
        pid: 1,
        process_start_id: 0,
        instance_id: 1,
        os: "linux".to_owned(),
        os_version: "6.12".to_owned(),
        cpu_arch: "x86_64".to_owned(),
        cpu_model: "Test CPU".to_owned(),
        cpu_cores: 8,
        ram_mb: 16_384,
        gpu_backend: String::new(),
        gpu_adapter: String::new(),
        gpu_driver_version: String::new(),
        gpu_vram_mb: 0,
        gpu_shared_mem_mb: 0,
        gpu_vendor_id: 0,
        gpu_device_id: 0,
        swapchain_mode: String::new(),
        display_hz: 60,
        display_scale_pct: 100,
        pacer_mode: String::new(),
        started_at_ms: 1_700_000_000_000,
        detected_at_ms: 0,
        last_milestone: Milestone::PluginCreate.as_str().to_owned(),
        last_milestone_at_ms: 1_700_000_000_000,
        elapsed_since_milestone_ms: 0,
        exit_class: String::new(),
        process_uptime_ms: 0,
        blocks_done: 0,
        set_processing_count: 0,
        native_report_id: String::new(),
        breadcrumbs: Vec::new(),
        panic: None,
        native_crash: None,
        audio_perf: None,
        ui_never_visible: None,
        gpu_error: None,
        ui_health: None,
        recent_frame_ms: Vec::new(),
        hang_frames: Vec::new(),
        recovered_after_ms: None,
    }
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn clean_lifecycle_clears_sentinel_and_produces_zero_pending_reports() {
    let _global = read_global_state();
    let tmp = TempDir::new("clean");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.demo"));
    let sentinel = guard.sentinel_path().to_path_buf();
    assert!(
        !sentinel.exists(),
        "bare plugin_create must not arm the freeze sentinel"
    );

    let handle = guard.handle();
    with_active_session(&handle, || {
        record_milestone(Milestone::EditorOpenEnter, "embedded");
        assert!(super::flush_diagnostics());
        assert!(sentinel.exists(), "EditorOpenEnter must arm the sentinel");
        record_milestone(Milestone::WindowCreateEnter, "1200x800");
        record_milestone(Milestone::WindowCreateOk, "win32");
        record_milestone(Milestone::GpuProbeEnter, "d3d11");
        record_gpu_info("D3D11", "Test GPU 9000", "560.94");
        record_milestone(Milestone::GpuDeviceOk, "D3D11");
        record_milestone(Milestone::SwapchainAttachEnter, "1200x800");
        record_milestone(Milestone::SwapchainAttachOk, "rgba8");
        record_milestone(Milestone::FirstFramePresentOk, "first-frame");
    });

    let snap = handle.snapshot();
    assert_eq!(snap.last_milestone, "first_frame_present_ok");
    assert_eq!(snap.gpu_backend, "D3D11");
    assert_eq!(snap.gpu_adapter, "Test GPU 9000");
    assert_eq!(snap.gpu_driver_version, "560.94");
    assert_eq!(snap.breadcrumbs.len(), 9);
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "FirstFramePresentOk must disarm and remove the startup freeze sentinel"
    );

    guard.record_editor_close_ok();
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "clean editor_close_ok must clear the active sentinel"
    );

    // Re-opening the editor re-arms the sentinel; dropping the guard clears it again.
    guard.milestone(Milestone::EditorOpenEnter, "reopen");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists(), "reopening editor must re-arm sentinel");
    drop(guard);
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "clean plugin_destroy_ok must clear the active sentinel"
    );

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.demo");
    assert!(
        pending.is_empty(),
        "clean session must yield zero pending reports"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn stale_dead_pid_sentinel_promotes_to_freeze_or_crash_report_with_exact_milestone() {
    let _global = read_global_state();
    let tmp = TempDir::new("freeze");
    let plugin_dir = tmp.0.join("com.example.freeze");
    fs::create_dir_all(&plugin_dir).expect("create plugin dir");

    // Simulate a Bitwig UI deadlock force-killed via Task Manager while inside `swapchain_attach_enter`.
    // PID 999_999_991 is guaranteed not to exist.
    let stale_pid = 999_999_991u32;
    let stale_ts = 1_700_000_000_000u64;
    let stale_report = DiagnosticsReport {
        schema_version: SCHEMA_VERSION,
        kind: ReportKind::FreezeOrCrash,
        report_id: format!("active-{stale_pid}-7"),
        plugin_id: "com.example.freeze".to_owned(),
        plugin_name: "DemoSynth".to_owned(),
        plugin_version: "2.0.0".to_owned(),
        git_sha: "deadbeef".to_owned(),
        monorepo_sha: String::new(),
        format: "CLAP".to_owned(),
        host_name: "Bitwig Studio".to_owned(),
        host_process: "Bitwig Studio.exe".to_owned(),
        pid: stale_pid,
        process_start_id: 0,
        instance_id: 7,
        os: "windows".to_owned(),
        os_version: "Windows 10.0.26100".to_owned(),
        cpu_arch: "x86_64".to_owned(),
        cpu_model: "AMD Ryzen 7 7800X3D".to_owned(),
        cpu_cores: 16,
        ram_mb: 32_768,
        gpu_backend: "D3D11".to_owned(),
        gpu_adapter: "AMD Radeon RX 7900 XTX".to_owned(),
        gpu_driver_version: "24.10.1".to_owned(),
        gpu_vram_mb: 24_576,
        gpu_shared_mem_mb: 16_384,
        gpu_vendor_id: 0x1002,
        gpu_device_id: 0x744C,
        swapchain_mode: "FlipDiscard".to_owned(),
        display_hz: 144,
        display_scale_pct: 125,
        pacer_mode: "DwmVBlank".to_owned(),
        started_at_ms: stale_ts,
        detected_at_ms: 0,
        last_milestone: Milestone::SwapchainAttachEnter.as_str().to_owned(),
        last_milestone_at_ms: stale_ts + 420,
        elapsed_since_milestone_ms: 0,
        breadcrumbs: vec![
            Breadcrumb {
                ts_ms: stale_ts,
                milestone: Milestone::PluginCreate.as_str().to_owned(),
                detail: String::new(),
            },
            Breadcrumb {
                ts_ms: stale_ts + 100,
                milestone: Milestone::WindowCreateOk.as_str().to_owned(),
                detail: "hwnd".to_owned(),
            },
            Breadcrumb {
                ts_ms: stale_ts + 420,
                milestone: Milestone::SwapchainAttachEnter.as_str().to_owned(),
                detail: "1920x1080".to_owned(),
            },
        ],
        panic: None,
        native_crash: None,
        audio_perf: None,
        exit_class: String::new(),
        process_uptime_ms: 0,
        blocks_done: 0,
        set_processing_count: 0,
        native_report_id: String::new(),
        recovered_after_ms: None,
        ui_never_visible: None,
        gpu_error: None,
        ui_health: None,
        recent_frame_ms: Vec::new(),
        hang_frames: Vec::new(),
    };

    let active_path = plugin_dir.join(format!("active-{stale_pid}-7.json"));
    fs::write(&active_path, stale_report.to_json()).expect("write stale sentinel");

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.freeze");
    assert_eq!(
        pending.len(),
        1,
        "stale dead-PID sentinel must promote once"
    );
    assert!(
        !active_path.exists(),
        "stale active sentinel must be removed after promotion"
    );

    let item = pending.into_iter().next().expect("one pending report");
    assert_eq!(item.report.kind, ReportKind::FreezeOrCrash);
    assert_eq!(item.report.exit_class, super::EXIT_CLASS_UNKNOWN);
    assert_eq!(item.report.process_uptime_ms, 420);
    assert_eq!(item.report.last_milestone, "swapchain_attach_enter");
    assert_eq!(item.report.host_process, "Bitwig Studio.exe");
    assert_eq!(item.report.os_version, "Windows 10.0.26100");
    assert_eq!(item.report.gpu_backend, "D3D11");
    assert_eq!(item.report.gpu_adapter, "AMD Radeon RX 7900 XTX");
    assert_eq!(item.report.breadcrumbs.len(), 3);
    assert!(
        item.report.elapsed_since_milestone_ms > 0,
        "promoted freeze report must record elapsed ms since last milestone"
    );
    assert!(
        item.path()
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("freeze-or-crash-")),
        "promoted file must have freeze-or-crash-* prefix"
    );

    // Atomic submission moves the report into `submitted/` and clears pending.
    let submitted_path = item.mark_submitted().expect("mark_submitted");
    assert!(submitted_path.exists(), "submitted copy must exist");
    assert!(
        take_pending_crash_reports_in(&tmp.0, "com.example.freeze").is_empty(),
        "submitted report must no longer appear in pending"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn live_pid_sentinel_is_not_promoted() {
    let _global = read_global_state();
    let tmp = TempDir::new("live");
    let _guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.live"));
    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.live");
    assert!(
        pending.is_empty(),
        "active sentinel belonging to a live PID must not be promoted"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn panic_capture_persists_message_location_breadcrumbs_and_survives_clean_drop() {
    let _global = read_global_state();
    let tmp = TempDir::new("panic");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.panic"));
    let handle = guard.handle();

    let result = with_active_session(&handle, || {
        record_milestone(Milestone::EditorOpenEnter, "vst3");
        record_milestone(Milestone::GpuProbeEnter, "vulkan");
        capture_panic_boundary("gui_open", false, || {
            panic!("simulated gpu surface failure");
        })
    });
    assert!(
        !result,
        "capture_panic_boundary must return fallback on panic"
    );

    // Clean plugin unload clears `active-*` but MUST keep the immutable `panic-*.json`.
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.panic");
    assert_eq!(pending.len(), 1, "caught panic must survive clean shutdown");
    let report = &pending[0].report;
    assert_eq!(report.kind, ReportKind::Panic);
    assert_eq!(report.last_milestone, "gpu_probe_enter");
    assert_eq!(report.breadcrumbs.len(), 3);
    let panic = report.panic.as_ref().expect("panic detail present");
    assert_eq!(panic.action, "gui_open");
    assert!(
        panic.message.contains("simulated gpu surface failure"),
        "panic message missing: {}",
        panic.message
    );
    assert!(
        !panic.location.is_empty(),
        "panic location must be populated"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn breadcrumb_ring_and_pending_report_rotation_stay_bounded() {
    let _global = read_global_state();
    let tmp = TempDir::new("bounded");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.bounded"));
    for i in 0..50 {
        guard.milestone(Milestone::WindowCreateOk, &format!("step-{i}"));
    }
    let snap = guard.handle().snapshot();
    assert_eq!(
        snap.breadcrumbs.len(),
        MAX_BREADCRUMBS,
        "breadcrumb ring must stay capped at MAX_BREADCRUMBS"
    );
    assert_eq!(
        snap.breadcrumbs.last().map(|b| b.detail.as_str()),
        Some("step-49")
    );

    drop(guard);
    // More panics than are kept, over enough sessions to stay under the cap of each.
    let panics: Vec<usize> = (0..MAX_PENDING_REPORTS + 5).collect();
    for session in panics.chunks(8) {
        let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.bounded"));
        for i in session {
            let location = format!("src/lib.rs:42:{i}");
            guard.record_panic("process", &location, &format!("panic #{i}"), "bt");
        }
    }

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.bounded");
    assert!(
        pending.len() <= MAX_PENDING_REPORTS,
        "pending reports must be rotated to at most {MAX_PENDING_REPORTS}, got {}",
        pending.len()
    );
    assert_eq!(pending.len(), MAX_PENDING_REPORTS);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn begin_in_session_respects_own_base_dir_opt_out_independently() {
    let _global = read_global_state();
    let tmp_opted_out = TempDir::new("base-dir-opt-out");
    let tmp_active = TempDir::new("base-dir-active");

    // Opt out ONLY `tmp_opted_out`: sessions rooted there must suppress persistence,
    // while sessions rooted in `tmp_active` remain completely unaffected.
    super::transport::set_auto_upload_enabled_in(&tmp_opted_out.0, false);

    let guard_off = SessionGuard::begin_in(&tmp_opted_out.0, sample_info("com.example.off"));
    guard_off.milestone(Milestone::EditorOpenEnter, "open");
    guard_off.record_panic("process", "src/lib.rs:1:1", "should-be-suppressed", "bt");
    assert!(super::flush_diagnostics());
    assert!(
        !guard_off.sentinel_path().exists(),
        "opted-out base_dir must not write a sentinel"
    );
    drop(guard_off);
    assert!(
        take_pending_crash_reports_in(&tmp_opted_out.0, "com.example.off").is_empty(),
        "opted-out base_dir must persist zero panic reports"
    );

    // An active sibling root must still persist all rotated panic reports deterministically
    // and honor a mid-session opt-out in its own `base_dir` immediately.
    let guard_on = SessionGuard::begin_in(&tmp_active.0, sample_info("com.example.on"));
    for i in 0..2 {
        guard_on.record_panic(
            "process",
            &format!("src/lib.rs:2:{i}"),
            &format!("before-{i}"),
            "bt",
        );
    }
    super::transport::set_auto_upload_enabled_in(&tmp_active.0, false);
    for i in 0..3 {
        guard_on.record_panic(
            "process",
            &format!("src/lib.rs:3:{i}"),
            &format!("during-{i}"),
            "bt",
        );
    }
    assert_eq!(
        take_pending_crash_reports_in(&tmp_active.0, "com.example.on").len(),
        2,
        "mid-session opt-out in base_dir must suppress subsequent panic writes"
    );
    assert_eq!(
        dispatch_pending_crash_reports_in(&tmp_active.0, "com.example.on"),
        0,
        "opted-out base_dir must suppress dispatch_pending_crash_reports_in"
    );
    super::transport::set_auto_upload_enabled_in(&tmp_active.0, true);
    for i in 0..6 {
        guard_on.record_panic(
            "process",
            &format!("src/lib.rs:4:{i}"),
            &format!("after-{i}"),
            "bt",
        );
    }
    drop(guard_on);
    assert_eq!(
        take_pending_crash_reports_in(&tmp_active.0, "com.example.on").len(),
        8,
        "reports are saved again after opting back in"
    );
}

#[test]
fn windows_rva_veh_module_guard_and_zero_alloc_json_roundtrip() {
    // RVA calculation edge cases
    assert_eq!(
        compute_rva(0x7FF6_1234_5678, 0x7FF6_1234_0000),
        Some(0x5678)
    );
    assert_eq!(compute_rva(0x7FF6_1234_0000, 0x7FF6_1234_0000), Some(0));
    assert_eq!(compute_rva(0x1000, 0x2000), None);
    assert_eq!(compute_rva(0x1000, 0), None);

    // Module-scope guard: strictly owns-module only
    assert!(belongs_to_own_module(0x7FF8_0000_0000, 0x7FF8_0000_0000));
    assert!(!belongs_to_own_module(0x7FF8_0000_0000, 0x7FF8_0010_0000));
    assert!(!belongs_to_own_module(0, 0));

    // Fatal exception allowlist: accepts native faults, ignores C++/CLR/debugger/SetThreadName
    assert!(is_fatal_exception_code(STATUS_ACCESS_VIOLATION));
    assert!(is_fatal_exception_code(STATUS_ILLEGAL_INSTRUCTION));
    assert!(is_fatal_exception_code(STATUS_STACK_OVERFLOW));
    assert!(is_fatal_exception_code(STATUS_HEAP_CORRUPTION));
    assert_eq!(
        exception_code_name(STATUS_ACCESS_VIOLATION),
        "STATUS_ACCESS_VIOLATION"
    );
    assert!(!is_fatal_exception_code(0xE06D_7363)); // MSVC C++ EH
    assert!(!is_fatal_exception_code(0xE043_4352)); // .NET CLR
    assert!(!is_fatal_exception_code(0x406D_1388)); // SetThreadName
    assert!(!is_fatal_exception_code(0x8000_0003)); // Breakpoint

    // Zero-alloc VEH JSON formatter round-trips through strict parser
    let meta = VehMetadataSnapshot {
        plugin_id: "com.example.veh",
        plugin_name: "DemoSynth",
        plugin_version: "1.2.3",
        git_sha: "cafebabe",
        format: "VST3",
        host_name: "Bitwig Studio",
        host_process: "Bitwig Studio.exe",
        pid: 4242,
        process_start_id: 0x1234_5678,
        instance_id: 3,
        os: "windows",
        os_version: "Windows 10.0.26100",
        cpu_arch: "x86_64",
        gpu_backend: "D3D11",
        gpu_adapter: "NVIDIA RTX 4090",
        gpu_driver_version: "566.03",
        last_milestone: "swapchain_attach_enter",
        last_milestone_at_ms: 1_700_000_001_000,
        started_at_ms: 1_700_000_000_000,
        module_name: "demosynth.vst3",
    };
    let mut buf = vec![0u8; 4096];
    let len = format_veh_json_into(
        &mut buf,
        &meta,
        STATUS_ACCESS_VIOLATION,
        0x7FF8_0005_4321,
        0x7FF8_0000_0000,
    );
    assert!(len > 0);
    let parsed = DiagnosticsReport::from_json(&buf[..len]).expect("VEH JSON must parse cleanly");
    assert_eq!(parsed.kind, ReportKind::NativeCrash);
    assert_eq!(parsed.plugin_id, "com.example.veh");
    assert_eq!(parsed.last_milestone, "swapchain_attach_enter");
    let native = parsed.native_crash.expect("native_crash detail present");
    assert_eq!(native.exception_code, STATUS_ACCESS_VIOLATION);
    assert_eq!(native.exception_name, "STATUS_ACCESS_VIOLATION");
    assert_eq!(native.rva, 0x5_4321);
    assert_eq!(native.module_base, 0x7FF8_0000_0000);
    assert_eq!(native.fault_address, 0x7FF8_0005_4321);
    assert_eq!(native.module_name, "demosynth.vst3");
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn corrupt_sentinel_is_discarded_and_uploader_hook_dispatches_reports() {
    let _global = write_global_state();
    let _clear_handler = ClearHandlerGuard;
    let tmp = TempDir::new("corrupt");
    let plugin_dir = tmp.0.join("com.example.hook");
    fs::create_dir_all(&plugin_dir).expect("create dir");
    fs::write(plugin_dir.join("active-999999992-1.json"), b"{truncated").expect("write corrupt");

    // Corrupt sentinel is cleaned up without panicking.
    assert_eq!(
        take_pending_crash_reports_in(&tmp.0, "com.example.hook").len(),
        0
    );
    assert!(!plugin_dir.join("active-999999992-1.json").exists());

    // Now write one valid panic report and dispatch through the global report handler.
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.hook"));
    guard.record_panic("editor_open", "editor.rs:99:1", "boom", "trace");
    drop(guard);

    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&received);
    install_report_handler(move |pending| {
        sink.lock().unwrap().push(pending.report.report_id.clone());
        let _ = pending.mark_submitted();
    });
    let dispatched = dispatch_pending_crash_reports_in(&tmp.0, "com.example.hook");
    assert_eq!(dispatched, 1);
    assert_eq!(received.lock().unwrap().len(), 1);
    assert_eq!(
        take_pending_crash_reports_in(&tmp.0, "com.example.hook").len(),
        0
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn gpu_failure_is_persisted_deduped_and_redacted() {
    let _global = read_global_state();
    let tmp = TempDir::new("gpu-fail");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.gpufail"));
    guard.set_gpu_info("D3d11", "GTX 750", "31.0.15.3623");
    guard.record_gpu_failure(
        "surface_attach_failed",
        r"failed at C:\Users\biki\AppData\Local\shader.hlsl for biki@example.com",
    );
    // Second identical (plugin, stage) call in the same process is rate-limited.
    guard.record_gpu_failure("surface_attach_failed", "duplicate");
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.gpufail");
    assert_eq!(
        pending.len(),
        1,
        "gpu failure must dedupe per (plugin, stage)"
    );
    let r = &pending[0].report;
    assert_eq!(r.kind, ReportKind::GpuFailure);
    assert_eq!(r.last_milestone, "gpu_failure:surface_attach_failed");
    let last_detail = &r.breadcrumbs.last().expect("breadcrumb").detail;
    assert!(
        !last_detail.contains("biki"),
        "username/email must be redacted: {last_detail}"
    );
    assert!(
        last_detail.contains("<user>"),
        "expected <user> placeholder: {last_detail}"
    );
    assert!(
        last_detail.contains("<email>"),
        "expected <email> placeholder: {last_detail}"
    );

    // While `pending` is still held, concurrent readers must not double-claim the same file.
    assert_eq!(
        take_pending_crash_reports_in(&tmp.0, "com.example.gpufail").len(),
        0,
        "in-flight lease must prevent concurrent double-claim"
    );
    // Dropping without mark_submitted releases the lease so retry sees it again.
    drop(pending);
    let retried = take_pending_crash_reports_in(&tmp.0, "com.example.gpufail");
    assert_eq!(
        retried.len(),
        1,
        "dropping unsubmitted report must release in-flight lease"
    );
}

#[test]
fn transport_sha256_redaction_and_v2_envelope_contract() {
    use super::transport;
    assert_eq!(
        transport::sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        transport::redact_text(
            "/Users/alice/dev/plugin.rs and /home/bob/a.rs and C:\\Users\\carol\\x.rs mail bob@foo.bar"
        ),
        "/Users/<user>/dev/plugin.rs and /home/<user>/a.rs and C:\\Users\\<user>\\x.rs mail <email>"
    );
    assert!(transport::is_valid_https_endpoint(
        "https://matari-audio.com/api/support/mui"
    ));
    assert!(!transport::is_valid_https_endpoint(
        "http://matari-audio.com/api/support/mui"
    ));
    assert!(!transport::is_valid_https_endpoint(
        "https://matari-audio.com/api with space"
    ));
    assert_eq!(
        transport::split_https_url("https://matari-audio.com/api/support/mui"),
        Some(("matari-audio.com", 443, "/api/support/mui"))
    );
    // Hard-disabled under #[cfg(test)].
    assert!(!transport::auto_upload_allowed());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn uneventful_ends_leave_context_but_no_report() {
    let _global = read_global_state();
    let tmp = TempDir::new("no-report");
    let id = "com.example.quiet";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    with_active_session(&guard.handle(), || {
        record_software_render("probe.no_gpu", "/home/alice/ui for alice@example.com");
    });
    let snap = guard.handle().snapshot();
    let crumb = snap.breadcrumbs.last().expect("breadcrumb");
    assert_eq!(crumb.milestone, "software_render:probe.no_gpu");
    assert!(!crumb.detail.contains("alice"), "{}", crumb.detail);

    // A dead process whose last step had finished was closed, not broken.
    let dir = tmp.0.join(id);
    fs::create_dir_all(&dir).expect("create dir");
    for (n, (milestone, reported)) in [
        (Milestone::PluginCreate, false),
        (Milestone::FirstFramePresentOk, false),
        (Milestone::GpuProbeEnter, true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut dead = snap.clone();
        dead.process_start_id ^= 0xDEAD_BEEF;
        dead.last_milestone = milestone.as_str().to_owned();
        let path = dir.join(format!("active-{}-{n}.json", dead.pid));
        fs::write(&path, dead.to_json()).expect("write sentinel");
        let pending = take_pending_crash_reports_in(&tmp.0, id);
        assert_eq!(!pending.is_empty(), reported, "{milestone:?}");
        assert!(!path.exists());
    }
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn hardware_display_and_pacer_fields_roundtrip_and_legacy_json_parses_with_defaults() {
    let _global = read_global_state();
    let tmp = TempDir::new("hw-fields");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.hwfields"));
    let handle = guard.handle();

    with_active_session(&handle, || {
        record_milestone(Milestone::EditorOpenEnter, "open");
        record_gpu_info("D3D11", "NVIDIA RTX 4090", "566.03");
        record_gpu_details(24_576, 32_768, 0x10DE, 0x2684);
        record_display_info("FlipDiscard", 240, 150);
        record_pacer_mode("DwmVBlank");
    });

    // Active sentinel on disk must persist all updated hardware/display/pacer fields.
    assert!(super::flush_diagnostics());
    let sentinel_bytes = fs::read(guard.sentinel_path()).expect("read active sentinel");
    let parsed = DiagnosticsReport::from_json(&sentinel_bytes).expect("parse sentinel");
    assert_eq!(parsed.gpu_vram_mb, 24_576);
    assert_eq!(parsed.gpu_shared_mem_mb, 32_768);
    assert_eq!(parsed.gpu_vendor_id, 0x10DE);
    assert_eq!(parsed.gpu_device_id, 0x2684);
    assert_eq!(parsed.swapchain_mode, "FlipDiscard");
    assert_eq!(parsed.display_hz, 240);
    assert_eq!(parsed.display_scale_pct, 150);
    assert_eq!(parsed.pacer_mode, "DwmVBlank");
    assert_eq!(parsed, handle.snapshot());

    // Guard setters update the same fields too.
    guard.record_gpu_details(8_192, 16_384, 0x8086, 0x56A0);
    guard.record_display_info("BitBlt", 60, 100);
    guard.record_pacer_mode("SetTimer10ms");
    let updated = handle.snapshot();
    assert_eq!(updated.gpu_vram_mb, 8_192);
    assert_eq!(updated.gpu_shared_mem_mb, 16_384);
    assert_eq!(updated.gpu_vendor_id, 0x8086);
    assert_eq!(updated.gpu_device_id, 0x56A0);
    assert_eq!(updated.swapchain_mode, "BitBlt");
    assert_eq!(updated.display_hz, 60);
    assert_eq!(updated.display_scale_pct, 100);
    assert_eq!(updated.pacer_mode, "SetTimer10ms");

    // Full JSON round-trip preserves all 11 fields.
    let roundtrip =
        DiagnosticsReport::from_json(updated.to_json().as_bytes()).expect("round-trip parse");
    assert_eq!(roundtrip, updated);

    // Legacy JSON omitting all 11 hardware/display/pacer fields must parse cleanly with defaults.
    let legacy_json = br#"{"schema_version":1,"kind":"gpu_failure","report_id":"gpu-failure-1-2-3-4","plugin_id":"com.example.legacy","plugin_name":"Legacy","plugin_version":"1.0.0","git_sha":"abc","format":"CLAP","host_name":"Bitwig","host_process":"bitwig","pid":2,"instance_id":3,"os":"windows","os_version":"Windows 10.0.22631","cpu_arch":"x86_64","gpu_backend":"D3D11","gpu_adapter":"GTX 1060","gpu_driver_version":"555.99","started_at_ms":100,"detected_at_ms":200,"last_milestone":"gpu_failure:probe","last_milestone_at_ms":200,"elapsed_since_milestone_ms":0,"breadcrumbs":[]}"#;
    let legacy = DiagnosticsReport::from_json(legacy_json).expect("legacy JSON must parse");
    assert_eq!(legacy.plugin_id, "com.example.legacy");
    assert_eq!(legacy.kind, ReportKind::GpuFailure);
    assert_eq!(legacy.cpu_model, "");
    assert_eq!(legacy.cpu_cores, 0);
    assert_eq!(legacy.ram_mb, 0);
    assert_eq!(legacy.gpu_vram_mb, 0);
    assert_eq!(legacy.gpu_shared_mem_mb, 0);
    assert_eq!(legacy.gpu_vendor_id, 0);
    assert_eq!(legacy.gpu_device_id, 0);
    assert_eq!(legacy.swapchain_mode, "");
    assert_eq!(legacy.display_hz, 0);
    assert_eq!(legacy.display_scale_pct, 0);
    assert_eq!(legacy.pacer_mode, "");
}

#[test]
#[cfg_attr(miri, ignore = "host hardware queries disabled under miri")]
fn platform_hardware_specs_populate_non_empty_values_on_host() {
    let _global = read_global_state();
    let model = super::platform::cpu_model();
    let cores = super::platform::cpu_cores();
    let ram = super::platform::ram_mb();
    assert!(!model.is_empty(), "cpu_model must be non-empty on host");
    assert!(cores > 0, "cpu_cores must be > 0 on host");
    assert!(ram > 0, "ram_mb must be > 0 on host");

    let tmp = TempDir::new("host-hw");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.hosthw"));
    let snap = guard.handle().snapshot();
    assert_eq!(snap.cpu_model, model);
    assert_eq!(snap.cpu_cores, cores);
    assert_eq!(snap.ram_mb, ram);
}

#[test]
fn veh_lock_free_module_range_and_pe_size_of_image() {
    use super::veh::{address_in_module_range, parse_pe_size_of_image};

    assert!(!address_in_module_range(0x1000, 0, 0x2000));
    assert!(!address_in_module_range(0x0FFF, 0x1000, 0x5000));
    assert!(address_in_module_range(0x1000, 0x1000, 0x5000));
    assert!(address_in_module_range(0x4FFF, 0x1000, 0x5000));
    assert!(!address_in_module_range(0x5000, 0x1000, 0x5000));

    let mut hdr = vec![0u8; 256];
    hdr[0] = b'M';
    hdr[1] = b'Z';
    let pe_off = 0x80u32;
    hdr[0x3C..0x40].copy_from_slice(&pe_off.to_le_bytes());
    hdr[0x80..0x84].copy_from_slice(b"PE\0\0");
    let size_off = 0x80 + 4 + 20 + 56;
    hdr[size_off..size_off + 4].copy_from_slice(&0x0012_3000u32.to_le_bytes());
    assert_eq!(parse_pe_size_of_image(&hdr), Some(0x0012_3000));

    hdr[0x80] = b'X';
    assert_eq!(parse_pe_size_of_image(&hdr), None);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn first_frame_disarms_sentinel_and_late_milestones_never_resurrect_it() {
    let _global = read_global_state();
    let tmp = TempDir::new("first-frame-disarm");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.firstframe"));
    let sentinel = guard.sentinel_path().to_path_buf();
    let handle = guard.handle();
    assert!(
        !sentinel.exists(),
        "bare plugin_create must not arm freeze sentinel"
    );

    with_active_session(&handle, || {
        record_milestone(Milestone::EditorOpenEnter, "vst3");
        record_milestone(Milestone::SwapchainAttachOk, "rgba8");
        assert!(super::flush_diagnostics());
        assert!(sentinel.exists(), "sentinel stays armed during startup");

        record_milestone(Milestone::FirstFramePresentOk, "first-frame");
        assert!(super::flush_diagnostics());
        assert!(
            !sentinel.exists(),
            "FirstFramePresentOk must disarm and remove the freeze sentinel"
        );

        // Late milestones after FirstFramePresentOk must never resurrect the sentinel.
        record_milestone(Milestone::WindowCreateOk, "late-window");
        record_milestone(Milestone::GpuDeviceOk, "late-gpu");
        record_milestone(Milestone::SwapchainAttachOk, "late-swapchain");
        record_milestone(Milestone::FirstFramePresentOk, "late-frame");
        assert!(super::flush_diagnostics());
        assert!(
            !sentinel.exists(),
            "late milestones after post-boot disarm must not resurrect sentinel"
        );

        // Post-boot panic capture still works even after freeze sentinel disarm.
        capture_panic_boundary("post_boot_action", (), || {
            panic!("post-boot panic after first frame");
        });
    });

    // Re-opening the editor re-arms the sentinel; closing disarms it and late milestones
    // after `record_editor_close_ok()` cannot resurrect it.
    guard.milestone(Milestone::EditorOpenEnter, "reopen");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists(), "EditorOpenEnter re-arms sentinel");
    guard.record_editor_close_ok();
    assert!(super::flush_diagnostics());
    assert!(!sentinel.exists(), "editor_close_ok disarms sentinel");
    guard.milestone(Milestone::SwapchainAttachOk, "late-after-close");
    guard.milestone(Milestone::GpuDeviceOk, "late-after-close-gpu");
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "late milestones after record_editor_close_ok must not resurrect sentinel"
    );

    // After plugin destroy, even EditorOpenEnter cannot resurrect the sentinel.
    drop(guard);
    handle.record_milestone(Milestone::EditorOpenEnter, "late-after-destroy");
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "milestones after plugin destroy must not resurrect sentinel"
    );

    // Only the real post-boot panic report exists; zero false-positive freeze reports.
    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.firstframe");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].report.kind, ReportKind::Panic);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn git_sha_compile_time_fallback_and_late_set_build_git_sha_backfill() {
    let _global = read_global_state();
    // Compile-time fallback from `build.rs` must populate a non-empty git SHA in a git checkout.
    let compiled = super::compiled_git_sha();
    assert!(
        !compiled.is_empty(),
        "MOOSE_BUILD_GIT_SHA must be populated at compile time by build.rs"
    );

    let tmp = TempDir::new("git-sha");
    let mut empty_sha_info = sample_info("com.example.gitsha.default");
    empty_sha_info.git_sha.clear();
    let default_guard = SessionGuard::begin_in(&tmp.0, empty_sha_info);
    let default_handle = default_guard.handle();

    let mut explicit_info = sample_info("com.example.gitsha.explicit");
    explicit_info.git_sha = "explicit-override-999".to_owned();
    let explicit_guard = SessionGuard::begin_in(&tmp.0, explicit_info);
    let explicit_handle = explicit_guard.handle();

    // Even before `set_build_git_sha`, the default session already has a non-empty git SHA.
    assert!(
        !default_handle.snapshot().git_sha.is_empty(),
        "session git_sha must fall back to compile-time SHA"
    );

    // Calling `set_build_git_sha` AFTER `SessionGuard::begin` (standalone init order)
    // backfills the default session without clobbering an explicit SessionInfo::git_sha.
    with_active_session(&default_handle, || {
        super::set_build_git_sha("late-standalone-sha-42");
    });
    let expected = super::BUILD_GIT_SHA
        .get()
        .expect("BUILD_GIT_SHA initialized")
        .as_str();
    assert_eq!(default_handle.snapshot().git_sha, expected);
    assert_eq!(explicit_handle.snapshot().git_sha, "explicit-override-999");
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn gpu_fallback_chain_deduplicates_to_single_incident_per_process() {
    let _global = read_global_state();
    let tmp = TempDir::new("gpu-chain");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.gpuchain"));
    let handle = guard.handle();

    with_active_session(&handle, || {
        record_gpu_failure("gpu.submit_failed", "device removed");
        // Repeated same (stage, code=0) must deduplicate.
        record_gpu_failure("gpu.submit_failed", "device removed again");
        record_gpu_failure("gpu.surface_detached", "swapchain lost");
        record_gpu_failure("gpu.surface_attach_failed", "reattach failed");
        record_software_render("runtime.surface_detached", "falling back to CPU");
    });

    // All cascading events are preserved in breadcrumbs for debugging.
    let snap = handle.snapshot();
    let milestones: Vec<&str> = snap
        .breadcrumbs
        .iter()
        .map(|b| b.milestone.as_str())
        .collect();
    assert!(milestones.contains(&"gpu_failure:gpu.submit_failed"));
    assert!(milestones.contains(&"gpu_failure:gpu.surface_detached"));
    assert!(milestones.contains(&"gpu_failure:gpu.surface_attach_failed"));
    assert!(milestones.contains(&"software_render:runtime.surface_detached"));
    drop(guard);

    // Distinct `(stage, code)` GPU failures emit separately (up to cap 8), while duplicate
    // `(stage, code)` pairs deduplicate and software_render shares the same bucket when capped.
    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.gpuchain");
    let gpu_milestones: Vec<&str> = pending
        .iter()
        .filter(|p| p.report.kind == ReportKind::GpuFailure)
        .map(|p| p.report.last_milestone.as_str())
        .collect();
    assert_eq!(gpu_milestones.len(), 3);
    assert!(gpu_milestones.contains(&"gpu_failure:gpu.submit_failed"));
    assert!(gpu_milestones.contains(&"gpu_failure:gpu.surface_detached"));
    assert!(gpu_milestones.contains(&"gpu_failure:gpu.surface_attach_failed"));

    // A separate plugin in the same process is unaffected by the first plugin's dedupe.
    let other = SessionGuard::begin_in(&tmp.0, sample_info("com.example.gpuchain.other"));
    other.record_gpu_failure("gpu.probe_failed", "no device");
    drop(other);
    let other_pending = take_pending_crash_reports_in(&tmp.0, "com.example.gpuchain.other");
    assert_eq!(other_pending.len(), 1);
    assert_eq!(other_pending[0].report.kind, ReportKind::GpuFailure);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn multi_instance_hang_attribution_routes_strictly_to_stalled_session() {
    let _global = read_global_state();
    let _scan_guard = super::watchdog::scan_lock();
    let tmp = TempDir::new("hang-attrib");

    // Create A first, then B so PROCESS_ACTIVE_SESSION points at B.
    let guard_a = SessionGuard::begin_in(&tmp.0, sample_info("com.example.hang.a"));
    let handle_a = guard_a.handle();
    let _guard_b = SessionGuard::begin_in(&tmp.0, sample_info("com.example.hang.b"));

    let probe_a = super::HangProbe::new_for_session("audio.process", 1_000, &handle_a);
    let _busy = probe_a.enter();
    let _stage = probe_a.enter_stage("audio.fft");

    let mut fired = Vec::new();
    for _ in 0..3 {
        fired.extend(
            super::watchdog::scan_entries(500, false)
                .into_iter()
                .filter(|h| {
                    h.session
                        .as_ref()
                        .is_some_and(|s| s.snapshot().plugin_id == "com.example.hang.a")
                }),
        );
    }
    assert_eq!(fired.len(), 1, "expected exactly one hang fire for A");
    super::watchdog::dispatch_fired(fired);

    let pending_a: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.hang.a")
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::Hang)
        .collect();
    let pending_b: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.hang.b")
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::Hang)
        .collect();
    assert_eq!(
        pending_a.len(),
        1,
        "stalled probe A must report against session A"
    );
    assert!(
        pending_b.is_empty(),
        "unrelated newer session B must receive zero hang reports"
    );
    assert_eq!(pending_a[0].report.kind, ReportKind::Hang);
    assert_eq!(pending_a[0].report.last_milestone, "hang:audio.process");
    let detail = &pending_a[0]
        .report
        .breadcrumbs
        .last()
        .expect("hang breadcrumb")
        .detail;
    assert!(
        detail.contains("audio.process") && detail.contains("substage=audio.fft"),
        "hang detail must include stage and substage: {detail}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn validator_exclusion_gate_blocks_persistence_handlers_and_discards_legacy_files() {
    let _global = write_global_state();
    let _clear_handler = ClearHandlerGuard;
    let tmp = TempDir::new("validator-gate");
    let hits = Arc::new(AtomicU64::new(0));
    let hits_cb = Arc::clone(&hits);
    install_report_handler(move |pending| {
        hits_cb.fetch_add(1, Ordering::SeqCst);
        let _ = pending.mark_submitted();
    });

    for (idx, host) in [
        "vst3-validator",
        "minihost",
        "minihost_cpp.exe",
        "validator64",
        "clap-validator",
        "pluginval",
        "cargo-moose",
    ]
    .into_iter()
    .enumerate()
    {
        let plugin_id = format!("com.example.val.{idx}");
        let guard = SessionGuard::begin_in_for_host(&tmp.0, sample_info(&plugin_id), host);
        guard.milestone(Milestone::EditorOpenEnter, "open");
        guard.record_panic("open", "src/lib.rs:1:1", "panic", "bt");
        guard.record_gpu_failure("gpu.probe", "fail");
        guard.record_software_render("cpu", "fallback");

        let dir = tmp.0.join(&plugin_id);
        assert!(
            !dir.exists() || fs::read_dir(&dir).unwrap().next().is_none(),
            "dev-tool host {host} must write zero files to disk"
        );

        // Pre-seed a legacy validator report and sentinel on disk; auto-dispatch must NOT
        // invoke the handler and pending load must discard both legacy files.
        fs::create_dir_all(&dir).expect("create dir");
        let mut legacy = guard.handle().snapshot();
        legacy.kind = ReportKind::Panic;
        legacy.report_id = format!("panic-legacy-{idx}");
        let legacy_path = dir.join(format!("{}.json", legacy.report_id));
        fs::write(&legacy_path, legacy.to_json()).expect("write legacy report");
        let sentinel_path = dir.join(format!("active-999999995-{idx}.json"));
        let mut sentinel = legacy.clone();
        sentinel.kind = ReportKind::FreezeOrCrash;
        sentinel.pid = 999_999_995;
        fs::write(&sentinel_path, sentinel.to_json()).expect("write legacy sentinel");

        super::auto_dispatch_pending_reports_impl(&tmp.0, &plugin_id, host, true, false);
        super::dispatch_live_report_inner(&tmp.0, &legacy_path, &legacy, true, true, 0);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "dev-tool host {host} must invoke REPORT_HANDLER zero times"
        );

        // Loading under a normal host discards the legacy validator files instead of
        // returning them or letting them evict real user reports.
        assert!(
            take_pending_crash_reports_in(&tmp.0, &plugin_id).is_empty(),
            "legacy validator files must be discarded"
        );
        assert!(
            !legacy_path.exists(),
            "legacy validator report must be deleted"
        );
        assert!(
            !sentinel_path.exists(),
            "legacy validator sentinel must be deleted"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn panic_latch_captures_non_empty_location_and_backtrace() {
    let _global = read_global_state();
    let tmp = TempDir::new("panic-latch");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.latch"));
    let handle = guard.handle();
    let latch = crate::wrapper::PanicLatch::new();
    latch.bind_session(&handle);

    let res = crate::wrapper::run_audio_block_latched::<(), ()>(&latch, "CLAP", || {
        panic!("simulated audio panic");
    });
    assert!(res.is_none());

    let mut seen = String::new();
    with_active_session(&handle, || {
        latch.report_with(|msg| {
            seen.push_str(msg);
        });
    });
    assert!(seen.contains("simulated audio panic"));
    drop(guard);

    let pending: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.latch")
        .into_iter()
        .filter(|p| {
            p.report
                .panic
                .as_ref()
                .is_some_and(|d| d.action == "panic_latch")
        })
        .collect();
    assert_eq!(pending.len(), 1);
    let panic = pending[0]
        .report
        .panic
        .as_ref()
        .expect("panic detail present");
    assert_eq!(panic.action, "panic_latch");
    assert!(
        !panic.location.is_empty() && panic.location.contains("tests.rs:"),
        "expected source location in PanicLatch report, got {:?}",
        panic.location
    );
    assert!(
        !panic.backtrace.is_empty(),
        "expected non-empty backtrace in PanicLatch report"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn auto_upload_opt_out_persists_and_suppresses_reports() {
    let _global = write_global_state();
    let _clear_handler = ClearHandlerGuard;

    let tmp = TempDir::new("opt-out");
    // Opt-out defaults to true when no config file exists.
    assert!(super::transport::load_auto_upload_enabled_in(&tmp.0));
    super::transport::set_auto_upload_enabled_in(&tmp.0, false);
    assert!(!super::transport::load_auto_upload_enabled_in(&tmp.0));
    super::transport::set_auto_upload_enabled_in(&tmp.0, true);
    assert!(super::transport::load_auto_upload_enabled_in(&tmp.0));

    // Pure gate matrix.
    assert!(super::report_allowed_eval("reaper", false, false, true));
    assert!(!super::report_allowed_eval("reaper", false, false, false));
    assert!(!super::report_allowed_eval("reaper", true, false, true));
    assert!(!super::report_allowed_eval("reaper", false, true, true));
    assert!(!super::report_allowed_eval(
        "vst3-validator",
        false,
        false,
        true
    ));

    // Keep public default-root accessors pinned without mutating a shared
    // `MOOSE_DIAGNOSTICS_DIR/config.json` across parallel nextest processes.
    let _: fn(bool) = super::set_auto_upload_enabled;
    assert_eq!(
        super::is_auto_upload_enabled(),
        super::auto_upload_enabled()
    );

    let hits = Arc::new(AtomicU64::new(0));
    let hits_cb = Arc::clone(&hits);
    install_report_handler(move |pending| {
        hits_cb.fetch_add(1, Ordering::SeqCst);
        let _ = pending.mark_submitted();
    });

    super::transport::set_auto_upload_enabled_in(&tmp.0, false);
    assert!(!super::transport::is_auto_upload_enabled_in(&tmp.0));

    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.optout"));
    guard.milestone(Milestone::EditorOpenEnter, "open");
    guard.record_panic("open", "src/lib.rs:1:1", "suppressed", "bt");
    super::auto_dispatch_pending_reports_impl(&tmp.0, "com.example.optout", "reaper", true, false);
    assert!(super::flush_diagnostics());
    assert!(!guard.sentinel_path().exists());
    assert_eq!(
        take_pending_crash_reports_in(&tmp.0, "com.example.optout"),
        []
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(
        dispatch_pending_crash_reports_in(&tmp.0, "com.example.optout"),
        0
    );
    assert_eq!(
        super::dispatch_pending_crash_reports("com.example.optout"),
        0
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn pid_reuse_with_mismatched_start_id_promotes_sentinel_and_audio_enter_arms_sentinel() {
    let _global = read_global_state();
    let tmp = TempDir::new("pid-reuse");
    let live_pid = super::platform::current_pid();
    let live_start = super::platform::current_process_start_id();
    assert!(
        live_start > 0,
        "process_start_time_id must return non-zero on host OS"
    );
    assert!(super::platform::process_is_alive(live_pid, live_start));
    assert!(!super::platform::process_is_alive(
        live_pid,
        live_start ^ 0xDEAD_BEEF
    ));

    let plugin_dir = tmp.0.join("com.example.reuse");
    fs::create_dir_all(&plugin_dir).expect("create dir");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.reuse"));
    let sentinel = guard.sentinel_path().to_path_buf();
    assert!(!sentinel.exists(), "plugin_create must not arm sentinel");
    guard.milestone(Milestone::AudioProcessEnter, "activate");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists(), "AudioProcessEnter must arm sentinel");
    drop(guard);
    assert!(super::flush_diagnostics());
    assert!(!sentinel.exists(), "drop must clear armed sentinel");

    // Seed a sentinel whose PID equals our live PID but with a mismatched start ID.
    let mut reused = SessionGuard::begin_in(&tmp.0, sample_info("com.example.reuse"))
        .handle()
        .snapshot();
    reused.pid = live_pid;
    reused.process_start_id = live_start ^ 0xDEAD_BEEF;
    reused.last_milestone = Milestone::AudioProcessEnter.as_str().to_owned();
    let path = plugin_dir.join(format!("active-{live_pid}-999.json"));
    fs::write(&path, reused.to_json()).expect("write reused sentinel");

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.reuse");
    assert_eq!(pending.len(), 1, "reused PID sentinel must be promoted");
    assert!(!path.exists());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn repeated_idle_visit_is_per_instance_and_emits_breadcrumb() {
    let _global = read_global_state();
    let tmp = TempDir::new("idle-visit");
    let guard_a = SessionGuard::begin_in(&tmp.0, sample_info("com.example.idle.a"));
    let guard_b = SessionGuard::begin_in(&tmp.0, sample_info("com.example.idle.b"));
    let handle_a = guard_a.handle();
    let handle_b = guard_b.handle();

    handle_a.record_editor_visit(5_000, 0);
    handle_b.record_editor_visit(5_000, 0);
    // Neither instance has seen two idle visits on its own yet.
    assert!(
        !handle_a
            .snapshot()
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "repeated_idle_visit")
    );
    assert!(
        !handle_b
            .snapshot()
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "repeated_idle_visit")
    );

    // Second idle visit on A emits the breadcrumb strictly on A, with zero pending reports.
    handle_a.record_editor_visit(5_000, 0);
    assert!(
        handle_a
            .snapshot()
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "repeated_idle_visit")
    );
    assert!(
        !handle_b
            .snapshot()
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "repeated_idle_visit")
    );
    let is_unrelated_thread_panic = |p: &super::PendingCrashReport| {
        p.report
            .panic
            .as_ref()
            .is_some_and(|d| d.action == "thread_panic")
    };
    assert_eq!(
        take_pending_crash_reports_in(&tmp.0, "com.example.idle.a")
            .into_iter()
            .filter(|p| !is_unrelated_thread_panic(p))
            .collect::<Vec<_>>(),
        []
    );
    assert_eq!(
        take_pending_crash_reports_in(&tmp.0, "com.example.idle.b")
            .into_iter()
            .filter(|p| !is_unrelated_thread_panic(p))
            .collect::<Vec<_>>(),
        []
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn validator_reports_are_purged_before_pruning_so_real_reports_survive() {
    let _global = read_global_state();
    let tmp = TempDir::new("purge-before-prune");
    let plugin_id = "com.example.evict";
    let dir = tmp.0.join(plugin_id);
    fs::create_dir_all(&dir).expect("create dir");

    let base = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id))
        .handle()
        .snapshot();
    // Seed 2 older real user reports.
    for i in 0..2 {
        let mut real = base.clone();
        real.kind = ReportKind::Panic;
        real.host_process = "reaper".to_owned();
        real.detected_at_ms = 1_000 + i;
        real.report_id = format!("panic-real-{i}");
        fs::write(dir.join(format!("{}.json", real.report_id)), real.to_json())
            .expect("write real report");
    }
    // Sleep slightly so validator files have strictly newer mtimes than the real reports.
    std::thread::sleep(std::time::Duration::from_millis(20));
    for i in 0..MAX_PENDING_REPORTS {
        let mut val = base.clone();
        val.kind = ReportKind::Panic;
        val.host_process = "minihost-cli.exe".to_owned();
        val.detected_at_ms = 2_000 + i as u64;
        val.report_id = format!("panic-val-{i}");
        fs::write(dir.join(format!("{}.json", val.report_id)), val.to_json())
            .expect("write validator report");
    }

    let pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert_eq!(
        pending.len(),
        2,
        "validator reports must be purged before MAX_PENDING_REPORTS pruning so real reports survive"
    );
    assert!(
        pending.iter().all(|p| p.report.host_process == "reaper"),
        "only real user reports should remain"
    );
    for i in 0..MAX_PENDING_REPORTS {
        assert!(!dir.join(format!("panic-val-{i}.json")).exists());
    }
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn two_instance_panic_latch_routes_strictly_to_bound_session() {
    let _global = read_global_state();
    let tmp = TempDir::new("latch-two-inst");

    let guard_a = SessionGuard::begin_in(&tmp.0, sample_info("com.example.latch.a"));
    let handle_a = guard_a.handle();
    let _guard_b = SessionGuard::begin_in(&tmp.0, sample_info("com.example.latch.b"));

    let latch_a = crate::wrapper::PanicLatch::new();
    latch_a.bind_session(&handle_a);

    let res = crate::wrapper::run_audio_block_latched::<(), ()>(&latch_a, "CLAP", || {
        panic!("panic in instance A");
    });
    assert!(res.is_none());
    // Intentionally do NOT wrap in `with_active_session`: PROCESS_ACTIVE_SESSION points at B!
    latch_a.report_with(|_| {});

    // Filter to `panic_latch` reports so an unrelated parallel test's global-hook
    // `thread_panic` landing on PROCESS_ACTIVE_SESSION (B) cannot flake this check.
    let is_this_latch_panic = |p: &super::PendingCrashReport| {
        p.report
            .panic
            .as_ref()
            .is_some_and(|d| d.action == "panic_latch")
    };
    let pending_a: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.latch.a")
        .into_iter()
        .filter(is_this_latch_panic)
        .collect();
    let pending_b: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.latch.b")
        .into_iter()
        .filter(is_this_latch_panic)
        .collect();
    assert_eq!(pending_a.len(), 1, "bound latch must route panic to A");
    assert_eq!(pending_b, [], "unrelated newer session B must receive 0");
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn host_callback_probe_uses_tls_session_and_hang_probe_new_autobinds_tls() {
    let _global = read_global_state();
    let _scan_guard = super::watchdog::scan_lock();
    let tmp = TempDir::new("tls-probe");

    let guard_a = SessionGuard::begin_in(&tmp.0, sample_info("com.example.tls.a"));
    let handle_a = guard_a.handle();
    let _guard_b = SessionGuard::begin_in(&tmp.0, sample_info("com.example.tls.b"));

    let ui_probe = with_active_session(&handle_a, || super::HangProbe::new("ui.frame.tls", 1_000));
    let _ui_busy = ui_probe.enter();

    let cb_fired = with_active_session(&handle_a, || {
        let _cb = super::enter_host_callback_probe();
        let mut fired = Vec::new();
        for _ in 0..22 {
            fired.extend(
                super::watchdog::scan_entries(500, false)
                    .into_iter()
                    .filter(|h| matches!(h.stage, "ui.frame.tls" | "host.callback")),
            );
        }
        fired
    });

    assert!(
        cb_fired.iter().any(|h| h.stage == "ui.frame.tls"
            && h.session
                .as_ref()
                .is_some_and(|s| s.snapshot().plugin_id == "com.example.tls.a")),
        "HangProbe::new must auto-bind TLS active session A"
    );
    assert!(
        cb_fired.iter().any(|h| h.stage == "host.callback"
            && h.session
                .as_ref()
                .is_some_and(|s| s.snapshot().plugin_id == "com.example.tls.a")),
        "enter_host_callback_probe must attribute via instance A's own probe, never B"
    );
    assert!(
        cb_fired.iter().all(|h| h
            .session
            .as_ref()
            .is_none_or(|s| s.snapshot().plugin_id != "com.example.tls.b")),
        "unrelated newer session B must never receive TLS-attributed hangs"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn concurrent_host_callbacks_isolate_stalled_instance_from_active_instance() {
    let _global = read_global_state();
    let _scan_guard = super::watchdog::scan_lock();
    let tmp = TempDir::new("concurrent-host-cb");

    // Create A first, then B so PROCESS_ACTIVE_SESSION points at B.
    let guard_a = SessionGuard::begin_in(&tmp.0, sample_info("com.example.cb.a"));
    let handle_a = guard_a.handle();
    let guard_b = SessionGuard::begin_in(&tmp.0, sample_info("com.example.cb.b"));
    let handle_b = guard_b.handle();

    let (a_entered_tx, a_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (a_release_tx, a_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (b_tick_tx, b_tick_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (b_done_tx, b_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (b_stop_tx, b_stop_rx) = std::sync::mpsc::sync_channel::<()>(1);

    let thread_a = std::thread::spawn(move || {
        with_active_session(&handle_a, || {
            let _stalled = super::enter_host_callback_probe();
            a_entered_tx.send(()).expect("signal A entered");
            a_release_rx.recv().expect("wait for release");
        });
    });
    let thread_b = std::thread::spawn(move || {
        with_active_session(&handle_b, || {
            loop {
                // Execute a healthy host callback on B between every watchdog tick.
                let healthy = super::enter_host_callback_probe();
                drop(healthy);
                b_done_tx.send(()).expect("ack B callback");
                if b_stop_rx.try_recv().is_ok() {
                    break;
                }
                if b_tick_rx.recv().is_err() {
                    break;
                }
            }
        });
    });

    a_entered_rx.recv().expect("A entered host callback");
    let mut fired = Vec::new();
    let ticks = super::HOST_CALLBACK_HANG_MS / 500;
    for _ in 0..=ticks {
        b_done_rx.recv().expect("B ran callback");
        fired.extend(
            super::watchdog::scan_entries(500, false)
                .into_iter()
                .filter(|h| {
                    h.stage == "host.callback"
                        && h.session.as_ref().is_some_and(|s| {
                            matches!(
                                s.snapshot().plugin_id.as_str(),
                                "com.example.cb.a" | "com.example.cb.b"
                            )
                        })
                }),
        );
        let _ = b_tick_tx.send(());
    }
    let _ = b_stop_tx.send(());
    drop(b_tick_tx);
    a_release_tx.send(()).expect("release A");
    thread_a.join().expect("join thread A");
    thread_b.join().expect("join thread B");

    assert_eq!(
        fired.len(),
        1,
        "activity on B must not reset A's stalled host.callback timer (expected exactly 1 hang)"
    );
    super::watchdog::dispatch_fired(fired);

    let hangs_a: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.cb.a")
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::Hang)
        .collect();
    let hangs_b: Vec<_> = take_pending_crash_reports_in(&tmp.0, "com.example.cb.b")
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::Hang)
        .collect();
    assert_eq!(hangs_a.len(), 1, "stalled callback on A must report to A");
    assert_eq!(hangs_a[0].report.last_milestone, "hang:host.callback");
    assert_eq!(hangs_b, [], "active instance B must receive zero hangs");
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn audio_process_enter_arms_sentinel_once_and_does_not_resurrect_after_first_frame() {
    let _global = read_global_state();
    let tmp = TempDir::new("audio-once");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.audioonce"));
    let sentinel = guard.sentinel_path().to_path_buf();
    assert!(!sentinel.exists());
    guard.milestone(Milestone::AudioProcessEnter, "first");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists());
    guard.milestone(Milestone::FirstFramePresentOk, "present");
    assert!(super::flush_diagnostics());
    assert!(!sentinel.exists());
    // Subsequent audio reactivations must not resurrect the startup sentinel.
    guard.milestone(Milestone::AudioProcessEnter, "reactivate");
    assert!(super::flush_diagnostics());
    assert!(!sentinel.exists());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn audio_overruns_surface_in_session_snapshot_and_json_reports_separately_from_host_xruns() {
    let _global = read_global_state();
    let tmp = TempDir::new("audio-overruns");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.overruns"));
    let handle = guard.handle();

    let latch = crate::wrapper::PanicLatch::new();
    latch.bind_session(&handle);

    // 128 samples @ 48 kHz => 2.6667 ms budget.
    // A 20 ms callback is far below the 3,000 ms hang watchdog, yet must be visibly
    // captured as a deadline overrun with host_xrun_count remaining independent.
    latch.record_audio_block_timing(std::time::Duration::from_micros(600), 128, 48_000.0);
    latch.record_audio_block_timing(std::time::Duration::from_millis(20), 128, 48_000.0);
    latch.record_audio_block_timing(std::time::Duration::from_millis(5), 128, 48_000.0);
    latch.record_audio_block_timing(std::time::Duration::from_micros(800), 128, 48_000.0);
    latch.record_host_xrun();

    // Also verify the RAII `begin_audio_block_timing` guard records a block wait-free with
    // zero allocations/locks under `rt-paranoid`.
    let ((), rt_violations) = crate::rt::audit(|| {
        let _rt = crate::rt::RtSection::enter();
        let _timing = latch.begin_audio_block_timing(128, 48_000.0);
    });
    assert_eq!(rt_violations, 0);

    let dsp = handle
        .dsp_perf_snapshot()
        .expect("bound session exposes dsp perf snapshot");
    assert_eq!(dsp.blocks, 5);
    assert_eq!(dsp.deadline_overruns, 2);
    assert_eq!(dsp.host_xrun_count, 1);
    assert_eq!(dsp.xruns, 1);
    assert!((dsp.worst_block_us - 20_000.0).abs() < 1e-2);
    assert_eq!(dsp.max_overrun_streak, 2);

    // Session snapshot and persisted JSON report both preserve `audio_perf` verbatim.
    let snap = handle.snapshot();
    let perf = snap.audio_perf.expect("audio_perf attached to snapshot");
    assert_eq!(perf.blocks, 5);
    assert_eq!(perf.deadline_overruns, 2);
    assert_eq!(perf.host_xrun_count, 1);
    assert_eq!(perf.worst_block_us, 20_000);
    assert_eq!(perf.last_budget_us, 2_667);
    assert_eq!(perf.worst_overrun_ratio_pct, 750);
    assert_eq!(perf.max_overrun_streak, 2);

    let json = snap.to_json();
    let parsed = DiagnosticsReport::from_json(json.as_bytes()).expect("round-trip report JSON");
    assert_eq!(parsed.audio_perf, Some(perf));

    // Persisted panic report embeds the recorded audio overrun telemetry.
    handle.record_panic("process", "src/dsp.rs:42:5", "overrun context", "bt");
    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.overruns");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].report.audio_perf, Some(perf));
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn cross_dylib_auto_upload_pref_sync_and_fallible_persistence() {
    let _global = read_global_state();
    let tmp = TempDir::new("cross-dylib-pref");

    // Two independent caches emulate Plugin A and Plugin B loaded as separate dylibs
    // inside the same host DAW process.
    let plugin_a = super::transport::AutoUploadPrefCache::new();
    let plugin_b = super::transport::AutoUploadPrefCache::new();

    // 1. Default ON (opt-out) when config.json is absent.
    assert!(plugin_a.is_enabled_in(&tmp.0));
    assert!(plugin_b.is_enabled_in(&tmp.0));
    assert!(super::transport::is_auto_upload_enabled_in(&tmp.0));

    // 2. Plugin A persists opt-out atomically; Plugin B observes `false` immediately
    //    without waiting for a DAW restart.
    plugin_a
        .try_set_enabled_in(&tmp.0, false)
        .expect("persist opt-out");
    assert!(!plugin_a.is_enabled_in(&tmp.0));
    assert!(
        !plugin_b.is_enabled_in(&tmp.0),
        "Plugin B must observe Plugin A's config.json write immediately"
    );
    assert!(!super::transport::load_auto_upload_enabled_in(&tmp.0));

    // 3. External rewrite back to `true` (e.g. another dylib or user edit) is observed
    //    immediately even within the same filesystem mtime tick.
    fs::write(
        tmp.0.join("config.json"),
        b"{\"auto_upload_enabled\":true}\n",
    )
    .expect("external rewrite");
    assert!(plugin_b.is_enabled_in(&tmp.0));
    assert!(plugin_a.is_enabled_in(&tmp.0));

    // 4. External opt-out followed by deletion reverts to default ON (`true`).
    plugin_a
        .try_set_enabled_in(&tmp.0, false)
        .expect("persist opt-out again");
    assert!(!plugin_b.is_enabled_in(&tmp.0));
    fs::remove_file(tmp.0.join("config.json")).expect("remove config.json");
    assert!(
        plugin_b.is_enabled_in(&tmp.0),
        "deleting config.json must restore default ON"
    );

    // 5. `try_set_auto_upload_enabled_in` surfaces real I/O errors on an unwritable path
    //    (a regular file cannot be used as a parent directory on any OS, even as root).
    let _: fn(bool) -> std::io::Result<()> = super::try_set_auto_upload_enabled;
    let blocker_file = tmp.0.join("not-a-directory");
    fs::write(&blocker_file, b"file").expect("create blocker file");
    let err = super::transport::try_set_auto_upload_enabled_in(&blocker_file, false)
        .expect_err("writing config.json under a regular file must fail with io::Error");
    assert_ne!(err.kind(), std::io::ErrorKind::Other);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn headless_first_audio_block_disarms_sentinel_while_crash_before_ok_still_promotes() {
    let _global = read_global_state();
    let _scan_guard = super::watchdog::scan_lock();
    let tmp = TempDir::new("audio-ok-disarm");

    // (a) Healthy headless session: AudioProcessEnter arms sentinel; completing one
    //     timed block inside run_audio_block_latched sets the wait-free signal with zero
    //     rt-paranoid violations; watchdog drain disarms the sentinel so an unclean exit
    //     (no drop / no plugin_destroy) produces zero freeze_or_crash reports.
    let healthy_id = "com.example.headless.ok";
    let guard_ok = SessionGuard::begin_in(&tmp.0, sample_info(healthy_id));
    let handle_ok = guard_ok.handle();
    let sentinel_ok = guard_ok.sentinel_path().to_path_buf();
    let latch_ok = crate::wrapper::PanicLatch::new();
    latch_ok.bind_session(&handle_ok);

    guard_ok.milestone(Milestone::AudioProcessEnter, "clap");
    assert!(super::flush_diagnostics());
    assert!(sentinel_ok.exists(), "AudioProcessEnter must arm sentinel");

    // Early return before entering timed DSP (blocks == 0) must NOT disarm.
    let skipped = crate::wrapper::run_audio_block_latched::<(), ()>(&latch_ok, "CLAP", || {});
    assert!(skipped.is_some());
    super::watchdog::drain_audio_process_ok();
    assert!(super::flush_diagnostics());
    assert!(
        sentinel_ok.exists(),
        "pre-DSP early return with zero recorded blocks must not disarm sentinel"
    );

    // One real clean timed audio block under rt-paranoid audit.
    let (res, rt_violations) = crate::rt::audit(|| {
        crate::wrapper::run_audio_block_latched::<(), ()>(&latch_ok, "CLAP", || {
            let _rt = crate::rt::RtSection::enter();
            let _timing = latch_ok.begin_audio_block_timing(128, 48_000.0);
        })
    });
    assert!(res.is_some());
    assert_eq!(rt_violations, 0);
    // The audio thread never performs disk I/O directly; the sentinel stays armed until
    // the cold watchdog thread drains the wait-free signal.
    assert!(sentinel_ok.exists());
    super::watchdog::drain_audio_process_ok();
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel_ok.exists(),
        "watchdog drain after first clean audio block must disarm sentinel"
    );
    let snap = handle_ok.snapshot();
    assert_eq!(snap.last_milestone, Milestone::AudioProcessOk.as_str());
    assert!(
        snap.breadcrumbs
            .iter()
            .any(|b| b.milestone == Milestone::AudioProcessOk.as_str())
    );
    // Simulate unclean host exit (TerminateProcess / fast-exit without plugin_destroy):
    // no stale sentinel remains on disk and nothing promotes to freeze_or_crash.
    drop(guard_ok);
    assert_eq!(take_pending_crash_reports_in(&tmp.0, healthy_id), []);

    // (b) Crash / panic during the first audio block leaves the sentinel armed and
    //     promotes to freeze_or_crash (audio_process_enter) on the next launch.
    let crash_id = "com.example.headless.crash";
    let guard_crash = SessionGuard::begin_in(&tmp.0, sample_info(crash_id));
    let handle_crash = guard_crash.handle();
    let sentinel_crash = guard_crash.sentinel_path().to_path_buf();
    let latch_crash = crate::wrapper::PanicLatch::new();
    latch_crash.bind_session(&handle_crash);

    guard_crash.milestone(Milestone::AudioProcessEnter, "vst3");
    assert!(super::flush_diagnostics());
    assert!(sentinel_crash.exists());
    let panicked = crate::wrapper::run_audio_block_latched::<(), ()>(&latch_crash, "VST3", || {
        let _timing = latch_crash.begin_audio_block_timing(128, 48_000.0);
        panic!("boom in first audio block");
    });
    assert!(panicked.is_none());
    // Block 2: latched silence returns early (`Some(())`) without advancing `blocks`.
    // Must NOT falsely disarm the sentinel even though Block 1's timing guard dropped.
    let block2_silenced =
        crate::wrapper::run_audio_block_latched::<(), ()>(&latch_crash, "VST3", || {
            assert!(latch_crash.is_failed());
        });
    assert!(block2_silenced.is_some());
    super::watchdog::drain_audio_process_ok();
    assert!(super::flush_diagnostics());
    assert!(
        sentinel_crash.exists(),
        "panic during first audio block + latched silence on block 2 must leave sentinel armed"
    );

    // Simulate dead-PID promotion of the orphaned sentinel.
    let raw = fs::read(&sentinel_crash).expect("read armed sentinel");
    let mut orphaned = DiagnosticsReport::from_json(&raw).expect("parse armed sentinel");
    orphaned.process_start_id ^= 0xDEAD_BEEF;
    fs::write(&sentinel_crash, orphaned.to_json()).expect("write orphaned sentinel");

    let pending = take_pending_crash_reports_in(&tmp.0, crash_id);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].report.kind, ReportKind::UncleanExit);
    assert_eq!(
        pending[0].report.last_milestone,
        Milestone::AudioProcessEnter.as_str()
    );
    drop(guard_crash);

    // (c) Concurrent editor open: AudioProcessOk clears only audio_armed and must NOT
    //     disarm an in-flight editor startup sentinel or overwrite editor_open_enter.
    let both_id = "com.example.headless.both";
    let guard_both = SessionGuard::begin_in(&tmp.0, sample_info(both_id));
    let handle_both = guard_both.handle();
    let sentinel_both = guard_both.sentinel_path().to_path_buf();
    guard_both.milestone(Milestone::AudioProcessEnter, "au");
    guard_both.milestone(Milestone::EditorOpenEnter, "au");
    assert!(super::flush_diagnostics());
    assert!(sentinel_both.exists());
    guard_both.milestone(Milestone::AudioProcessOk, "first-block");
    assert!(super::flush_diagnostics());
    assert!(
        sentinel_both.exists(),
        "AudioProcessOk must keep sentinel armed while editor open is in flight"
    );
    let both_on_disk = DiagnosticsReport::from_json(
        &fs::read(&sentinel_both).expect("read sentinel with editor armed"),
    )
    .expect("parse sentinel");
    assert_eq!(
        both_on_disk.last_milestone,
        Milestone::EditorOpenEnter.as_str()
    );
    assert!(
        both_on_disk
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == Milestone::AudioProcessOk.as_str())
    );
    guard_both.milestone(Milestone::FirstFramePresentOk, "first-frame");
    assert!(super::flush_diagnostics());
    assert!(!sentinel_both.exists());
    let _ = handle_both;

    // (d) Out-of-order `AudioProcessOk -> AudioProcessEnter` must neither re-arm nor
    //     clobber `last_milestone` or push a duplicate `audio_process_enter` breadcrumb.
    let ooo_id = "com.example.headless.ooo";
    let guard_ooo = SessionGuard::begin_in(&tmp.0, sample_info(ooo_id));
    let handle_ooo = guard_ooo.handle();
    let sentinel_ooo = guard_ooo.sentinel_path().to_path_buf();
    guard_ooo.milestone(Milestone::AudioProcessOk, "early-ok");
    let crumbs_before_enter = handle_ooo.snapshot().breadcrumbs.len();
    guard_ooo.milestone(Milestone::AudioProcessEnter, "late-enter");
    assert!(super::flush_diagnostics());
    assert!(!sentinel_ooo.exists());
    let ooo_snap = handle_ooo.snapshot();
    assert_eq!(ooo_snap.last_milestone, Milestone::AudioProcessOk.as_str());
    assert_eq!(ooo_snap.breadcrumbs.len(), crumbs_before_enter);

    // (e) `EditorOpenEnter -> AudioProcessEnter` preserves `editor_open_enter` as
    //     `last_milestone` while still arming `audio_sentinel` and recording the breadcrumb.
    let ed_first_id = "com.example.headless.editorfirst";
    let guard_ed = SessionGuard::begin_in(&tmp.0, sample_info(ed_first_id));
    let sentinel_ed = guard_ed.sentinel_path().to_path_buf();
    guard_ed.milestone(Milestone::EditorOpenEnter, "clap");
    guard_ed.milestone(Milestone::AudioProcessEnter, "clap");
    assert!(super::flush_diagnostics());
    assert!(sentinel_ed.exists());
    let ed_on_disk =
        DiagnosticsReport::from_json(&fs::read(&sentinel_ed).expect("read editor-first sentinel"))
            .expect("parse editor-first sentinel");
    assert_eq!(
        ed_on_disk.last_milestone,
        Milestone::EditorOpenEnter.as_str()
    );
    assert!(
        ed_on_disk
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == Milestone::AudioProcessEnter.as_str())
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn record_hang_links_watchdog_stage_into_active_sentinel_and_promoted_report() {
    let _global = read_global_state();
    let tmp = TempDir::new("hang-sentinel-link");
    let plugin_id = "com.example.hang.link";

    // Instance A: armed sentinel receives a real record_hang with WatchdogStage::AudioDsp.
    let guard_a = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle_a = guard_a.handle();
    let sentinel_a = guard_a.sentinel_path().to_path_buf();
    guard_a.milestone(Milestone::AudioProcessEnter, "clap");
    assert!(super::flush_diagnostics());
    assert!(sentinel_a.exists());

    let expected_milestone = "hang:audio.process:audio.dsp";
    super::record_hang(
        &handle_a,
        "audio.process",
        Some(super::WatchdogStage::AudioDsp.as_str()),
        3_000,
        &[],
        &[],
    );

    // Active sentinel on disk must now carry the hang stage milestone and breadcrumb
    // with schema_version == 1 and unchanged top-level JSON keys.
    assert!(super::flush_diagnostics());
    let sentinel_bytes = fs::read(&sentinel_a).expect("read updated sentinel");
    let sentinel_json = std::str::from_utf8(&sentinel_bytes).expect("utf8 sentinel");
    let sentinel_report = DiagnosticsReport::from_json(&sentinel_bytes).expect("parse sentinel");
    assert_eq!(sentinel_report.schema_version, SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 1);
    assert_eq!(sentinel_report.last_milestone, expected_milestone);
    assert!(
        sentinel_report
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == expected_milestone)
    );
    assert!(
        !sentinel_json.contains("\"hang_stage\""),
        "must not introduce new top-level JSON keys"
    );

    // Instance B (same plugin_id): process-wide dedupe suppresses a duplicate hang-*.json,
    // yet instance B's armed sentinel must STILL link the hang stage milestone.
    let guard_b = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle_b = guard_b.handle();
    let sentinel_b = guard_b.sentinel_path().to_path_buf();
    guard_b.milestone(Milestone::EditorOpenEnter, "clap");
    super::record_hang(
        &handle_b,
        "audio.process",
        Some(super::WatchdogStage::AudioDsp.as_str()),
        3_500,
        &[],
        &[],
    );

    // Simulate force-kill of both instances by rewriting their sentinels with a dead start ID.
    assert!(super::flush_diagnostics());
    for path in [&sentinel_a, &sentinel_b] {
        let mut r = DiagnosticsReport::from_json(&fs::read(path).expect("read sentinel"))
            .expect("parse sentinel");
        r.process_start_id ^= 0xDEAD_BEEF;
        fs::write(path, r.to_json()).expect("write dead sentinel");
    }

    let pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    let promoted: Vec<_> = pending
        .iter()
        .filter(|p| p.report.kind == ReportKind::FreezeOrCrash)
        .collect();
    let hangs: Vec<_> = pending
        .iter()
        .filter(|p| p.report.kind == ReportKind::Hang)
        .collect();
    assert_eq!(hangs.len(), 1, "process-wide dedupe keeps 1 hang report");
    assert_eq!(hangs[0].report.last_milestone, "hang:audio.process");
    assert!(
        hangs[0]
            .report
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == expected_milestone)
    );
    assert_eq!(promoted.len(), 2, "both orphaned sentinels promote");
    for p in promoted {
        assert_eq!(p.report.last_milestone, expected_milestone);
        assert!(
            p.report
                .breadcrumbs
                .iter()
                .any(|b| b.milestone == expected_milestone)
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "spawns background writer thread")]
fn async_writer_zero_sync_io_coalesces_100_flaps_and_shuts_down_cleanly() {
    use super::writer::{AsyncDiagWriter, DiagIoJob, SubmitOutcome};
    use std::time::{Duration, Instant};

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let executed = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));

    let writer = AsyncDiagWriter::new_with_executor(8, {
        let executed = Arc::clone(&executed);
        let release_rx = Arc::clone(&release_rx);
        let first_blocked = std::sync::atomic::AtomicBool::new(false);
        move |job| {
            if !first_blocked.swap(true, Ordering::AcqRel) {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            if let DiagIoJob::WriteSentinel { body, .. } = job {
                executed.lock().unwrap().push(body);
            }
        }
    });

    let sentinel_path = PathBuf::from("nonexistent/active-1-1.json");
    // Prime one job so the background thread is actively blocked inside executor.
    assert_eq!(
        writer.submit(DiagIoJob::WriteSentinel {
            base_dir: PathBuf::from("nonexistent"),
            path: sentinel_path.clone(),
            body: b"initial".to_vec(),
            host_process: "reaper".to_owned(),
            allow_test_harness: true,
        }),
        SubmitOutcome::Enqueued
    );
    started_rx.recv().expect("writer blocked in first job");

    // Fire 100 rapid flaps while the writer thread is stalled on disk I/O.
    let t0 = Instant::now();
    let mut coalesced = 0u64;
    for i in 0..100u32 {
        let outcome = writer.submit(DiagIoJob::WriteSentinel {
            base_dir: PathBuf::from("nonexistent"),
            path: sentinel_path.clone(),
            body: format!("flap-{i}").into_bytes(),
            host_process: "reaper".to_owned(),
            allow_test_harness: true,
        });
        if outcome == SubmitOutcome::Coalesced {
            coalesced += 1;
        }
    }
    let caller_elapsed = t0.elapsed();
    assert!(
        caller_elapsed < Duration::from_millis(50),
        "100 rapid flaps must never block caller thread (took {caller_elapsed:?})"
    );
    assert_eq!(
        coalesced, 99,
        "100 same-path sentinel flaps must coalesce to 1 queued write"
    );
    assert_eq!(writer.stats().pending_len, 1);
    assert!(
        executed.lock().unwrap().is_empty(),
        "zero writes may complete synchronously on caller while worker is blocked"
    );

    // Release stalled worker and verify clean shutdown drains queued state without hanging.
    let _ = release_tx.send(());
    assert!(writer.shutdown(Duration::from_secs(2)));
    let log = executed.lock().unwrap();
    assert_eq!(
        log.len(),
        2,
        "expected initial + latest coalesced flap only"
    );
    assert_eq!(log[0].as_slice(), b"initial");
    assert_eq!(log[1].as_slice(), b"flap-99");
}

#[test]
#[cfg_attr(miri, ignore = "spawns background writer thread")]
fn async_writer_bounds_queue_and_drops_excess_reports_without_blocking() {
    use super::writer::{AsyncDiagWriter, DiagIoJob, SubmitOutcome};
    use std::time::Duration;

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let written = Arc::new(AtomicU64::new(0));

    let cap = 8usize;
    let writer = AsyncDiagWriter::new_with_executor(cap, {
        let release_rx = Arc::clone(&release_rx);
        let written = Arc::clone(&written);
        let first_blocked = std::sync::atomic::AtomicBool::new(false);
        move |_job| {
            if !first_blocked.swap(true, Ordering::AcqRel) {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            written.fetch_add(1, Ordering::Relaxed);
        }
    });

    let base_report =
        SessionGuard::begin_in(&TempDir::new("bounded-q").0, sample_info("com.example.q"))
            .handle()
            .snapshot();
    let make_report_job = |i: usize| DiagIoJob::WriteReport {
        base_dir: PathBuf::from("nonexistent"),
        dir: PathBuf::from("nonexistent"),
        path: PathBuf::from(format!("nonexistent/error-{i}.json")),
        body: b"{}".to_vec(),
        report: Box::new(base_report.clone()),
        allow_test_harness: true,
        consent_epoch: 0,
    };

    assert_eq!(writer.submit(make_report_job(0)), SubmitOutcome::Enqueued);
    started_rx.recv().expect("writer blocked in first report");

    let mut dropped = 0u64;
    for i in 1..=120usize {
        if writer.submit(make_report_job(i)) == SubmitOutcome::Dropped {
            dropped += 1;
        }
    }
    let st = writer.stats();
    assert!(
        st.pending_len <= cap,
        "queue must never exceed capacity {cap}"
    );
    assert_eq!(dropped, 120 - cap as u64);
    assert_eq!(st.dropped, dropped);

    let _ = release_tx.send(());
    assert!(writer.shutdown(Duration::from_secs(2)));
    assert_eq!(written.load(Ordering::Relaxed), (1 + cap) as u64);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn session_non_fatal_error_burst_stays_bounded_and_panic_remains_synchronous() {
    let _global = read_global_state();
    let tmp = TempDir::new("error-burst");
    let plugin_id = "com.example.errorburst";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();

    let suppressed_before = super::SUPPRESSED_INCIDENTS.load(Ordering::Relaxed);
    for i in 0..100u32 {
        handle.record_pacer_mode(&format!("mode-{i}"));
        handle.record_error(&format!("stage.flap_{i}"), &format!("detail-{i}"));
    }
    let suppressed_after = super::SUPPRESSED_INCIDENTS.load(Ordering::Relaxed);
    assert!(
        suppressed_after > suppressed_before,
        "100 rapid distinct-stage errors must trigger burst suppression"
    );
    assert_eq!(handle.snapshot().breadcrumbs.len(), MAX_BREADCRUMBS);

    // Fatal panic report MUST be written synchronously (visible WITHOUT flush_diagnostics).
    handle.record_panic("process", "src/lib.rs:10:1", "fatal-sync", "bt");
    let plugin_dir = tmp.0.join(plugin_id);
    let panic_visible_immediately = fs::read_dir(&plugin_dir)
        .expect("read plugin dir")
        .flatten()
        .any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("panic-"))
        });
    assert!(
        panic_visible_immediately,
        "fatal panic report must be persisted synchronously without flushing async writer"
    );

    drop(guard);
    let pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert!(
        pending.len() <= MAX_PENDING_REPORTS,
        "pending files on disk must stay bounded to {MAX_PENDING_REPORTS}, got {}",
        pending.len()
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn burst_suppressed_incident_key_is_not_blacklisted_after_window_resets() {
    let _global = read_global_state();
    let tmp = TempDir::new("burst-no-blacklist");
    let plugin_id = "com.example.burstreset";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();

    // Exhaust the per-session burst window with distinct stages.
    for i in 0..super::MAX_INCIDENTS_PER_SESSION_BURST {
        handle.record_error(&format!("stage.fill_{i}"), "fill");
    }
    // This distinct stage is burst-suppressed and MUST NOT be inserted into EMITTED_INCIDENTS.
    let deferred_stage = "stage.after_burst_reset";
    handle.record_error(deferred_stage, "suppressed-once");
    assert!(super::flush_diagnostics());
    assert!(
        !take_pending_crash_reports_in(&tmp.0, plugin_id)
            .iter()
            .any(|p| p.report.last_milestone == format!("error:{deferred_stage}")),
        "burst-suppressed incident must not emit during exhausted window"
    );

    // Simulate burst window rollover by moving `incident_window_start_ms` back in time.
    {
        let mut st = handle
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.incident_window_start_ms = st
            .incident_window_start_ms
            .saturating_sub(super::INCIDENT_BURST_WINDOW_MS + 1);
    }

    handle.record_error(deferred_stage, "emitted-after-reset");
    assert!(super::flush_diagnostics());
    let pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert!(
        pending
            .iter()
            .any(|p| p.report.last_milestone == format!("error:{deferred_stage}")),
        "burst-suppressed incident must still emit once window resets"
    );
}

#[test]
#[cfg_attr(miri, ignore = "spawns background writer thread")]
fn remove_sentinel_is_never_dropped_when_queue_is_full_of_reports() {
    use super::writer::{AsyncDiagWriter, DiagIoJob, SubmitOutcome};
    use std::time::Duration;

    let tmp = TempDir::new("remove-never-dropped");
    let sentinel_path = tmp.0.join("active-1-1.json");
    fs::write(&sentinel_path, b"armed").expect("seed active sentinel");

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let removed = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let cap = 4usize;
    let writer = AsyncDiagWriter::new_with_executor(cap, {
        let release_rx = Arc::clone(&release_rx);
        let removed = Arc::clone(&removed);
        let first_blocked = std::sync::atomic::AtomicBool::new(false);
        move |job| {
            if !first_blocked.swap(true, Ordering::AcqRel) {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            if let DiagIoJob::RemoveSentinel { path } = job {
                let _ = fs::remove_file(&path);
                removed.store(true, Ordering::Release);
            }
        }
    });

    let base_report = SessionGuard::begin_in(&tmp.0, sample_info("com.example.rmq"))
        .handle()
        .snapshot();
    let make_report_job = |i: usize| DiagIoJob::WriteReport {
        base_dir: tmp.0.clone(),
        dir: tmp.0.clone(),
        path: tmp.0.join(format!("error-{i}.json")),
        body: b"{}".to_vec(),
        report: Box::new(base_report.clone()),
        allow_test_harness: true,
        consent_epoch: 0,
    };

    assert_eq!(writer.submit(make_report_job(0)), SubmitOutcome::Enqueued);
    started_rx.recv().expect("worker blocked in first report");
    for i in 1..=cap {
        assert_eq!(writer.submit(make_report_job(i)), SubmitOutcome::Enqueued);
    }

    // Queue is completely full of WriteReport jobs; RemoveSentinel MUST still be accepted
    // (evicting an oldest report rather than dropping the sentinel removal).
    assert_eq!(
        writer.submit(DiagIoJob::RemoveSentinel {
            path: sentinel_path.clone(),
        }),
        SubmitOutcome::Enqueued,
        "RemoveSentinel must never be dropped when queue is full"
    );
    assert_eq!(writer.stats().dropped, 1, "oldest report should be evicted");

    let _ = release_tx.send(());
    assert!(writer.shutdown(Duration::from_secs(2)));
    assert!(
        removed.load(Ordering::Acquire) && !sentinel_path.exists(),
        "RemoveSentinel must execute and remove the sentinel file"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn dropping_armed_session_clears_sentinel_immediately() {
    let _global = read_global_state();
    let tmp = TempDir::new("drop-armed");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.droparmed"));
    let sentinel = guard.sentinel_path().to_path_buf();
    guard.milestone(Milestone::EditorOpenEnter, "open");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists());
    // Dropping an armed session runs a bounded flush so immediate exit won't orphan it.
    drop(guard);
    assert!(
        !sentinel.exists(),
        "dropping armed SessionGuard must clear sentinel without caller calling flush_diagnostics"
    );
}

#[test]
#[cfg_attr(miri, ignore = "spawns background writer thread")]
fn flush_wakes_promptly_under_continuous_submits_and_never_returns_early_on_eviction() {
    use super::writer::{AsyncDiagWriter, DiagIoJob, SubmitOutcome};
    use std::time::{Duration, Instant};

    // (a) flush() wakes promptly once its target completes even while a producer keeps
    //     submitting new jobs (so the queue never becomes empty).
    let (gate0_tx, gate0_rx) = std::sync::mpsc::channel::<()>();
    let (block_tx, block_rx) = std::sync::mpsc::channel::<()>();
    let (job0_started_tx, job0_started_rx) = std::sync::mpsc::channel::<()>();
    let gate0_rx = Arc::new(Mutex::new(gate0_rx));
    let block_rx = Arc::new(Mutex::new(block_rx));
    let seen = Arc::new(AtomicU64::new(0));
    let writer = Arc::new(AsyncDiagWriter::new_with_executor(16, {
        let gate0_rx = Arc::clone(&gate0_rx);
        let block_rx = Arc::clone(&block_rx);
        let seen = Arc::clone(&seen);
        move |_job| {
            let n = seen.fetch_add(1, Ordering::AcqRel) + 1;
            if n == 1 {
                let _ = job0_started_tx.send(());
                let _ = gate0_rx.lock().unwrap().recv();
            } else if n == 2 {
                // Keep later jobs pending while flush(target=1) checks completion.
                let _ = block_rx.lock().unwrap().recv();
            }
        }
    }));

    let tmp = TempDir::new("flush-seq");
    let base_report = SessionGuard::begin_in(&tmp.0, sample_info("com.example.fseq"))
        .handle()
        .snapshot();
    let make_report = |i: usize| DiagIoJob::WriteReport {
        base_dir: tmp.0.clone(),
        dir: tmp.0.clone(),
        path: tmp.0.join(format!("error-{i}.json")),
        body: b"{}".to_vec(),
        report: Box::new(base_report.clone()),
        allow_test_harness: true,
        consent_epoch: 0,
    };

    assert_eq!(writer.submit(make_report(0)), SubmitOutcome::Enqueued);
    job0_started_rx.recv().expect("job 0 in flight");
    let writer_flusher = Arc::clone(&writer);
    let flush_thread = std::thread::spawn(move || writer_flusher.flush(Duration::from_secs(2)));
    // Wait deterministically until flush() has captured target=1 and registered as a waiter.
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while writer.flush_waiter_count() == 0 && Instant::now() < wait_deadline {
        std::thread::yield_now();
    }
    assert_eq!(
        writer.flush_waiter_count(),
        1,
        "flush waiter must be registered"
    );
    // Enqueue later jobs so the queue stays non-empty; job 1 will block in the worker.
    for i in 1..=5usize {
        assert_eq!(writer.submit(make_report(i)), SubmitOutcome::Enqueued);
    }
    let t0 = Instant::now();
    let _ = gate0_tx.send(());
    assert!(
        flush_thread.join().expect("join flush"),
        "flush must wake once target finishes even while queue stays non-empty"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "flush should not wait for later blocked jobs"
    );
    let _ = block_tx.send(());
    assert!(writer.shutdown(Duration::from_secs(2)));

    // (b) flush() must NOT return early while an earlier job is still blocked in the worker
    //     when a later WriteReport is evicted by RemoveSentinel.
    let (ev_started_tx, ev_started_rx) = std::sync::mpsc::channel::<()>();
    let (ev_release_tx, ev_release_rx) = std::sync::mpsc::channel::<()>();
    let ev_release_rx = Arc::new(Mutex::new(ev_release_rx));
    let first_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer2 = AsyncDiagWriter::new_with_executor(2, {
        let ev_release_rx = Arc::clone(&ev_release_rx);
        let first_done = Arc::clone(&first_done);
        let first_blocked = std::sync::atomic::AtomicBool::new(false);
        move |_job| {
            if !first_blocked.swap(true, Ordering::AcqRel) {
                let _ = ev_started_tx.send(());
                let _ = ev_release_rx.lock().unwrap().recv();
                first_done.store(true, Ordering::Release);
            }
        }
    });

    assert_eq!(writer2.submit(make_report(0)), SubmitOutcome::Enqueued);
    ev_started_rx.recv().expect("job 0 blocked in worker");
    assert_eq!(writer2.submit(make_report(1)), SubmitOutcome::Enqueued);
    assert_eq!(writer2.submit(make_report(2)), SubmitOutcome::Enqueued);
    // Evicts report 1 (later job) while job 0 is still blocked in worker.
    assert_eq!(
        writer2.submit(DiagIoJob::RemoveSentinel {
            path: tmp.0.join("active-1-1.json"),
        }),
        SubmitOutcome::Enqueued
    );
    assert!(
        !writer2.flush(Duration::from_millis(60)),
        "flush must NOT return true while earlier job 0 is still in flight"
    );
    assert!(
        !first_done.load(Ordering::Acquire),
        "job 0 must still be blocked when flush timed out"
    );
    let _ = ev_release_tx.send(());
    assert!(writer2.flush(Duration::from_secs(2)));
    assert!(first_done.load(Ordering::Acquire));
    assert!(writer2.shutdown(Duration::from_secs(2)));
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn offline_audio_block_uses_offline_hang_probe_and_ignores_rt_threshold() {
    let _global = read_global_state();
    let _scan_guard = super::watchdog::scan_lock();
    let tmp = TempDir::new("offline-watchdog-probe");

    let offline_id = "com.example.hang.offline_mode";
    let rt_id = "com.example.hang.realtime_mode";
    let guard_offline = SessionGuard::begin_in(&tmp.0, sample_info(offline_id));
    let guard_rt = SessionGuard::begin_in(&tmp.0, sample_info(rt_id));
    let handle_offline = guard_offline.handle();
    let handle_rt = guard_rt.handle();

    let latch_offline = crate::wrapper::PanicLatch::new();
    latch_offline.bind_session(&handle_offline);
    let latch_rt = crate::wrapper::PanicLatch::new();
    latch_rt.bind_session(&handle_rt);

    let fired_for =
        |entries: &[super::watchdog::FiredHang], id: &str| -> Vec<(&'static str, u64)> {
            entries
                .iter()
                .filter(|h| {
                    h.session
                        .as_ref()
                        .is_some_and(|s| s.snapshot().plugin_id == id)
                })
                .map(|h| (h.stage, h.stalled_ms))
                .collect()
        };

    // Offline block must enter `audio.process.offline` (60 s), NOT `audio.process` (3 s).
    let offline_done = crate::wrapper::run_audio_block_latched_for_mode::<(), ()>(
        &latch_offline,
        "CLAP",
        crate::config::ProcessMode::Offline,
        || {
            // Prime last_seq after enter().
            let _ = super::watchdog::scan_entries(500, false);

            // Exceeding the realtime 3 s threshold must NOT fire any hang in Offline mode.
            let at_rt = super::watchdog::scan_entries(super::AUDIO_HANG_MS, false);
            assert_eq!(
                fired_for(&at_rt, offline_id),
                vec![],
                "offline block must not trip the 3 s realtime watchdog"
            );

            // Just shy of the 60 s offline threshold must still not fire.
            let remaining_before_fire = super::OFFLINE_AUDIO_HANG_MS - super::AUDIO_HANG_MS - 500;
            let just_shy = super::watchdog::scan_entries(remaining_before_fire, false);
            assert_eq!(fired_for(&just_shy, offline_id), vec![]);

            // Reaching OFFLINE_AUDIO_HANG_MS fires `audio.process.offline` once.
            let at_offline = super::watchdog::scan_entries(500, false);
            assert_eq!(
                fired_for(&at_offline, offline_id),
                vec![("audio.process.offline", super::OFFLINE_AUDIO_HANG_MS)]
            );
        },
    );
    assert!(offline_done.is_some());

    // Realtime block must still enter `audio.process` (3 s) and fire at AUDIO_HANG_MS.
    let rt_done = crate::wrapper::run_audio_block_latched_for_mode::<(), ()>(
        &latch_rt,
        "CLAP",
        crate::config::ProcessMode::Realtime,
        || {
            let _ = super::watchdog::scan_entries(500, false);
            let shy = super::watchdog::scan_entries(super::AUDIO_HANG_MS - 500, false);
            assert_eq!(fired_for(&shy, rt_id), vec![]);

            let at_rt = super::watchdog::scan_entries(500, false);
            assert_eq!(
                fired_for(&at_rt, rt_id),
                vec![("audio.process", super::AUDIO_HANG_MS)]
            );
        },
    );
    assert!(rt_done.is_some());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn offline_audio_block_skips_rt_overruns_and_still_disarms_first_block_sentinel() {
    let _global = read_global_state();
    let _scan_guard = super::watchdog::scan_lock();
    let tmp = TempDir::new("offline-audio-ok-disarm");

    let plugin_id = "com.example.headless.offline.ok";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();
    let sentinel = guard.sentinel_path().to_path_buf();
    let latch = crate::wrapper::PanicLatch::new();
    latch.bind_session(&handle);

    guard.milestone(Milestone::AudioProcessEnter, "vst3");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists(), "AudioProcessEnter must arm sentinel");

    // Deliberately exceed a 1-frame @ 48 kHz budget (~20.8 us) by ~100x in Offline mode.
    let res = crate::wrapper::run_audio_block_latched_for_mode::<(), ()>(
        &latch,
        "VST3",
        crate::config::ProcessMode::Offline,
        || {
            let _timing = latch.begin_audio_block_timing_for_mode(
                1,
                48_000.0,
                crate::config::ProcessMode::Offline,
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        },
    );
    assert!(res.is_some());

    // Realtime perf counters must remain completely untouched by offline blocks.
    let snap = latch.dsp_perf_snapshot();
    assert_eq!(snap.blocks, 0);
    assert_eq!(snap.deadline_overruns, 0);
    assert_eq!(snap.peak_cpu_pct, 0.0);
    assert_eq!(snap.worst_overrun_ratio, 0.0);
    assert_eq!(snap.worst_block_us, 0.0);
    assert_eq!(snap.overrun_streak, 0);
    assert_eq!(snap.max_overrun_streak, 0);
    assert_eq!(snap.total_avg_us, 0.0);
    assert_eq!(snap.history_len, 0);

    // Cold watchdog drain must still disarm the startup sentinel after the clean offline block.
    super::watchdog::drain_audio_process_ok();
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "first clean offline audio block must still disarm the startup sentinel"
    );
    assert_eq!(
        handle.snapshot().last_milestone,
        Milestone::AudioProcessOk.as_str()
    );

    // A subsequent realtime block must record `blocks == 1` (not inflated by the offline block).
    let rt_res = crate::wrapper::run_audio_block_latched_for_mode::<(), ()>(
        &latch,
        "VST3",
        crate::config::ProcessMode::Realtime,
        || {
            let _timing = latch.begin_audio_block_timing_for_mode(
                128,
                48_000.0,
                crate::config::ProcessMode::Realtime,
            );
        },
    );
    assert!(rt_res.is_some());
    assert_eq!(latch.dsp_perf_snapshot().blocks, 1);
    drop(guard);

    // An offline block that panics must NOT disarm the sentinel.
    let crash_id = "com.example.headless.offline.crash";
    let guard_crash = SessionGuard::begin_in(&tmp.0, sample_info(crash_id));
    let handle_crash = guard_crash.handle();
    let sentinel_crash = guard_crash.sentinel_path().to_path_buf();
    let latch_crash = crate::wrapper::PanicLatch::new();
    latch_crash.bind_session(&handle_crash);

    guard_crash.milestone(Milestone::AudioProcessEnter, "au");
    assert!(super::flush_diagnostics());
    assert!(sentinel_crash.exists());
    let panicked = crate::wrapper::run_audio_block_latched_for_mode::<(), ()>(
        &latch_crash,
        "AU",
        crate::config::ProcessMode::Offline,
        || {
            let _timing = latch_crash.begin_audio_block_timing_for_mode(
                64,
                48_000.0,
                crate::config::ProcessMode::Offline,
            );
            panic!("offline boom");
        },
    );
    assert!(panicked.is_none());
    super::watchdog::drain_audio_process_ok();
    assert!(super::flush_diagnostics());
    assert!(
        sentinel_crash.exists(),
        "panicking offline block must leave sentinel armed"
    );
    drop(guard_crash);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn disarm_audio_process_clears_idle_sentinel_and_preserves_rearm_and_editor_open() {
    let tmp = TempDir::new("disarm-audio-process");

    // (a) Armed -> disarmed clears sentinel on disk and returns to Idle so a subsequent
    //     start_processing/set_processing(true) can re-arm and still catch genuine crashes.
    let id = "com.example.disarm.rearm";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let sentinel = guard.sentinel_path().to_path_buf();
    guard.milestone(Milestone::AudioProcessEnter, "vst3");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists());

    guard.disarm_audio_process();
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "disarm_audio_process must remove active sentinel when no editor open is in flight"
    );
    assert_eq!(
        guard.handle().snapshot().last_milestone,
        Milestone::PluginCreate.as_str()
    );

    // Re-arming after disarm still catches a real un-disarmed crash inside active process().
    guard.milestone(Milestone::AudioProcessEnter, "vst3");
    assert!(super::flush_diagnostics());
    assert!(
        sentinel.exists(),
        "re-arming after disarm must arm sentinel"
    );
    let raw = fs::read(&sentinel).expect("read re-armed sentinel");
    let mut orphaned = DiagnosticsReport::from_json(&raw).expect("parse re-armed sentinel");
    orphaned.process_start_id ^= 0xDEAD_BEEF;
    fs::write(&sentinel, orphaned.to_json()).expect("write orphaned sentinel");
    let pending = take_pending_crash_reports_in(&tmp.0, id);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].report.kind, ReportKind::UncleanExit);
    assert_eq!(
        pending[0].report.last_milestone,
        Milestone::AudioProcessEnter.as_str()
    );
    drop(guard);

    // (b) Concurrent editor open: disarm_audio_process must NOT remove an active editor
    //     sentinel or clobber editor_open_enter.
    let ed_id = "com.example.disarm.editor";
    let guard_ed = SessionGuard::begin_in(&tmp.0, sample_info(ed_id));
    let sentinel_ed = guard_ed.sentinel_path().to_path_buf();
    guard_ed.milestone(Milestone::EditorOpenEnter, "clap");
    guard_ed.milestone(Milestone::AudioProcessEnter, "clap");
    assert!(super::flush_diagnostics());
    assert!(sentinel_ed.exists());
    guard_ed.disarm_audio_process();
    assert!(super::flush_diagnostics());
    assert!(
        sentinel_ed.exists(),
        "disarm_audio_process must keep sentinel armed while editor open is in flight"
    );
    assert_eq!(
        guard_ed.handle().snapshot().last_milestone,
        Milestone::EditorOpenEnter.as_str()
    );
    guard_ed.milestone(Milestone::FirstFramePresentOk, "first-frame");
    assert!(super::flush_diagnostics());
    assert!(!sentinel_ed.exists());
    drop(guard_ed);

    // (c) Once AudioProcessOk has completed (Done), disarm_audio_process is a no-op and
    //     a subsequent AudioProcessEnter must NOT re-arm.
    let done_id = "com.example.disarm.done";
    let guard_done = SessionGuard::begin_in(&tmp.0, sample_info(done_id));
    let sentinel_done = guard_done.sentinel_path().to_path_buf();
    guard_done.milestone(Milestone::AudioProcessEnter, "clap");
    guard_done.milestone(Milestone::AudioProcessOk, "first-block");
    assert!(super::flush_diagnostics());
    assert!(!sentinel_done.exists());
    guard_done.disarm_audio_process();
    guard_done.milestone(Milestone::AudioProcessEnter, "clap");
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel_done.exists(),
        "AudioProcessOk -> disarm -> AudioProcessEnter must not re-arm once Done"
    );
    drop(guard_done);

    // (d) Lock-free audio-thread `request_arm_audio_process` / `request_disarm_audio_process`:
    //     zero allocations inside `RtSection`, cancels cleanly before drain, and reconciles
    //     via `flush_diagnostics()`.
    let rt_id = "com.example.disarm.rt";
    let guard_rt = SessionGuard::begin_in(&tmp.0, sample_info(rt_id));
    let sentinel_rt = guard_rt.sentinel_path().to_path_buf();
    let ((), cancel_allocs) = crate::rt::audit(|| {
        let _rt = crate::rt::RtSection::enter();
        guard_rt.request_arm_audio_process();
        guard_rt.request_disarm_audio_process();
    });
    assert_eq!(cancel_allocs, 0);
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel_rt.exists(),
        "arm + disarm before drain must leave no sentinel on disk"
    );

    let ((), arm_allocs) = crate::rt::audit(|| {
        let _rt = crate::rt::RtSection::enter();
        guard_rt.request_arm_audio_process();
    });
    assert_eq!(arm_allocs, 0);
    assert!(super::flush_diagnostics());
    assert!(sentinel_rt.exists());

    // Cold main-thread `disarm_audio_process()` clears both pending desired bit and sentinel.
    guard_rt.request_arm_audio_process();
    guard_rt.disarm_audio_process();
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel_rt.exists(),
        "main-thread disarm_audio_process must clear any pending arm request"
    );
    drop(guard_rt);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn first_frame_submitted_keeps_sentinel_armed_until_present_ok() {
    let _global = read_global_state();
    let tmp = TempDir::new("first-frame-submitted");
    let id = "com.example.firstframe";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let sentinel = guard.sentinel_path().to_path_buf();

    guard.milestone(Milestone::EditorOpenEnter, "vst3");
    assert!(super::flush_diagnostics());
    assert!(sentinel.exists());
    guard.milestone(Milestone::FirstFrameSubmitted, "wgpu-submit");
    assert!(super::flush_diagnostics());
    assert!(
        sentinel.exists(),
        "FirstFrameSubmitted must NOT disarm the editor startup sentinel"
    );
    assert_eq!(
        guard.handle().snapshot().last_milestone,
        Milestone::FirstFrameSubmitted.as_str()
    );

    guard.milestone(Milestone::FirstFramePresentOk, "shown");
    assert!(super::flush_diagnostics());
    assert!(
        !sentinel.exists(),
        "FirstFramePresentOk must disarm the editor startup sentinel"
    );
    drop(guard);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn ui_never_visible_emits_once_per_session_and_round_trips_json() {
    let _global = read_global_state();
    let tmp = TempDir::new("ui-never-visible");
    let id = "com.example.uinv";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let handle = guard.handle();

    let detail = super::UiNeverVisibleDetail {
        open_ms: 4_250,
        shown_frames: 0,
        busy_frames: 12,
        hidden_frames: 48,
        retry_frames: 3,
        view_hidden: true,
        has_window: false,
        occlusion_bits: 0x0000_0002,
        view_w: 1280,
        view_h: 720,
        layer_w: 2560,
        layer_h: 1440,
        drawable_w: 0,
        drawable_h: 0,
        scale_pct: 200,
        backend: "Metal",
        reason: "layer_zero_drawable",
    };

    with_active_session(&handle, || {
        super::record_ui_never_visible(&detail);
        // Second call in the same session must deduplicate.
        super::record_ui_never_visible(&detail);
    });
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, id);
    assert_eq!(pending.len(), 1);
    let rep = &pending[0].report;
    assert_eq!(rep.kind, ReportKind::UiNeverVisible);
    let parsed = rep.ui_never_visible.as_ref().expect("ui_never_visible");
    assert_eq!(parsed.open_ms, 4_250);
    assert_eq!(parsed.busy_frames, 12);
    assert_eq!(parsed.hidden_frames, 48);
    assert_eq!(parsed.retry_frames, 3);
    assert!(parsed.view_hidden);
    assert!(!parsed.has_window);
    assert_eq!(parsed.occlusion_bits, 2);
    assert_eq!(parsed.layer_w, 2560);
    assert_eq!(parsed.scale_pct, 200);
    assert_eq!(parsed.backend, "Metal");
    assert_eq!(parsed.reason, "layer_zero_drawable");
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn caught_panic_dedups_per_action_location_caps_and_ignores_silenced() {
    let _global = read_global_state();
    let tmp = TempDir::new("caught-panic-dedup");
    let id = "com.example.caughtpanic";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let handle = guard.handle();

    with_active_session(&handle, || {
        // Must record even inside quiet_panic_hook::silenced (VST3 timer context).
        crate::wrapper::quiet_panic_hook::silenced(|| {
            super::record_caught_panic("timer.tick", "gui.rs:569", "boom 1", "bt1");
            // Same (action, location) must deduplicate.
            super::record_caught_panic("timer.tick", "gui.rs:569", "boom 2", "bt2");
        });
        // Emit 10 more distinct locations; session cap is 8 total.
        for i in 0..10 {
            let loc = format!("mod.rs:{i}");
            super::record_caught_panic("timer.tick", &loc, "distinct boom", "");
        }
    });
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, id);
    assert_eq!(pending.len(), 8);
    assert!(pending.iter().all(|p| p.report.kind == ReportKind::Panic));
    assert!(pending.iter().any(|p| {
        p.report
            .panic
            .as_ref()
            .is_some_and(|d| d.location == "gui.rs:569" && d.message == "boom 1")
    }));
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn gpu_error_dedups_by_stage_and_code_caps_at_eight_and_round_trips() {
    let _global = read_global_state();
    let tmp = TempDir::new("gpu-error-v2");
    let id = "com.example.gpuerror.v2";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let handle = guard.handle();

    let first = super::GpuErrorDetail {
        stage: "present",
        api_call: "IDXGISwapChain::Present",
        domain: "DXGI",
        code: -2_005_270_523, // DXGI_ERROR_DEVICE_REMOVED (0x887A0005 as i32 -> i64)
        pipeline_id: "quad.msdf",
        pixel_format: "Bgra8UnormSrgb",
        prims: 1_240,
        draws: 18,
        atlas_size: [2048, 2048],
        upload_bytes: 65_536,
        staging_capacity: 262_144,
        attempt: 1,
        action: "recreate_swapchain",
        message: "device removed",
    };

    with_active_session(&handle, || {
        super::record_gpu_error(&first);
        // Duplicate (stage, code) must be suppressed.
        super::record_gpu_error(&first);
        // Same stage, different code must emit.
        let mut second = first;
        second.code = -2_005_270_521;
        super::record_gpu_error(&second);
        // Emit 10 more distinct codes; per-plugin cap is 8.
        for c in 1..=10i64 {
            let mut next = first;
            next.stage = "submit";
            next.code = c;
            super::record_gpu_error(&next);
        }
    });
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, id);
    assert_eq!(pending.len(), 8);
    let matched = pending
        .iter()
        .find_map(|p| {
            p.report
                .gpu_error
                .as_ref()
                .filter(|g| g.code == -2_005_270_523)
        })
        .expect("structured gpu_error with negative i64 code must round-trip");
    assert_eq!(matched.stage, "present");
    assert_eq!(matched.api_call, "IDXGISwapChain::Present");
    assert_eq!(matched.domain, "DXGI");
    assert_eq!(matched.pipeline_id, "quad.msdf");
    assert_eq!(matched.pixel_format, "Bgra8UnormSrgb");
    assert_eq!(matched.prims, 1_240);
    assert_eq!(matched.draws, 18);
    assert_eq!(matched.atlas_size, [2048, 2048]);
    assert_eq!(matched.upload_bytes, 65_536);
    assert_eq!(matched.staging_capacity, 262_144);
    assert_eq!(matched.attempt, 1);
    assert_eq!(matched.action, "recreate_swapchain");
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn exit_class_classifies_native_crash_short_lived_unknown_and_round_trips_monorepo_sha() {
    let _global = read_global_state();
    let tmp = TempDir::new("exit-class");
    let id = "com.example.exitclass";
    let dir = tmp.0.join(id);
    fs::create_dir_all(&dir).expect("create plugin dir");

    let base_report = |pid: u32, start_id: u64, uptime_ms: u64| -> DiagnosticsReport {
        let mut r = SessionGuard::begin_in(&tmp.0, sample_info("com.example.exitclass.tpl"))
            .handle()
            .snapshot();
        r.plugin_id = id.to_owned();
        r.pid = pid;
        r.process_start_id = start_id;
        r.started_at_ms = 1_700_000_000_000;
        r.last_milestone = Milestone::AudioProcessEnter.as_str().to_owned();
        r.last_milestone_at_ms = r.started_at_ms + uptime_ms;
        r.process_uptime_ms = uptime_ms;
        r.blocks_done = 42;
        r.set_processing_count = 3;
        r.monorepo_sha = "0123456789abcdef".to_owned();
        r
    };

    // 1. Matched native crash -> FreezeOrCrash + exit_class="native_crash" + native_report_id.
    let mut native = base_report(999_999_901, 0xAAAA_1111, 1_200);
    native.kind = ReportKind::NativeCrash;
    native.report_id = "native-crash-1700000001200-999999901-1".to_owned();
    fs::write(
        dir.join("native-crash-1700000001200-999999901-1.json"),
        native.to_json(),
    )
    .expect("write native crash");
    let s_native = base_report(999_999_901, 0xAAAA_1111, 1_200);
    fs::write(dir.join("active-999999901-1.json"), s_native.to_json()).expect("write sentinel");

    // 2. Short-lived scanner (< 5000ms, no native crash) -> UncleanExit + exit_class="short_lived".
    let s_short = base_report(999_999_902, 0xBBBB_2222, 850);
    fs::write(dir.join("active-999999902-2.json"), s_short.to_json()).expect("write sentinel");

    // 3. Long-lived abrupt exit (>= 5000ms, no native crash) -> UncleanExit + exit_class="unknown".
    let s_unknown = base_report(999_999_903, 0xCCCC_3333, 12_500);
    fs::write(dir.join("active-999999903-3.json"), s_unknown.to_json()).expect("write sentinel");

    let pending = take_pending_crash_reports_in(&tmp.0, id);
    let r_native = pending
        .iter()
        .find(|p| p.report.pid == 999_999_901 && p.report.kind == ReportKind::FreezeOrCrash)
        .expect("matched native sentinel promotes to FreezeOrCrash");
    assert_eq!(r_native.report.exit_class, super::EXIT_CLASS_NATIVE_CRASH);
    assert_eq!(
        r_native.report.native_report_id,
        "native-crash-1700000001200-999999901-1"
    );
    assert_eq!(r_native.report.blocks_done, 42);
    assert_eq!(r_native.report.set_processing_count, 3);
    assert_eq!(r_native.report.monorepo_sha, "0123456789abcdef");

    let r_short = pending
        .iter()
        .find(|p| p.report.pid == 999_999_902)
        .expect("short-lived sentinel promotes to UncleanExit");
    assert_eq!(r_short.report.kind, ReportKind::UncleanExit);
    assert_eq!(r_short.report.exit_class, super::EXIT_CLASS_SHORT_LIVED);
    assert_eq!(r_short.report.process_uptime_ms, 850);

    let r_unknown = pending
        .iter()
        .find(|p| p.report.pid == 999_999_903)
        .expect("unknown sentinel promotes to UncleanExit");
    assert_eq!(r_unknown.report.kind, ReportKind::UncleanExit);
    assert_eq!(r_unknown.report.exit_class, super::EXIT_CLASS_UNKNOWN);
    assert_eq!(r_unknown.report.process_uptime_ms, 12_500);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn first_frame_submitted_and_editor_open_enter_promote_as_freeze_or_crash_even_when_short_lived() {
    let _global = read_global_state();
    let tmp = TempDir::new("editor-startup-promote");
    let id = "com.example.editorstartup";
    let dir = tmp.0.join(id);
    fs::create_dir_all(&dir).expect("create plugin dir");

    let make_sentinel = |pid: u32, inst: u64, milestone: Milestone, uptime_ms: u64| {
        let mut r = SessionGuard::begin_in(&tmp.0, sample_info("com.example.editorstartup.tpl"))
            .handle()
            .snapshot();
        r.plugin_id = id.to_owned();
        r.pid = pid;
        r.instance_id = inst;
        r.process_start_id = 0;
        r.started_at_ms = 1_700_000_000_000;
        r.last_milestone = milestone.as_str().to_owned();
        r.last_milestone_at_ms = r.started_at_ms + uptime_ms;
        r.process_uptime_ms = uptime_ms;
        r
    };

    // Dead PIDs at any editor-startup milestone (`first_frame_submitted`, `editor_open_enter`,
    // `window_create_enter`, `gpu_probe_enter`) with short uptime must NOT be deleted or
    // demoted to `unclean_exit` / `short_lived`.
    let cases = [
        (999_999_911u32, 1u64, Milestone::FirstFrameSubmitted, 900u64),
        (999_999_912, 2, Milestone::EditorOpenEnter, 1_000),
        (999_999_913, 3, Milestone::WindowCreateEnter, 500),
        (999_999_914, 4, Milestone::GpuProbeEnter, 600),
    ];
    let paths: Vec<_> = cases
        .iter()
        .map(|&(pid, inst, milestone, uptime_ms)| {
            let path = dir.join(format!("active-{pid}-{inst}.json"));
            let sentinel = make_sentinel(pid, inst, milestone, uptime_ms);
            fs::write(&path, sentinel.to_json()).expect("write editor-startup sentinel");
            path
        })
        .collect();

    let pending = take_pending_crash_reports_in(&tmp.0, id);
    for path in &paths {
        assert!(!path.exists(), "promoted sentinel {path:?} must be removed");
    }

    for &(pid, _, milestone, _) in &cases {
        let promoted = pending
            .iter()
            .find(|p| p.report.pid == pid)
            .unwrap_or_else(|| {
                panic!(
                    "{} dead-PID sentinel must be preserved and promoted",
                    milestone.as_str()
                )
            });
        assert_eq!(promoted.report.kind, ReportKind::FreezeOrCrash);
        assert_eq!(promoted.report.last_milestone, milestone.as_str());
        assert_eq!(promoted.report.exit_class, super::EXIT_CLASS_UNKNOWN);
        assert!(
            promoted
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("freeze-or-crash-")),
            "{} sentinel must use freeze-or-crash-* prefix",
            milestone.as_str()
        );
    }
}

#[test]
fn format_stalled_thread_frames_uses_cached_own_module_without_loader_lookup() {
    let base = 0x7FF6_1000_0000usize;
    let end = base + 0x0040_0000;

    // PC inside own module + duplicate caller RVA is deduplicated.
    let in_own = super::veh::format_stalled_thread_frames(
        base + 0x1234,
        &[0x1234, 0x5678],
        base,
        end,
        "demo.vst3",
    );
    assert_eq!(in_own, vec!["demo.vst3+0x1234", "demo.vst3+0x5678"]);

    // PC outside own module (e.g. inside GPU driver / OS loader lock) is recorded without
    // calling any module-loader API, followed by own-module caller RVAs.
    let external = super::veh::format_stalled_thread_frames(
        0x7FFA_9999_0010,
        &[0x2200, 0x3300],
        base,
        end,
        "demo.vst3",
    );
    assert_eq!(
        external,
        vec![
            "unmapped+0x7ffa99990010",
            "demo.vst3+0x2200",
            "demo.vst3+0x3300",
        ]
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn live_snapshot_returns_none_without_session_and_some_with_active_session() {
    let _global = write_global_state();
    // Ensure no lingering process fallback session exists before testing unbound state.
    *super::PROCESS_ACTIVE_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = std::sync::Weak::new();

    assert!(
        super::live_snapshot().is_none(),
        "live_snapshot() must return None when no session is bound"
    );

    let tmp = TempDir::new("live-snap-bound");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.livesnap"));
    let handle = guard.handle();

    let snap = with_active_session(&handle, || {
        super::live_snapshot().expect("live_snapshot() must return Some inside active session")
    });
    assert_eq!(snap.plugin_id, "com.example.livesnap");
    assert_eq!(snap.plugin_name, "DemoSynth");
    assert_eq!(snap.plugin_version, "1.2.3");
    assert_eq!(snap.git_sha, "abc1234def");
    assert_eq!(snap.format, "CLAP");
    assert_eq!(snap.host_name, "Bitwig Studio");
    assert_eq!(snap.os, std::env::consts::OS);
    assert_eq!(snap.cpu_arch, std::env::consts::ARCH);
    assert_eq!(snap.log_dir, tmp.0.join("com.example.livesnap"));
    assert_eq!(snap.last_milestone, Milestone::PluginCreate.as_str());
    assert_eq!(snap.breadcrumbs.len(), 1);

    drop(handle);
    drop(guard);
    assert!(
        super::live_snapshot().is_none(),
        "live_snapshot() must return None again after all session handles drop"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn live_snapshot_reflects_gpu_display_pacer_errors_audio_and_report_counts() {
    let _global = read_global_state();
    let tmp = TempDir::new("live-snap-full");
    let id = "com.example.livesnap.full";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let handle = guard.handle();
    let latch = crate::wrapper::PanicLatch::new();
    latch.bind_session(&handle);

    let plugin_dir = tmp.0.join(id);
    let submitted_dir = plugin_dir.join("submitted");
    fs::create_dir_all(&submitted_dir).expect("create submitted dir");
    // Countable pending reports (2)
    fs::write(plugin_dir.join("panic-100.json"), b"{}").expect("write pending 1");
    fs::write(plugin_dir.join("hang-200.json"), b"{}").expect("write pending 2");
    // Non-report files (including stray `.json`) that MUST be excluded from pending_reports
    fs::write(plugin_dir.join("config.json"), b"{}").expect("write config.json");
    fs::write(plugin_dir.join("sentinel-1.json"), b"{}").expect("write sentinel");
    fs::write(plugin_dir.join("active-999-1.json"), b"{}").expect("write active sentinel");
    fs::write(plugin_dir.join("stray-notes.json"), b"{}").expect("write stray json");
    fs::write(plugin_dir.join("upload.log"), b"ok\n").expect("write upload.log");
    // Submitted reports (3)
    fs::write(submitted_dir.join("panic-1.json"), b"{}").expect("write sub 1");
    fs::write(submitted_dir.join("gpu-failure-2.json"), b"{}").expect("write sub 2");
    fs::write(submitted_dir.join("freeze-or-crash-3.json"), b"{}").expect("write sub 3");
    fs::write(submitted_dir.join("notes.txt"), b"ignore").expect("write sub non-json");

    let gpu_err = super::GpuErrorDetail {
        stage: "present",
        api_call: "IDXGISwapChain::Present",
        domain: "DXGI",
        code: -2_005_270_523,
        pipeline_id: "quad.msdf",
        pixel_format: "Bgra8UnormSrgb",
        prims: 420,
        draws: 9,
        atlas_size: [2048, 2048],
        upload_bytes: 32_768,
        staging_capacity: 131_072,
        attempt: 1,
        action: "recreate_swapchain",
        message: "device removed on /Users/alice/project",
    };

    with_active_session(&handle, || {
        record_milestone(Milestone::AudioProcessEnter, "clap");
        record_gpu_info("Vulkan", "Test Radeon RX", "24.8.1");
        record_gpu_details(16_384, 8_192, 0x1002, 0x744C);
        record_display_info("Mailbox", 144, 150);
        record_pacer_mode("WaitableSwapChain");
        record_milestone(Milestone::FirstFramePresentOk, "present");
        super::record_gpu_error(&gpu_err);
    });
    assert!(super::flush_diagnostics());

    latch.record_audio_block_timing(std::time::Duration::from_micros(500), 128, 48_000.0);
    latch.record_audio_block_timing(std::time::Duration::from_micros(1_200), 256, 48_000.0);
    latch.record_host_xrun();

    let snap = handle.live_snapshot();
    assert_eq!(snap.gpu_backend, "Vulkan");
    assert_eq!(snap.gpu_adapter, "Test Radeon RX");
    assert_eq!(snap.gpu_driver_version, "24.8.1");
    assert_eq!(snap.gpu_vram_mb, 16_384);
    assert_eq!(snap.swapchain_mode, "Mailbox");
    assert_eq!(snap.display_hz, 144);
    assert_eq!(snap.display_scale_pct, 150);
    assert_eq!(snap.pacer_mode, "WaitableSwapChain");
    assert_eq!(snap.last_milestone, Milestone::FirstFramePresentOk.as_str());

    let err = snap.gpu_error.as_ref().expect("gpu_error present");
    assert_eq!(err.stage, "present");
    assert_eq!(err.api_call, "IDXGISwapChain::Present");
    assert_eq!(err.domain, "DXGI");
    assert_eq!(err.code, -2_005_270_523);
    assert_eq!(err.action, "recreate_swapchain");
    assert!(!err.message.contains("alice"));
    assert!(err.message.contains("<user>"));

    assert_eq!(snap.blocks_done, 2);
    assert_eq!(snap.set_processing_count, 1);
    let perf = snap.audio_perf.expect("audio_perf present");
    assert_eq!(perf.summary.blocks, 2);
    assert_eq!(perf.xruns, 1);
    assert_eq!(perf.sample_rate_hz, 48_000);
    assert_eq!(perf.last_block_size, 256);
    assert_eq!(perf.max_block_size, 256);
    assert!(perf.cpu_pct > 0.0);
    assert!(perf.peak_pct >= perf.cpu_pct);

    // 2 seeded (`panic-100.json`, `hang-200.json`) + 1 flushed `gpu-failure-*.json`;
    // `stray-notes.json`, `config.json`, `sentinel-*`, `active-*`, and `upload.log` are excluded.
    assert_eq!(snap.pending_reports, 3);
    assert_eq!(snap.submitted_reports, 3);
    assert!(
        snap.breadcrumbs
            .iter()
            .any(|b| b.milestone == Milestone::FirstFramePresentOk.as_str())
    );
    assert!(
        snap.breadcrumbs
            .iter()
            .any(|b| b.milestone == "gpu_failure:present")
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn live_snapshot_caches_report_counts_within_ttl() {
    let _global = write_global_state();
    let tmp = TempDir::new("live-snap-ttl");
    let id = "com.example.livesnap.ttl";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let handle = guard.handle();

    let plugin_dir = tmp.0.join(id);
    let submitted_dir = plugin_dir.join("submitted");
    fs::create_dir_all(&submitted_dir).expect("create submitted dir");
    fs::write(plugin_dir.join("panic-1.json"), b"{}").expect("write pending 1");
    fs::write(submitted_dir.join("panic-0.json"), b"{}").expect("write submitted 1");

    let first = handle.live_snapshot();
    assert_eq!(first.pending_reports, 1);
    assert_eq!(first.submitted_reports, 1);
    assert!(first.auto_upload_enabled);
    assert_eq!(handle.report_count_scans(), 1);
    assert_eq!(handle.auto_upload_pref_reads(), 1);

    // Mutate disk immediately within the 2-second TTL; repeated calls must reuse cache
    // with zero `read_dir` and zero `stat("config.json")` syscalls.
    fs::write(plugin_dir.join("panic-2.json"), b"{}").expect("write pending 2");
    fs::write(submitted_dir.join("panic-3.json"), b"{}").expect("write submitted 2");

    for _ in 0..20 {
        let cached = handle.live_snapshot();
        assert_eq!(cached.pending_reports, 1);
        assert_eq!(cached.submitted_reports, 1);
        assert!(cached.auto_upload_enabled);
    }
    assert_eq!(
        handle.report_count_scans(),
        1,
        "repeated live_snapshot() calls within 2s TTL must not re-scan the filesystem"
    );
    assert_eq!(
        handle.auto_upload_pref_reads(),
        1,
        "repeated live_snapshot() calls within 2s TTL must not re-stat config.json"
    );

    // In-process auto-upload toggle immediately invalidates only the pref cache via the
    // monotonic generation counter without waiting for the 2s TTL or re-scanning dirs.
    super::transport::set_auto_upload_enabled_in(&tmp.0, false);
    let toggled = handle.live_snapshot();
    assert!(!toggled.auto_upload_enabled);
    assert_eq!(handle.auto_upload_pref_reads(), 2);
    assert_eq!(handle.report_count_scans(), 1);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn live_snapshot_reflects_non_structured_gpu_failure_without_clobbering_structured_error() {
    let _global = read_global_state();
    let tmp = TempDir::new("live-snap-gpu-failure");
    let id = "com.example.livesnap.gpufail";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(id));
    let handle = guard.handle();

    with_active_session(&handle, || {
        record_gpu_failure("gpu.probe_failed", "adapter enumeration failed");
    });

    let snap1 = handle.live_snapshot();
    let err1 = snap1
        .gpu_error
        .as_ref()
        .expect("record_gpu_failure must populate live_snapshot().gpu_error");
    assert_eq!(err1.stage, "gpu.probe_failed");
    assert_eq!(err1.message, "adapter enumeration failed");

    // Recording a richer structured error upgrades `gpu_error`, and a subsequent plain
    // `record_gpu_failure` must not clobber the structured error.
    let structured = super::GpuErrorDetail {
        stage: "present",
        api_call: "IDXGISwapChain::Present",
        domain: "DXGI",
        code: -2_005_270_523,
        action: "recreate_swapchain",
        message: "device removed",
        ..Default::default()
    };
    with_active_session(&handle, || {
        super::record_gpu_error(&structured);
        record_gpu_failure("gpu.submit_not_dispatched", "secondary fallback note");
    });

    let snap2 = handle.live_snapshot();
    let err2 = snap2
        .gpu_error
        .as_ref()
        .expect("structured gpu_error preserved");
    assert_eq!(err2.stage, "present");
    assert_eq!(err2.domain, "DXGI");
    assert_eq!(err2.code, -2_005_270_523);
}

#[test]
fn format_summary_redacts_windows_spaced_username_in_log_dir_and_messages() {
    let snap = super::LiveDiagnosticsSnapshot {
        plugin_id: "com.example.demo".to_owned(),
        plugin_name: "DemoPlugin".to_owned(),
        plugin_version: "1.0.0".to_owned(),
        git_sha: String::new(),
        monorepo_sha: String::new(),
        format: "VST3".to_owned(),
        host_name: "Studio Host".to_owned(),
        host_process: "host.exe".to_owned(),
        os: "windows".to_owned(),
        os_version: "11".to_owned(),
        cpu_arch: "x86_64".to_owned(),
        cpu_model: "Test CPU".to_owned(),
        cpu_cores: 8,
        ram_mb: 16_384,
        gpu_backend: "D3D11".to_owned(),
        gpu_adapter: "Test Adapter".to_owned(),
        gpu_driver_version: "31.0".to_owned(),
        gpu_vram_mb: 8_192,
        swapchain_mode: "FlipDiscard".to_owned(),
        display_hz: 60,
        display_scale_pct: 100,
        pacer_mode: "DwmVBlank".to_owned(),
        last_milestone: "first_frame_present_ok".to_owned(),
        gpu_error: Some(super::GpuErrorRecord {
            stage: "shader".to_owned(),
            message:
                r"compile failed at C:\Users\John Smith\AppData\Local\MatariAudio\cache\a.hlsl"
                    .to_owned(),
            ..Default::default()
        }),
        ui_never_visible: None,
        blocks_done: 0,
        set_processing_count: 0,
        audio_perf: None,
        auto_upload_enabled: true,
        endpoint_configured: false,
        log_dir: PathBuf::from(r"C:\Users\John Smith\AppData\Local\MatariAudio\com.example.demo"),
        pending_reports: 0,
        submitted_reports: 0,
        breadcrumbs: vec![Breadcrumb {
            ts_ms: 1,
            milestone: "plugin_create".to_owned(),
            detail: "in /home/alice failed at /tmp/foo and /Users/Jane Doe/Library/Logs/p.log"
                .to_owned(),
        }],
    };

    let summary = snap.format_summary();
    assert!(
        summary.contains(r"Log Dir: C:\Users\<user>\AppData\Local\MatariAudio\com.example.demo"),
        "expected full Windows spaced username redacted: {summary}"
    );
    assert!(
        summary.contains(r"C:\Users\<user>\AppData\Local\MatariAudio\cache\a.hlsl"),
        "expected Windows spaced username redacted in GPU error: {summary}"
    );
    assert!(
        summary.contains("in /home/<user> failed at /tmp/foo and /Users/<user>/Library/Logs/p.log"),
        "expected bare prose path and macOS spaced username redacted cleanly: {summary}"
    );
    assert!(!summary.contains("John"), "first name leaked: {summary}");
    assert!(!summary.contains("Smith"), "last name leaked: {summary}");
    assert!(
        !summary.contains("Jane"),
        "macOS first name leaked: {summary}"
    );
    assert!(
        !summary.contains("Doe"),
        "macOS last name leaked: {summary}"
    );
    assert!(!summary.contains("alice"), "linux user leaked: {summary}");
}

#[test]
fn live_snapshot_format_summary_redacts_and_includes_key_sections() {
    let snap = super::LiveDiagnosticsSnapshot {
        plugin_id: "com.example.synth".to_owned(),
        plugin_name: "DemoSynth".to_owned(),
        plugin_version: "2.4.1".to_owned(),
        git_sha: "deadbeef".to_owned(),
        monorepo_sha: "cafebabe".to_owned(),
        format: "VST3".to_owned(),
        host_name: "Reaper".to_owned(),
        host_process: "reaper.exe".to_owned(),
        os: "linux".to_owned(),
        os_version: "6.12".to_owned(),
        cpu_arch: "x86_64".to_owned(),
        cpu_model: "Test CPU 8-Core".to_owned(),
        cpu_cores: 8,
        ram_mb: 32_768,
        gpu_backend: "Vulkan".to_owned(),
        gpu_adapter: "Test GPU".to_owned(),
        gpu_driver_version: "560.35".to_owned(),
        gpu_vram_mb: 12_288,
        swapchain_mode: "Fifo".to_owned(),
        display_hz: 120,
        display_scale_pct: 125,
        pacer_mode: "DisplayLink".to_owned(),
        last_milestone: "first_frame_present_ok".to_owned(),
        gpu_error: Some(super::GpuErrorRecord {
            stage: "submit".to_owned(),
            api_call: "vkQueueSubmit".to_owned(),
            domain: "Vulkan".to_owned(),
            code: -4,
            action: "fallback_cpu".to_owned(),
            message: "VK_ERROR_DEVICE_LOST for /home/bob/session".to_owned(),
            ..Default::default()
        }),
        ui_never_visible: Some(super::UiNeverVisibleRecord {
            open_ms: 3_500,
            shown_frames: 0,
            busy_frames: 4,
            hidden_frames: 10,
            retry_frames: 2,
            view_w: 1024,
            view_h: 640,
            drawable_w: 0,
            drawable_h: 0,
            scale_pct: 200,
            backend: "Metal".to_owned(),
            reason: "layer_zero_drawable".to_owned(),
            ..Default::default()
        }),
        blocks_done: 1_024,
        set_processing_count: 2,
        audio_perf: Some(super::LiveAudioPerf {
            summary: super::AudioPerfSummary {
                blocks: 1_024,
                deadline_overruns: 1,
                host_xrun_count: 3,
                worst_block_us: 3_100,
                last_budget_us: 2_667,
                worst_overrun_ratio_pct: 116,
                max_overrun_streak: 1,
            },
            cpu_pct: 14.5,
            peak_pct: 116.2,
            avg_block_us: 386.0,
            xruns: 3,
            sample_rate_hz: 48_000,
            last_block_size: 128,
            max_block_size: 256,
        }),
        auto_upload_enabled: true,
        endpoint_configured: true,
        log_dir: PathBuf::from("/home/bob/.local/share/moose/com.example.synth"),
        pending_reports: 2,
        submitted_reports: 5,
        breadcrumbs: vec![
            Breadcrumb {
                ts_ms: 1,
                milestone: "plugin_create".to_owned(),
                detail: String::new(),
            },
            Breadcrumb {
                ts_ms: 2,
                milestone: "first_frame_present_ok".to_owned(),
                detail: "user bob@example.com".to_owned(),
            },
        ],
    };

    let summary = snap.format_summary();
    assert!(
        summary
            .contains("Plugin: DemoSynth 2.4.1 (com.example.synth) [sha deadbeef / mono cafebabe]")
    );
    assert!(summary.contains("Host: Reaper (VST3) · reaper.exe"));
    assert!(
        summary.contains("System: linux 6.12 · x86_64 · Test CPU 8-Core (8 cores) · 32768 MB RAM")
    );
    assert!(summary.contains("Audio: blocks=1024, activations=2, 48000 Hz, max_block=256, cpu=14.5%, peak=116.2%, xruns=3, overruns=1"));
    assert!(summary.contains("Graphics: Vulkan · Test GPU (driver 560.35, 12288 MB VRAM)"));
    assert!(summary.contains("Display: Fifo · 120 Hz · 125% · pacer=DisplayLink"));
    assert!(summary.contains("Last Milestone: first_frame_present_ok"));
    assert!(summary.contains("GPU Error: stage=submit api=vkQueueSubmit domain=Vulkan code=-4 action=fallback_cpu msg=VK_ERROR_DEVICE_LOST for /home/<user>/session"));
    assert!(
        summary.contains(
            "UI Visibility Warning: backend=Metal reason=layer_zero_drawable open_ms=3500"
        )
    );
    assert!(
        summary
            .contains("Diagnostics: auto_upload=on, endpoint=configured, pending=2, submitted=5")
    );
    assert!(summary.contains("Log Dir: /home/<user>/.local/share/moose/com.example.synth"));
    assert!(summary.contains("Breadcrumbs (2):"));
    assert!(summary.contains("  - plugin_create"));
    assert!(summary.contains("  - first_frame_present_ok (user <email>)"));
    assert!(
        !summary.contains("bob"),
        "usernames and emails must be redacted: {summary}"
    );
}

#[test]
fn ui_health_v1_json_round_trip_and_none_omission() {
    use super::{
        UI_HEALTH_STALL_BIN_COUNT, UiHealthDetector, UiHealthRecord, UiSurfaceRoute, UiWindowRole,
    };

    assert_eq!(ReportKind::UiHealth.as_str(), "ui_health");
    assert_eq!(
        ReportKind::from_str("ui_health"),
        Some(ReportKind::UiHealth)
    );

    let all_detectors = [
        (UiHealthDetector::DeadClick, "dead_click"),
        (
            UiHealthDetector::HoverWithoutActivation,
            "hover_without_activation",
        ),
        (
            UiHealthDetector::FocusRequestRejectedLoop,
            "focus_request_rejected_loop",
        ),
        (UiHealthDetector::TextEditLost, "text_edit_lost"),
        (
            UiHealthDetector::ClipboardOrDialogSilentFailure,
            "clipboard_or_dialog_silent_failure",
        ),
        (
            UiHealthDetector::PopupOrModalUnreachable,
            "popup_or_modal_unreachable",
        ),
        (
            UiHealthDetector::InputEventStarvation,
            "input_event_starvation",
        ),
        (
            UiHealthDetector::TouchOrPointerCancelStuck,
            "touch_or_pointer_cancel_stuck",
        ),
        (
            UiHealthDetector::StuckZeroOrTinyViewport,
            "stuck_zero_or_tiny_viewport",
        ),
        (
            UiHealthDetector::SilentBlankOrMonochromeFrame,
            "silent_blank_or_monochrome_frame",
        ),
        (
            UiHealthDetector::GlyphAtlasEmptyWhileTextPresent,
            "glyph_atlas_empty_while_text_present",
        ),
        (
            UiHealthDetector::PipelineOrReplayFailure,
            "pipeline_or_replay_failure",
        ),
        (
            UiHealthDetector::MainThreadFrameStall,
            "main_thread_frame_stall",
        ),
    ];
    for (det, wire) in all_detectors {
        assert_eq!(det.as_str(), wire);
        assert_eq!(UiHealthDetector::from_str(wire), Some(det));
    }
    assert_eq!(UiHealthDetector::from_str("unknown_detector"), None);

    for (role, wire) in [
        (UiWindowRole::Main, "main"),
        (UiWindowRole::Settings, "settings"),
        (UiWindowRole::About, "about"),
        (UiWindowRole::Diagnostics, "diagnostics"),
        (UiWindowRole::License, "license"),
        (UiWindowRole::Popup, "popup"),
        (UiWindowRole::Unknown, "unknown"),
    ] {
        assert_eq!(role.as_str(), wire);
        assert_eq!(UiWindowRole::from_str(wire), Some(role));
    }
    assert_eq!(UiWindowRole::from_str("bogus"), None);

    for (route, wire) in [
        (UiSurfaceRoute::Embedded, "embedded"),
        (UiSurfaceRoute::NativeChild, "native_child"),
        (UiSurfaceRoute::Standalone, "standalone"),
        (UiSurfaceRoute::Unknown, "unknown"),
    ] {
        assert_eq!(route.as_str(), wire);
        assert_eq!(UiSurfaceRoute::from_str(wire), Some(route));
    }
    assert_eq!(UiSurfaceRoute::from_str("bogus"), None);

    let mut base = sample_report("com.example.uihealth.rt");

    // When `ui_health` is None, `"ui_health_v1"` must be omitted from serialized JSON.
    let none_json = base.to_json();
    assert!(
        !none_json.contains("\"ui_health_v1\""),
        "ui_health_v1 must be omitted when None: {none_json}"
    );
    let parsed_none = DiagnosticsReport::from_json(none_json.as_bytes()).expect("parse none");
    assert_eq!(parsed_none.ui_health, None);

    let record = UiHealthRecord {
        detector: UiHealthDetector::MainThreadFrameStall,
        reason: "frame_budget_exceeded".to_owned(),
        stage: "ui.health.delivery".to_owned(),
        evidence_class: "stall_histogram_gt_500ms".to_owned(),
        window_role: UiWindowRole::Settings,
        route: UiSurfaceRoute::NativeChild,
        window_ordinal: 2,
        surface_epoch: 17,
        eligible_elapsed_ms: 42_500,
        recovered: true,
        suppressed_count: 5,
        attempt_occlusion_bits: 0b101,
        snapshot_occlusion_bits: 0b011,
        expected_size: [1200, 800],
        actual_size: [1200, 800],
        primary_downs: 12,
        primary_hits: 11,
        action_acks: 10,
        frame_submits: 240,
        frame_completions: 238,
        stall_bins: [100, 80, 30, 15, 8, 4, 2, 1, 0, 0, 1],
    };
    assert_eq!(record.stall_bins.len(), UI_HEALTH_STALL_BIN_COUNT);

    base.kind = ReportKind::UiHealth;
    base.report_id = "ui-health-1700000000000-1-1-1".to_owned();
    base.gpu_backend = "vulkan".to_owned();
    base.swapchain_mode = "fifo".to_owned();
    base.pacer_mode = "displaylink".to_owned();
    base.last_milestone = "ui.health.main_thread_frame_stall".to_owned();
    base.breadcrumbs = vec![Breadcrumb {
        ts_ms: base.started_at_ms,
        milestone: Milestone::PluginCreate.as_str().to_owned(),
        detail: String::new(),
    }];
    base.ui_health = Some(record.clone());

    let json = base.to_json();
    assert!(json.contains("\"kind\":\"ui_health\""));
    assert!(json.contains("\"ui_health_v1\":{"));
    let parsed = DiagnosticsReport::from_json(json.as_bytes()).expect("parse ui_health report");
    assert_eq!(parsed, base);
    assert_eq!(parsed.ui_health, Some(record));

    // Malformed `ui_health_v1` (unknown detector or wrong stall_bins length) fails closed.
    let bad_detector = json.replace("main_thread_frame_stall", "not_a_real_detector");
    assert!(
        DiagnosticsReport::from_json(bad_detector.as_bytes()).is_none(),
        "unknown detector must fail closed"
    );
    let bad_bins = json.replace("[100,80,30,15,8,4,2,1,0,0,1]", "[1,2,3]");
    assert!(
        DiagnosticsReport::from_json(bad_bins.as_bytes()).is_none(),
        "wrong stall_bins length must fail closed"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_canary_privacy_blocks_all_sensitive_leaks() {
    use super::{
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiSurfaceRoute,
        UiWindowRole,
    };

    let _global = read_global_state();
    let tmp = TempDir::new("ui-health-canary");
    let mut info = sample_info("com.example.uihealth.canary");
    info.host_name = "Studio /home/alice/secret.wav alice@secret.example".to_owned();

    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(&tmp.0, info, None, limiter);
    let handle = guard.handle();

    let canaries = [
        "MTR-9F3A-8C21-7D4E-1B02",
        "mtr-1234-5678-abcd",
        "alice@secret.example",
        "/home/alice/secret.wav",
        "https://secret.example/token",
        "secret.wav",
        "secret.example",
        "9F3A",
        "alice",
    ];

    // Inject canaries into lifecycle breadcrumbs, non-closed breadcrumbs, and GPU info.
    handle.record_milestone(
        Milestone::EditorOpenEnter,
        "MTR-9F3A-8C21-7D4E-1B02 alice@secret.example /home/alice/secret.wav",
    );
    handle.record_milestone(
        Milestone::WindowCreateOk,
        "https://secret.example/token mtr-1234-5678-abcd",
    );
    handle.record_software_render(
        "https://secret.example/token",
        "MTR-9F3A-8C21-7D4E-1B02 /home/alice/secret.wav",
    );
    handle.record_gpu_info(
        "Vulkan",
        "GPU /home/alice/secret.wav",
        "driver alice@secret.example",
    );

    // Inject canaries directly into UiHealthRecord string fields as well.
    let dirty = UiHealthRecord {
        detector: UiHealthDetector::DeadClick,
        reason: "alice@secret.example /home/alice/secret.wav".to_owned(),
        stage: "https://secret.example/token".to_owned(),
        evidence_class: "MTR-9F3A-8C21-7D4E-1B02".to_owned(),
        window_role: UiWindowRole::Main,
        route: UiSurfaceRoute::Embedded,
        primary_downs: 5,
        primary_hits: 5,
        action_acks: 0,
        ..UiHealthRecord::default()
    };

    assert_eq!(
        handle.record_ui_health_at(dirty, 10_000_000),
        UiHealthOutcome::Reported
    );
    // Also verify lowercase license-key canary is rejected on a second distinct detector.
    let dirty_lower = UiHealthRecord {
        detector: UiHealthDetector::TextEditLost,
        reason: "mtr-1234-5678-abcd".to_owned(),
        stage: "deadbeef1234".to_owned(),
        evidence_class: "a".repeat(65),
        window_role: UiWindowRole::License,
        route: UiSurfaceRoute::NativeChild,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(dirty_lower, 10_001_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());

    let plugin_dir = tmp.0.join("com.example.uihealth.canary");
    let health_files: Vec<PathBuf> = fs::read_dir(&plugin_dir)
        .expect("read plugin dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("ui-health-") && super::has_json_extension(n))
        })
        .collect();
    assert_eq!(health_files.len(), 2, "expected 2 written ui-health files");

    for path in &health_files {
        let raw = fs::read_to_string(path).expect("read written ui-health file");
        for canary in canaries {
            assert!(
                !raw.contains(canary),
                "canary {canary:?} leaked into on-disk ui-health JSON: {raw}"
            );
        }
        let parsed = DiagnosticsReport::from_json(raw.as_bytes()).expect("parse written report");
        assert_eq!(parsed.kind, ReportKind::UiHealth);
        assert!(parsed.panic.is_none());
        assert!(parsed.native_crash.is_none());
        assert!(parsed.gpu_error.is_none());
        assert!(parsed.ui_never_visible.is_none());
        assert_eq!(parsed.hang_frames, Vec::<String>::new());
        assert!(
            parsed
                .breadcrumbs
                .iter()
                .all(|bc| bc.detail.is_empty() && Milestone::from_str(&bc.milestone).is_some()),
            "ui_health breadcrumbs must contain only closed milestones with empty details: {:?}",
            parsed.breadcrumbs
        );
        let uh = parsed.ui_health.as_ref().expect("ui_health_v1 present");
        assert_eq!(uh.reason, "unspecified");
        assert_eq!(uh.stage, "ui.health.unspecified");
        assert_eq!(uh.evidence_class, "unspecified");

        // Also check the v2 upload envelope carries zero canaries.
        let (_id, envelope) =
            super::transport::build_v2_envelope(&parsed).expect("build v2 envelope");
        for canary in canaries {
            assert!(
                !envelope.contains(canary),
                "canary {canary:?} leaked into upload envelope: {envelope}"
            );
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_strict_consent_fail_closed_and_immediate_opt_out_purge() {
    use super::{
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiWindowRole,
        transport,
    };

    let _global = write_global_state();
    let tmp = TempDir::new("ui-health-consent");
    let plugin_id = "com.example.uihealth.consent";
    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(&tmp.0, sample_info(plugin_id), None, limiter);
    let handle = guard.handle();

    // 1. Missing config.json defaults to allowed (opt-out model).
    assert!(transport::load_auto_upload_enabled_in(&tmp.0));
    let rec = UiHealthRecord {
        detector: UiHealthDetector::DeadClick,
        reason: "no_action_ack".to_owned(),
        stage: "ui.health.input".to_owned(),
        evidence_class: "click_without_ack".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(rec.clone(), 20_000_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());
    assert_eq!(take_pending_crash_reports_in(&tmp.0, plugin_id).len(), 1);

    // 2. Flipping auto_upload_enabled to false immediately purges pending ui-health files
    // and suppresses new emissions without consuming cooldown latches.
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, false, 20_000_500)
        .expect("disable auto upload");
    assert!(!transport::load_auto_upload_enabled_in(&tmp.0));
    assert!(!transport::is_ui_health_consent_allowed_in(&tmp.0));

    let plugin_dir = tmp.0.join(plugin_id);
    let remaining_health: Vec<_> = fs::read_dir(&plugin_dir)
        .expect("read plugin dir")
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("ui-health-"))
        })
        .collect();
    assert!(
        remaining_health.is_empty(),
        "opting out must immediately remove pending ui-health files on disk"
    );

    let rec2 = UiHealthRecord {
        detector: UiHealthDetector::StuckZeroOrTinyViewport,
        reason: "zero_drawable".to_owned(),
        stage: "ui.health.surface".to_owned(),
        evidence_class: "viewport_0x0".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(rec2.clone(), 20_001_000),
        UiHealthOutcome::SuppressedOptOut
    );
    assert!(super::flush_diagnostics());

    // Re-enabling auto_upload must NOT send the stale pre-opt-out report, AND `rec2` must
    // succeed immediately because SuppressedOptOut did NOT consume cooldown or caps.
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, true, 20_001_500)
        .expect("re-enable auto upload");
    assert!(
        take_pending_crash_reports_in(&tmp.0, plugin_id).is_empty(),
        "stale pre-opt-out ui-health reports must never be sent after re-opt-in"
    );
    assert_eq!(
        handle.record_ui_health_at(rec2, 20_002_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());
    assert_eq!(take_pending_crash_reports_in(&tmp.0, plugin_id).len(), 1);

    // 3. A corrupt config.json may hold an opt-out we cannot read: nothing is sent.
    let cfg_path = tmp.0.join("config.json");
    let rec3 = UiHealthRecord {
        detector: UiHealthDetector::SilentBlankOrMonochromeFrame,
        reason: "monochrome_5s".to_owned(),
        stage: "ui.health.present".to_owned(),
        evidence_class: "blank_surface".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    for bad_payload in [
        b"{not valid json".as_slice(),
        b"".as_slice(),
        b"{}".as_slice(),
        br#"{"auto_upload_enabled":"true"}"#.as_slice(),
        br#"{"auto_upload_enabled":1}"#.as_slice(),
        br#"{"auto_upload_enabled":true,"x":01}"#.as_slice(),
        br#"{"auto_upload_enabled":true,"x":-01}"#.as_slice(),
        br#"{"auto_upload_enabled":true,}"#.as_slice(),
        br#"{"auto_upload_enabled":true} trailing"#.as_slice(),
        br#"{"auto_upload_enabled":true,"auto_upload_enabled":true}"#.as_slice(),
    ] {
        fs::write(&cfg_path, bad_payload).expect("write corrupt config.json");
        assert!(
            !transport::load_auto_upload_enabled_in(&tmp.0),
            "consent must fail closed for {:?}",
            std::str::from_utf8(bad_payload)
        );
        assert_eq!(
            handle.record_ui_health_at(rec3.clone(), 20_003_000),
            UiHealthOutcome::SuppressedOptOut
        );
    }

    // Pending ui-health files are also purged when strict consent is denied on pickup.
    assert!(
        take_pending_crash_reports_in(&tmp.0, plugin_id).is_empty(),
        "corrupt config must suppress and purge pending ui-health reports"
    );

    // Restoring valid config.json lets rec3 succeed immediately (no latches consumed).
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, true, 20_003_500)
        .expect("restore valid config");
    assert_eq!(
        handle.record_ui_health_at(rec3, 20_004_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());
    assert_eq!(take_pending_crash_reports_in(&tmp.0, plugin_id).len(), 1);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_cooldown_and_rolling_caps_deterministic() {
    use super::{
        UI_HEALTH_COOLDOWN_MS, UI_HEALTH_PROCESS_WINDOW_MS, UI_HEALTH_SESSION_WINDOW_MS,
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiWindowRole,
    };

    let _global = read_global_state();
    let tmp = TempDir::new("ui-health-limits");
    let plugin_id = "com.example.uihealth.limits";
    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));

    let g1 =
        SessionGuard::begin_in_isolated(&tmp.0, sample_info(plugin_id), None, Arc::clone(&limiter));
    let h1 = g1.handle();

    let make = |detector: UiHealthDetector, reason: &str, role: UiWindowRole| UiHealthRecord {
        detector,
        reason: reason.to_owned(),
        stage: "ui.health.delivery".to_owned(),
        evidence_class: "deterministic_test".to_owned(),
        window_role: role,
        ..UiHealthRecord::default()
    };

    let t0 = 50_000_000u64;

    // 1. 10-minute cooldown suppresses duplicates and accumulates suppressed_count.
    assert_eq!(
        h1.record_ui_health_at(
            make(UiHealthDetector::DeadClick, "no_ack", UiWindowRole::Main),
            t0
        ),
        UiHealthOutcome::Reported
    );
    assert_eq!(
        h1.record_ui_health_at(
            make(UiHealthDetector::DeadClick, "no_ack", UiWindowRole::Main),
            t0 + 1_000
        ),
        UiHealthOutcome::SuppressedCooldown
    );
    assert_eq!(
        h1.record_ui_health_at(
            make(UiHealthDetector::DeadClick, "no_ack", UiWindowRole::Main),
            t0 + UI_HEALTH_COOLDOWN_MS - 1
        ),
        UiHealthOutcome::SuppressedCooldown
    );

    // Different window_role has its own cooldown key (session emission #2).
    assert_eq!(
        h1.record_ui_health_at(
            make(
                UiHealthDetector::DeadClick,
                "no_ack",
                UiWindowRole::Settings
            ),
            t0 + 2_000
        ),
        UiHealthOutcome::Reported
    );

    // At t0 + 10 min, the Main DeadClick cooldown expires and carries suppressed_count == 2
    // (session emission #3).
    assert_eq!(
        h1.record_ui_health_at(
            make(UiHealthDetector::DeadClick, "no_ack", UiWindowRole::Main),
            t0 + UI_HEALTH_COOLDOWN_MS
        ),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());

    let reports = take_pending_crash_reports_in(&tmp.0, plugin_id);
    let refreshed = reports
        .iter()
        .find(|p| {
            p.report.detected_at_ms == t0 + UI_HEALTH_COOLDOWN_MS
                && p.report
                    .ui_health
                    .as_ref()
                    .is_some_and(|u| u.window_role == UiWindowRole::Main)
        })
        .expect("post-cooldown ui-health report written");
    assert_eq!(
        refreshed
            .report
            .ui_health
            .as_ref()
            .expect("ui_health")
            .suppressed_count,
        2,
        "next allowed emission must report accumulated cooldown suppressed_count"
    );

    // 2. Per-session cap: 3 emitted in 30 min -> 4th distinct detector is SuppressedCap.
    assert_eq!(
        h1.record_ui_health_at(
            make(
                UiHealthDetector::TextEditLost,
                "commit_dropped",
                UiWindowRole::Main
            ),
            t0 + UI_HEALTH_COOLDOWN_MS + 1_000
        ),
        UiHealthOutcome::SuppressedCap
    );

    // 3. Per-process cap: second session can still emit 3 more (total 6/hr across process).
    let g2 =
        SessionGuard::begin_in_isolated(&tmp.0, sample_info(plugin_id), None, Arc::clone(&limiter));
    let h2 = g2.handle();
    for (idx, det) in [
        UiHealthDetector::HoverWithoutActivation,
        UiHealthDetector::FocusRequestRejectedLoop,
        UiHealthDetector::InputEventStarvation,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            h2.record_ui_health_at(
                make(det, "proc_fill", UiWindowRole::Main),
                t0 + UI_HEALTH_COOLDOWN_MS + 2_000 + idx as u64 * 1_000
            ),
            UiHealthOutcome::Reported
        );
    }

    // 7th emission within 1 hour on a fresh third session hits the per-process cap (6/hr).
    let g3 =
        SessionGuard::begin_in_isolated(&tmp.0, sample_info(plugin_id), None, Arc::clone(&limiter));
    let h3 = g3.handle();
    assert_eq!(
        h3.record_ui_health_at(
            make(
                UiHealthDetector::PopupOrModalUnreachable,
                "offscreen",
                UiWindowRole::Popup
            ),
            t0 + UI_HEALTH_SESSION_WINDOW_MS
        ),
        UiHealthOutcome::SuppressedCap,
        "process cap (6/hr) must block even a brand-new session"
    );

    // Even though h1's 30-minute session window has expired at t0 + 30 min, the 6/hr process
    // cap still blocks h1 until t0 + 1 hr.
    assert_eq!(
        h1.record_ui_health_at(
            make(
                UiHealthDetector::PipelineOrReplayFailure,
                "replay_err",
                UiWindowRole::Main
            ),
            t0 + UI_HEALTH_SESSION_WINDOW_MS + 5_000
        ),
        UiHealthOutcome::SuppressedCap
    );

    // At t0 + 1 hr, the earliest process emission expires -> h1 can report again.
    assert_eq!(
        h1.record_ui_health_at(
            make(
                UiHealthDetector::PipelineOrReplayFailure,
                "replay_err",
                UiWindowRole::Main
            ),
            t0 + UI_HEALTH_PROCESS_WINDOW_MS
        ),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_queue_rejected_preserves_latches_and_reserves_crash_capacity() {
    use super::writer::{AsyncDiagWriter, DiagIoJob, SubmitOutcome};
    use super::{
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiWindowRole,
    };
    use std::sync::Condvar;
    use std::time::Duration;

    let _global = read_global_state();
    let tmp = TempDir::new("ui-health-queue");
    let plugin_id = "com.example.uihealth.queue";

    // Deterministic blocking gate inside a 4-slot writer:
    // 75% threshold = 3 queued slots, reserving the 4th slot (25%) for crash/hang reports.
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let executed_kinds = Arc::new(Mutex::new(Vec::<ReportKind>::new()));

    let gate_worker = Arc::clone(&gate);
    let kinds_worker = Arc::clone(&executed_kinds);
    let writer = Arc::new(AsyncDiagWriter::new_with_executor(4, move |job| {
        if let DiagIoJob::WriteReport { report, .. } = job {
            kinds_worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(report.kind);
        } else if let DiagIoJob::WriteSentinel { .. } = job {
            let (lock, cv) = &*gate_worker;
            let mut state = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.0 = true;
            cv.notify_all();
            while !state.1 {
                state = cv
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }));

    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(
        &tmp.0,
        sample_info(plugin_id),
        Some(Arc::clone(&writer)),
        limiter,
    );
    let handle = guard.handle();

    // 1. Submit one sentinel job to park the worker thread deterministically (zero sleep).
    assert_eq!(
        writer.submit(DiagIoJob::WriteSentinel {
            base_dir: tmp.0.clone(),
            path: tmp.0.join("block-0.json"),
            body: b"{}".to_vec(),
            host_process: "Reaper".to_owned(),
            allow_test_harness: true,
        }),
        SubmitOutcome::Enqueued
    );
    {
        let (lock, cv) = &*gate;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.0 {
            state = cv
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    // 2. Fill 3 of 4 queued slots (75% full) with distinct sentinel writes.
    for idx in 1..=3 {
        assert_eq!(
            writer.submit(DiagIoJob::WriteSentinel {
                base_dir: tmp.0.clone(),
                path: tmp.0.join(format!("queued-{idx}.json")),
                body: b"{}".to_vec(),
                host_process: "Reaper".to_owned(),
                allow_test_harness: true,
            }),
            SubmitOutcome::Enqueued
        );
    }

    // 3. Queue is at 75% (3/4): UiHealth MUST be rejected without consuming cooldown/caps.
    let rec = UiHealthRecord {
        detector: UiHealthDetector::GlyphAtlasEmptyWhileTextPresent,
        reason: "empty_atlas".to_owned(),
        stage: "ui.health.text".to_owned(),
        evidence_class: "glyph_missing".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    let t0 = 60_000_000u64;
    assert_eq!(
        handle.record_ui_health_at(rec.clone(), t0),
        UiHealthOutcome::QueueRejected
    );

    // 4. Crash/hang report MUST still enqueue cleanly into the reserved 4th slot (25%).
    let mut hang_report = handle.snapshot();
    hang_report.kind = ReportKind::Hang;
    hang_report.report_id = "hang-60000000-1-1-1".to_owned();
    assert_eq!(
        writer.submit(DiagIoJob::WriteReport {
            base_dir: tmp.0.clone(),
            dir: tmp.0.join(plugin_id),
            path: tmp.0.join(plugin_id).join("hang-60000000-1-1-1.json"),
            body: hang_report.to_json().into_bytes(),
            report: Box::new(hang_report),
            allow_test_harness: true,
            consent_epoch: 0,
        }),
        SubmitOutcome::Enqueued,
        "hang/crash reports must still enqueue into reserved capacity when UiHealth is rejected"
    );

    // 5. Release worker gate and flush: hang report ran, rejected UiHealth never ran.
    {
        let (lock, cv) = &*gate;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1 = true;
        cv.notify_all();
    }
    assert!(writer.flush(Duration::from_secs(2)));
    {
        let ran = executed_kinds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(*ran, vec![ReportKind::Hang]);
    }

    // 6. Now that the queue is drained, submitting the exact same UiHealthRecord succeeds
    // immediately (proving QueueRejected did NOT consume cooldown or session/process caps).
    assert_eq!(
        handle.record_ui_health_at(rec, t0 + 1),
        UiHealthOutcome::Reported
    );
    assert!(writer.flush(Duration::from_secs(2)));
    {
        let ran = executed_kinds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(*ran, vec![ReportKind::Hang, ReportKind::UiHealth]);
    }

    assert!(writer.shutdown(Duration::from_secs(2)));
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_strict_token_stage_clamp_and_metadata_projection() {
    use super::{
        MAX_UI_HEALTH_SUPPRESSED_COUNT, UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter,
        UiHealthRecord, UiSurfaceRoute, UiWindowRole, sanitize_ui_health_stage,
        sanitize_ui_health_token,
    };

    let _global = read_global_state();

    // Direct unit checks on closed token & stage validators.
    for bad_token in [
        "secret.wav",
        "secret.example",
        "9bad",
        "bad-token",
        "",
        "Upper",
    ] {
        assert_eq!(
            sanitize_ui_health_token(bad_token),
            "unspecified",
            "token {bad_token:?} must be rejected"
        );
    }
    assert_eq!(
        sanitize_ui_health_token("dead_click_no_ack"),
        "dead_click_no_ack"
    );

    for bad_stage in [
        "delivery",
        "ui.health.",
        "ui.health..bad",
        "ui.health.secret/path",
        "ui.health.alice@secret.example",
        "",
    ] {
        assert_eq!(
            sanitize_ui_health_stage(bad_stage),
            "ui.health.unspecified",
            "stage {bad_stage:?} must be rejected"
        );
    }
    assert_eq!(
        sanitize_ui_health_stage("ui.health.input.hit-test"),
        "ui.health.input.hit-test"
    );

    let tmp = TempDir::new("ui-health-j01-j03");
    let plugin_id = "com.example.uihealth.strict";
    let mut info = sample_info(plugin_id);
    info.host_name = "Host relative/secret.wav ftp://secret.example/file".to_owned();
    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(&tmp.0, info, None, limiter);
    let handle = guard.handle();

    // Inject arbitrary/canary values into GPU backend, adapter, swapchain_mode, pacer_mode.
    handle.record_gpu_info(
        "WeirdPrivateBackend/alice",
        "GPU relative/secret.wav ftp://secret.example/file MTR-1111-2222-3333",
        "driver 1.0",
    );
    handle.record_display_info("alice@secret.example", 60, 100);
    handle.record_pacer_mode("alice@secret.example");

    let dirty = UiHealthRecord {
        detector: UiHealthDetector::DeadClick,
        reason: "secret.wav".to_owned(),
        stage: "delivery".to_owned(),
        evidence_class: "secret.example".to_owned(),
        window_role: UiWindowRole::Main,
        route: UiSurfaceRoute::Embedded,
        suppressed_count: u32::MAX,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(dirty, 70_000_000),
        UiHealthOutcome::Reported
    );

    let dirty2 = UiHealthRecord {
        detector: UiHealthDetector::TextEditLost,
        reason: "9bad".to_owned(),
        stage: "ui.health..bad".to_owned(),
        evidence_class: "bad-token".to_owned(),
        window_role: UiWindowRole::Settings,
        route: UiSurfaceRoute::NativeChild,
        suppressed_count: MAX_UI_HEALTH_SUPPRESSED_COUNT + 42,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(dirty2, 70_001_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());

    let pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert_eq!(pending.len(), 2);
    for item in &pending {
        let raw = fs::read_to_string(item.path()).expect("read written file");
        let (_id, envelope) =
            super::transport::build_v2_envelope(&item.report).expect("build envelope");
        for forbidden in [
            "relative/secret.wav",
            "ftp://secret.example/file",
            "ftp://",
            "secret.wav",
            "secret.example",
            "alice",
            "9bad",
            "bad-token",
            "MTR-1111",
            "WeirdPrivateBackend",
        ] {
            assert!(
                !raw.contains(forbidden),
                "{forbidden:?} leaked in file: {raw}"
            );
            assert!(
                !envelope.contains(forbidden),
                "{forbidden:?} leaked in envelope: {envelope}"
            );
        }
        assert_eq!(item.report.gpu_backend, "unknown");
        assert_eq!(item.report.swapchain_mode, "unknown");
        assert_eq!(item.report.pacer_mode, "unknown");
        let uh = item.report.ui_health.as_ref().expect("ui_health_v1");
        assert_eq!(uh.reason, "unspecified");
        assert_eq!(uh.stage, "ui.health.unspecified");
        assert_eq!(uh.evidence_class, "unspecified");
        assert_eq!(uh.suppressed_count, MAX_UI_HEALTH_SUPPRESSED_COUNT);
    }

    // Deserializing JSON with an out-of-range suppressed_count also clamps to 1_000_000_000.
    let oversized_json = pending[0]
        .report
        .to_json()
        .replace("1000000000", "2000000000");
    let reparsed = DiagnosticsReport::from_json(oversized_json.as_bytes()).expect("reparse");
    assert_eq!(
        reparsed
            .ui_health
            .as_ref()
            .expect("ui_health")
            .suppressed_count,
        MAX_UI_HEALTH_SUPPRESSED_COUNT
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_in_flight_opt_out_and_rapid_re_opt_in_revokes_write_and_upload() {
    use super::writer::{AsyncDiagWriter, DiagIoJob};
    use super::{
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiWindowRole,
        transport,
    };
    use std::sync::Condvar;
    use std::time::Duration;

    let _global = write_global_state();
    let _clear = ClearHandlerGuard;
    let handler_hits = Arc::new(AtomicU64::new(0));
    let hits_cb = Arc::clone(&handler_hits);
    install_report_handler(move |_| {
        hits_cb.fetch_add(1, Ordering::SeqCst);
    });

    let tmp = TempDir::new("ui-health-inflight-revoke");
    let plugin_id = "com.example.uihealth.inflight";

    // Gate parks the writer thread AFTER popping the UiHealth job (simulating in-flight work)
    // and then runs the real default writer executor once unblocked.
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let gate_worker = Arc::clone(&gate);
    let writer = Arc::new(AsyncDiagWriter::new_with_executor(4, move |job| {
        if let DiagIoJob::WriteReport { ref report, .. } = job
            && report.kind == ReportKind::UiHealth
        {
            let (lock, cv) = &*gate_worker;
            let mut state = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.0 = true;
            cv.notify_all();
            while !state.1 {
                state = cv
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        super::writer::execute_default_job(job);
    }));

    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(
        &tmp.0,
        sample_info(plugin_id),
        Some(Arc::clone(&writer)),
        limiter,
    );
    let handle = guard.handle();

    let t0 = 80_000_000u64;
    let rec = UiHealthRecord {
        detector: UiHealthDetector::DeadClick,
        reason: "in_flight_test".to_owned(),
        stage: "ui.health.input".to_owned(),
        evidence_class: "click_no_ack".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    let epoch_before = transport::ui_health_consent_epoch();
    assert_eq!(
        handle.record_ui_health_at(rec, t0),
        UiHealthOutcome::Reported
    );

    // Wait deterministically until the worker thread has popped the UiHealth job in flight.
    {
        let (lock, cv) = &*gate;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.0 {
            state = cv
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    // Perform rapid opt-out -> re-opt-in while the job is in flight on the writer thread.
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, false, t0 + 100).expect("opt out");
    assert!(transport::ui_health_consent_epoch() > epoch_before);
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, true, t0 + 200).expect("re-opt-in");

    // Release the worker thread; it must observe the revoked consent_epoch & watermark and
    // refuse to persist or dispatch the pre-opt-out report.
    {
        let (lock, cv) = &*gate;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1 = true;
        cv.notify_all();
    }
    assert!(writer.flush(Duration::from_secs(2)));
    assert!(writer.shutdown(Duration::from_secs(2)));

    assert!(
        take_pending_crash_reports_in(&tmp.0, plugin_id).is_empty(),
        "in-flight pre-opt-out UiHealth job must never be written after rapid opt-out -> re-opt-in"
    );

    // Direct live-dispatch check: even if a pre-opt-out report reached dispatch_live_report_inner
    // after re-opt-in with its old consent_epoch, it must be discarded and never invoke the handler.
    let mut stale_report = handle.snapshot();
    stale_report.kind = ReportKind::UiHealth;
    stale_report.detected_at_ms = t0;
    let stale_path = tmp.0.join(plugin_id).join("ui-health-stale-live.json");
    fs::write(&stale_path, stale_report.to_json()).expect("write stale live report");
    super::dispatch_live_report_inner(&tmp.0, &stale_path, &stale_report, true, true, epoch_before);
    assert_eq!(
        handler_hits.load(Ordering::SeqCst),
        0,
        "revoked consent_epoch must prevent live dispatch even after re-opt-in"
    );
    assert!(
        !stale_path.exists(),
        "revoked live UiHealth report file must be deleted"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_full_queue_evicts_ui_health_for_crash_report() {
    use super::writer::{AsyncDiagWriter, DiagIoJob, SubmitOutcome};
    use super::{UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord};
    use std::sync::Condvar;
    use std::time::Duration;

    let _global = read_global_state();
    let tmp = TempDir::new("ui-health-evict");
    let plugin_id = "com.example.uihealth.evict";

    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let executed_kinds = Arc::new(Mutex::new(Vec::<ReportKind>::new()));

    let gate_worker = Arc::clone(&gate);
    let kinds_worker = Arc::clone(&executed_kinds);
    let writer = Arc::new(AsyncDiagWriter::new_with_executor(
        4,
        move |job| match job {
            DiagIoJob::WriteSentinel { .. } => {
                let (lock, cv) = &*gate_worker;
                let mut state = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.0 = true;
                cv.notify_all();
                while !state.1 {
                    state = cv
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
            DiagIoJob::WriteReport { report, .. } => {
                kinds_worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(report.kind);
            }
            DiagIoJob::RemoveSentinel { .. } => {}
        },
    ));

    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(
        &tmp.0,
        sample_info(plugin_id),
        Some(Arc::clone(&writer)),
        limiter,
    );
    let handle = guard.handle();

    // 1. Park worker thread deterministically.
    assert_eq!(
        writer.submit(DiagIoJob::WriteSentinel {
            base_dir: tmp.0.clone(),
            path: tmp.0.join("park.json"),
            body: b"{}".to_vec(),
            host_process: "Reaper".to_owned(),
            allow_test_harness: true,
        }),
        SubmitOutcome::Enqueued
    );
    {
        let (lock, cv) = &*gate;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.0 {
            state = cv
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    // 2. Fill 3 slots (75%) with UiHealth reports and the 4th slot (100%) with an Error report.
    let t0 = 90_000_000u64;
    for (idx, det) in [
        UiHealthDetector::DeadClick,
        UiHealthDetector::TextEditLost,
        UiHealthDetector::MainThreadFrameStall,
    ]
    .into_iter()
    .enumerate()
    {
        let rec = UiHealthRecord {
            detector: det,
            reason: "queue_fill".to_owned(),
            stage: "ui.health.delivery".to_owned(),
            evidence_class: "evict_test".to_owned(),
            ..UiHealthRecord::default()
        };
        assert_eq!(
            handle.record_ui_health_at(rec, t0 + idx as u64 * 1_000),
            UiHealthOutcome::Reported
        );
    }

    let mut err_report = handle.snapshot();
    err_report.kind = ReportKind::Error;
    err_report.report_id = "error-90000000-1-1-1".to_owned();
    assert_eq!(
        writer.submit(DiagIoJob::WriteReport {
            base_dir: tmp.0.clone(),
            dir: tmp.0.join(plugin_id),
            path: tmp.0.join(plugin_id).join("error-90000000-1-1-1.json"),
            body: err_report.to_json().into_bytes(),
            report: Box::new(err_report),
            allow_test_harness: true,
            consent_epoch: 0,
        }),
        SubmitOutcome::Enqueued
    );

    // 3. Queue is now 4/4 (100% full). Submitting a Hang report MUST evict the oldest UiHealth
    // report rather than dropping the Hang report.
    let mut hang_report = handle.snapshot();
    hang_report.kind = ReportKind::Hang;
    hang_report.report_id = "hang-90000000-1-1-2".to_owned();
    assert_eq!(
        writer.submit(DiagIoJob::WriteReport {
            base_dir: tmp.0.clone(),
            dir: tmp.0.join(plugin_id),
            path: tmp.0.join(plugin_id).join("hang-90000000-1-1-2.json"),
            body: hang_report.to_json().into_bytes(),
            report: Box::new(hang_report),
            allow_test_harness: true,
            consent_epoch: 0,
        }),
        SubmitOutcome::Enqueued,
        "full queue containing UiHealth must evict UiHealth to accept fatal/hang reports"
    );
    assert_eq!(writer.stats().dropped, 1);

    {
        let (lock, cv) = &*gate;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1 = true;
        cv.notify_all();
    }
    assert!(writer.flush(Duration::from_secs(2)));
    assert!(writer.shutdown(Duration::from_secs(2)));

    let ran = executed_kinds
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        *ran,
        vec![
            ReportKind::UiHealth,
            ReportKind::UiHealth,
            ReportKind::Error,
            ReportKind::Hang,
        ]
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_surviving_file_after_opt_out_never_dispatched_after_re_opt_in() {
    use super::{
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiWindowRole,
        transport,
    };

    let _global = write_global_state();
    let _clear = ClearHandlerGuard;
    let dispatched_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let ids_cb = Arc::clone(&dispatched_ids);
    install_report_handler(move |item| {
        ids_cb
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(item.report.report_id.clone());
    });

    let tmp = TempDir::new("ui-health-surviving");
    let plugin_id = "com.example.uihealth.surviving";
    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(&tmp.0, sample_info(plugin_id), None, limiter);
    let handle = guard.handle();

    let t0 = 95_000_000u64;
    let rec = UiHealthRecord {
        detector: UiHealthDetector::StuckZeroOrTinyViewport,
        reason: "zero_size".to_owned(),
        stage: "ui.health.surface".to_owned(),
        evidence_class: "viewport_zero".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(rec, t0),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());

    // Snapshot the written file on disk so we can simulate an unremovable surviving file
    // (e.g. locked file on Windows or permission error during purge).
    let plugin_dir = tmp.0.join(plugin_id);
    let surviving_path = fs::read_dir(&plugin_dir)
        .expect("read plugin dir")
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("ui-health-"))
        })
        .expect("initial ui-health file on disk");
    let surviving_bytes = fs::read(&surviving_path).expect("read initial ui-health file");

    // 1. User opts out at t0 + 1_000 (watermark persisted in config.json).
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, false, t0 + 1_000).expect("opt out");

    // 2. Simulate the pre-opt-out file surviving purge on disk (fs::remove_file failed).
    fs::write(&surviving_path, &surviving_bytes).expect("restore surviving pre-opt-out file");

    // 3. User re-opts in at t0 + 2_000, AND clear in-memory watermark to simulate process restart.
    transport::try_set_auto_upload_enabled_at_in(&tmp.0, true, t0 + 2_000).expect("re-opt-in");
    transport::clear_in_memory_opt_out_watermark_in(&tmp.0);

    // 4. Pending pickup & dispatch MUST refuse to pick up or upload the surviving file.
    assert_eq!(
        dispatch_pending_crash_reports_in(&tmp.0, plugin_id),
        0,
        "surviving pre-opt-out ui-health file must never be dispatched after re-opt-in"
    );
    assert!(
        dispatched_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    // 5. A genuinely new post-re-opt-in UiHealth report (> watermark) IS dispatched cleanly.
    let rec_new = UiHealthRecord {
        detector: UiHealthDetector::SilentBlankOrMonochromeFrame,
        reason: "post_reopt_in".to_owned(),
        stage: "ui.health.present".to_owned(),
        evidence_class: "blank_frame".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    assert_eq!(
        handle.record_ui_health_at(rec_new, t0 + 3_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());
    assert_eq!(dispatch_pending_crash_reports_in(&tmp.0, plugin_id), 1);
    assert_eq!(
        dispatched_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/threads (miri isolation)")]
fn ui_health_v1_post_envelope_opt_out_aborts_detached_upload() {
    use super::{
        UiHealthDetector, UiHealthOutcome, UiHealthProcessLimiter, UiHealthRecord, UiWindowRole,
        transport,
    };

    let _global = write_global_state();
    let tmp = TempDir::new("ui-health-post-env-revoke");
    let plugin_id = "com.example.uihealth.postenv";
    let limiter = Arc::new(Mutex::new(UiHealthProcessLimiter::default()));
    let guard = SessionGuard::begin_in_isolated(&tmp.0, sample_info(plugin_id), None, limiter);
    let handle = guard.handle();

    let t0 = 98_000_000u64;
    let rec = UiHealthRecord {
        detector: UiHealthDetector::DeadClick,
        reason: "post_env_check".to_owned(),
        stage: "ui.health.input".to_owned(),
        evidence_class: "click_no_ack".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    let epoch_before = transport::ui_health_consent_epoch();
    assert_eq!(
        handle.record_ui_health_at(rec, t0),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());

    let mut pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert_eq!(pending.len(), 1);
    let item = pending.pop().expect("pending ui-health report");
    let report_path = item.path().to_path_buf();
    assert!(report_path.exists());

    // Opt out (and even rapidly re-opt-in) AFTER envelope build, immediately before
    // transport dispatch: upload MUST be aborted with zero transport calls and file discarded.
    let send_calls = AtomicU64::new(0);
    let base_dir = tmp.0.clone();
    let sent = super::upload_pending_report_item(
        &tmp.0,
        item,
        true,
        epoch_before,
        || {
            transport::try_set_auto_upload_enabled_at_in(&base_dir, false, t0 + 100)
                .expect("opt out after envelope build");
            transport::try_set_auto_upload_enabled_at_in(&base_dir, true, t0 + 200)
                .expect("rapid re-opt-in before send");
        },
        |_body, _id| {
            send_calls.fetch_add(1, Ordering::SeqCst);
            Delivery::Confirmed
        },
    );
    assert_eq!(
        sent,
        Delivery::Refused,
        "opt-out after envelope construction must abort detached upload"
    );
    assert_eq!(
        send_calls.load(Ordering::SeqCst),
        0,
        "aborted detached upload must invoke transport zero times"
    );
    assert!(
        !report_path.exists(),
        "aborted pre-opt-out report must be discarded from disk"
    );

    // Positive control: a fresh post-re-opt-in report with matching epoch uploads cleanly.
    let rec_fresh = UiHealthRecord {
        detector: UiHealthDetector::MainThreadFrameStall,
        reason: "post_reopt_upload".to_owned(),
        stage: "ui.health.frame".to_owned(),
        evidence_class: "stall_detected".to_owned(),
        window_role: UiWindowRole::Main,
        ..UiHealthRecord::default()
    };
    let epoch_after = transport::ui_health_consent_epoch();
    assert_eq!(
        handle.record_ui_health_at(rec_fresh, t0 + 1_000),
        UiHealthOutcome::Reported
    );
    assert!(super::flush_diagnostics());
    let fresh_item = take_pending_crash_reports_in(&tmp.0, plugin_id)
        .pop()
        .expect("fresh pending report");
    let sent_fresh = super::upload_pending_report_item(
        &tmp.0,
        fresh_item,
        true,
        epoch_after,
        || {},
        |_body, _id| {
            send_calls.fetch_add(1, Ordering::SeqCst);
            Delivery::Confirmed
        },
    );
    assert_eq!(sent_fresh, Delivery::Confirmed);
    assert_eq!(send_calls.load(Ordering::SeqCst), 1);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn unrecovered_hang_promotes_sentinel_to_freeze_or_crash() {
    let _global = read_global_state();
    let tmp = TempDir::new("hang-unrecovered");
    let plugin_id = "com.example.hang.unrecovered";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();

    guard.milestone(Milestone::EditorOpenEnter, "au");
    guard.milestone(Milestone::FirstFrameSubmitted, "frame-1");
    super::record_hang(
        &handle,
        "ui.frame",
        Some("gpu.pso_create"),
        5_022,
        &[16, 17],
        &[],
    );
    assert!(super::flush_diagnostics());

    // Simulate a process that died while the hang was still active (no recovery recorded).
    let mut dead = handle.snapshot();
    assert_eq!(dead.last_milestone, "hang:ui.frame:gpu.pso_create");
    assert_eq!(dead.recovered_after_ms, None);
    dead.process_start_id ^= 0xDEAD_BEEF;
    let dir = tmp.0.join(plugin_id);
    let sentinel = dir.join(format!("active-{}-901.json", dead.pid));
    fs::write(&sentinel, dead.to_json()).expect("write dead sentinel");

    // Cleanly drop live guard before scanning the simulated dead sentinel.
    drop(guard);
    assert!(super::flush_diagnostics());

    let promoted: Vec<_> = take_pending_crash_reports_in(&tmp.0, plugin_id)
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::FreezeOrCrash)
        .collect();
    assert_eq!(
        promoted.len(),
        1,
        "genuine unrecovered hang must promote to freeze_or_crash"
    );
    assert_eq!(
        promoted[0].report.last_milestone,
        "hang:ui.frame:gpu.pso_create"
    );
    assert_eq!(promoted[0].report.recovered_after_ms, None);
    assert!(!sentinel.exists());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn recovered_hang_clears_active_hang_milestone_and_clean_exit_has_no_false_freeze_or_crash() {
    let _global = read_global_state();
    let tmp = TempDir::new("hang-recovered-clean");
    let plugin_id = "com.example.hang.recovered.clean";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();

    guard.milestone(Milestone::EditorOpenEnter, "au");
    guard.milestone(Milestone::FirstFrameSubmitted, "frame-1");
    super::record_hang(
        &handle,
        "ui.frame",
        Some("gpu.pso_create"),
        5_022,
        &[16, 17],
        &[],
    );

    // An unrelated stage recovery must NOT clear the active `ui.frame` hang milestone.
    super::record_hang_recovery(&handle, "audio.process", 2_000);
    assert_eq!(
        handle.snapshot().last_milestone,
        "hang:ui.frame:gpu.pso_create"
    );

    // Matching stage recovery clears the active hang milestone while preserving stall history.
    super::record_hang_recovery(&handle, "ui.frame", 16_577);
    assert!(super::flush_diagnostics());

    let snap = handle.snapshot();
    assert_eq!(snap.last_milestone, "hang_recovered:ui.frame");
    assert_eq!(snap.recovered_after_ms, Some(16_577));
    assert!(
        snap.breadcrumbs
            .iter()
            .any(|b| b.milestone == "hang:ui.frame:gpu.pso_create"),
        "historical hang breadcrumb must be preserved"
    );
    assert!(
        snap.breadcrumbs
            .iter()
            .any(|b| b.milestone == "hang_recovered:ui.frame"
                && b.detail.contains("recovered_after_ms=16577")),
        "hang recovery breadcrumb must be preserved"
    );

    // Sentinel persisted on disk must also reflect the cleared active-hang milestone.
    let sentinel_bytes = fs::read(guard.sentinel_path()).expect("read active sentinel");
    let persisted = DiagnosticsReport::from_json(&sentinel_bytes).expect("parse sentinel");
    assert_eq!(persisted.last_milestone, "hang_recovered:ui.frame");
    assert_eq!(persisted.recovered_after_ms, Some(16_577));

    // Even if a dead-PID sentinel captured right after recovery remained on disk (or a legacy
    // sentinel still had `last_milestone = hang:ui.frame:gpu.pso_create` with a later matching
    // `hang_recovered:ui.frame` breadcrumb), promotion must NOT emit a false `freeze_or_crash`.
    let dir = tmp.0.join(plugin_id);
    let mut dead_recovered = persisted.clone();
    dead_recovered.process_start_id ^= 0xDEAD_BEEF;
    let recovered_sentinel = dir.join(format!("active-{}-902.json", dead_recovered.pid));
    fs::write(&recovered_sentinel, dead_recovered.to_json()).expect("write recovered sentinel");

    let mut legacy_recovered = dead_recovered;
    legacy_recovered.last_milestone = "hang:ui.frame:gpu.pso_create".to_owned();
    let legacy_sentinel = dir.join(format!("active-{}-903.json", legacy_recovered.pid));
    fs::write(&legacy_sentinel, legacy_recovered.to_json()).expect("write legacy sentinel");

    // Clean exit removes the live sentinel.
    guard.milestone(Milestone::FirstFramePresentOk, "shown");
    drop(guard);
    assert!(super::flush_diagnostics());

    let pending = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert!(
        pending
            .iter()
            .all(|p| p.report.kind != ReportKind::FreezeOrCrash),
        "recovered hang followed by clean exit must never emit freeze_or_crash: {pending:?}"
    );
    assert!(
        pending.iter().any(|p| p.report.kind == ReportKind::Hang),
        "live hang report from the stall itself must still be preserved"
    );
    assert!(!recovered_sentinel.exists());
    assert!(!legacy_sentinel.exists());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn recovered_hang_then_later_unrelated_unclean_exit_classifies_independently_with_history() {
    let _global = read_global_state();
    let tmp = TempDir::new("hang-recovered-unclean");
    let plugin_id = "com.example.hang.recovered.unclean";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();

    guard.milestone(Milestone::EditorOpenEnter, "au");
    guard.milestone(Milestone::FirstFrameSubmitted, "frame-1");
    super::record_hang(
        &handle,
        "ui.frame",
        Some("gpu.pso_create"),
        5_022,
        &[16, 17],
        &[],
    );
    super::record_hang_recovery(&handle, "ui.frame", 16_577);
    guard.milestone(Milestone::FirstFramePresentOk, "shown");

    // Later unrelated activity enters audio processing, then the host exits uncleanly without
    // any native crash, panic, or new hang.
    guard.milestone(Milestone::AudioProcessEnter, "au");
    assert!(super::flush_diagnostics());

    let mut dead = handle.snapshot();
    assert_eq!(dead.last_milestone, Milestone::AudioProcessEnter.as_str());
    dead.process_start_id ^= 0xDEAD_BEEF;
    let dir = tmp.0.join(plugin_id);
    let sentinel = dir.join(format!("active-{}-904.json", dead.pid));
    fs::write(&sentinel, dead.to_json()).expect("write dead sentinel");

    drop(guard);
    assert!(super::flush_diagnostics());

    let promoted: Vec<_> = take_pending_crash_reports_in(&tmp.0, plugin_id)
        .into_iter()
        .filter(|p| p.report.kind != ReportKind::Hang)
        .collect();
    assert_eq!(
        promoted.len(),
        1,
        "unrelated unclean exit after hang recovery must produce one promoted report"
    );
    assert_eq!(
        promoted[0].report.kind,
        ReportKind::UncleanExit,
        "later unrelated unclean exit must not be promoted into freeze_or_crash"
    );
    assert_eq!(
        promoted[0].report.last_milestone,
        Milestone::AudioProcessEnter.as_str()
    );
    assert_eq!(promoted[0].report.recovered_after_ms, Some(16_577));
    assert!(
        promoted[0]
            .report
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "hang:ui.frame:gpu.pso_create"),
        "stall breadcrumb must be preserved in later unclean exit report"
    );
    assert!(
        promoted[0]
            .report
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "hang_recovered:ui.frame"),
        "recovery breadcrumb must be preserved in later unclean exit report"
    );
    assert!(!sentinel.exists());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn record_breadcrumb_redacts_detail_without_mutating_last_milestone() {
    let _global = read_global_state();
    let tmp = TempDir::new("diag-crumb");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.crumb"));
    let handle = guard.handle();

    with_active_session(&handle, || {
        super::record_breadcrumb(
            "au.view_factory.enter",
            "preferred=800x600 path=/Users/alice/secret.txt",
        );
    });

    let snap = handle.snapshot();
    assert_eq!(snap.last_milestone, Milestone::PluginCreate.as_str());
    let crumb = snap.breadcrumbs.last().expect("breadcrumb recorded");
    assert_eq!(crumb.milestone, "au.view_factory.enter");
    assert!(crumb.detail.contains("preferred=800x600"));
    assert!(
        !crumb.detail.contains("alice"),
        "breadcrumb detail must redact paths: {}",
        crumb.detail
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn overlapping_hangs_recover_b_keeps_a_active_and_recover_both_clears_cleanly() {
    let _global = read_global_state();
    let tmp = TempDir::new("hang-overlapping");
    let plugin_id = "com.example.hang.overlapping";
    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let handle = guard.handle();

    guard.milestone(Milestone::EditorOpenEnter, "au");
    guard.milestone(Milestone::FirstFrameSubmitted, "frame-1");

    // Hang A, then Hang B, then recover B -> A is still unresolved!
    super::record_hang(
        &handle,
        "ui.frame",
        Some("gpu.pso_create"),
        5_022,
        &[16, 17],
        &[],
    );
    super::record_hang(&handle, "audio.process", None, 2_100, &[], &[]);
    assert_eq!(handle.snapshot().last_milestone, "hang:audio.process");

    super::record_hang_recovery(&handle, "audio.process", 2_500);
    assert!(super::flush_diagnostics());

    let after_recover_b = handle.snapshot();
    assert_eq!(
        after_recover_b.last_milestone, "hang:ui.frame:gpu.pso_create",
        "recovering hang B while hang A is unresolved must restore hang A as active milestone"
    );

    // Simulating a dead process right here must still classify unresolved hang A as freeze_or_crash.
    let dir = tmp.0.join(plugin_id);
    let mut dead_a_active = after_recover_b.clone();
    dead_a_active.process_start_id ^= 0xDEAD_BEEF;
    let sentinel_a = dir.join(format!("active-{}-910.json", dead_a_active.pid));
    fs::write(&sentinel_a, dead_a_active.to_json()).expect("write sentinel with unresolved A");

    let promoted_a: Vec<_> = take_pending_crash_reports_in(&tmp.0, plugin_id)
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::FreezeOrCrash)
        .collect();
    assert_eq!(
        promoted_a.len(),
        1,
        "unresolved hang A must still promote to freeze_or_crash after hang B recovered"
    );
    assert_eq!(
        promoted_a[0].report.last_milestone,
        "hang:ui.frame:gpu.pso_create"
    );
    assert!(!sentinel_a.exists());

    // Now recover A as well -> zero active hangs remain -> sentinel clears to hang_recovered:ui.frame.
    super::record_hang_recovery(&handle, "ui.frame", 16_577);
    assert!(super::flush_diagnostics());
    let after_recover_both = handle.snapshot();
    assert_eq!(after_recover_both.last_milestone, "hang_recovered:ui.frame");

    let mut dead_both_recovered = after_recover_both;
    dead_both_recovered.process_start_id ^= 0xDEAD_BEEF;
    let sentinel_clean = dir.join(format!("active-{}-911.json", dead_both_recovered.pid));
    fs::write(&sentinel_clean, dead_both_recovered.to_json())
        .expect("write sentinel with both hangs recovered");

    guard.milestone(Milestone::FirstFramePresentOk, "shown");
    drop(guard);
    assert!(super::flush_diagnostics());

    let promoted_after_both: Vec<_> = take_pending_crash_reports_in(&tmp.0, plugin_id)
        .into_iter()
        .filter(|p| p.report.kind == ReportKind::FreezeOrCrash)
        .collect();
    assert!(
        promoted_after_both.is_empty(),
        "recovering both hangs must leave zero freeze_or_crash reports: {promoted_after_both:?}"
    );
    assert!(!sentinel_clean.exists());
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn persisted_hang_recovered_b_sentinel_still_promotes_unresolved_hang_a_and_ignores_all_recovered()
{
    let _global = read_global_state();
    let tmp = TempDir::new("hang-persisted-fallback");
    let plugin_id = "com.example.hang.persisted.fallback";
    let dir = tmp.0.join(plugin_id);
    fs::create_dir_all(&dir).expect("create plugin diag dir");

    let guard = SessionGuard::begin_in(&tmp.0, sample_info(plugin_id));
    let mut base = guard.handle().snapshot();
    drop(guard);
    assert!(super::flush_diagnostics());
    base.process_start_id ^= 0xDEAD_BEEF;

    // Persisted sentinel whose last milestone is `hang_recovered:B` while breadcrumbs are
    // `[hang:A, hang:B, hang_recovered:B]` -> hang A is still unresolved and must promote.
    let mut unresolved_a = base.clone();
    unresolved_a.last_milestone = "hang_recovered:audio.process".to_owned();
    unresolved_a.breadcrumbs = vec![
        super::Breadcrumb {
            ts_ms: base.started_at_ms + 1_000,
            milestone: "hang:ui.frame:gpu.pso_create".to_owned(),
            detail: "stalled_ms=5022".to_owned(),
        },
        super::Breadcrumb {
            ts_ms: base.started_at_ms + 2_000,
            milestone: "hang:audio.process".to_owned(),
            detail: "stalled_ms=2100".to_owned(),
        },
        super::Breadcrumb {
            ts_ms: base.started_at_ms + 2_500,
            milestone: "hang_recovered:audio.process".to_owned(),
            detail: "recovered_after_ms=2500".to_owned(),
        },
    ];
    let unresolved_sentinel = dir.join(format!("active-{}-920.json", unresolved_a.pid));
    fs::write(&unresolved_sentinel, unresolved_a.to_json())
        .expect("write persisted unresolved-A sentinel");

    // Persisted sentinel with `last_milestone = hang_recovered:B` where every hang stage has a
    // subsequent matching recovery `[hang:A, hang:B, hang_recovered:B, hang_recovered:A]` -> clean.
    let mut all_recovered = unresolved_a;
    all_recovered.breadcrumbs.push(super::Breadcrumb {
        ts_ms: base.started_at_ms + 3_000,
        milestone: "hang_recovered:ui.frame".to_owned(),
        detail: "recovered_after_ms=16577".to_owned(),
    });
    let recovered_sentinel = dir.join(format!("active-{}-921.json", all_recovered.pid));
    fs::write(&recovered_sentinel, all_recovered.to_json())
        .expect("write persisted all-recovered sentinel");

    let promoted = take_pending_crash_reports_in(&tmp.0, plugin_id);
    assert_eq!(
        promoted.len(),
        1,
        "only the sentinel with unresolved hang A should promote: {promoted:?}"
    );
    assert_eq!(promoted[0].report.kind, ReportKind::FreezeOrCrash);
    assert_eq!(
        promoted[0].report.last_milestone,
        "hang_recovered:audio.process"
    );
    assert_eq!(promoted[0].report.breadcrumbs.len(), 3);
    assert!(!unresolved_sentinel.exists());
    assert!(!recovered_sentinel.exists());
}

#[test]
fn only_the_report_servers_own_answer_settles_a_report() {
    use super::transport::read_receipt;
    for (status, answer, expected) in [
        (200, r#"{"ok":true,"report_id":"a"}"#, Delivery::Confirmed),
        (200, r#"{"ok":true,"report_id":"b"}"#, Delivery::Unreachable),
        (200, r#"{"ok":true}"#, Delivery::Unreachable),
        (
            200,
            "<html>Sign in to this network</html>",
            Delivery::Unreachable,
        ),
        (204, "", Delivery::Unreachable),
        (422, r#"{"error":"invalid report"}"#, Delivery::Refused),
        (400, "<html>proxy</html>", Delivery::Unreachable),
        (429, r#"{"error":"slow down"}"#, Delivery::Unreachable),
        (502, r#"{"error":"issue tracker"}"#, Delivery::Later),
    ] {
        assert_eq!(
            read_receipt(status, answer.as_bytes(), "a"),
            expected,
            "{status} {answer}"
        );
    }
}

/// Any loaded plugin sends every plugin's reports, and none leaves the disk unconfirmed.
#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn saved_reports_of_every_plugin_stay_until_confirmed() {
    let _global = write_global_state();
    let tmp = TempDir::new("drain");
    let ids = ["com.example.one", "com.example.two"];
    for id in ids {
        let guard = SessionGuard::begin_in_for_host(&tmp.0, sample_info(id), "reaper");
        guard.record_panic("create", "src/lib.rs:1:1", "boom", "bt");
    }
    let drain =
        |send: &mut dyn FnMut(&[u8], &str) -> Delivery| super::delivery::drain(&tmp.0, true, send);
    let waiting = || {
        ids.iter()
            .map(|id| take_pending_crash_reports_in(&tmp.0, id).len())
            .sum::<usize>()
    };

    let mut tried = 0;
    assert!(!drain(&mut |_, _| {
        tried += 1;
        Delivery::Unreachable
    }));
    assert_eq!((tried, waiting()), (1, 2), "offline: one try, nothing lost");

    // The server fails on the first report only.
    let mut answers = [Delivery::Later, Delivery::Confirmed].into_iter();
    assert!(!drain(&mut |_, _| answers.next().expect("one try each")));
    assert_eq!(waiting(), 1, "the other plugin's report still got through");

    let candidate = tmp
        .0
        .join(ids[0])
        .join("native-crash-1-999999995-1.json.candidate");
    let mut crash = sample_report(ids[0]);
    crash.kind = ReportKind::NativeCrash;
    crash.report_id = "native-crash-1-999999995-1".to_owned();
    fs::write(&candidate, crash.to_json()).expect("write candidate");
    super::transport::set_auto_upload_enabled_in(&tmp.0, false);
    drain(&mut |_, _| panic!("sent after the user opted out"));
    assert!(candidate.exists(), "opted out: saved files are not touched");
    super::transport::set_auto_upload_enabled_in(&tmp.0, true);
    let mut settled = 0;
    assert!(drain(&mut |_, _| {
        settled += 1;
        Delivery::Refused
    }));
    assert_eq!(
        (settled, waiting()),
        (2, 0),
        "a refusal settles a report too"
    );
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn saved_reports_from_test_binaries_are_dropped_not_sent() {
    let _global = write_global_state();
    let tmp = TempDir::new("drain-fixture");
    for (id, host) in [
        ("aax-fault", "moose_aax-5e7500f5c11444c8"),
        ("com.example.real", "reaper"),
    ] {
        let guard = SessionGuard::begin_in_for_host(&tmp.0, sample_info(id), host);
        guard.record_panic("create", "src/lib.rs:1:1", "boom", "bt");
    }
    let mut sent = 0;
    assert!(super::delivery::drain(&tmp.0, true, |_, _| {
        sent += 1;
        Delivery::Confirmed
    }));
    assert_eq!(sent, 1, "only the real host's report is sent");
    assert_eq!(take_pending_crash_reports_in(&tmp.0, "aax-fault").len(), 0);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn crash_candidates_count_only_once_their_process_is_gone() {
    let tmp = TempDir::new("candidate");
    let id = "com.example.candidate";
    let dir = tmp.0.join(id);
    fs::create_dir_all(&dir).expect("plugin dir");
    let mut report = sample_report(id);
    report.kind = ReportKind::NativeCrash;
    for pid in [std::process::id(), 999_999_995] {
        report.pid = pid;
        report.report_id = format!("native-crash-1-{pid}-1");
        fs::write(
            dir.join(format!("{}.json.candidate", report.report_id)),
            report.to_json(),
        )
        .expect("write candidate");
    }
    let pending = take_pending_crash_reports_in(&tmp.0, id);
    let pids: Vec<u32> = pending.iter().map(|item| item.report.pid).collect();
    assert_eq!(pids, [999_999_995]);
}

/// The fault was handled if the same thread finishes a later call, even when the plugin closes
/// before the watchdog looks.
#[test]
#[cfg(not(miri))]
fn closing_the_plugin_withdraws_a_handled_candidate() {
    let _global = write_global_state();
    let tmp = TempDir::new("withdraw");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.withdraw"));
    let own = guard
        .inner
        .veh_crash_path
        .with_added_extension(super::veh::CANDIDATE_EXTENSION);
    let other = own.with_file_name(format!(
        "native-crash-1-{}-77777.json.candidate",
        std::process::id()
    ));
    for path in [&own, &other] {
        fs::write(path, "{}").expect("write candidate");
    }
    super::veh::mark_candidate_of_this_thread();
    drop(super::enter_host_callback_probe());
    drop(guard);
    assert!(!own.exists(), "handled, so not a crash");
    assert!(other.exists(), "another plugin's candidate in this process");
}
