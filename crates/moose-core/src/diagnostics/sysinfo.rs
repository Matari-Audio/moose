//! Cross-platform system-information collection, PII redaction, and support bundle formatting.
//!
//! Strictly off-audio-thread. Uses safe `std` APIs and read-only OS metadata files
//! (`/proc/meminfo`, `/proc/cpuinfo`, `/etc/os-release`, `SystemVersion.plist`) with
//! safe fallbacks so no `unsafe` FFI or subprocess spawning is required.

use std::fmt::Write as _;

/// Caller-supplied plugin, host, and build metadata passed into [`collect`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectOptions<'a> {
    /// Human-readable plugin name.
    pub plugin_name: &'a str,
    /// Plugin semantic version string.
    pub version: &'a str,
    /// Build git commit SHA (falls back to build-time/runtime env when empty).
    pub git_sha: &'a str,
    /// Build date string (falls back to `MOOSE_BUILD_DATE` when empty).
    pub build_date: &'a str,
    /// Plugin format label (e.g. `"CLAP"`, `"VST3"`, `"AU"`, `"AAX"`, `"Standalone"`).
    pub format: &'a str,
    /// Host DAW name (falls back to host executable basename when empty).
    pub host_daw: &'a str,
    /// Active GPU renderer / backend description (e.g. `"Vulkan (AMD Radeon)"`, `"Metal"`).
    pub gpu_renderer: &'a str,
}

/// Snapshot of plugin, host, OS, CPU, memory, and GPU diagnostics metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemInfo {
    /// Plugin display name.
    pub plugin_name: String,
    /// Plugin version string.
    pub version: String,
    /// Build git SHA (empty if unavailable).
    pub git_sha: String,
    /// Build date string (empty if unavailable).
    pub build_date: String,
    /// Plugin format (e.g. `CLAP`, `VST3`, `AU`, `Standalone`).
    pub format: String,
    /// Host DAW name or host executable basename.
    pub host_daw: String,
    /// Operating system name and version.
    pub os: String,
    /// CPU target architecture (e.g. `x86_64`, `aarch64`).
    pub arch: String,
    /// Logical CPU core count available to the process.
    pub cpu_cores: usize,
    /// Detected CPU SIMD / instruction-set features.
    pub cpu_features: Vec<String>,
    /// Total system physical memory in MiB (`0` when unavailable).
    pub total_ram_mb: u64,
    /// Active GPU renderer or graphics backend name.
    pub gpu_renderer: String,
}

/// Collects best-effort system and environment metadata without touching audio threads.
#[must_use]
pub fn collect(options: &CollectOptions<'_>) -> SystemInfo {
    let plugin_name = non_empty_or(options.plugin_name, "unknown");
    let version = non_empty_or(options.version, "0.0.0");
    let git_sha = super::current_git_sha(options.git_sha);
    let build_date = resolve_build_date(options.build_date);
    let format = non_empty_or(options.format, "unknown");
    let host_daw = if options.host_daw.trim().is_empty() {
        super::platform::host_process_name()
    } else {
        options.host_daw.trim().to_owned()
    };
    let os = {
        let detected = super::platform::os_version_string();
        if detected.is_empty() {
            std::env::consts::OS.to_owned()
        } else {
            detected
        }
    };
    let arch = std::env::consts::ARCH.to_owned();
    let cpu_cores = detect_cpu_cores();
    let cpu_features = detect_cpu_features();
    let total_ram_mb = detect_total_ram_mb();
    let gpu_renderer = non_empty_or(options.gpu_renderer, "unknown");

    SystemInfo {
        plugin_name,
        version,
        git_sha,
        build_date,
        format,
        host_daw,
        os,
        arch,
        cpu_cores,
        cpu_features,
        total_ram_mb,
        gpu_renderer,
    }
}

/// Redacts user home directories and usernames read from the current process environment.
///
/// Scrubs `$HOME`, `$USER`, `$LOGNAME`, `%USERPROFILE%`, and `%USERNAME%` cleanly,
/// replacing home paths with `<HOME>` and standalone username occurrences with `<USER>`.
#[must_use]
pub fn redact_pii(text: &str) -> String {
    #[cfg(miri)]
    {
        text.to_owned()
    }
    #[cfg(not(miri))]
    {
        let mut homes = Vec::new();
        for key in ["HOME", "USERPROFILE"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    homes.push(trimmed.to_owned());
                }
            }
        }
        let mut users = Vec::new();
        for key in ["USER", "USERNAME", "LOGNAME"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    users.push(trimmed.to_owned());
                }
            }
        }
        let home_refs: Vec<&str> = homes.iter().map(String::as_str).collect();
        let user_refs: Vec<&str> = users.iter().map(String::as_str).collect();
        redact_pii_with(text, &home_refs, &user_refs)
    }
}

/// Deterministic PII redaction using explicit home-directory and username lists.
///
/// Home directories are scrubbed before usernames (longest first) so full paths such as
/// `/home/alice/project` become `<HOME>/project` rather than `/home/<USER>/project`.
#[must_use]
pub fn redact_pii_with(text: &str, home_dirs: &[&str], usernames: &[&str]) -> String {
    let mut out = text.to_owned();

    // Collect home directory variants (verbatim, trimmed trailing separators, and forward/backslash forms).
    let mut home_patterns: Vec<String> = Vec::new();
    for raw in home_dirs {
        let trimmed = raw.trim().trim_end_matches(['/', '\\']);
        if trimmed.len() < 2 {
            continue;
        }
        push_unique(&mut home_patterns, trimmed.to_owned());
        if trimmed.contains('\\') {
            push_unique(&mut home_patterns, trimmed.replace('\\', "/"));
        }
    }
    // Longest paths first so nested or more specific prefixes win.
    home_patterns.sort_by_key(|a| std::cmp::Reverse(a.len()));

    for pat in &home_patterns {
        out = replace_case_aware(
            &out,
            pat,
            "<HOME>",
            pat.contains('\\') || is_windows_drive_path(pat),
        );
    }

    let mut user_patterns: Vec<&str> = usernames
        .iter()
        .map(|s| s.trim())
        .filter(|s| s.len() >= 2)
        .collect();
    user_patterns.sort_by_key(|a| std::cmp::Reverse(a.len()));
    user_patterns.dedup();

    for user in user_patterns {
        out = out.replace(user, "<USER>");
    }

    out
}

/// Formats a clean, PII-redacted system-info text bundle suitable for clipboard copy
/// or issue templates.
#[must_use]
pub fn format_bundle(info: &SystemInfo, extra: Option<&str>) -> String {
    let mut raw = String::with_capacity(512);
    let _ = writeln!(raw, "Plugin: {} {}", info.plugin_name, info.version);
    if !info.git_sha.trim().is_empty() {
        let _ = writeln!(raw, "Git SHA: {}", info.git_sha.trim());
    }
    if !info.build_date.trim().is_empty() {
        let _ = writeln!(raw, "Build Date: {}", info.build_date.trim());
    }
    let _ = writeln!(raw, "Format: {}", info.format);
    let _ = writeln!(raw, "Host DAW: {}", info.host_daw);
    let _ = writeln!(raw, "OS: {} ({})", info.os, info.arch);
    let _ = writeln!(raw, "CPU Cores: {}", info.cpu_cores);
    if info.cpu_features.is_empty() {
        let _ = writeln!(raw, "CPU Features: none");
    } else {
        let _ = writeln!(raw, "CPU Features: {}", info.cpu_features.join(", "));
    }
    if info.total_ram_mb > 0 {
        let _ = writeln!(raw, "Total RAM: {} MB", info.total_ram_mb);
    } else {
        let _ = writeln!(raw, "Total RAM: unknown");
    }
    let _ = writeln!(raw, "GPU Renderer: {}", info.gpu_renderer);

    if let Some(extra_text) = extra.map(str::trim).filter(|s| !s.is_empty()) {
        raw.push('\n');
        raw.push_str(extra_text);
        raw.push('\n');
    }

    redact_pii(&raw)
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn resolve_build_date(explicit: &str) -> String {
    let trimmed = explicit.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    option_env!("MOOSE_BUILD_DATE")
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn detect_cpu_cores() -> usize {
    #[cfg(miri)]
    {
        1
    }
    #[cfg(not(miri))]
    {
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
    }
}

fn detect_cpu_features() -> Vec<String> {
    #[cfg(miri)]
    {
        Vec::new()
    }
    #[cfg(not(miri))]
    {
        let mut features = Vec::new();

        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            for (present, label) in [
                (std::arch::is_x86_feature_detected!("sse2"), "SSE2"),
                (std::arch::is_x86_feature_detected!("sse3"), "SSE3"),
                (std::arch::is_x86_feature_detected!("ssse3"), "SSSE3"),
                (std::arch::is_x86_feature_detected!("sse4.1"), "SSE4.1"),
                (std::arch::is_x86_feature_detected!("sse4.2"), "SSE4.2"),
                (std::arch::is_x86_feature_detected!("avx"), "AVX"),
                (std::arch::is_x86_feature_detected!("avx2"), "AVX2"),
                (std::arch::is_x86_feature_detected!("fma"), "FMA"),
                (std::arch::is_x86_feature_detected!("avx512f"), "AVX512F"),
            ] {
                if present {
                    features.push(label.to_owned());
                }
            }
        }

        #[cfg(target_arch = "aarch64")]
        {
            features.push("NEON".to_owned());
        }

        #[cfg(target_os = "linux")]
        if features.is_empty()
            && let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo")
        {
            features = parse_proc_cpuinfo_features(&cpuinfo);
        }

        features
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_cpuinfo_features(cpuinfo: &str) -> Vec<String> {
    let Some(flags_line) = cpuinfo.lines().find_map(|line| {
        let (key, val) = line.split_once(':')?;
        let key = key.trim();
        (key == "flags" || key == "Features").then_some(val)
    }) else {
        return Vec::new();
    };

    let known = [
        ("sse2", "SSE2"),
        ("pni", "SSE3"),
        ("sse3", "SSE3"),
        ("ssse3", "SSSE3"),
        ("sse4_1", "SSE4.1"),
        ("sse4_2", "SSE4.2"),
        ("avx", "AVX"),
        ("avx2", "AVX2"),
        ("fma", "FMA"),
        ("avx512f", "AVX512F"),
        ("asimd", "NEON"),
        ("neon", "NEON"),
        ("sve", "SVE"),
    ];

    let mut out = Vec::new();
    for token in flags_line.split_whitespace() {
        for &(raw, label) in &known {
            if token == raw {
                push_unique(&mut out, label.to_owned());
            }
        }
    }
    out
}

fn detect_total_ram_mb() -> u64 {
    #[cfg(all(target_os = "linux", not(miri)))]
    {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|content| parse_proc_meminfo_mb(&content))
            .unwrap_or(0)
    }
    #[cfg(not(all(target_os = "linux", not(miri))))]
    {
        0
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_meminfo_mb(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb_str = line.strip_prefix("MemTotal:")?.split_whitespace().next()?;
    let kb: u64 = kb_str.parse().ok()?;
    Some(kb / 1024)
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.iter().any(|existing| existing == &value) {
        list.push(value);
    }
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn replace_case_aware(
    haystack: &str,
    needle: &str,
    replacement: &str,
    case_insensitive: bool,
) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    if !case_insensitive {
        return haystack.replace(needle, replacement);
    }

    // ASCII case-insensitive replacement preserves non-ASCII characters safely.
    if !needle.is_ascii() {
        return haystack.replace(needle, replacement);
    }

    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0;

    while let Some(rel_idx) = hay_lower[cursor..].find(&needle_lower) {
        let start = cursor + rel_idx;
        out.push_str(&haystack[cursor..start]);
        out.push_str(replacement);
        cursor = start + needle.len();
    }
    out.push_str(&haystack[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_pii_scrubs_unix_and_windows_paths_and_usernames() {
        let input = "\
Log: /home/alice/plugins/preset.json
Win: C:\\Users\\Alice\\AppData\\Local\\Audio\\crash.log
WinSlash: c:/users/alice/Documents/session.als
User: alice logged in";

        let redacted = redact_pii_with(
            input,
            &["/home/alice", r"C:\Users\Alice"],
            &["alice", "Alice"],
        );

        assert!(!redacted.contains("alice"));
        assert!(!redacted.contains("Alice"));
        assert!(redacted.contains("Log: <HOME>/plugins/preset.json"));
        assert!(redacted.contains(r"Win: <HOME>\AppData\Local\Audio\crash.log"));
        assert!(redacted.contains("WinSlash: <HOME>/Documents/session.als"));
        assert!(redacted.contains("User: <USER> logged in"));
    }

    #[test]
    fn redact_pii_ignores_empty_and_single_char_entries() {
        let input = "path /tmp/a/file.txt";
        let redacted = redact_pii_with(input, &["", "/"], &["", "a"]);
        assert_eq!(redacted, input);
    }

    #[test]
    fn format_bundle_includes_all_fields_and_optional_extra() {
        let info = SystemInfo {
            plugin_name: "SynthLab".to_owned(),
            version: "2.1.0".to_owned(),
            git_sha: "abc1234".to_owned(),
            build_date: "2026-12-18".to_owned(),
            format: "CLAP".to_owned(),
            host_daw: "REAPER".to_owned(),
            os: "Linux 6.12".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_cores: 16,
            cpu_features: vec!["SSE2".to_owned(), "AVX2".to_owned(), "FMA".to_owned()],
            total_ram_mb: 32768,
            gpu_renderer: "Vulkan (RADV)".to_owned(),
        };

        let bundle = format_bundle(&info, Some("Recent error: failed to open preset"));
        assert!(bundle.contains("Plugin: SynthLab 2.1.0"));
        assert!(bundle.contains("Git SHA: abc1234"));
        assert!(bundle.contains("Build Date: 2026-12-18"));
        assert!(bundle.contains("Format: CLAP"));
        assert!(bundle.contains("Host DAW: REAPER"));
        assert!(bundle.contains("OS: Linux 6.12 (x86_64)"));
        assert!(bundle.contains("CPU Cores: 16"));
        assert!(bundle.contains("CPU Features: SSE2, AVX2, FMA"));
        assert!(bundle.contains("Total RAM: 32768 MB"));
        assert!(bundle.contains("GPU Renderer: Vulkan (RADV)"));
        assert!(bundle.contains("Recent error: failed to open preset"));
    }

    #[test]
    fn format_bundle_omits_empty_optional_fields() {
        let info = SystemInfo {
            plugin_name: "Gain".to_owned(),
            version: "1.0.0".to_owned(),
            git_sha: String::new(),
            build_date: String::new(),
            format: "VST3".to_owned(),
            host_daw: "Bitwig".to_owned(),
            os: "macOS 15".to_owned(),
            arch: "aarch64".to_owned(),
            cpu_cores: 10,
            cpu_features: Vec::new(),
            total_ram_mb: 0,
            gpu_renderer: "Metal".to_owned(),
        };

        let bundle = format_bundle(&info, Some("   "));
        assert!(!bundle.contains("Git SHA:"));
        assert!(!bundle.contains("Build Date:"));
        assert!(bundle.contains("CPU Features: none"));
        assert!(bundle.contains("Total RAM: unknown"));
    }

    #[test]
    fn parses_proc_meminfo_and_cpuinfo() {
        let meminfo = "MemTotal:       49152000 kB\nMemFree:        12345678 kB\n";
        assert_eq!(parse_proc_meminfo_mb(meminfo), Some(48_000));

        let cpuinfo = "processor\t: 0\nflags\t\t: fpu sse2 pni ssse3 sse4_1 sse4_2 avx avx2 fma\n";
        assert_eq!(
            parse_proc_cpuinfo_features(cpuinfo),
            vec![
                "SSE2", "SSE3", "SSSE3", "SSE4.1", "SSE4.2", "AVX", "AVX2", "FMA"
            ]
        );
    }

    #[test]
    fn collect_populates_basic_runtime_fields() {
        let info = collect(&CollectOptions {
            plugin_name: "TestPlugin",
            version: "0.1.0",
            format: "Standalone",
            ..CollectOptions::default()
        });
        assert_eq!(info.plugin_name, "TestPlugin");
        assert_eq!(info.version, "0.1.0");
        assert_eq!(info.format, "Standalone");
        assert_ne!(info.os, "");
        assert_ne!(info.arch, "");
        assert!(info.cpu_cores >= 1);
    }
}
