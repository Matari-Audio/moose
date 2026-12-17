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
    dispatch_pending_crash_reports_in, install_report_handler, record_display_info,
    record_gpu_details, record_gpu_failure, record_gpu_info, record_milestone, record_pacer_mode,
    record_software_render, take_pending_crash_reports_in, with_active_session,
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
    assert!(
        !sentinel.exists(),
        "FirstFramePresentOk must disarm and remove the startup freeze sentinel"
    );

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

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn gpu_failure_is_persisted_deduped_and_redacted() {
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
fn software_render_is_persisted_deduped_redacted_and_roundtrips() {
    let tmp = TempDir::new("sw-render");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.swrender"));
    let handle = guard.handle();

    with_active_session(&handle, || {
        record_software_render(
            "warp_fallback",
            r"fell back to CPU at /home/alice/plugin/ui.rs for alice@example.com",
        );
        // Second call in the same process for the same plugin is rate-limited.
        record_software_render("warp_fallback", "duplicate");
    });
    guard.record_software_render("warp_fallback", "duplicate-via-guard");
    drop(guard);

    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.swrender");
    assert_eq!(
        pending.len(),
        1,
        "expected one deduped software_render report"
    );

    let sw = pending
        .iter()
        .find(|p| p.report.kind == ReportKind::SoftwareRender)
        .expect("software_render report must be picked up");
    assert!(
        sw.path()
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("software-render-")),
        "expected software-render-* filename, got {:?}",
        sw.path()
    );
    assert_eq!(sw.report.kind.as_str(), "software_render");
    assert_eq!(sw.report.last_milestone, "software_render:warp_fallback");
    let last_detail = &sw.report.breadcrumbs.last().expect("breadcrumb").detail;
    assert!(
        !last_detail.contains("alice"),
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

    // JSON round-trip preserves ReportKind::SoftwareRender and all fields identically.
    let json = sw.report.to_json();
    let parsed = DiagnosticsReport::from_json(json.as_bytes()).expect("round-trip parse");
    assert_eq!(parsed, sw.report);
}

#[test]
#[cfg_attr(miri, ignore = "requires host filesystem/PID (miri isolation)")]
fn hardware_display_and_pacer_fields_roundtrip_and_legacy_json_parses_with_defaults() {
    let tmp = TempDir::new("hw-fields");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.hwfields"));
    let handle = guard.handle();

    with_active_session(&handle, || {
        record_gpu_info("D3D11", "NVIDIA RTX 4090", "566.03");
        record_gpu_details(24_576, 32_768, 0x10DE, 0x2684);
        record_display_info("FlipDiscard", 240, 150);
        record_pacer_mode("DwmVBlank");
    });

    // Active sentinel on disk must persist all updated hardware/display/pacer fields.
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
    let tmp = TempDir::new("first-frame-disarm");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.firstframe"));
    let sentinel = guard.sentinel_path().to_path_buf();
    let handle = guard.handle();
    assert!(sentinel.exists(), "sentinel armed on plugin_create");

    with_active_session(&handle, || {
        record_milestone(Milestone::EditorOpenEnter, "vst3");
        record_milestone(Milestone::SwapchainAttachOk, "rgba8");
        assert!(sentinel.exists(), "sentinel stays armed during startup");

        record_milestone(Milestone::FirstFramePresentOk, "first-frame");
        assert!(
            !sentinel.exists(),
            "FirstFramePresentOk must disarm and remove the freeze sentinel"
        );

        // Late milestones after FirstFramePresentOk must never resurrect the sentinel.
        record_milestone(Milestone::WindowCreateOk, "late-window");
        record_milestone(Milestone::GpuDeviceOk, "late-gpu");
        record_milestone(Milestone::SwapchainAttachOk, "late-swapchain");
        record_milestone(Milestone::FirstFramePresentOk, "late-frame");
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
    assert!(sentinel.exists(), "EditorOpenEnter re-arms sentinel");
    guard.record_editor_close_ok();
    assert!(!sentinel.exists(), "editor_close_ok disarms sentinel");
    guard.milestone(Milestone::SwapchainAttachOk, "late-after-close");
    guard.milestone(Milestone::GpuDeviceOk, "late-after-close-gpu");
    assert!(
        !sentinel.exists(),
        "late milestones after record_editor_close_ok must not resurrect sentinel"
    );

    // After plugin destroy, even EditorOpenEnter cannot resurrect the sentinel.
    drop(guard);
    handle.record_milestone(Milestone::EditorOpenEnter, "late-after-destroy");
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
    let tmp = TempDir::new("gpu-chain");
    let guard = SessionGuard::begin_in(&tmp.0, sample_info("com.example.gpuchain"));
    let handle = guard.handle();

    with_active_session(&handle, || {
        record_gpu_failure("gpu.submit_failed", "device removed");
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

    // Exactly 1 pending incident is emitted for the entire cascade.
    let pending = take_pending_crash_reports_in(&tmp.0, "com.example.gpuchain");
    assert_eq!(
        pending.len(),
        1,
        "cascading GPU fallback chain must emit exactly 1 incident per plugin per process"
    );
    assert_eq!(pending[0].report.kind, ReportKind::GpuFailure);
    assert_eq!(
        pending[0].report.last_milestone,
        "gpu_failure:gpu.submit_failed"
    );

    // A separate plugin in the same process is unaffected by the first plugin's dedupe.
    let other = SessionGuard::begin_in(&tmp.0, sample_info("com.example.gpuchain.other"));
    other.record_software_render("direct_warp", "no hardware adapter");
    drop(other);
    let other_pending = take_pending_crash_reports_in(&tmp.0, "com.example.gpuchain.other");
    assert_eq!(other_pending.len(), 1);
    assert_eq!(other_pending[0].report.kind, ReportKind::SoftwareRender);
}
