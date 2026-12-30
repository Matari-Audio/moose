//! Structured, privacy-safe installer errors preserving stage and raw OS error codes.

use std::fmt;
use std::io;
use std::path::Path;

const MAX_DETAIL_CHARS: usize = 200;

/// Operation stage in the self-update pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallStage {
    Verify,
    Prepare,
    Download,
    Unpack,
    Stage,
    Backup,
    Swap,
    Rollback,
    Elevate,
}

impl InstallStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Prepare => "prepare",
            Self::Download => "download",
            Self::Unpack => "unpack",
            Self::Stage => "stage",
            Self::Backup => "backup",
            Self::Swap => "swap",
            Self::Rollback => "rollback",
            Self::Elevate => "elevate",
        }
    }
}

/// Outcome of rolling back a partial swap after a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RollbackStatus {
    Ok,
    Failed {
        kind: &'static str,
        raw_os_error: Option<i32>,
    },
}

impl RollbackStatus {
    #[must_use]
    pub fn failed(error: &io::Error) -> Self {
        Self::Failed {
            kind: io_kind_label(error.kind()),
            raw_os_error: error.raw_os_error(),
        }
    }
}

/// Structured failure from an update installation step.
///
/// Formats into a compact, locale-independent telemetry string with stage, operation,
/// raw OS error code (when available), and zero user filesystem paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallError {
    /// The user explicitly cancelled an OS administrator elevation prompt (e.g. macOS `-128`).
    Cancelled {
        stage: InstallStage,
        tool: &'static str,
        code: Option<i32>,
    },
    /// A filesystem or OS I/O error at `stage`.
    Io {
        stage: InstallStage,
        op: &'static str,
        kind: &'static str,
        raw_os_error: Option<i32>,
        target_shape: Option<&'static str>,
        rollback: Option<RollbackStatus>,
    },
    /// An external OS helper exited with a nonzero status.
    ///
    /// Carries only allow-listed reason tokens and numeric codes — never raw external stderr text.
    Process {
        stage: InstallStage,
        tool: &'static str,
        exit_code: Option<i32>,
        reason: &'static str,
        error_code: Option<i32>,
    },
    /// A non-I/O verification or format error (sanitized, path-free).
    Message { stage: InstallStage, detail: String },
}

impl InstallError {
    #[must_use]
    pub fn io(
        stage: InstallStage,
        op: &'static str,
        error: &io::Error,
        target_shape: Option<&'static str>,
    ) -> Self {
        Self::Io {
            stage,
            op,
            kind: io_kind_label(error.kind()),
            raw_os_error: error.raw_os_error(),
            target_shape,
            rollback: None,
        }
    }

    #[must_use]
    pub fn message(stage: InstallStage, detail: impl AsRef<str>) -> Self {
        Self::Message {
            stage,
            detail: sanitize_telemetry_text(detail.as_ref()),
        }
    }

    #[must_use]
    pub fn process(
        stage: InstallStage,
        tool: &'static str,
        exit_code: Option<i32>,
        stderr: &[u8],
    ) -> Self {
        let text = String::from_utf8_lossy(stderr);
        Self::Process {
            stage,
            tool,
            exit_code,
            reason: classify_process_reason(&text),
            error_code: extract_process_error_code(&text),
        }
    }

    #[must_use]
    pub const fn cancelled(stage: InstallStage, tool: &'static str, code: Option<i32>) -> Self {
        Self::Cancelled { stage, tool, code }
    }

    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }

    #[cfg(test)]
    #[must_use]
    pub const fn stage(&self) -> InstallStage {
        match self {
            Self::Cancelled { stage, .. }
            | Self::Io { stage, .. }
            | Self::Process { stage, .. }
            | Self::Message { stage, .. } => *stage,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io { raw_os_error, .. } => *raw_os_error,
            Self::Cancelled { .. } | Self::Process { .. } | Self::Message { .. } => None,
        }
    }

    #[must_use]
    pub fn with_rollback(mut self, status: Option<RollbackStatus>) -> Self {
        if let Self::Io { rollback, .. } = &mut self {
            *rollback = status;
        }
        self
    }

    /// Formats a failure associated with a specific bundle filename (never a directory path).
    #[must_use]
    pub fn for_bundle(&self, bundle_name: &str) -> String {
        let clean_name = Path::new(bundle_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bundle");
        format!("{clean_name}: {self}")
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled { stage, tool, code } => {
                write!(f, "stage={} tool={tool} outcome=cancelled", stage.as_str())?;
                if let Some(code) = code {
                    write!(f, " code={code}")?;
                }
                Ok(())
            }
            Self::Io {
                stage,
                op,
                kind,
                raw_os_error,
                target_shape,
                rollback,
            } => {
                write!(f, "stage={} op={op} kind={kind}", stage.as_str())?;
                if let Some(code) = raw_os_error {
                    write!(f, " os_error={code}")?;
                }
                if let Some(shape) = target_shape {
                    write!(f, " shape={shape}")?;
                }
                if let Some(rb) = rollback {
                    match rb {
                        RollbackStatus::Ok => write!(f, " rollback=ok")?,
                        RollbackStatus::Failed { kind, raw_os_error } => {
                            write!(
                                f,
                                " stage={} rollback=failed kind={kind}",
                                InstallStage::Rollback.as_str()
                            )?;
                            if let Some(code) = raw_os_error {
                                write!(f, " rollback_os_error={code}")?;
                            }
                        }
                    }
                }
                Ok(())
            }
            Self::Process {
                stage,
                tool,
                exit_code,
                reason,
                error_code,
            } => {
                write!(f, "stage={} tool={tool}", stage.as_str())?;
                if let Some(code) = exit_code {
                    write!(f, " exit={code}")?;
                }
                write!(f, " reason={reason}")?;
                if let Some(code) = error_code {
                    write!(f, " code={code}")?;
                }
                Ok(())
            }
            Self::Message { stage, detail } => {
                write!(f, "stage={} {detail}", stage.as_str())
            }
        }
    }
}

/// Classifies the on-disk shape of `path` without recording the path itself.
#[must_use]
pub fn path_shape(path: &Path) -> Option<&'static str> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Some("symlink"),
        Ok(meta) if meta.is_dir() => Some("dir"),
        Ok(meta) if meta.is_file() => Some("file"),
        Ok(_) => Some("other"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some("missing"),
        Err(_) => None,
    }
}

/// Stable, English, locale-independent name for `io::ErrorKind`.
#[must_use]
pub const fn io_kind_label(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::AlreadyExists => "already_exists",
        io::ErrorKind::InvalidInput => "invalid_input",
        io::ErrorKind::InvalidData => "invalid_data",
        io::ErrorKind::TimedOut => "timed_out",
        io::ErrorKind::Interrupted => "interrupted",
        io::ErrorKind::Unsupported => "unsupported",
        io::ErrorKind::UnexpectedEof => "unexpected_eof",
        io::ErrorKind::WouldBlock => "would_block",
        io::ErrorKind::WriteZero => "write_zero",
        io::ErrorKind::DirectoryNotEmpty => "directory_not_empty",
        io::ErrorKind::IsADirectory => "is_a_directory",
        io::ErrorKind::NotADirectory => "not_a_directory",
        io::ErrorKind::ReadOnlyFilesystem => "read_only_fs",
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::CrossesDevices => "crosses_devices",
        io::ErrorKind::ResourceBusy => "resource_busy",
        io::ErrorKind::ExecutableFileBusy => "executable_busy",
        _ => "other",
    }
}

/// Maps external helper stderr (`osascript`, `powershell`, `ditto`, `pkgutil`) onto a
/// closed, privacy-safe set of reason tokens so raw user text or paths never enter telemetry.
#[must_use]
fn classify_process_reason(stderr: &str) -> &'static str {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("not authorized")
        || lower.contains("operation not permitted")
    {
        "permission_denied"
    } else if lower.contains("already exists") || lower.contains("file exists") {
        "already_exists"
    } else if lower.contains("no such file")
        || lower.contains("cannot find")
        || lower.contains("not found")
    {
        "not_found"
    } else if lower.contains("did not match")
        || lower.contains("checksum")
        || lower.contains("shasum")
    {
        "hash_mismatch"
    } else if lower.contains("no space left") || lower.contains("disk full") {
        "disk_full"
    } else if lower.contains("read-only file system") {
        "read_only_fs"
    } else if lower.contains("being used by another process")
        || lower.contains("resource busy")
        || lower.contains("in use")
    {
        "busy_or_locked"
    } else if lower.contains("invalid package")
        || lower.contains("not a valid")
        || lower.contains("signature")
        || lower.contains("untrusted")
    {
        "pkg_invalid"
    } else if lower.contains("unzip") || lower.contains("end-of-central-directory") {
        "unzip_failed"
    } else if lower.contains("installer:")
        || lower.contains("failed to install")
        || lower.contains("install failed")
    {
        "installer_failed"
    } else if lower.contains("authorization") || lower.contains("privilege") {
        "elevation_denied"
    } else {
        "nonzero_exit"
    }
}

/// Extracts a terminal parenthesized numeric error code (e.g. `(-128)`, `(126)`) or an
/// `os error N` code from helper stderr.
#[must_use]
pub fn trailing_parenthesized_code(stderr: &str) -> Option<i32> {
    let trimmed = stderr.trim_end();
    let without_close = trimmed.strip_suffix(')')?;
    let open = without_close.rfind('(')?;
    let digits = &without_close[open + 1..];
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i32>().ok()
}

fn extract_process_error_code(stderr: &str) -> Option<i32> {
    if let Some(code) = trailing_parenthesized_code(stderr) {
        return Some(code);
    }
    let lower = stderr.to_ascii_lowercase();
    if let Some(pos) = lower.find("os error ") {
        let rest = &stderr[pos + "os error ".len()..];
        let digits: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Ok(code) = digits.parse::<i32>() {
            return Some(code);
        }
    }
    None
}

/// Strips filesystem paths, `file://` URIs, emails, and control characters from external
/// error text so installer telemetry never leaks usernames or directory layouts.
#[must_use]
pub fn sanitize_telemetry_text(raw: &str) -> String {
    let normalized = collapse_whitespace(raw);
    let redacted_paths = redact_paths(&normalized);
    let scrubbed_fragments = redact_remaining_path_tokens(&redacted_paths);
    let redacted = redact_emails(&scrubbed_fragments);
    truncate_chars(&collapse_whitespace(&redacted), MAX_DETAIL_CHARS)
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn redact_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Quoted strings containing a path root are redacted as a single `<path>`.
        // For single quotes, require a boundary before the opening quote and after the closing
        // quote so apostrophes inside names (e.g. `O'Connor`) do not prematurely terminate paths.
        if bytes[i] == b'"'
            && let Some(end_rel) = input[i + 1..].find('"')
        {
            let inner = &input[i + 1..i + 1 + end_rel];
            if starts_with_path_root(inner.as_bytes(), 0) {
                out.push_str("<path>");
                i += end_rel + 2;
                continue;
            }
        }
        let quote_boundary_before = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b':' | b'=' | b'(' | b'[' | b'<' | b',' | b';'
            );
        if quote_boundary_before
            && bytes[i] == b'\''
            && let Some(end_idx) = find_closing_single_quote(bytes, i + 1)
        {
            let inner = &input[i + 1..end_idx];
            if starts_with_path_root(inner.as_bytes(), 0) {
                out.push_str("<path>");
                i = end_idx + 1;
                continue;
            }
        }

        let boundary_before = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b':' | b'=' | b'(' | b'[' | b'<' | b',' | b';' | b'"' | b'\''
            );

        if boundary_before && starts_with_path_root(bytes, i) {
            let end = consume_unquoted_path(bytes, i);
            out.push_str("<path>");
            i = end;
            continue;
        }

        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_closing_single_quote(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            let after_ok = j + 1 == bytes.len()
                || bytes[j + 1].is_ascii_whitespace()
                || matches!(bytes[j + 1], b':' | b';' | b',' | b')' | b']' | b'>' | b'.');
            if after_ok {
                return Some(j);
            }
        }
        j += 1;
    }
    None
}

fn starts_with_path_root(bytes: &[u8], i: usize) -> bool {
    let rest = &bytes[i..];
    // file:// URI
    if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"file://") {
        return true;
    }
    // Windows UNC or extended-length path: \\server\share or \\?\C:\...
    if rest.len() >= 3 && rest[0] == b'\\' && rest[1] == b'\\' && !rest[2].is_ascii_whitespace() {
        return true;
    }
    // Windows drive path: C:\... or C:/...
    if rest.len() >= 3
        && rest[0].is_ascii_alphabetic()
        && rest[1] == b':'
        && (rest[2] == b'\\' || rest[2] == b'/')
    {
        return true;
    }
    // Home-relative path: ~/...
    if rest.len() >= 2 && rest[0] == b'~' && (rest[1] == b'/' || rest[1] == b'\\') {
        return true;
    }
    // Unix absolute path: /foo... (avoid matching bare `/` or `/ ` or `(-1)`).
    if rest.len() >= 2 && rest[0] == b'/' && is_path_segment_char(rest[1]) {
        return true;
    }
    false
}

fn is_path_segment_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'~' | b'+')
}

fn is_path_stop_char(b: u8) -> bool {
    matches!(b, b'"' | b';' | b',' | b')' | b']' | b'>' | b'\n' | b'\r')
}

/// Defense-in-depth pass: any remaining token containing a path separator (`/` or `\`) is
/// redacted to `<path>` so fragmented or unusually quoted paths can never leak.
fn redact_remaining_path_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_was_path = false;
    for (idx, token) in input.split(' ').enumerate() {
        let is_path_like = token.contains('/') || token.contains('\\');
        if is_path_like {
            if !prev_was_path {
                if idx > 0 {
                    out.push(' ');
                }
                out.push_str("<path>");
                prev_was_path = true;
            }
            continue;
        }
        prev_was_path = token == "<path>";
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(token);
    }
    out
}

fn consume_unquoted_path(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start;

    loop {
        while i < len && !bytes[i].is_ascii_whitespace() && !is_path_stop_char(bytes[i]) {
            // Stop at a trailing `:` followed by whitespace/EOL (e.g. `cp: /Users/a/b: Permission denied`),
            // except for the drive-letter colon (`C:\`) or `file://`.
            if bytes[i] == b':'
                && i > start + 1
                && !(i >= start + 4 && bytes[i..].starts_with(b"://"))
                && (i + 1 == len || bytes[i + 1].is_ascii_whitespace())
            {
                return i;
            }
            i += 1;
        }
        // If followed by spaces and another path-bearing segment (e.g. `C:\Program Files\Common Files\a.vst3`
        // or `/Users/Alice Smith/Library/Application Support/a.zip`), keep consuming through that segment.
        if i < len && bytes[i] == b' ' && next_word_continues_path(bytes, i + 1) {
            i += 1;
            continue;
        }
        return i;
    }
}

fn next_word_continues_path(bytes: &[u8], mut j: usize) -> bool {
    let len = bytes.len();
    while j < len && !bytes[j].is_ascii_whitespace() && !is_path_stop_char(bytes[j]) {
        if bytes[j] == b'/' || bytes[j] == b'\\' {
            return true;
        }
        if bytes[j] == b':' && (j + 1 == len || bytes[j + 1].is_ascii_whitespace()) {
            return false;
        }
        j += 1;
    }
    false
}

fn redact_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, token) in input.split(' ').enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if let Some(at) = token.find('@') {
            let local = &token[..at];
            let domain = &token[at + 1..];
            if !local.is_empty() && domain.contains('.') && domain.len() >= 3 {
                out.push_str("<email>");
                continue;
            }
        }
        out.push_str(token);
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}
