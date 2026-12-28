//! Bounded, zero-dependency JSON serialization and parsing for diagnostics records.
//!
//! Avoids pulling `serde` / `serde_json` into `moose-core` while guaranteeing
//! deterministic escaping, bounded recursion depth, and fail-closed parsing on
//! corrupt or truncated sentinel files.

use std::fmt::Write as _;

use super::{
    AudioPerfSummary, Breadcrumb, DiagnosticsReport, GpuErrorRecord, MAX_BREADCRUMBS,
    MAX_UI_HEALTH_SUPPRESSED_COUNT, Milestone, NativeCrashDetail, PanicDetail, ReportKind,
    SCHEMA_VERSION, UI_HEALTH_STALL_BIN_COUNT, UiHealthDetector, UiHealthRecord,
    UiNeverVisibleRecord, UiSurfaceRoute, UiWindowRole, sanitize_ui_health_backend,
    sanitize_ui_health_mode, sanitize_ui_health_stage, sanitize_ui_health_token,
};

/// Maximum JSON document size accepted by the parser (256 KiB).
pub(crate) const MAX_JSON_BYTES: usize = 256 * 1024;
/// Maximum nesting depth permitted by the parser.
const MAX_JSON_DEPTH: usize = 8;

/// Append a JSON-escaped string body (without surrounding quotes) to `out`.
pub(crate) fn push_escaped(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn push_kv_str(out: &mut String, first: &mut bool, key: &str, value: &str) {
    if !*first {
        out.push(',');
    }
    *first = false;
    out.push('"');
    push_escaped(out, key);
    out.push_str("\":\"");
    push_escaped(out, value);
    out.push('"');
}

fn push_kv_u64(out: &mut String, first: &mut bool, key: &str, value: u64) {
    if !*first {
        out.push(',');
    }
    *first = false;
    out.push('"');
    push_escaped(out, key);
    let _ = write!(out, "\":{value}");
}

fn push_kv_i64(out: &mut String, first: &mut bool, key: &str, value: i64) {
    if !*first {
        out.push(',');
    }
    *first = false;
    out.push('"');
    push_escaped(out, key);
    let _ = write!(out, "\":{value}");
}

fn push_kv_bool(out: &mut String, first: &mut bool, key: &str, value: bool) {
    if !*first {
        out.push(',');
    }
    *first = false;
    out.push('"');
    push_escaped(out, key);
    out.push_str(if value { "\":true" } else { "\":false" });
}

/// Serialize a [`DiagnosticsReport`] to compact, valid JSON.
#[must_use]
pub(crate) fn serialize_report(report: &DiagnosticsReport) -> String {
    let mut out = String::with_capacity(1024);
    out.push('{');
    let mut first = true;
    push_kv_u64(
        &mut out,
        &mut first,
        "schema_version",
        u64::from(report.schema_version),
    );
    push_kv_str(&mut out, &mut first, "kind", report.kind.as_str());
    push_kv_str(&mut out, &mut first, "report_id", &report.report_id);
    push_kv_str(&mut out, &mut first, "plugin_id", &report.plugin_id);
    push_kv_str(&mut out, &mut first, "plugin_name", &report.plugin_name);
    push_kv_str(
        &mut out,
        &mut first,
        "plugin_version",
        &report.plugin_version,
    );
    push_kv_str(&mut out, &mut first, "git_sha", &report.git_sha);
    if !report.monorepo_sha.is_empty() {
        push_kv_str(&mut out, &mut first, "monorepo_sha", &report.monorepo_sha);
    }
    let is_ui_health = report.kind == ReportKind::UiHealth;
    push_kv_str(&mut out, &mut first, "format", &report.format);
    if is_ui_health {
        let host_name = super::transport::redact_ui_health_metadata(&report.host_name);
        let host_process = super::transport::redact_ui_health_metadata(&report.host_process);
        push_kv_str(&mut out, &mut first, "host_name", &host_name);
        push_kv_str(&mut out, &mut first, "host_process", &host_process);
    } else {
        push_kv_str(&mut out, &mut first, "host_name", &report.host_name);
        push_kv_str(&mut out, &mut first, "host_process", &report.host_process);
    }
    push_kv_u64(&mut out, &mut first, "pid", u64::from(report.pid));
    push_kv_u64(
        &mut out,
        &mut first,
        "process_start_id",
        report.process_start_id,
    );
    push_kv_u64(&mut out, &mut first, "instance_id", report.instance_id);
    push_kv_str(&mut out, &mut first, "os", &report.os);
    push_kv_str(&mut out, &mut first, "os_version", &report.os_version);
    push_kv_str(&mut out, &mut first, "cpu_arch", &report.cpu_arch);
    push_kv_str(&mut out, &mut first, "cpu_model", &report.cpu_model);
    push_kv_u64(
        &mut out,
        &mut first,
        "cpu_cores",
        u64::from(report.cpu_cores),
    );
    push_kv_u64(&mut out, &mut first, "ram_mb", report.ram_mb);
    push_gpu_and_display_fields(&mut out, &mut first, report);
    push_kv_u64(&mut out, &mut first, "started_at_ms", report.started_at_ms);
    push_kv_u64(
        &mut out,
        &mut first,
        "detected_at_ms",
        report.detected_at_ms,
    );
    if is_ui_health {
        let last_milestone = sanitize_ui_health_stage(&report.last_milestone);
        push_kv_str(&mut out, &mut first, "last_milestone", &last_milestone);
    } else {
        push_kv_str(
            &mut out,
            &mut first,
            "last_milestone",
            &report.last_milestone,
        );
    }
    push_kv_u64(
        &mut out,
        &mut first,
        "last_milestone_at_ms",
        report.last_milestone_at_ms,
    );
    push_kv_u64(
        &mut out,
        &mut first,
        "elapsed_since_milestone_ms",
        report.elapsed_since_milestone_ms,
    );
    push_v2_scalar_fields(&mut out, &mut first, report);
    push_detail_sections(&mut out, report);
    push_v2_detail_sections(&mut out, report);
    out.push('}');
    out
}

fn push_gpu_and_display_fields(out: &mut String, first: &mut bool, report: &DiagnosticsReport) {
    let is_ui_health = report.kind == ReportKind::UiHealth;
    if is_ui_health {
        let gpu_backend = sanitize_ui_health_backend(&report.gpu_backend);
        let gpu_adapter = super::transport::redact_ui_health_metadata(&report.gpu_adapter);
        let gpu_driver = super::transport::redact_ui_health_metadata(&report.gpu_driver_version);
        push_kv_str(out, first, "gpu_backend", &gpu_backend);
        push_kv_str(out, first, "gpu_adapter", &gpu_adapter);
        push_kv_str(out, first, "gpu_driver_version", &gpu_driver);
    } else {
        push_kv_str(out, first, "gpu_backend", &report.gpu_backend);
        push_kv_str(out, first, "gpu_adapter", &report.gpu_adapter);
        push_kv_str(out, first, "gpu_driver_version", &report.gpu_driver_version);
    }
    push_kv_u64(out, first, "gpu_vram_mb", report.gpu_vram_mb);
    push_kv_u64(out, first, "gpu_shared_mem_mb", report.gpu_shared_mem_mb);
    push_kv_u64(out, first, "gpu_vendor_id", u64::from(report.gpu_vendor_id));
    push_kv_u64(out, first, "gpu_device_id", u64::from(report.gpu_device_id));
    if is_ui_health {
        let swapchain_mode = sanitize_ui_health_mode(&report.swapchain_mode);
        push_kv_str(out, first, "swapchain_mode", &swapchain_mode);
    } else {
        push_kv_str(out, first, "swapchain_mode", &report.swapchain_mode);
    }
    push_kv_u64(out, first, "display_hz", u64::from(report.display_hz));
    push_kv_u64(
        out,
        first,
        "display_scale_pct",
        u64::from(report.display_scale_pct),
    );
    if is_ui_health {
        let pacer_mode = sanitize_ui_health_mode(&report.pacer_mode);
        push_kv_str(out, first, "pacer_mode", &pacer_mode);
    } else {
        push_kv_str(out, first, "pacer_mode", &report.pacer_mode);
    }
}

fn push_v2_scalar_fields(out: &mut String, first: &mut bool, report: &DiagnosticsReport) {
    if !report.exit_class.is_empty() {
        push_kv_str(out, first, "exit_class", &report.exit_class);
    }
    if report.process_uptime_ms != 0 {
        push_kv_u64(out, first, "process_uptime_ms", report.process_uptime_ms);
    }
    if report.blocks_done != 0 {
        push_kv_u64(out, first, "blocks_done", report.blocks_done);
    }
    if report.set_processing_count != 0 {
        push_kv_u64(
            out,
            first,
            "set_processing_count",
            report.set_processing_count,
        );
    }
    if !report.native_report_id.is_empty() {
        push_kv_str(out, first, "native_report_id", &report.native_report_id);
    }
    if let Some(recovered_ms) = report.recovered_after_ms {
        push_kv_u64(out, first, "recovered_after_ms", recovered_ms);
    }
}

fn push_detail_sections(out: &mut String, report: &DiagnosticsReport) {
    let is_ui_health = report.kind == ReportKind::UiHealth;
    out.push_str(",\"breadcrumbs\":[");
    let mut emitted = 0usize;
    for crumb in report.breadcrumbs.iter().take(MAX_BREADCRUMBS) {
        if is_ui_health && Milestone::from_str(&crumb.milestone).is_none() {
            continue;
        }
        if emitted > 0 {
            out.push(',');
        }
        emitted += 1;
        out.push('{');
        let mut cf = true;
        push_kv_u64(out, &mut cf, "ts_ms", crumb.ts_ms);
        push_kv_str(out, &mut cf, "milestone", &crumb.milestone);
        let detail = if is_ui_health { "" } else { &crumb.detail };
        push_kv_str(out, &mut cf, "detail", detail);
        out.push('}');
    }
    out.push(']');

    if is_ui_health {
        return;
    }

    if let Some(panic) = &report.panic {
        out.push_str(",\"panic\":{");
        let mut pf = true;
        push_kv_str(out, &mut pf, "action", &panic.action);
        push_kv_str(out, &mut pf, "thread", &panic.thread);
        push_kv_str(out, &mut pf, "location", &panic.location);
        push_kv_str(out, &mut pf, "message", &panic.message);
        push_kv_str(out, &mut pf, "backtrace", &panic.backtrace);
        out.push('}');
    }

    if let Some(native) = &report.native_crash {
        out.push_str(",\"native_crash\":{");
        let mut nf = true;
        push_kv_u64(
            out,
            &mut nf,
            "exception_code",
            u64::from(native.exception_code),
        );
        push_kv_str(out, &mut nf, "exception_name", &native.exception_name);
        push_kv_u64(out, &mut nf, "rva", native.rva);
        push_kv_u64(out, &mut nf, "module_base", native.module_base);
        push_kv_u64(out, &mut nf, "fault_address", native.fault_address);
        push_kv_str(out, &mut nf, "module_name", &native.module_name);
        if !native.thread_name.is_empty() {
            push_kv_str(out, &mut nf, "thread_name", &native.thread_name);
        }
        if native.stack_base != 0 {
            push_kv_u64(out, &mut nf, "stack_base", native.stack_base);
        }
        if native.stack_limit != 0 {
            push_kv_u64(out, &mut nf, "stack_limit", native.stack_limit);
        }
        if native.rsp != 0 {
            push_kv_u64(out, &mut nf, "rsp", native.rsp);
        }
        if !native.caller_rvas.is_empty() {
            out.push_str(",\"caller_rvas\":[");
            for (idx, rva) in native
                .caller_rvas
                .iter()
                .take(super::veh::MAX_CALLER_RVAS)
                .enumerate()
            {
                if idx > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{rva}");
            }
            out.push(']');
        }
        out.push('}');
    }

    if let Some(perf) = &report.audio_perf {
        out.push_str(",\"audio_perf\":{");
        let mut af = true;
        push_kv_u64(out, &mut af, "blocks", perf.blocks);
        push_kv_u64(out, &mut af, "deadline_overruns", perf.deadline_overruns);
        push_kv_u64(out, &mut af, "host_xrun_count", perf.host_xrun_count);
        push_kv_u64(out, &mut af, "worst_block_us", perf.worst_block_us);
        push_kv_u64(out, &mut af, "last_budget_us", perf.last_budget_us);
        push_kv_u64(
            out,
            &mut af,
            "worst_overrun_ratio_pct",
            u64::from(perf.worst_overrun_ratio_pct),
        );
        push_kv_u64(
            out,
            &mut af,
            "max_overrun_streak",
            u64::from(perf.max_overrun_streak),
        );
        out.push('}');
    }
}

fn push_v2_detail_sections(out: &mut String, report: &DiagnosticsReport) {
    let is_ui_health = report.kind == ReportKind::UiHealth;
    if !is_ui_health && let Some(uv) = &report.ui_never_visible {
        out.push_str(",\"ui_never_visible\":{");
        let mut uf = true;
        push_kv_u64(out, &mut uf, "open_ms", uv.open_ms);
        push_kv_u64(out, &mut uf, "shown_frames", u64::from(uv.shown_frames));
        push_kv_u64(out, &mut uf, "busy_frames", u64::from(uv.busy_frames));
        push_kv_u64(out, &mut uf, "hidden_frames", u64::from(uv.hidden_frames));
        push_kv_u64(out, &mut uf, "retry_frames", u64::from(uv.retry_frames));
        push_kv_bool(out, &mut uf, "view_hidden", uv.view_hidden);
        push_kv_bool(out, &mut uf, "has_window", uv.has_window);
        push_kv_u64(out, &mut uf, "occlusion_bits", uv.occlusion_bits);
        push_kv_u64(out, &mut uf, "view_w", u64::from(uv.view_w));
        push_kv_u64(out, &mut uf, "view_h", u64::from(uv.view_h));
        push_kv_u64(out, &mut uf, "layer_w", u64::from(uv.layer_w));
        push_kv_u64(out, &mut uf, "layer_h", u64::from(uv.layer_h));
        push_kv_u64(out, &mut uf, "drawable_w", u64::from(uv.drawable_w));
        push_kv_u64(out, &mut uf, "drawable_h", u64::from(uv.drawable_h));
        push_kv_u64(out, &mut uf, "scale_pct", u64::from(uv.scale_pct));
        push_kv_str(out, &mut uf, "backend", &uv.backend);
        push_kv_str(out, &mut uf, "reason", &uv.reason);
        out.push('}');
    }

    if !is_ui_health && let Some(ge) = &report.gpu_error {
        out.push_str(",\"gpu_error\":{");
        let mut gf = true;
        push_kv_str(out, &mut gf, "stage", &ge.stage);
        push_kv_str(out, &mut gf, "api_call", &ge.api_call);
        push_kv_str(out, &mut gf, "domain", &ge.domain);
        push_kv_i64(out, &mut gf, "code", ge.code);
        push_kv_str(out, &mut gf, "pipeline_id", &ge.pipeline_id);
        push_kv_str(out, &mut gf, "pixel_format", &ge.pixel_format);
        push_kv_u64(out, &mut gf, "prims", u64::from(ge.prims));
        push_kv_u64(out, &mut gf, "draws", u64::from(ge.draws));
        let _ = write!(
            out,
            ",\"atlas_size\":[{},{}]",
            ge.atlas_size[0], ge.atlas_size[1]
        );
        push_kv_u64(out, &mut gf, "upload_bytes", ge.upload_bytes);
        push_kv_u64(out, &mut gf, "staging_capacity", ge.staging_capacity);
        push_kv_u64(out, &mut gf, "attempt", u64::from(ge.attempt));
        push_kv_str(out, &mut gf, "action", &ge.action);
        push_kv_str(out, &mut gf, "message", &ge.message);
        out.push('}');
    }

    if let Some(uh) = &report.ui_health {
        let reason = sanitize_ui_health_token(&uh.reason);
        let stage = sanitize_ui_health_stage(&uh.stage);
        let evidence_class = sanitize_ui_health_token(&uh.evidence_class);
        let suppressed_count = uh.suppressed_count.min(MAX_UI_HEALTH_SUPPRESSED_COUNT);
        out.push_str(",\"ui_health_v1\":{");
        let mut hf = true;
        push_kv_str(out, &mut hf, "detector", uh.detector.as_str());
        push_kv_str(out, &mut hf, "reason", &reason);
        push_kv_str(out, &mut hf, "stage", &stage);
        push_kv_str(out, &mut hf, "evidence_class", &evidence_class);
        push_kv_str(out, &mut hf, "window_role", uh.window_role.as_str());
        push_kv_str(out, &mut hf, "route", uh.route.as_str());
        push_kv_u64(out, &mut hf, "window_ordinal", u64::from(uh.window_ordinal));
        push_kv_u64(out, &mut hf, "surface_epoch", u64::from(uh.surface_epoch));
        push_kv_u64(out, &mut hf, "eligible_elapsed_ms", uh.eligible_elapsed_ms);
        push_kv_bool(out, &mut hf, "recovered", uh.recovered);
        push_kv_u64(
            out,
            &mut hf,
            "suppressed_count",
            u64::from(suppressed_count),
        );
        push_kv_u64(
            out,
            &mut hf,
            "attempt_occlusion_bits",
            u64::from(uh.attempt_occlusion_bits),
        );
        push_kv_u64(
            out,
            &mut hf,
            "snapshot_occlusion_bits",
            u64::from(uh.snapshot_occlusion_bits),
        );
        let _ = write!(
            out,
            ",\"expected_size\":[{},{}]",
            uh.expected_size[0], uh.expected_size[1]
        );
        let _ = write!(
            out,
            ",\"actual_size\":[{},{}]",
            uh.actual_size[0], uh.actual_size[1]
        );
        push_kv_u64(out, &mut hf, "primary_downs", u64::from(uh.primary_downs));
        push_kv_u64(out, &mut hf, "primary_hits", u64::from(uh.primary_hits));
        push_kv_u64(out, &mut hf, "action_acks", u64::from(uh.action_acks));
        push_kv_u64(out, &mut hf, "frame_submits", u64::from(uh.frame_submits));
        push_kv_u64(
            out,
            &mut hf,
            "frame_completions",
            u64::from(uh.frame_completions),
        );
        out.push_str(",\"stall_bins\":[");
        for (idx, count) in uh.stall_bins.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(out, "{count}");
        }
        out.push_str("]}");
    }

    if !is_ui_health && !report.recent_frame_ms.is_empty() {
        out.push_str(",\"recent_frame_ms\":[");
        for (idx, ms) in report
            .recent_frame_ms
            .iter()
            .take(super::watchdog::RECENT_FRAME_RING_LEN)
            .enumerate()
        {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(out, "{ms}");
        }
        out.push(']');
    }

    if !is_ui_health && !report.hang_frames.is_empty() {
        out.push_str(",\"hang_frames\":[");
        for (idx, frame) in report
            .hang_frames
            .iter()
            .take(super::veh::MAX_CALLER_RVAS)
            .enumerate()
        {
            if idx > 0 {
                out.push(',');
            }
            out.push('"');
            push_escaped(out, frame);
            out.push('"');
        }
        out.push(']');
    }
}

/// Parses a JSON object into its fields, in order. `None` on malformed or oversized input.
#[must_use]
pub(crate) fn parse_fields(bytes: &[u8]) -> Option<Vec<(String, JsonValue)>> {
    if bytes.len() > MAX_JSON_BYTES {
        return None;
    }
    let mut parser = Parser::new(std::str::from_utf8(bytes).ok()?);
    let root = parser.parse_value(0)?;
    parser.skip_ws();
    match root {
        JsonValue::Object(fields) if parser.is_eof() => Some(fields),
        _ => None,
    }
}

/// Parse a [`DiagnosticsReport`] from JSON bytes. Returns `None` on malformed,
/// oversized, or unsupported input.
#[must_use]
pub(crate) fn parse_report(bytes: &[u8]) -> Option<DiagnosticsReport> {
    if bytes.is_empty() || bytes.len() > MAX_JSON_BYTES {
        return None;
    }
    let fields = parse_fields(bytes)?;

    let mut report = DiagnosticsReport {
        schema_version: SCHEMA_VERSION,
        kind: ReportKind::FreezeOrCrash,
        report_id: String::new(),
        plugin_id: String::new(),
        plugin_name: String::new(),
        plugin_version: String::new(),
        git_sha: String::new(),
        monorepo_sha: String::new(),
        format: String::new(),
        host_name: String::new(),
        host_process: String::new(),
        pid: 0,
        process_start_id: 0,
        instance_id: 0,
        os: String::new(),
        os_version: String::new(),
        cpu_arch: String::new(),
        cpu_model: String::new(),
        cpu_cores: 0,
        ram_mb: 0,
        gpu_backend: String::new(),
        gpu_adapter: String::new(),
        gpu_driver_version: String::new(),
        gpu_vram_mb: 0,
        gpu_shared_mem_mb: 0,
        gpu_vendor_id: 0,
        gpu_device_id: 0,
        swapchain_mode: String::new(),
        display_hz: 0,
        display_scale_pct: 0,
        pacer_mode: String::new(),
        started_at_ms: 0,
        detected_at_ms: 0,
        last_milestone: String::new(),
        last_milestone_at_ms: 0,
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
    };

    for (key, value) in fields {
        match key.as_str() {
            "schema_version" => {
                report.schema_version = u32::try_from(value.as_u64()?).ok()?;
            }
            "kind" => {
                report.kind = ReportKind::from_str(value.as_str()?)?;
            }
            "report_id" => report.report_id = value.into_string()?,
            "plugin_id" => report.plugin_id = value.into_string()?,
            "plugin_name" => report.plugin_name = value.into_string()?,
            "plugin_version" => report.plugin_version = value.into_string()?,
            "git_sha" => report.git_sha = value.into_string()?,
            "monorepo_sha" => report.monorepo_sha = value.into_string()?,
            "format" => report.format = value.into_string()?,
            "host_name" => report.host_name = value.into_string()?,
            "host_process" => report.host_process = value.into_string()?,
            "pid" => report.pid = u32::try_from(value.as_u64()?).ok()?,
            "process_start_id" => report.process_start_id = value.as_u64()?,
            "instance_id" => report.instance_id = value.as_u64()?,
            "os" => report.os = value.into_string()?,
            "os_version" => report.os_version = value.into_string()?,
            "cpu_arch" => report.cpu_arch = value.into_string()?,
            "cpu_model" => report.cpu_model = value.into_string()?,
            "cpu_cores" => report.cpu_cores = u32::try_from(value.as_u64()?).ok()?,
            "ram_mb" => report.ram_mb = value.as_u64()?,
            "gpu_backend" => report.gpu_backend = value.into_string()?,
            "gpu_adapter" => report.gpu_adapter = value.into_string()?,
            "gpu_driver_version" => report.gpu_driver_version = value.into_string()?,
            "gpu_vram_mb" => report.gpu_vram_mb = value.as_u64()?,
            "gpu_shared_mem_mb" => report.gpu_shared_mem_mb = value.as_u64()?,
            "gpu_vendor_id" => report.gpu_vendor_id = u32::try_from(value.as_u64()?).ok()?,
            "gpu_device_id" => report.gpu_device_id = u32::try_from(value.as_u64()?).ok()?,
            "swapchain_mode" => report.swapchain_mode = value.into_string()?,
            "display_hz" => report.display_hz = u32::try_from(value.as_u64()?).ok()?,
            "display_scale_pct" => {
                report.display_scale_pct = u32::try_from(value.as_u64()?).ok()?;
            }
            "pacer_mode" => report.pacer_mode = value.into_string()?,
            "started_at_ms" => report.started_at_ms = value.as_u64()?,
            "detected_at_ms" => report.detected_at_ms = value.as_u64()?,
            "last_milestone" => report.last_milestone = value.into_string()?,
            "last_milestone_at_ms" => report.last_milestone_at_ms = value.as_u64()?,
            "elapsed_since_milestone_ms" => report.elapsed_since_milestone_ms = value.as_u64()?,
            "exit_class" => report.exit_class = value.into_string()?,
            "process_uptime_ms" => report.process_uptime_ms = value.as_u64()?,
            "blocks_done" => report.blocks_done = value.as_u64()?,
            "set_processing_count" => report.set_processing_count = value.as_u64()?,
            "native_report_id" => report.native_report_id = value.into_string()?,
            "recovered_after_ms" if !matches!(value, JsonValue::Null) => {
                report.recovered_after_ms = Some(value.as_u64()?);
            }
            "breadcrumbs" => {
                let JsonValue::Array(items) = value else {
                    return None;
                };
                report.breadcrumbs.reserve(items.len().min(MAX_BREADCRUMBS));
                for item in items.into_iter().take(MAX_BREADCRUMBS) {
                    report.breadcrumbs.push(parse_breadcrumb(item)?);
                }
            }
            "panic" if !matches!(value, JsonValue::Null) => {
                report.panic = Some(parse_panic(value)?);
            }
            "native_crash" if !matches!(value, JsonValue::Null) => {
                report.native_crash = Some(parse_native_crash(value)?);
            }
            "audio_perf" if !matches!(value, JsonValue::Null) => {
                report.audio_perf = Some(parse_audio_perf(value)?);
            }
            "ui_never_visible" | "gpu_error" | "ui_health_v1" | "recent_frame_ms"
            | "hang_frames" => {
                apply_v2_field(&mut report, key.as_str(), value)?;
            }
            _ => {}
        }
    }

    if report.plugin_id.is_empty() {
        return None;
    }
    Some(report)
}

fn apply_v2_field(report: &mut DiagnosticsReport, key: &str, value: JsonValue) -> Option<()> {
    match key {
        "ui_never_visible" if !matches!(value, JsonValue::Null) => {
            report.ui_never_visible = Some(parse_ui_never_visible(value)?);
        }
        "gpu_error" if !matches!(value, JsonValue::Null) => {
            report.gpu_error = Some(parse_gpu_error(value)?);
        }
        "ui_health_v1" if !matches!(value, JsonValue::Null) => {
            report.ui_health = Some(parse_ui_health(value)?);
        }
        "recent_frame_ms" => {
            let JsonValue::Array(items) = value else {
                return None;
            };
            report
                .recent_frame_ms
                .reserve(items.len().min(super::watchdog::RECENT_FRAME_RING_LEN));
            for item in items
                .into_iter()
                .take(super::watchdog::RECENT_FRAME_RING_LEN)
            {
                report
                    .recent_frame_ms
                    .push(u32::try_from(item.as_u64()?).ok()?);
            }
        }
        "hang_frames" => {
            let JsonValue::Array(items) = value else {
                return None;
            };
            report
                .hang_frames
                .reserve(items.len().min(super::veh::MAX_CALLER_RVAS));
            for item in items.into_iter().take(super::veh::MAX_CALLER_RVAS) {
                report.hang_frames.push(item.into_string()?);
            }
        }
        _ => {}
    }
    Some(())
}

fn parse_breadcrumb(value: JsonValue) -> Option<Breadcrumb> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut ts_ms = 0u64;
    let mut milestone = String::new();
    let mut detail = String::new();
    for (k, v) in fields {
        match k.as_str() {
            "ts_ms" => ts_ms = v.as_u64()?,
            "milestone" => milestone = v.into_string()?,
            "detail" => detail = v.into_string()?,
            _ => {}
        }
    }
    Some(Breadcrumb {
        ts_ms,
        milestone,
        detail,
    })
}

fn parse_panic(value: JsonValue) -> Option<PanicDetail> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut detail = PanicDetail::default();
    for (k, v) in fields {
        match k.as_str() {
            "action" => detail.action = v.into_string()?,
            "thread" => detail.thread = v.into_string()?,
            "location" => detail.location = v.into_string()?,
            "message" => detail.message = v.into_string()?,
            "backtrace" => detail.backtrace = v.into_string()?,
            _ => {}
        }
    }
    Some(detail)
}

fn parse_native_crash(value: JsonValue) -> Option<NativeCrashDetail> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut detail = NativeCrashDetail::default();
    for (k, v) in fields {
        match k.as_str() {
            "exception_code" => detail.exception_code = u32::try_from(v.as_u64()?).ok()?,
            "exception_name" => detail.exception_name = v.into_string()?,
            "rva" => detail.rva = v.as_u64()?,
            "module_base" => detail.module_base = v.as_u64()?,
            "fault_address" => detail.fault_address = v.as_u64()?,
            "module_name" => detail.module_name = v.into_string()?,
            "thread_name" => detail.thread_name = v.into_string()?,
            "stack_base" => detail.stack_base = v.as_u64()?,
            "stack_limit" => detail.stack_limit = v.as_u64()?,
            "rsp" => detail.rsp = v.as_u64()?,
            "caller_rvas" => {
                let JsonValue::Array(items) = v else {
                    return None;
                };
                detail
                    .caller_rvas
                    .reserve(items.len().min(super::veh::MAX_CALLER_RVAS));
                for item in items.into_iter().take(super::veh::MAX_CALLER_RVAS) {
                    detail.caller_rvas.push(item.as_u64()?);
                }
            }
            _ => {}
        }
    }
    Some(detail)
}

fn parse_audio_perf(value: JsonValue) -> Option<AudioPerfSummary> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut perf = AudioPerfSummary::default();
    for (k, v) in fields {
        match k.as_str() {
            "blocks" => perf.blocks = v.as_u64()?,
            "deadline_overruns" => perf.deadline_overruns = v.as_u64()?,
            "host_xrun_count" => perf.host_xrun_count = v.as_u64()?,
            "worst_block_us" => perf.worst_block_us = v.as_u64()?,
            "last_budget_us" => perf.last_budget_us = v.as_u64()?,
            "worst_overrun_ratio_pct" => {
                perf.worst_overrun_ratio_pct = u32::try_from(v.as_u64()?).ok()?;
            }
            "max_overrun_streak" => {
                perf.max_overrun_streak = u32::try_from(v.as_u64()?).ok()?;
            }
            _ => {}
        }
    }
    Some(perf)
}

fn parse_ui_never_visible(value: JsonValue) -> Option<UiNeverVisibleRecord> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut rec = UiNeverVisibleRecord::default();
    for (k, v) in fields {
        match k.as_str() {
            "open_ms" => rec.open_ms = v.as_u64()?,
            "shown_frames" => rec.shown_frames = u32::try_from(v.as_u64()?).ok()?,
            "busy_frames" => rec.busy_frames = u32::try_from(v.as_u64()?).ok()?,
            "hidden_frames" => rec.hidden_frames = u32::try_from(v.as_u64()?).ok()?,
            "retry_frames" => rec.retry_frames = u32::try_from(v.as_u64()?).ok()?,
            "view_hidden" => rec.view_hidden = v.as_bool()?,
            "has_window" => rec.has_window = v.as_bool()?,
            "occlusion_bits" => rec.occlusion_bits = v.as_u64()?,
            "view_w" => rec.view_w = u32::try_from(v.as_u64()?).ok()?,
            "view_h" => rec.view_h = u32::try_from(v.as_u64()?).ok()?,
            "layer_w" => rec.layer_w = u32::try_from(v.as_u64()?).ok()?,
            "layer_h" => rec.layer_h = u32::try_from(v.as_u64()?).ok()?,
            "drawable_w" => rec.drawable_w = u32::try_from(v.as_u64()?).ok()?,
            "drawable_h" => rec.drawable_h = u32::try_from(v.as_u64()?).ok()?,
            "scale_pct" => rec.scale_pct = u32::try_from(v.as_u64()?).ok()?,
            "backend" => rec.backend = v.into_string()?,
            "reason" => rec.reason = v.into_string()?,
            _ => {}
        }
    }
    Some(rec)
}

fn parse_gpu_error(value: JsonValue) -> Option<GpuErrorRecord> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut rec = GpuErrorRecord::default();
    for (k, v) in fields {
        match k.as_str() {
            "stage" => rec.stage = v.into_string()?,
            "api_call" => rec.api_call = v.into_string()?,
            "domain" => rec.domain = v.into_string()?,
            "code" => rec.code = v.as_i64()?,
            "pipeline_id" => rec.pipeline_id = v.into_string()?,
            "pixel_format" => rec.pixel_format = v.into_string()?,
            "prims" => rec.prims = u32::try_from(v.as_u64()?).ok()?,
            "draws" => rec.draws = u32::try_from(v.as_u64()?).ok()?,
            "atlas_size" => {
                let JsonValue::Array(items) = v else {
                    return None;
                };
                if items.len() != 2 {
                    return None;
                }
                rec.atlas_size = [
                    u32::try_from(items[0].as_u64()?).ok()?,
                    u32::try_from(items[1].as_u64()?).ok()?,
                ];
            }
            "upload_bytes" => rec.upload_bytes = v.as_u64()?,
            "staging_capacity" => rec.staging_capacity = v.as_u64()?,
            "attempt" => rec.attempt = u32::try_from(v.as_u64()?).ok()?,
            "action" => rec.action = v.into_string()?,
            "message" => rec.message = v.into_string()?,
            _ => {}
        }
    }
    Some(rec)
}

fn parse_u32_pair(value: JsonValue) -> Option<[u32; 2]> {
    let JsonValue::Array(items) = value else {
        return None;
    };
    if items.len() != 2 {
        return None;
    }
    Some([
        u32::try_from(items[0].as_u64()?).ok()?,
        u32::try_from(items[1].as_u64()?).ok()?,
    ])
}

fn parse_ui_health(value: JsonValue) -> Option<UiHealthRecord> {
    let JsonValue::Object(fields) = value else {
        return None;
    };
    let mut detector: Option<UiHealthDetector> = None;
    let mut rec = UiHealthRecord::default();
    for (k, v) in fields {
        match k.as_str() {
            "detector" => {
                detector = Some(UiHealthDetector::from_str(v.as_str()?)?);
            }
            "reason" => rec.reason = sanitize_ui_health_token(v.as_str()?),
            "stage" => rec.stage = sanitize_ui_health_stage(v.as_str()?),
            "evidence_class" => rec.evidence_class = sanitize_ui_health_token(v.as_str()?),
            "window_role" => rec.window_role = UiWindowRole::from_str(v.as_str()?)?,
            "route" => rec.route = UiSurfaceRoute::from_str(v.as_str()?)?,
            "window_ordinal" => rec.window_ordinal = u16::try_from(v.as_u64()?).ok()?,
            "surface_epoch" => rec.surface_epoch = u32::try_from(v.as_u64()?).ok()?,
            "eligible_elapsed_ms" => rec.eligible_elapsed_ms = v.as_u64()?,
            "recovered" => rec.recovered = v.as_bool()?,
            "suppressed_count" => {
                rec.suppressed_count = u32::try_from(v.as_u64()?)
                    .ok()?
                    .min(MAX_UI_HEALTH_SUPPRESSED_COUNT);
            }
            "attempt_occlusion_bits" => {
                rec.attempt_occlusion_bits = u32::try_from(v.as_u64()?).ok()?;
            }
            "snapshot_occlusion_bits" => {
                rec.snapshot_occlusion_bits = u32::try_from(v.as_u64()?).ok()?;
            }
            "expected_size" => rec.expected_size = parse_u32_pair(v)?,
            "actual_size" => rec.actual_size = parse_u32_pair(v)?,
            "primary_downs" => rec.primary_downs = u32::try_from(v.as_u64()?).ok()?,
            "primary_hits" => rec.primary_hits = u32::try_from(v.as_u64()?).ok()?,
            "action_acks" => rec.action_acks = u32::try_from(v.as_u64()?).ok()?,
            "frame_submits" => rec.frame_submits = u32::try_from(v.as_u64()?).ok()?,
            "frame_completions" => rec.frame_completions = u32::try_from(v.as_u64()?).ok()?,
            "stall_bins" => {
                let JsonValue::Array(items) = v else {
                    return None;
                };
                if items.len() != UI_HEALTH_STALL_BIN_COUNT {
                    return None;
                }
                for (slot, item) in rec.stall_bins.iter_mut().zip(items) {
                    *slot = u32::try_from(item.as_u64()?).ok()?;
                }
            }
            _ => {}
        }
    }
    rec.detector = detector?;
    Some(rec)
}

pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Number(u64),
    SignedNumber(i64),
    String(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl JsonValue {
    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::SignedNumber(n) => u64::try_from(*n).ok(),
            _ => None,
        }
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::SignedNumber(n) => Some(*n),
            Self::Number(n) => i64::try_from(*n).ok(),
            _ => None,
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn into_string(self) -> Option<String> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn into_strings(self) -> Option<Vec<String>> {
        match self {
            Self::Array(items) => items.into_iter().map(Self::into_string).collect(),
            _ => None,
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    const fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonValue> {
        if depth >= MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b'0'..=b'9' => self.parse_u64().map(JsonValue::Number),
            b'-' => self.parse_i64().map(JsonValue::SignedNumber),
            b't' => self
                .consume_literal(b"true")
                .map(|()| JsonValue::Bool(true)),
            b'f' => self
                .consume_literal(b"false")
                .map(|()| JsonValue::Bool(false)),
            b'n' => self.consume_literal(b"null").map(|()| JsonValue::Null),
            _ => None,
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..)?.starts_with(lit) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut fields = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonValue::Object(fields));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            fields.push((key, value));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonValue::Object(fields));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonValue::Array(items));
        }
        loop {
            let value = self.parse_value(depth)?;
            items.push(value);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonValue::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if let Some(ch) = char::from_u32(u32::from(code)) {
                                out.push(ch);
                            } else {
                                out.push(char::REPLACEMENT_CHARACTER);
                            }
                        }
                        _ => return None,
                    }
                }
                c if c < 0x20 => return None,
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        let hex = std::str::from_utf8(slice).ok()?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_u64(&mut self) -> Option<u64> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return None;
        }
        // RFC 8259 §6: leading zeros (e.g. `01`, `00`) are invalid JSON numbers.
        if self.pos - start > 1 && self.bytes[start] == b'0' {
            return None;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        s.parse::<u64>().ok()
    }

    fn parse_i64(&mut self) -> Option<i64> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return None;
        }
        // RFC 8259 §6: leading zeros (e.g. `-01`, `-00`) are invalid JSON numbers.
        if self.pos - digits_start > 1 && self.bytes[digits_start] == b'0' {
            return None;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        s.parse::<i64>().ok()
    }
}
