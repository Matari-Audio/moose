//! Bounded, zero-dependency JSON serialization and parsing for diagnostics records.
//!
//! Avoids pulling `serde` / `serde_json` into `moose-core` while guaranteeing
//! deterministic escaping, bounded recursion depth, and fail-closed parsing on
//! corrupt or truncated sentinel files.

use std::fmt::Write as _;

use super::transport::redact_ui_health_metadata;
use super::veh::MAX_CALLER_RVAS;
use super::watchdog::RECENT_FRAME_RING_LEN;
use super::{
    AudioPerfSummary, Breadcrumb, DiagnosticsReport, GpuErrorRecord, MAX_BREADCRUMBS,
    MAX_UI_HEALTH_SUPPRESSED_COUNT, Milestone, NativeCrashDetail, PanicDetail, ReportKind,
    SCHEMA_VERSION, UiHealthDetector, UiHealthRecord, UiNeverVisibleRecord, UiSurfaceRoute,
    UiWindowRole, sanitize_ui_health_backend, sanitize_ui_health_mode, sanitize_ui_health_stage,
    sanitize_ui_health_token,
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

pub(super) fn push_quoted(out: &mut String, value: &str) {
    out.push('"');
    push_escaped(out, value);
    out.push('"');
}

struct ObjWriter<'a> {
    out: &'a mut String,
    first: bool,
}

impl<'a> ObjWriter<'a> {
    fn write_into(out: &'a mut String, f: impl FnOnce(&mut Self)) {
        out.push('{');
        let mut w = Self { out, first: true };
        f(&mut w);
        w.out.push('}');
    }

    fn key(&mut self, key: &str) {
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
        push_quoted(self.out, key);
        self.out.push(':');
    }

    fn str(&mut self, key: &str, value: &str) {
        self.key(key);
        push_quoted(self.out, value);
    }

    fn str_non_empty(&mut self, key: &str, value: &str) {
        if !value.is_empty() {
            self.str(key, value);
        }
    }

    fn u64(&mut self, key: &str, value: impl Into<u64>) {
        self.key(key);
        let _ = write!(self.out, "{}", value.into());
    }

    fn u64_nonzero(&mut self, key: &str, value: u64) {
        if value != 0 {
            self.u64(key, value);
        }
    }

    fn i64(&mut self, key: &str, value: i64) {
        self.key(key);
        let _ = write!(self.out, "{value}");
    }

    fn bool(&mut self, key: &str, value: bool) {
        self.key(key);
        self.out.push_str(if value { "true" } else { "false" });
    }

    fn obj(&mut self, key: &str, f: impl FnOnce(&mut ObjWriter<'_>)) {
        self.key(key);
        ObjWriter::write_into(self.out, f);
    }

    fn arr<T>(
        &mut self,
        key: &str,
        items: impl IntoIterator<Item = T>,
        mut emit: impl FnMut(&mut String, T),
    ) {
        self.key(key);
        self.out.push('[');
        for (idx, item) in items.into_iter().enumerate() {
            if idx > 0 {
                self.out.push(',');
            }
            emit(self.out, item);
        }
        self.out.push(']');
    }

    fn u64_arr<T: Into<u64>>(&mut self, key: &str, items: impl IntoIterator<Item = T>) {
        self.arr(key, items, |out, v| {
            let _ = write!(out, "{}", v.into());
        });
    }
}

/// Serialize a [`DiagnosticsReport`] to compact, valid JSON.
#[must_use]
pub(crate) fn serialize_report(report: &DiagnosticsReport) -> String {
    let mut out = String::with_capacity(1024);
    let ui_health = report.kind == ReportKind::UiHealth;
    let str_ui = |w: &mut ObjWriter<'_>, key: &str, val: &str, sanitize: fn(&str) -> String| {
        if ui_health {
            w.str(key, &sanitize(val));
        } else {
            w.str(key, val);
        }
    };
    ObjWriter::write_into(&mut out, |w| {
        w.u64("schema_version", report.schema_version);
        w.str("kind", report.kind.as_str());
        w.str("report_id", &report.report_id);
        w.str("plugin_id", &report.plugin_id);
        w.str("plugin_name", &report.plugin_name);
        w.str("plugin_version", &report.plugin_version);
        w.str("git_sha", &report.git_sha);
        w.str_non_empty("monorepo_sha", &report.monorepo_sha);
        w.str("format", &report.format);
        str_ui(w, "host_name", &report.host_name, redact_ui_health_metadata);
        str_ui(
            w,
            "host_process",
            &report.host_process,
            redact_ui_health_metadata,
        );
        w.u64("pid", report.pid);
        w.u64("process_start_id", report.process_start_id);
        w.u64("instance_id", report.instance_id);
        w.str("os", &report.os);
        w.str("os_version", &report.os_version);
        w.str("cpu_arch", &report.cpu_arch);
        w.str("cpu_model", &report.cpu_model);
        w.u64("cpu_cores", report.cpu_cores);
        w.u64("ram_mb", report.ram_mb);
        str_ui(
            w,
            "gpu_backend",
            &report.gpu_backend,
            sanitize_ui_health_backend,
        );
        str_ui(
            w,
            "gpu_adapter",
            &report.gpu_adapter,
            redact_ui_health_metadata,
        );
        str_ui(
            w,
            "gpu_driver_version",
            &report.gpu_driver_version,
            redact_ui_health_metadata,
        );
        w.u64("gpu_vram_mb", report.gpu_vram_mb);
        w.u64("gpu_shared_mem_mb", report.gpu_shared_mem_mb);
        w.u64("gpu_vendor_id", report.gpu_vendor_id);
        w.u64("gpu_device_id", report.gpu_device_id);
        str_ui(
            w,
            "swapchain_mode",
            &report.swapchain_mode,
            sanitize_ui_health_mode,
        );
        w.u64("display_hz", report.display_hz);
        w.u64("display_scale_pct", report.display_scale_pct);
        str_ui(w, "pacer_mode", &report.pacer_mode, sanitize_ui_health_mode);
        w.u64("started_at_ms", report.started_at_ms);
        w.u64("detected_at_ms", report.detected_at_ms);
        str_ui(
            w,
            "last_milestone",
            &report.last_milestone,
            sanitize_ui_health_stage,
        );
        w.u64("last_milestone_at_ms", report.last_milestone_at_ms);
        w.u64(
            "elapsed_since_milestone_ms",
            report.elapsed_since_milestone_ms,
        );
        w.str_non_empty("exit_class", &report.exit_class);
        w.u64_nonzero("process_uptime_ms", report.process_uptime_ms);
        w.u64_nonzero("blocks_done", report.blocks_done);
        w.u64_nonzero("set_processing_count", report.set_processing_count);
        w.str_non_empty("native_report_id", &report.native_report_id);
        if let Some(ms) = report.recovered_after_ms {
            w.u64("recovered_after_ms", ms);
        }
        write_detail_sections(w, report, ui_health);
    });
    out
}

fn write_detail_sections(w: &mut ObjWriter<'_>, report: &DiagnosticsReport, ui_health: bool) {
    let crumbs = report
        .breadcrumbs
        .iter()
        .take(MAX_BREADCRUMBS)
        .filter(|c| !ui_health || Milestone::from_str(&c.milestone).is_some());
    w.arr("breadcrumbs", crumbs, |out, c| {
        ObjWriter::write_into(out, |cw| {
            cw.u64("ts_ms", c.ts_ms);
            cw.str("milestone", &c.milestone);
            cw.str("detail", if ui_health { "" } else { &c.detail });
        });
    });

    if !ui_health {
        if let Some(p) = &report.panic {
            w.obj("panic", |pw| {
                pw.str("action", &p.action);
                pw.str("thread", &p.thread);
                pw.str("location", &p.location);
                pw.str("message", &p.message);
                pw.str("backtrace", &p.backtrace);
            });
        }
        if let Some(n) = &report.native_crash {
            w.obj("native_crash", |nw| {
                nw.u64("exception_code", n.exception_code);
                nw.str("exception_name", &n.exception_name);
                nw.u64("rva", n.rva);
                nw.u64("module_base", n.module_base);
                nw.u64("fault_address", n.fault_address);
                nw.str("module_name", &n.module_name);
                nw.str_non_empty("thread_name", &n.thread_name);
                nw.u64_nonzero("stack_base", n.stack_base);
                nw.u64_nonzero("stack_limit", n.stack_limit);
                nw.u64_nonzero("rsp", n.rsp);
                if !n.caller_rvas.is_empty() {
                    nw.u64_arr(
                        "caller_rvas",
                        n.caller_rvas.iter().copied().take(MAX_CALLER_RVAS),
                    );
                }
            });
        }
        if let Some(perf) = &report.audio_perf {
            w.obj("audio_perf", |aw| {
                aw.u64("blocks", perf.blocks);
                aw.u64("deadline_overruns", perf.deadline_overruns);
                aw.u64("host_xrun_count", perf.host_xrun_count);
                aw.u64("worst_block_us", perf.worst_block_us);
                aw.u64("last_budget_us", perf.last_budget_us);
                aw.u64("worst_overrun_ratio_pct", perf.worst_overrun_ratio_pct);
                aw.u64("max_overrun_streak", perf.max_overrun_streak);
            });
        }
        if let Some(uv) = &report.ui_never_visible {
            w.obj("ui_never_visible", |uw| {
                uw.u64("open_ms", uv.open_ms);
                uw.u64("shown_frames", uv.shown_frames);
                uw.u64("busy_frames", uv.busy_frames);
                uw.u64("hidden_frames", uv.hidden_frames);
                uw.u64("retry_frames", uv.retry_frames);
                uw.bool("view_hidden", uv.view_hidden);
                uw.bool("has_window", uv.has_window);
                uw.u64("occlusion_bits", uv.occlusion_bits);
                uw.u64("view_w", uv.view_w);
                uw.u64("view_h", uv.view_h);
                uw.u64("layer_w", uv.layer_w);
                uw.u64("layer_h", uv.layer_h);
                uw.u64("drawable_w", uv.drawable_w);
                uw.u64("drawable_h", uv.drawable_h);
                uw.u64("scale_pct", uv.scale_pct);
                uw.str("backend", &uv.backend);
                uw.str("reason", &uv.reason);
            });
        }
        if let Some(ge) = &report.gpu_error {
            w.obj("gpu_error", |gw| {
                gw.str("stage", &ge.stage);
                gw.str("api_call", &ge.api_call);
                gw.str("domain", &ge.domain);
                gw.i64("code", ge.code);
                gw.str("pipeline_id", &ge.pipeline_id);
                gw.str("pixel_format", &ge.pixel_format);
                gw.u64("prims", ge.prims);
                gw.u64("draws", ge.draws);
                gw.u64_arr("atlas_size", ge.atlas_size);
                gw.u64("upload_bytes", ge.upload_bytes);
                gw.u64("staging_capacity", ge.staging_capacity);
                gw.u64("attempt", ge.attempt);
                gw.str("action", &ge.action);
                gw.str("message", &ge.message);
            });
        }
    }

    if let Some(uh) = &report.ui_health {
        w.obj("ui_health_v1", |hw| {
            hw.str("detector", uh.detector.as_str());
            hw.str("reason", &sanitize_ui_health_token(&uh.reason));
            hw.str("stage", &sanitize_ui_health_stage(&uh.stage));
            hw.str(
                "evidence_class",
                &sanitize_ui_health_token(&uh.evidence_class),
            );
            hw.str("window_role", uh.window_role.as_str());
            hw.str("route", uh.route.as_str());
            hw.u64("window_ordinal", uh.window_ordinal);
            hw.u64("surface_epoch", uh.surface_epoch);
            hw.u64("eligible_elapsed_ms", uh.eligible_elapsed_ms);
            hw.bool("recovered", uh.recovered);
            hw.u64(
                "suppressed_count",
                uh.suppressed_count.min(MAX_UI_HEALTH_SUPPRESSED_COUNT),
            );
            hw.u64("attempt_occlusion_bits", uh.attempt_occlusion_bits);
            hw.u64("snapshot_occlusion_bits", uh.snapshot_occlusion_bits);
            hw.u64_arr("expected_size", uh.expected_size);
            hw.u64_arr("actual_size", uh.actual_size);
            hw.u64("primary_downs", uh.primary_downs);
            hw.u64("primary_hits", uh.primary_hits);
            hw.u64("action_acks", uh.action_acks);
            hw.u64("frame_submits", uh.frame_submits);
            hw.u64("frame_completions", uh.frame_completions);
            hw.u64_arr("stall_bins", uh.stall_bins);
        });
    }

    if !ui_health {
        if !report.recent_frame_ms.is_empty() {
            w.u64_arr(
                "recent_frame_ms",
                report
                    .recent_frame_ms
                    .iter()
                    .copied()
                    .take(RECENT_FRAME_RING_LEN),
            );
        }
        if !report.hang_frames.is_empty() {
            w.arr(
                "hang_frames",
                report.hang_frames.iter().take(super::veh::MAX_STACK_FRAMES),
                |out, frame| push_quoted(out, frame),
            );
        }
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

fn parse_opt<T>(
    slot: &mut Option<T>,
    value: JsonValue,
    parse: fn(JsonValue) -> Option<T>,
) -> Option<()> {
    if !matches!(value, JsonValue::Null) {
        *slot = Some(parse(value)?);
    }
    Some(())
}

fn parse_bounded_array<T>(
    value: JsonValue,
    out: &mut Vec<T>,
    limit: usize,
    mut parse_item: impl FnMut(JsonValue) -> Option<T>,
) -> Option<()> {
    let items = value.into_array()?;
    out.reserve(items.len().min(limit));
    for item in items.into_iter().take(limit) {
        out.push(parse_item(item)?);
    }
    Some(())
}

fn parse_u32_array<const N: usize>(value: JsonValue) -> Option<[u32; N]> {
    let items = value.into_array()?;
    if items.len() != N {
        return None;
    }
    let mut out = [0u32; N];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = item.as_u32()?;
    }
    Some(out)
}

/// Parse a [`DiagnosticsReport`] from JSON bytes. Returns `None` on malformed,
/// oversized, or unsupported input.
#[must_use]
pub(crate) fn parse_report(bytes: &[u8]) -> Option<DiagnosticsReport> {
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

    for (key, v) in fields {
        match key.as_str() {
            "schema_version" => report.schema_version = v.as_u32()?,
            "kind" => report.kind = ReportKind::from_str(v.as_str()?)?,
            "report_id" => report.report_id = v.into_string()?,
            "plugin_id" => report.plugin_id = v.into_string()?,
            "plugin_name" => report.plugin_name = v.into_string()?,
            "plugin_version" => report.plugin_version = v.into_string()?,
            "git_sha" => report.git_sha = v.into_string()?,
            "monorepo_sha" => report.monorepo_sha = v.into_string()?,
            "format" => report.format = v.into_string()?,
            "host_name" => report.host_name = v.into_string()?,
            "host_process" => report.host_process = v.into_string()?,
            "pid" => report.pid = v.as_u32()?,
            "process_start_id" => report.process_start_id = v.as_u64()?,
            "instance_id" => report.instance_id = v.as_u64()?,
            "os" => report.os = v.into_string()?,
            "os_version" => report.os_version = v.into_string()?,
            "cpu_arch" => report.cpu_arch = v.into_string()?,
            "cpu_model" => report.cpu_model = v.into_string()?,
            "cpu_cores" => report.cpu_cores = v.as_u32()?,
            "ram_mb" => report.ram_mb = v.as_u64()?,
            "gpu_backend" => report.gpu_backend = v.into_string()?,
            "gpu_adapter" => report.gpu_adapter = v.into_string()?,
            "gpu_driver_version" => report.gpu_driver_version = v.into_string()?,
            "gpu_vram_mb" => report.gpu_vram_mb = v.as_u64()?,
            "gpu_shared_mem_mb" => report.gpu_shared_mem_mb = v.as_u64()?,
            "gpu_vendor_id" => report.gpu_vendor_id = v.as_u32()?,
            "gpu_device_id" => report.gpu_device_id = v.as_u32()?,
            "swapchain_mode" => report.swapchain_mode = v.into_string()?,
            "display_hz" => report.display_hz = v.as_u32()?,
            "display_scale_pct" => report.display_scale_pct = v.as_u32()?,
            "pacer_mode" => report.pacer_mode = v.into_string()?,
            "started_at_ms" => report.started_at_ms = v.as_u64()?,
            "detected_at_ms" => report.detected_at_ms = v.as_u64()?,
            "last_milestone" => report.last_milestone = v.into_string()?,
            "last_milestone_at_ms" => report.last_milestone_at_ms = v.as_u64()?,
            "elapsed_since_milestone_ms" => report.elapsed_since_milestone_ms = v.as_u64()?,
            "exit_class" => report.exit_class = v.into_string()?,
            "process_uptime_ms" => report.process_uptime_ms = v.as_u64()?,
            "blocks_done" => report.blocks_done = v.as_u64()?,
            "set_processing_count" => report.set_processing_count = v.as_u64()?,
            "native_report_id" => report.native_report_id = v.into_string()?,
            "recovered_after_ms" => parse_opt(&mut report.recovered_after_ms, v, |x| x.as_u64())?,
            "breadcrumbs" => {
                parse_bounded_array(
                    v,
                    &mut report.breadcrumbs,
                    MAX_BREADCRUMBS,
                    parse_breadcrumb,
                )?;
            }
            "panic" => parse_opt(&mut report.panic, v, parse_panic)?,
            "native_crash" => parse_opt(&mut report.native_crash, v, parse_native_crash)?,
            "audio_perf" => parse_opt(&mut report.audio_perf, v, parse_audio_perf)?,
            "ui_never_visible" => {
                parse_opt(&mut report.ui_never_visible, v, parse_ui_never_visible)?;
            }
            "gpu_error" => parse_opt(&mut report.gpu_error, v, parse_gpu_error)?,
            "ui_health_v1" => parse_opt(&mut report.ui_health, v, parse_ui_health)?,
            "recent_frame_ms" => {
                parse_bounded_array(v, &mut report.recent_frame_ms, RECENT_FRAME_RING_LEN, |x| {
                    x.as_u32()
                })?;
            }
            "hang_frames" => parse_bounded_array(
                v,
                &mut report.hang_frames,
                super::veh::MAX_STACK_FRAMES,
                JsonValue::into_string,
            )?,
            _ => {}
        }
    }

    if report.plugin_id.is_empty() {
        return None;
    }
    Some(report)
}

fn parse_breadcrumb(value: JsonValue) -> Option<Breadcrumb> {
    let mut crumb = Breadcrumb {
        ts_ms: 0,
        milestone: String::new(),
        detail: String::new(),
    };
    for (k, v) in value.into_object()? {
        match k.as_str() {
            "ts_ms" => crumb.ts_ms = v.as_u64()?,
            "milestone" => crumb.milestone = v.into_string()?,
            "detail" => crumb.detail = v.into_string()?,
            _ => {}
        }
    }
    Some(crumb)
}

fn parse_panic(value: JsonValue) -> Option<PanicDetail> {
    let mut detail = PanicDetail::default();
    for (k, v) in value.into_object()? {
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
    let mut detail = NativeCrashDetail::default();
    for (k, v) in value.into_object()? {
        match k.as_str() {
            "exception_code" => detail.exception_code = v.as_u32()?,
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
                parse_bounded_array(v, &mut detail.caller_rvas, MAX_CALLER_RVAS, |x| x.as_u64())?;
            }
            _ => {}
        }
    }
    Some(detail)
}

fn parse_audio_perf(value: JsonValue) -> Option<AudioPerfSummary> {
    let mut perf = AudioPerfSummary::default();
    for (k, v) in value.into_object()? {
        match k.as_str() {
            "blocks" => perf.blocks = v.as_u64()?,
            "deadline_overruns" => perf.deadline_overruns = v.as_u64()?,
            "host_xrun_count" => perf.host_xrun_count = v.as_u64()?,
            "worst_block_us" => perf.worst_block_us = v.as_u64()?,
            "last_budget_us" => perf.last_budget_us = v.as_u64()?,
            "worst_overrun_ratio_pct" => perf.worst_overrun_ratio_pct = v.as_u32()?,
            "max_overrun_streak" => perf.max_overrun_streak = v.as_u32()?,
            _ => {}
        }
    }
    Some(perf)
}

fn parse_ui_never_visible(value: JsonValue) -> Option<UiNeverVisibleRecord> {
    let mut rec = UiNeverVisibleRecord::default();
    for (k, v) in value.into_object()? {
        match k.as_str() {
            "open_ms" => rec.open_ms = v.as_u64()?,
            "shown_frames" => rec.shown_frames = v.as_u32()?,
            "busy_frames" => rec.busy_frames = v.as_u32()?,
            "hidden_frames" => rec.hidden_frames = v.as_u32()?,
            "retry_frames" => rec.retry_frames = v.as_u32()?,
            "view_hidden" => rec.view_hidden = v.as_bool()?,
            "has_window" => rec.has_window = v.as_bool()?,
            "occlusion_bits" => rec.occlusion_bits = v.as_u64()?,
            "view_w" => rec.view_w = v.as_u32()?,
            "view_h" => rec.view_h = v.as_u32()?,
            "layer_w" => rec.layer_w = v.as_u32()?,
            "layer_h" => rec.layer_h = v.as_u32()?,
            "drawable_w" => rec.drawable_w = v.as_u32()?,
            "drawable_h" => rec.drawable_h = v.as_u32()?,
            "scale_pct" => rec.scale_pct = v.as_u32()?,
            "backend" => rec.backend = v.into_string()?,
            "reason" => rec.reason = v.into_string()?,
            _ => {}
        }
    }
    Some(rec)
}

fn parse_gpu_error(value: JsonValue) -> Option<GpuErrorRecord> {
    let mut rec = GpuErrorRecord::default();
    for (k, v) in value.into_object()? {
        match k.as_str() {
            "stage" => rec.stage = v.into_string()?,
            "api_call" => rec.api_call = v.into_string()?,
            "domain" => rec.domain = v.into_string()?,
            "code" => rec.code = v.as_i64()?,
            "pipeline_id" => rec.pipeline_id = v.into_string()?,
            "pixel_format" => rec.pixel_format = v.into_string()?,
            "prims" => rec.prims = v.as_u32()?,
            "draws" => rec.draws = v.as_u32()?,
            "atlas_size" => rec.atlas_size = parse_u32_array(v)?,
            "upload_bytes" => rec.upload_bytes = v.as_u64()?,
            "staging_capacity" => rec.staging_capacity = v.as_u64()?,
            "attempt" => rec.attempt = v.as_u32()?,
            "action" => rec.action = v.into_string()?,
            "message" => rec.message = v.into_string()?,
            _ => {}
        }
    }
    Some(rec)
}

fn parse_ui_health(value: JsonValue) -> Option<UiHealthRecord> {
    let mut detector = None;
    let mut rec = UiHealthRecord::default();
    for (k, v) in value.into_object()? {
        match k.as_str() {
            "detector" => detector = Some(UiHealthDetector::from_str(v.as_str()?)?),
            "reason" => rec.reason = sanitize_ui_health_token(v.as_str()?),
            "stage" => rec.stage = sanitize_ui_health_stage(v.as_str()?),
            "evidence_class" => rec.evidence_class = sanitize_ui_health_token(v.as_str()?),
            "window_role" => rec.window_role = UiWindowRole::from_str(v.as_str()?)?,
            "route" => rec.route = UiSurfaceRoute::from_str(v.as_str()?)?,
            "window_ordinal" => rec.window_ordinal = v.as_u16()?,
            "surface_epoch" => rec.surface_epoch = v.as_u32()?,
            "eligible_elapsed_ms" => rec.eligible_elapsed_ms = v.as_u64()?,
            "recovered" => rec.recovered = v.as_bool()?,
            "suppressed_count" => {
                rec.suppressed_count = v.as_u32()?.min(MAX_UI_HEALTH_SUPPRESSED_COUNT);
            }
            "attempt_occlusion_bits" => rec.attempt_occlusion_bits = v.as_u32()?,
            "snapshot_occlusion_bits" => rec.snapshot_occlusion_bits = v.as_u32()?,
            "expected_size" => rec.expected_size = parse_u32_array(v)?,
            "actual_size" => rec.actual_size = parse_u32_array(v)?,
            "primary_downs" => rec.primary_downs = v.as_u32()?,
            "primary_hits" => rec.primary_hits = v.as_u32()?,
            "action_acks" => rec.action_acks = v.as_u32()?,
            "frame_submits" => rec.frame_submits = v.as_u32()?,
            "frame_completions" => rec.frame_completions = v.as_u32()?,
            "stall_bins" => rec.stall_bins = parse_u32_array(v)?,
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

    fn as_u32(&self) -> Option<u32> {
        u32::try_from(self.as_u64()?).ok()
    }

    fn as_u16(&self) -> Option<u16> {
        u16::try_from(self.as_u64()?).ok()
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

    pub(crate) fn as_str(&self) -> Option<&str> {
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

    fn into_array(self) -> Option<Vec<Self>> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn into_object(self) -> Option<Vec<(String, Self)>> {
        match self {
            Self::Object(fields) => Some(fields),
            _ => None,
        }
    }

    pub(crate) fn into_strings(self) -> Option<Vec<String>> {
        self.into_array()?
            .into_iter()
            .map(Self::into_string)
            .collect()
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
        while self
            .peek()
            .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
        {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonValue> {
        if depth >= MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self
                .parse_delimited(b'}', |p| {
                    p.skip_ws();
                    let key = p.parse_string()?;
                    p.skip_ws();
                    if p.peek() != Some(b':') {
                        return None;
                    }
                    p.pos += 1;
                    Some((key, p.parse_value(depth + 1)?))
                })
                .map(JsonValue::Object),
            b'[' => self
                .parse_delimited(b']', |p| p.parse_value(depth + 1))
                .map(JsonValue::Array),
            b'"' => self.parse_string().map(JsonValue::String),
            b'0'..=b'9' => self
                .scan_int_str()?
                .parse::<u64>()
                .ok()
                .map(JsonValue::Number),
            b'-' => self
                .scan_int_str()?
                .parse::<i64>()
                .ok()
                .map(JsonValue::SignedNumber),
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

    fn parse_delimited<T>(
        &mut self,
        close: u8,
        mut parse_elem: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(close) {
            self.pos += 1;
            return Some(items);
        }
        loop {
            items.push(parse_elem(self)?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b if b == close => {
                    self.pos += 1;
                    return Some(items);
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
            match self.bytes[self.pos] {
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
                            out.push(
                                char::from_u32(u32::from(code))
                                    .unwrap_or(char::REPLACEMENT_CHARACTER),
                            );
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

    fn scan_int_str(&mut self) -> Option<&'a str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        // RFC 8259 §6: require at least one digit and reject leading zeros (`01`, `-00`).
        if self.pos == digits_start
            || (self.pos - digits_start > 1 && self.bytes[digits_start] == b'0')
        {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos]).ok()
    }
}
