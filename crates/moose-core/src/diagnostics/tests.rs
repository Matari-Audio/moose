use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::info::HostFormat;

use super::veh::{
    STATUS_ACCESS_VIOLATION, STATUS_HEAP_CORRUPTION, STATUS_ILLEGAL_INSTRUCTION,
    STATUS_STACK_OVERFLOW, VehMetadataSnapshot, belongs_to_own_module, compute_rva,
    exception_code_name, format_veh_json_into, is_fatal_exception_code,
};
use super::{
    Breadcrumb, DiagnosticsReport, MAX_BREADCRUMBS, MAX_PENDING_REPORTS, Milestone, ReportKind,
    SCHEMA_VERSION, SessionGuard, SessionInfo, capture_panic_boundary,
    dispatch_pending_crash_reports_in, install_report_handler, record_gpu_info, record_milestone,
    take_pending_crash_reports_in, with_active_session,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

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

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn clean_lifecycle_clears_sentinel_and_produces_zero_pending_reports() {
    let tmp = TempDir::new("clean");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.demo"));
    let sentinel = guard.sentinel_path().to_path_buf();
    assert!(
        sentinel.exists(),
        "active sentinel must be created on plugin_create"
    );

    let handle = guard.handle();
    with_active_session(&handle, || {
        record_milestone(Milestone::EditorOpenEnter, "embedded");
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

    guard.record_editor_close_ok();
    assert!(
        !sentinel.exists(),
        "clean editor_close_ok must clear the active sentinel"
    );

    // Re-opening the editor re-arms the sentinel; dropping the guard clears it again.
    guard.milestone(Milestone::EditorOpenEnter, "reopen");
    assert!(sentinel.exists(), "reopening editor must re-arm sentinel");
    drop(guard);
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
        format: "CLAP".to_owned(),
        host_name: "Bitwig Studio".to_owned(),
        host_process: "Bitwig Studio.exe".to_owned(),
        pid: stale_pid,
        instance_id: 7,
        os: "windows".to_owned(),
        os_version: "Windows 10.0.26100".to_owned(),
        cpu_arch: "x86_64".to_owned(),
        gpu_backend: "D3D11".to_owned(),
        gpu_adapter: "AMD Radeon RX 7900 XTX".to_owned(),
        gpu_driver_version: "24.10.1".to_owned(),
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

    // Emit more than MAX_PENDING_REPORTS panic records and verify rotation caps disk files.
    for i in 0..(MAX_PENDING_REPORTS + 5) {
        guard.record_panic("process", "src/lib.rs:42:5", &format!("panic #{i}"), "bt");
    }
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.bounded");
    assert!(
        pending.len() <= MAX_PENDING_REPORTS,
        "pending reports must be rotated to at most {MAX_PENDING_REPORTS}, got {}",
        pending.len()
    );
    assert_eq!(pending.len(), MAX_PENDING_REPORTS);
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
