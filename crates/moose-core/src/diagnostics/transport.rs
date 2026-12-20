//! Zero-dependency HTTPS transport, SHA-256 digest, and PII redaction for
//! framework-level crash, freeze, VEH, and GPU diagnostics auto-upload.
//!
//! - Windows: inbox `winhttp.dll` via `windows-sys` (no subprocess, respects system proxy & TLS 1.2+).
//! - Unix (Linux/macOS): inbox `/usr/bin/curl` (falling back to `curl` on `PATH`) with argv-only
//!   execution and JSON on stdin.
//! - Public open-source hygiene: silent unless `MOOSE_DEFAULT_DIAGNOSTICS_ENDPOINT` (compile-time)
//!   or `MOOSE_DIAGNOSTICS_ENDPOINT` (runtime override) is configured to an `https://` URL.
//! - Strictly disabled in tests (`cfg!(any(test, miri))`), debug builds (unless explicitly
//!   permitted), CI/harness environments, and whenever `MOOSE_DIAGNOSTICS_DISABLE` or
//!   `MOOSE_DIAGNOSTICS_UPLOAD_DISABLE` is truthy.

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use super::DiagnosticsReport;

/// Maximum serialized report JSON payload accepted by the server (64 KiB).
pub(crate) const MAX_REPORT_JSON_BYTES: usize = 64 * 1024;

const CONFIG_FILENAME: &str = "config.json";
/// `0` = uninitialized (read from disk on first query), `1` = disabled, `2` = enabled.
static AUTO_UPLOAD_STATE: AtomicU8 = AtomicU8::new(0);

fn parse_auto_upload_flag(bytes: &[u8]) -> Option<bool> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (_, rest) = text.split_once("\"auto_upload_enabled\"")?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn load_auto_upload_enabled_in(base_dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(base_dir.join(CONFIG_FILENAME)) else {
        // Opt-out: enabled by default until the user explicitly turns it off.
        return true;
    };
    parse_auto_upload_flag(&bytes).unwrap_or(true)
}

pub(crate) fn set_auto_upload_enabled_in(base_dir: &Path, enabled: bool) {
    let payload = if enabled {
        b"{\"auto_upload_enabled\":true}\n".as_slice()
    } else {
        b"{\"auto_upload_enabled\":false}\n".as_slice()
    };
    let _ = super::write_atomic(base_dir, &base_dir.join(CONFIG_FILENAME), payload);
}

/// Enables or disables automatic diagnostics reporting/upload and persists the choice
/// under [`super::default_diagnostics_root`]. Defaults to `true` (opt-out).
pub fn set_auto_upload_enabled(enabled: bool) {
    let encoded = if enabled { 2 } else { 1 };
    AUTO_UPLOAD_STATE.store(encoded, Ordering::Release);
    if !cfg!(miri) && !super::diagnostics_disabled() {
        set_auto_upload_enabled_in(&super::default_diagnostics_root(), enabled);
    }
}

/// Returns whether automatic diagnostics reporting/upload is enabled (defaults to `true`).
#[must_use]
pub fn is_auto_upload_enabled() -> bool {
    match AUTO_UPLOAD_STATE.load(Ordering::Acquire) {
        1 => false,
        2 => true,
        _ => {
            let loaded = if cfg!(miri) {
                true
            } else {
                load_auto_upload_enabled_in(&super::default_diagnostics_root())
            };
            let encoded = if loaded { 2 } else { 1 };
            match AUTO_UPLOAD_STATE.compare_exchange(
                0,
                encoded,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => loaded,
                Err(existing) => existing != 1,
            }
        }
    }
}

/// Backwards-compatible alias for [`is_auto_upload_enabled`].
#[must_use]
pub fn auto_upload_enabled() -> bool {
    is_auto_upload_enabled()
}

/// Resolves the diagnostics upload endpoint, if configured and valid (`https://`).
#[must_use]
pub(crate) fn resolved_endpoint() -> Option<String> {
    #[cfg(not(miri))]
    if let Ok(override_url) = std::env::var("MOOSE_DIAGNOSTICS_ENDPOINT") {
        let trimmed = override_url.trim();
        if !trimmed.is_empty() {
            return is_valid_https_endpoint(trimmed).then(|| trimmed.to_owned());
        }
    }
    let compiled = option_env!("MOOSE_DEFAULT_DIAGNOSTICS_ENDPOINT")
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    is_valid_https_endpoint(compiled).then(|| compiled.to_owned())
}

/// Returns `true` when background network upload is permitted in the current process.
#[must_use]
pub(crate) fn auto_upload_allowed() -> bool {
    if cfg!(any(test, miri)) {
        return false;
    }
    if !super::report_allowed() {
        return false;
    }
    if cfg!(debug_assertions) && !env_is_truthy("MOOSE_DIAGNOSTICS_ALLOW_DEBUG_UPLOAD") {
        return false;
    }
    if env_is_truthy("MOOSE_DIAGNOSTICS_UPLOAD_DISABLE") {
        return false;
    }
    // Never hit the network when running under test harnesses or custom temp dirs.
    for var in [
        "MOOSE_DIAGNOSTICS_DIR",
        "CI",
        "NEXTEST_RUN_ID",
        "CARGO_TARGET_TMPDIR",
    ] {
        if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
            return false;
        }
    }
    true
}

/// Reports produced inside plugin validators and test hosts are developer noise, not user
/// failures: they are neither persisted nor dispatched/uploaded, and any legacy files found on
/// disk are discarded.
#[must_use]
pub(crate) fn is_dev_tool_host(host_process: &str) -> bool {
    let name = host_process
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(host_process)
        .to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(
        stem,
        "clap-validator"
            | "pluginval"
            | "validator"
            | "validator64"
            | "vstvalidator"
            | "vst3-validator"
            | "auval"
            | "auvaltool"
            | "aax-validator"
            | "dsh"
    ) || stem.starts_with("cargo-moose")
        || stem.starts_with("minihost")
}

fn env_is_truthy(key: &str) -> bool {
    std::env::var(key).is_ok_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("0")
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
            && !trimmed.eq_ignore_ascii_case("off")
    })
}

/// Validates that `url` is a well-formed `https://host[/path]` endpoint with no whitespace or
/// control characters.
#[must_use]
pub(crate) fn is_valid_https_endpoint(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty()
        || url.len() > 512
        || url
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'"' || b == b'\'' || b == b'\\')
    {
        return false;
    }
    let host = rest.split('/').next().unwrap_or("");
    let host_only = host.split(':').next().unwrap_or("");
    !host_only.is_empty() && !host_only.contains('@') && host_only.contains('.')
}

/// Strips OS home-directory usernames and email-like tokens from diagnostic strings while
/// preserving crate-relative paths (e.g. `moose-core/src/...`) for debugging.
#[must_use]
pub(crate) fn redact_text(input: &str) -> String {
    let s = redact_home_paths(input);
    redact_emails(&s)
}

fn redact_home_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(prefix_len) = match_home_prefix(&input[i..]) {
            let prefix = &input[i..i + prefix_len];
            let sep = if prefix.contains('\\') { '\\' } else { '/' };
            out.push_str(prefix);
            i += prefix_len;
            let user_start = i;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'/'
                    || b == b'\\'
                    || b.is_ascii_whitespace()
                    || b == b':'
                    || b == b'"'
                    || b == b'\''
                    || b == b')'
                {
                    break;
                }
                i += 1;
            }
            if i > user_start {
                out.push_str("<user>");
            } else {
                let _ = sep;
            }
            continue;
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_home_prefix(s: &str) -> Option<usize> {
    if s.starts_with("/Users/") {
        return Some("/Users/".len());
    }
    if s.starts_with("/home/") {
        return Some("/home/".len());
    }
    let b = s.as_bytes();
    if b.len() >= 9
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
        && b[3..8].eq_ignore_ascii_case(b"users")
        && (b[8] == b'\\' || b[8] == b'/')
    {
        return Some(9);
    }
    None
}

fn redact_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for part in input.split_inclusive(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
    }) {
        let split_at = part
            .rfind(|c: char| {
                !c.is_whitespace() && !matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\'')
            })
            .map_or(0, |pos| {
                pos + part[pos..].chars().next().map_or(0, char::len_utf8)
            });
        let token = &part[..split_at];
        let trailing = &part[split_at..];
        if looks_like_email(token) {
            out.push_str("<email>");
        } else {
            out.push_str(token);
        }
        out.push_str(trailing);
    }
    out
}

fn looks_like_email(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'))
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

/// Returns a redacted copy of `report` safe to leave the local machine.
#[must_use]
pub(crate) fn redact_report(report: &DiagnosticsReport) -> DiagnosticsReport {
    let mut r = report.clone();
    r.host_name = redact_text(&r.host_name);
    r.host_process = redact_text(&r.host_process);
    r.gpu_adapter = redact_text(&r.gpu_adapter);
    r.gpu_driver_version = redact_text(&r.gpu_driver_version);
    for bc in &mut r.breadcrumbs {
        bc.detail = redact_text(&bc.detail);
    }
    if let Some(p) = &mut r.panic {
        p.location = redact_text(&p.location);
        p.message = redact_text(&p.message);
        p.backtrace = redact_text(&p.backtrace);
    }
    if let Some(nc) = &mut r.native_crash {
        nc.module_name = redact_text(&nc.module_name);
    }
    r
}

/// Builds the `schema: 2` envelope accepted by `/api/support/mui`:
/// `{"schema":2,"report_id":"<sha256(report_json)>","report_json":"<json>"}`.
///
/// Returns `None` if the redacted report exceeds [`MAX_REPORT_JSON_BYTES`] even after trimming
/// the panic backtrace.
#[must_use]
pub(crate) fn build_v2_envelope(report: &DiagnosticsReport) -> Option<(String, String)> {
    let mut redacted = redact_report(report);
    let mut report_json = redacted.to_json();
    if report_json.len() > MAX_REPORT_JSON_BYTES {
        if let Some(p) = &mut redacted.panic {
            let mut end = p.backtrace.len().min(4096);
            while end > 0 && !p.backtrace.is_char_boundary(end) {
                end -= 1;
            }
            p.backtrace.truncate(end);
        }
        report_json = redacted.to_json();
    }
    if report_json.len() > MAX_REPORT_JSON_BYTES {
        return None;
    }
    let report_id = sha256_hex(report_json.as_bytes());
    let mut envelope = String::with_capacity(report_json.len() + 128);
    envelope.push_str(r#"{"schema":2,"report_id":""#);
    envelope.push_str(&report_id);
    envelope.push_str(r#"","report_json":"#);
    push_json_escaped(&mut envelope, &report_json);
    envelope.push('}');
    Some((report_id, envelope))
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase 64-char hex.
#[must_use]
#[expect(
    clippy::many_single_char_names,
    reason = "FIPS 180-4 SHA-256 specification working variables (a..g, h, w)"
)]
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.chunks_exact(64) {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let o = i * 4;
            *slot = u32::from_be_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

/// Posts a JSON body to an `https://` endpoint, returning `true` only on HTTP 2xx.
#[must_use]
pub(crate) fn post_json(url: &str, body: &[u8]) -> bool {
    if !is_valid_https_endpoint(url) || body.len() > 140 * 1024 {
        return false;
    }
    post_json_platform(url, body)
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn post_json_platform(url: &str, body: &[u8]) -> bool {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER,
        WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen,
        WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReceiveResponse, WinHttpSendRequest,
        WinHttpSetTimeouts,
    };

    let Some((host, port, path)) = split_https_url(url) else {
        return false;
    };
    let ua = wide("moose-diagnostics/1");
    let host_w = wide(host);
    let verb_w = wide("POST");
    let path_w = wide(path);
    let headers_w = wide("Content-Type: application/json\r\n");

    // SAFETY: WinHTTP handles are checked for null and closed in reverse creation order.
    unsafe {
        let session = WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        );
        if session.is_null() {
            return false;
        }
        let _ = WinHttpSetTimeouts(session, 3_000, 3_000, 5_000, 8_000);
        let connect = WinHttpConnect(session, host_w.as_ptr(), port, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return false;
        }
        let request = WinHttpOpenRequest(
            connect,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return false;
        }
        let body_len = u32::try_from(body.len()).unwrap_or(0);
        let hdr_len = u32::try_from(headers_w.len().saturating_sub(1)).unwrap_or(0);
        let sent = WinHttpSendRequest(
            request,
            headers_w.as_ptr(),
            hdr_len,
            body.as_ptr() as *mut core::ffi::c_void,
            body_len,
            body_len,
            0,
        ) != 0;
        let ok = if sent && WinHttpReceiveResponse(request, null_mut()) != 0 {
            let mut status: u32 = 0;
            let mut status_len = u32::try_from(core::mem::size_of::<u32>()).unwrap_or(4);
            WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &raw mut status_len,
                null_mut(),
            ) != 0
                && (200..300).contains(&status)
        } else {
            false
        };
        let _ = WinHttpCloseHandle(request);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
        ok
    }
}

#[cfg(target_os = "windows")]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn split_https_url(url: &str) -> Option<(&str, u16, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 443u16),
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port, path))
}

#[cfg(all(unix, not(miri)))]
fn post_json_platform(url: &str, body: &[u8]) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // `/usr/bin/curl` first (never a PATH-hijacked binary on FHS systems); NixOS, Guix and
    // other non-FHS distros only have curl on PATH.
    let curl = if std::path::Path::new("/usr/bin/curl").is_file() {
        "/usr/bin/curl"
    } else {
        "curl"
    };
    let Ok(mut child) = Command::new(curl)
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "3",
            "--max-time",
            "8",
            "--max-filesize",
            "65536",
            "-sS",
            "--fail",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(body).is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    child.wait().is_ok_and(|st| st.success())
}

#[cfg(test)]
mod dev_tool_tests {
    #[test]
    fn validators_are_dev_tools_and_daws_are_not() {
        for host in [
            "clap-validator",
            "/usr/bin/pluginval",
            "C:\\x\\VSTValidator.exe",
            "vst3-validator",
            "minihost",
            "minihost-cli",
            "minihost_cpp.exe",
            "minihost_vst3",
            "validator64",
            "auvaltool",
        ] {
            assert!(super::is_dev_tool_host(host), "{host}");
        }
        for host in [
            "reaper",
            "Bitwig Studio",
            "Studio Pro.exe",
            "FL64.exe",
            "Logic Pro X",
        ] {
            assert!(!super::is_dev_tool_host(host), "{host}");
        }
    }
}

#[cfg(any(miri, not(any(target_os = "windows", unix))))]
fn post_json_platform(_url: &str, _body: &[u8]) -> bool {
    false
}
