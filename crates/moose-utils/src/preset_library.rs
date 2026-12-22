//! Unified preset library with bank layering, deterministic filtering,
//! atomic persistence, path-traversal protection, favorites JSON storage,
//! and snapshot-hash dirty tracking.
//!
//! Built directly on top of [`crate::presets::PresetStore`] with zero
//! external dependencies so format wrappers, editors, and CLI tools share
//! one consistent implementation.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::preset::{PresetMeta, parse_preset_file};
use crate::preset_browser::{match_spans, natural_cmp};
use crate::presets::{PresetError, PresetRef, PresetScope, PresetStore, enumerate_scope};
use crate::safe_filename;
use crate::state::{DeserializedState, deserialize_state};

/// Filename inside the user preset root storing favorite preset UUIDs.
pub const FAVORITES_FILE_NAME: &str = "favorites.json";

const FAVORITES_FORMAT_VERSION: u32 = 1;
/// Upper bound on favorites file size read into memory (4 MiB).
const MAX_FAVORITES_BYTES: u64 = 4 * 1024 * 1024;
/// Upper bound on JSON nesting depth to prevent stack exhaustion on hostile input.
const MAX_JSON_DEPTH: usize = 8;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// FNV-1a 64-bit content digest used for preset dirty-state tracking.
///
/// Uses the same offset basis and prime as [`crate::state::hash_plugin_id`].
#[must_use]
pub fn snapshot_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Returns `true` when `name` matches a Windows reserved device name
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`),
/// case-insensitively, ignoring any extension or trailing dots/spaces.
#[must_use]
pub fn is_windows_reserved_name(name: &str) -> bool {
    let trimmed = name.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches(char::is_whitespace);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_bytes(),
        b"CON"
            | b"PRN"
            | b"AUX"
            | b"NUL"
            | [b'C', b'O', b'M', b'1'..=b'9']
            | [b'L', b'P', b'T', b'1'..=b'9']
    )
}

/// Validate a single preset filename/display stem, rejecting empty input,
/// NUL/control characters, path separators, traversal segments (`.` / `..`),
/// NTFS reserved characters, and Windows reserved device names.
///
/// # Errors
///
/// Returns [`PresetError::InvalidName`] when the name is empty, or
/// [`PresetError::InvalidPath`] when traversal/control/separator characters
/// or Windows reserved device names are present.
pub fn validate_preset_name(raw: &str) -> Result<String, PresetError> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(PresetError::InvalidPath);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PresetError::InvalidName);
    }
    if matches!(trimmed, "." | "..")
        || trimmed.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
    {
        return Err(PresetError::InvalidPath);
    }
    let safe = safe_filename(trimmed);
    if safe.is_empty() {
        return Err(PresetError::InvalidName);
    }
    if is_windows_reserved_name(trimmed) || is_windows_reserved_name(&safe) {
        return Err(PresetError::InvalidPath);
    }
    Ok(safe)
}

/// Validate a relative preset subdirectory path (such as a category path),
/// rejecting absolute paths, drive prefixes, NUL/control characters, `..`
/// traversal segments, and Windows reserved device names.
///
/// Empty or whitespace-only input returns an empty [`PathBuf`] (meaning the
/// scope root itself).
///
/// # Errors
///
/// Returns [`PresetError::InvalidPath`] when any forbidden path construct
/// is detected.
pub fn validate_relative_path(raw: &str) -> Result<PathBuf, PresetError> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(PresetError::InvalidPath);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(PathBuf::new());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(PresetError::InvalidPath);
    }
    // Reject Windows drive prefixes such as `C:` or `C:\foo`.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PresetError::InvalidPath);
    }
    let mut out = PathBuf::new();
    for segment in trimmed.split(['/', '\\']) {
        let seg = segment.trim();
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(PresetError::InvalidPath);
        }
        if seg.contains([':', '<', '>', '"', '|', '?', '*']) {
            return Err(PresetError::InvalidPath);
        }
        let safe = safe_filename(seg);
        if safe.is_empty() || is_windows_reserved_name(seg) || is_windows_reserved_name(&safe) {
            return Err(PresetError::InvalidPath);
        }
        out.push(safe);
    }
    Ok(out)
}

/// Reject user preset category paths whose leading segment is `"packs"`
/// (ASCII case-insensitive), since `<user_root>/packs/` is reserved for
/// read-only third-party packs.
pub(crate) fn reject_reserved_packs_category(relative: &Path) -> Result<(), PresetError> {
    if let Some(first) = relative.components().next()
        && first
            .as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("packs"))
    {
        return Err(PresetError::InvalidPath);
    }
    Ok(())
}

/// Verify that `target` (or its deepest existing ancestor when `target` does
/// not yet exist) resolves inside canonicalized `root`, blocking symlink
/// escapes out of the user preset directory.
pub(crate) fn ensure_within_root(root: &Path, target: &Path) -> Result<(), PresetError> {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return Ok(());
    };
    let mut probe = target;
    loop {
        if probe.exists() || probe.symlink_metadata().is_ok() {
            let canon_probe = fs::canonicalize(probe).map_err(|_| PresetError::InvalidPath)?;
            if !canon_probe.starts_with(&canon_root) {
                return Err(PresetError::InvalidPath);
            }
            return Ok(());
        }
        let Some(parent) = probe.parent() else {
            return Err(PresetError::InvalidPath);
        };
        if parent == probe || parent.as_os_str().is_empty() {
            return Ok(());
        }
        probe = parent;
    }
}

fn path_to_forward_slashes(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Atomically write `bytes` to `destination` using a unique temporary file
/// in the same directory, `sync_all()`, and rename.
///
/// On failure before rename completes, the temporary file is removed so
/// partial writes never corrupt `destination` or leave stray artifacts.
///
/// # Errors
///
/// Returns any underlying [`io::Error`] from temp creation, write, sync,
/// or rename.
pub fn atomic_write(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    if destination.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination path has no file name",
        ));
    }
    let parent = match destination.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let (temp_path, mut file) = create_temp_file(parent)?;
    let write_res = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temp_path, destination)
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        sync_parent_dir(parent);
    }
    write_res
}

fn create_temp_file(dir: &Path) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".moose-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary file",
    ))
}

#[cfg(not(target_os = "windows"))]
fn replace_file(temp_path: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(temp_path, destination)
}

#[cfg(target_os = "windows")]
fn replace_file(temp_path: &Path, destination: &Path) -> io::Result<()> {
    match fs::rename(temp_path, destination) {
        Ok(()) => Ok(()),
        Err(orig_err) => {
            if destination.is_dir() || !destination.exists() {
                return Err(orig_err);
            }
            let parent = match destination.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let pid = std::process::id();
            let mut backup = None;
            for _ in 0..64 {
                let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = parent.join(format!(".moose-{pid}-{seq}.bak"));
                match fs::rename(destination, &candidate) {
                    Ok(()) => {
                        backup = Some(candidate);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            let Some(backup) = backup else {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "could not allocate unique backup file",
                ));
            };
            match fs::rename(temp_path, destination) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    Ok(())
                }
                Err(err) => {
                    let _ = fs::rename(&backup, destination);
                    Err(err)
                }
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn sync_parent_dir(dir: &Path) {
    // Best-effort: some virtual filesystems reject directory fsync with EINVAL.
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(target_os = "windows")]
fn sync_parent_dir(_dir: &Path) {}

// ---------------------------------------------------------------------------
// Favorites JSON (zero-dependency, deterministic, strict parser)
// ---------------------------------------------------------------------------

/// Serialize favorite preset UUIDs as deterministic, versioned JSON.
#[must_use]
pub fn serialize_favorites_json(favorites: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  \"version\": {FAVORITES_FORMAT_VERSION},");
    if favorites.is_empty() {
        out.push_str("  \"favorites\": []\n");
    } else {
        out.push_str("  \"favorites\": [\n");
        let len = favorites.len();
        for (idx, id) in favorites.iter().enumerate() {
            out.push_str("    \"");
            push_json_escaped(&mut out, id);
            if idx + 1 < len {
                out.push_str("\",\n");
            } else {
                out.push_str("\"\n");
            }
        }
        out.push_str("  ]\n");
    }
    out.push_str("}\n");
    out
}

fn push_json_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
}

/// Strictly parse versioned favorites JSON (`{"version":1,"favorites":[...]}`).
///
/// Unknown top-level fields are skipped for forward compatibility. Returns
/// `None` on malformed, truncated, oversized-depth, or wrong-version input.
#[must_use]
pub fn parse_favorites_json(input: &str) -> Option<BTreeSet<String>> {
    let mut p = JsonParser::new(input);
    p.skip_ws();
    p.expect_byte(b'{')?;
    p.skip_ws();

    let mut version: Option<u32> = None;
    let mut favorites: Option<BTreeSet<String>> = None;

    if p.peek_byte() == Some(b'}') {
        return None;
    }

    loop {
        p.skip_ws();
        let key = p.parse_string()?;
        p.skip_ws();
        p.expect_byte(b':')?;
        p.skip_ws();

        match key.as_str() {
            "version" => {
                if version.is_some() {
                    return None;
                }
                let v = p.parse_u32()?;
                version = Some(v);
            }
            "favorites" => {
                if favorites.is_some() {
                    return None;
                }
                favorites = Some(p.parse_string_array()?);
            }
            _ => {
                p.skip_value(1)?;
            }
        }

        p.skip_ws();
        match p.next_byte()? {
            b',' => {}
            b'}' => break,
            _ => return None,
        }
    }

    p.skip_ws();
    if !p.is_eof() {
        return None;
    }
    if version != Some(FAVORITES_FORMAT_VERSION) {
        return None;
    }
    favorites
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek_byte()?;
        self.pos += 1;
        Some(b)
    }

    fn expect_byte(&mut self, expected: u8) -> Option<()> {
        (self.next_byte()? == expected).then_some(())
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek_byte() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_u32(&mut self) -> Option<u32> {
        let start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return None;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        // Reject leading zeros on multi-digit numbers per RFC 8259.
        if s.len() > 1 && s.starts_with('0') {
            return None;
        }
        s.parse::<u32>().ok()
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let end = self.pos.checked_add(4)?;
        let slice = self.bytes.get(self.pos..end)?;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let s = std::str::from_utf8(slice).ok()?;
        let val = u16::from_str_radix(s, 16).ok()?;
        self.pos = end;
        Some(val)
    }

    fn parse_string(&mut self) -> Option<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        loop {
            let b = self.next_byte()?;
            match b {
                b'"' => return Some(out),
                b'\\' => match self.next_byte()? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&first) {
                            if self.next_byte()? != b'\\' || self.next_byte()? != b'u' {
                                return None;
                            }
                            let second = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&second) {
                                return None;
                            }
                            let code = 0x1_0000
                                + ((u32::from(first) - 0xD800) << 10)
                                + (u32::from(second) - 0xDC00);
                            char::from_u32(code)?
                        } else {
                            char::from_u32(u32::from(first))?
                        };
                        out.push(ch);
                    }
                    _ => return None,
                },
                0x00..=0x1F => return None,
                _ => {
                    // Decode UTF-8 sequence starting at `self.pos - 1`.
                    let start = self.pos - 1;
                    let width = utf8_char_width(b)?;
                    let end = start.checked_add(width)?;
                    let slice = self.bytes.get(start..end)?;
                    let s = std::str::from_utf8(slice).ok()?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_string_array(&mut self) -> Option<BTreeSet<String>> {
        self.expect_byte(b'[')?;
        self.skip_ws();
        let mut out = BTreeSet::new();
        if self.peek_byte() == Some(b']') {
            self.pos += 1;
            return Some(out);
        }
        loop {
            self.skip_ws();
            let item = self.parse_string()?;
            if !item.is_empty() {
                out.insert(item);
            }
            self.skip_ws();
            match self.next_byte()? {
                b',' => {}
                b']' => return Some(out),
                _ => return None,
            }
        }
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek_byte()? {
            b'"' => {
                let _ = self.parse_string()?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek_byte() == Some(b'}') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.next_byte()? {
                        b',' => {}
                        b'}' => return Some(()),
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek_byte() == Some(b']') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.next_byte()? {
                        b',' => {}
                        b']' => return Some(()),
                        _ => return None,
                    }
                }
            }
            b't' => self.consume_literal(b"true"),
            b'f' => self.consume_literal(b"false"),
            b'n' => self.consume_literal(b"null"),
            b'-' | b'0'..=b'9' => self.skip_number(),
            _ => None,
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> Option<()> {
        let end = self.pos.checked_add(lit.len())?;
        if self.bytes.get(self.pos..end)? == lit {
            self.pos = end;
            Some(())
        } else {
            None
        }
    }

    fn skip_number(&mut self) -> Option<()> {
        if self.peek_byte() == Some(b'-') {
            self.pos += 1;
        }
        let int_start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == int_start {
            return None;
        }
        if self.pos - int_start > 1 && self.bytes[int_start] == b'0' {
            return None;
        }
        if self.peek_byte() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos == frac_start {
                return None;
            }
        }
        if matches!(self.peek_byte(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek_byte(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos == exp_start {
                return None;
            }
        }
        Some(())
    }
}

const fn utf8_char_width(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7F => Some(1),
        0xC2..=0xDF => Some(2),
        0xE0..=0xEF => Some(3),
        0xF0..=0xF4 => Some(4),
        _ => None,
    }
}

/// Outcome of loading favorites from disk.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FavoritesLoad {
    /// Loaded favorite UUIDs (empty if missing, corrupt, or unreadable).
    pub favorites: BTreeSet<String>,
    /// `true` when an existing favorites file was malformed, truncated,
    /// non-UTF-8, oversized, or not a regular file and the loader fell back
    /// to an empty set.
    pub recovered_from_corrupt: bool,
    /// Set when reading failed due to a non-`NotFound` I/O error (such as
    /// permission denied or a transient filesystem error). Callers must not
    /// overwrite the existing file on disk while this is set.
    pub io_error: Option<io::ErrorKind>,
}

/// Load favorites from `path`, distinguishing missing files, corrupt/truncated
/// payloads (recoverable), and transient/permission I/O errors.
#[must_use]
pub fn load_favorites_file(path: &Path) -> FavoritesLoad {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return FavoritesLoad::default(),
        Err(err) => {
            // On Windows, `File::open` on a directory fails with `PermissionDenied`
            // rather than succeeding and letting `file.metadata()` classify it.
            if fs::metadata(path).is_ok_and(|meta| !meta.is_file()) {
                return FavoritesLoad {
                    favorites: BTreeSet::new(),
                    recovered_from_corrupt: true,
                    io_error: None,
                };
            }
            return FavoritesLoad {
                favorites: BTreeSet::new(),
                recovered_from_corrupt: false,
                io_error: Some(err.kind()),
            };
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            return FavoritesLoad {
                favorites: BTreeSet::new(),
                recovered_from_corrupt: false,
                io_error: Some(err.kind()),
            };
        }
    };
    if !meta.is_file() {
        return FavoritesLoad {
            favorites: BTreeSet::new(),
            recovered_from_corrupt: true,
            io_error: None,
        };
    }
    let mut buf = Vec::new();
    if let Err(err) = file.take(MAX_FAVORITES_BYTES + 1).read_to_end(&mut buf) {
        return FavoritesLoad {
            favorites: BTreeSet::new(),
            recovered_from_corrupt: false,
            io_error: Some(err.kind()),
        };
    }
    if buf.len() as u64 > MAX_FAVORITES_BYTES {
        return FavoritesLoad {
            favorites: BTreeSet::new(),
            recovered_from_corrupt: true,
            io_error: None,
        };
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        return FavoritesLoad {
            favorites: BTreeSet::new(),
            recovered_from_corrupt: true,
            io_error: None,
        };
    };
    match parse_favorites_json(text) {
        Some(favorites) => FavoritesLoad {
            favorites,
            recovered_from_corrupt: false,
            io_error: None,
        },
        None => FavoritesLoad {
            favorites: BTreeSet::new(),
            recovered_from_corrupt: true,
            io_error: None,
        },
    }
}

// ---------------------------------------------------------------------------
// Query & Unified PresetLibrary
// ---------------------------------------------------------------------------

/// Multi-criteria preset filter query with deterministic ordering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresetQuery {
    /// Multi-word case-insensitive substring query across name, category,
    /// author, comment, and tags.
    pub text: String,
    /// Required tags (all non-empty tags must match case-insensitively).
    pub tags: Vec<String>,
    /// Optional category filter (matched case-insensitively).
    pub category: Option<String>,
    /// When `true`, restrict results to favorited presets.
    pub favorites_only: bool,
    /// Optional bank/scope restriction (`Factory`, `User`, or `Pack`).
    pub bank: Option<PresetScope>,
}

impl PresetQuery {
    /// Construct an empty query matching all presets.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            text: String::new(),
            tags: Vec::new(),
            category: None,
            favorites_only: false,
            bank: None,
        }
    }

    /// Filter by free-text search query.
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// Require a tag (case-insensitive).
    #[must_use]
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Filter by category (case-insensitive).
    #[must_use]
    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    /// Restrict to favorited presets only.
    #[must_use]
    pub const fn favorites_only(mut self) -> Self {
        self.favorites_only = true;
        self
    }

    /// Restrict to a specific bank/scope.
    #[must_use]
    pub const fn with_bank(mut self, bank: PresetScope) -> Self {
        self.bank = Some(bank);
        self
    }

    /// Returns `true` when `entry` satisfies every active predicate in `self`.
    #[must_use]
    pub fn matches(&self, entry: &LibraryEntry) -> bool {
        if let Some(bank) = self.bank
            && entry.preset.scope != bank
        {
            return false;
        }
        if self.favorites_only && !entry.is_favorite {
            return false;
        }
        if let Some(cat) = self.category.as_deref().map(str::trim)
            && !cat.is_empty()
        {
            let entry_cat = entry.preset.category.as_deref().unwrap_or("");
            if !entry_cat.eq_ignore_ascii_case(cat) {
                return false;
            }
        }
        for required in &self.tags {
            let trimmed = required.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !entry
                .preset
                .tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(trimmed))
            {
                return false;
            }
        }
        if !self.text.trim().is_empty() {
            let preset = &entry.preset;
            let mut haystack = String::with_capacity(preset.name.len() + 64);
            haystack.push_str(&preset.name);
            for field in [
                preset.category.as_deref(),
                preset.author.as_deref(),
                preset.comment.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if !field.is_empty() {
                    haystack.push(' ');
                    haystack.push_str(field);
                }
            }
            for tag in &preset.tags {
                if !tag.is_empty() {
                    haystack.push(' ');
                    haystack.push_str(tag);
                }
            }
            if match_spans(&haystack, &self.text).is_none() {
                return false;
            }
        }
        true
    }
}

/// One entry in [`PresetLibrary`], combining discovery metadata with
/// favorite and factory-shadow state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    /// Underlying preset reference.
    pub preset: PresetRef,
    /// `true` when this preset's UUID is starred in favorites.
    pub is_favorite: bool,
    /// `true` when a user or pack copy shares its UUID with a factory preset
    /// and therefore shadows it.
    pub overrides_factory: bool,
}

/// Unified preset library layering read-only factory presets, writable user
/// presets, favorites persistence, deterministic filtering, and dirty tracking.
pub struct PresetLibrary {
    store: PresetStore,
    entries: Vec<LibraryEntry>,
    factory_uuids: BTreeSet<String>,
    favorites: BTreeSet<String>,
    favorites_recovered: bool,
    favorites_io_error: Option<io::ErrorKind>,
    active_uuid: Option<String>,
    active_baseline_hash: Option<u64>,
    active_current_hash: Option<u64>,
}

impl PresetLibrary {
    /// Wrap an existing [`PresetStore`] and perform an initial refresh.
    #[must_use]
    pub fn new(store: PresetStore) -> Self {
        let mut lib = Self {
            store,
            entries: Vec::new(),
            factory_uuids: BTreeSet::new(),
            favorites: BTreeSet::new(),
            favorites_recovered: false,
            favorites_io_error: None,
            active_uuid: None,
            active_baseline_hash: None,
            active_current_hash: None,
        };
        lib.refresh();
        lib
    }

    /// Underlying [`PresetStore`].
    #[must_use]
    pub const fn store(&self) -> &PresetStore {
        &self.store
    }

    /// Path to `favorites.json` inside the user preset root, if configured.
    #[must_use]
    pub fn favorites_path(&self) -> Option<PathBuf> {
        self.store.user_root().map(|r| r.join(FAVORITES_FILE_NAME))
    }

    /// Cached library entries in deterministic order.
    #[must_use]
    pub fn entries(&self) -> &[LibraryEntry] {
        &self.entries
    }

    /// Favorite preset UUIDs currently loaded in memory.
    #[must_use]
    pub const fn favorites(&self) -> &BTreeSet<String> {
        &self.favorites
    }

    /// `true` when the last [`Self::refresh`] recovered from a corrupt or
    /// truncated favorites file.
    #[must_use]
    pub const fn favorites_recovered(&self) -> bool {
        self.favorites_recovered
    }

    /// Non-`NotFound` I/O error kind from the last [`Self::refresh`] attempt
    /// to read `favorites.json`, if any. While set, mutations refuse to
    /// overwrite `favorites.json` on disk.
    #[must_use]
    pub const fn favorites_io_error(&self) -> Option<io::ErrorKind> {
        self.favorites_io_error
    }

    /// UUID of the currently loaded/active preset, if any.
    #[must_use]
    pub fn active_uuid(&self) -> Option<&str> {
        self.active_uuid.as_deref()
    }

    /// Baseline snapshot hash recorded for the active preset, if any.
    #[must_use]
    pub const fn active_baseline_hash(&self) -> Option<u64> {
        self.active_baseline_hash
    }

    /// Returns `true` if a factory preset with `uuid` exists on disk.
    #[must_use]
    pub fn has_factory_preset(&self, uuid: &str) -> bool {
        self.factory_uuids.contains(uuid)
    }

    /// Returns `true` when `uuid` currently resolves to a user/pack preset
    /// shadowing a factory preset.
    #[must_use]
    pub fn is_override(&self, uuid: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.preset.uuid == uuid && e.overrides_factory)
    }

    /// Re-scan factory, pack, and user scopes and reload favorites from disk.
    pub fn refresh(&mut self) {
        self.factory_uuids.clear();
        if let Some(factory_root) = self.store.factory_root() {
            for r in enumerate_scope(
                factory_root,
                PresetScope::Factory,
                self.store.vendor(),
                self.store.plugin_name(),
                self.store.plugin_id_hash(),
                self.store.extension(),
            ) {
                if !r.uuid.is_empty() {
                    self.factory_uuids.insert(r.uuid);
                }
            }
        }

        if let Some(fav_path) = self.favorites_path() {
            let loaded = load_favorites_file(&fav_path);
            if loaded.io_error.is_some() {
                // Preserve in-memory favorites on transient/permission errors
                // and block persist_favorites() from clobbering disk.
                self.favorites_io_error = loaded.io_error;
                self.favorites_recovered = false;
            } else {
                self.favorites = loaded.favorites;
                self.favorites_recovered = loaded.recovered_from_corrupt;
                self.favorites_io_error = None;
            }
        } else {
            self.favorites.clear();
            self.favorites_recovered = false;
            self.favorites_io_error = None;
        }

        let mut entries: Vec<LibraryEntry> = self
            .store
            .enumerate()
            .into_iter()
            .map(|preset| {
                let is_favorite = self.favorites.contains(&preset.uuid);
                let overrides_factory = preset.scope != PresetScope::Factory
                    && self.factory_uuids.contains(&preset.uuid);
                LibraryEntry {
                    preset,
                    is_favorite,
                    overrides_factory,
                }
            })
            .collect();

        entries.sort_by(|a, b| {
            scope_rank(a.preset.scope)
                .cmp(&scope_rank(b.preset.scope))
                .then_with(|| {
                    natural_cmp(
                        a.preset.category.as_deref().unwrap_or(""),
                        b.preset.category.as_deref().unwrap_or(""),
                    )
                })
                .then_with(|| natural_cmp(&a.preset.name, &b.preset.name))
                .then_with(|| a.preset.uuid.cmp(&b.preset.uuid))
        });
        self.entries = entries;
    }

    /// Filter cached entries using `query`, preserving deterministic ordering.
    #[must_use]
    pub fn query<'a>(&'a self, query: &PresetQuery) -> Vec<&'a LibraryEntry> {
        self.entries.iter().filter(|e| query.matches(e)).collect()
    }

    /// Resolve an entry by URI, UUID, or display name.
    #[must_use]
    pub fn find(&self, sel: &str) -> Option<&LibraryEntry> {
        if sel.is_empty() {
            return None;
        }
        let target_uuid = crate::presets::parse_preset_uri(sel).and_then(|(v, p, u)| {
            (v == safe_filename(self.store.vendor())
                && p == safe_filename(self.store.plugin_name()))
            .then_some(u)
        });
        if let Some(uuid) = target_uuid {
            return self.entries.iter().find(|e| e.preset.uuid == uuid);
        }
        if crate::presets::parse_preset_uri(sel).is_some() {
            return None;
        }
        self.entries
            .iter()
            .find(|e| e.preset.uuid == sel)
            .or_else(|| self.entries.iter().find(|e| e.preset.name == sel))
    }

    /// Distinct non-empty categories across all entries in natural sorted order.
    #[must_use]
    pub fn categories(&self) -> Vec<String> {
        let cats: BTreeSet<String> = self
            .entries
            .iter()
            .filter_map(|e| e.preset.category.clone())
            .filter(|c| !c.is_empty())
            .collect();
        let mut out: Vec<String> = cats.into_iter().collect();
        out.sort_by(|a, b| natural_cmp(a, b));
        out
    }

    /// Distinct tags across all entries in natural sorted order.
    #[must_use]
    pub fn tags(&self) -> Vec<String> {
        let tags: BTreeSet<String> = self
            .entries
            .iter()
            .flat_map(|e| e.preset.tags.iter().cloned())
            .filter(|t| !t.is_empty())
            .collect();
        let mut out: Vec<String> = tags.into_iter().collect();
        out.sort_by(|a, b| natural_cmp(a, b));
        out
    }

    /// Load a preset's state and record its serialized blob hash as the clean
    /// baseline for dirty tracking.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NotFound`] or [`PresetError::InvalidState`].
    pub fn load(&mut self, uri_or_uuid: &str) -> Result<DeserializedState, PresetError> {
        let entry = self.find(uri_or_uuid).ok_or(PresetError::NotFound)?.clone();
        let raw_bytes = fs::read(&entry.preset.path)?;
        let (_, blob) = parse_preset_file(&raw_bytes).ok_or(PresetError::InvalidState)?;
        let state = deserialize_state(&blob, self.store.plugin_id_hash())
            .ok_or(PresetError::InvalidState)?;
        let hash = snapshot_hash(&blob);
        self.active_uuid = Some(entry.preset.uuid);
        self.active_baseline_hash = Some(hash);
        self.active_current_hash = Some(hash);
        Ok(state)
    }

    /// Load a preset's state and baseline dirty tracking to the caller's
    /// live `snapshot_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NotFound`] or [`PresetError::InvalidState`].
    pub fn load_with_snapshot(
        &mut self,
        uri_or_uuid: &str,
        snapshot_bytes: &[u8],
    ) -> Result<DeserializedState, PresetError> {
        let state = self.load(uri_or_uuid)?;
        let hash = snapshot_hash(snapshot_bytes);
        self.active_baseline_hash = Some(hash);
        self.active_current_hash = Some(hash);
        Ok(state)
    }

    /// Validate metadata and save a user preset atomically.
    ///
    /// Refreshes the library cache, updates the active preset and baseline
    /// hash to the saved state blob, and clears the dirty flag.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::InvalidName`] / [`PresetError::InvalidPath`]
    /// for unsafe names or category paths, [`PresetError::NoUserDirectory`],
    /// [`PresetError::InvalidState`], or [`PresetError::Io`].
    pub fn save_user(
        &mut self,
        meta: PresetMeta,
        params: &[(u32, f64)],
        extra: &[u8],
    ) -> Result<PresetRef, PresetError> {
        let entries: Vec<(&str, u32, f64)> =
            params.iter().map(|&(id, value)| ("", id, value)).collect();
        self.save_user_for_schema(meta, 0, &entries, extra)
    }

    /// Schema-versioned sibling of [`Self::save_user`].
    ///
    /// # Errors
    ///
    /// As [`Self::save_user`].
    pub fn save_user_for_schema(
        &mut self,
        mut meta: PresetMeta,
        schema_version: u32,
        entries: &[(&str, u32, f64)],
        extra: &[u8],
    ) -> Result<PresetRef, PresetError> {
        let _ = validate_preset_name(&meta.name)?;
        if !meta.category.is_empty() {
            let safe_cat = validate_relative_path(&meta.category)?;
            reject_reserved_packs_category(&safe_cat)?;
            if safe_cat.as_os_str().is_empty() {
                meta.category.clear();
            } else {
                meta.category = path_to_forward_slashes(&safe_cat);
            }
        }
        let saved = self
            .store
            .save_for_schema(meta, schema_version, entries, extra)?;
        let raw_bytes = fs::read(&saved.path)?;
        let hash = parse_preset_file(&raw_bytes).map(|(_, blob)| snapshot_hash(&blob));
        self.refresh();
        self.active_uuid = Some(saved.uuid.clone());
        self.active_baseline_hash = hash;
        self.active_current_hash = hash;
        Ok(saved)
    }

    /// Save a user-scope override sharing a factory preset's UUID so the user
    /// copy shadows the read-only factory preset until reverted.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NotFound`] if no factory preset matches
    /// `factory_uuid`, or any error from [`Self::save_user`].
    pub fn save_user_override(
        &mut self,
        factory_uuid: &str,
        params: &[(u32, f64)],
        extra: &[u8],
    ) -> Result<PresetRef, PresetError> {
        let factory_root = self
            .store
            .factory_root()
            .ok_or(PresetError::NotFound)?
            .to_path_buf();
        let factory = enumerate_scope(
            &factory_root,
            PresetScope::Factory,
            self.store.vendor(),
            self.store.plugin_name(),
            self.store.plugin_id_hash(),
            self.store.extension(),
        )
        .into_iter()
        .find(|p| p.uuid == factory_uuid)
        .ok_or(PresetError::NotFound)?;

        let meta = PresetMeta {
            uuid: factory.uuid,
            name: factory.name,
            category: factory.category.unwrap_or_default(),
            author: factory.author.unwrap_or_default(),
            comment: factory.comment.unwrap_or_default(),
            tags: factory.tags,
            default: factory.default,
        };
        self.save_user(meta, params, extra)
    }

    /// Remove a user-scope override so the underlying factory preset becomes
    /// visible again.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NotFound`] if no preset matches or no factory
    /// base exists to revert to, [`PresetError::ReadOnlyScope`] if the preset
    /// is not currently overridden in the user scope, or [`PresetError::Io`].
    pub fn revert_to_factory(&mut self, uri_or_uuid: &str) -> Result<(), PresetError> {
        let entry = self.find(uri_or_uuid).ok_or(PresetError::NotFound)?.clone();
        if entry.preset.scope != PresetScope::User {
            return Err(PresetError::ReadOnlyScope);
        }
        if !self.factory_uuids.contains(&entry.preset.uuid) {
            return Err(PresetError::NotFound);
        }
        self.store.delete(&entry.preset.uuid)?;
        self.refresh();
        if self.active_uuid.as_deref() == Some(entry.preset.uuid.as_str()) {
            self.active_baseline_hash = None;
            self.active_current_hash = None;
        }
        Ok(())
    }

    /// Rename a user preset after validating the new display name.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::InvalidName`] / [`PresetError::InvalidPath`]
    /// for unsafe names, or errors from [`PresetStore::rename`].
    pub fn rename_user(&mut self, uri_or_uuid: &str, new_name: &str) -> Result<(), PresetError> {
        let _ = validate_preset_name(new_name)?;
        self.store.rename(uri_or_uuid, new_name.trim())?;
        self.refresh();
        Ok(())
    }

    /// Move a user preset into `new_category` after validating it as a safe
    /// relative path.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::InvalidPath`] for unsafe paths, or errors from
    /// [`PresetStore::recategorise`].
    pub fn recategorise_user(
        &mut self,
        uri_or_uuid: &str,
        new_category: &str,
    ) -> Result<(), PresetError> {
        let safe_cat = validate_relative_path(new_category)?;
        reject_reserved_packs_category(&safe_cat)?;
        let normalized = if safe_cat.as_os_str().is_empty() {
            String::new()
        } else {
            path_to_forward_slashes(&safe_cat)
        };
        self.store.recategorise(uri_or_uuid, &normalized)?;
        self.refresh();
        Ok(())
    }

    /// Delete a user preset. Factory and pack presets are rejected with
    /// [`PresetError::ReadOnlyScope`].
    ///
    /// When the deleted preset has no underlying factory preset, its UUID is
    /// also cleared from favorites and the active selection.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NotFound`], [`PresetError::ReadOnlyScope`],
    /// or [`PresetError::Io`].
    pub fn delete_user(&mut self, uri_or_uuid: &str) -> Result<(), PresetError> {
        let entry = self.find(uri_or_uuid).ok_or(PresetError::NotFound)?.clone();
        if entry.preset.scope != PresetScope::User {
            return Err(PresetError::ReadOnlyScope);
        }
        let has_factory = self.factory_uuids.contains(&entry.preset.uuid);
        self.store.delete(&entry.preset.uuid)?;
        if has_factory {
            if self.active_uuid.as_deref() == Some(entry.preset.uuid.as_str()) {
                self.active_baseline_hash = None;
                self.active_current_hash = None;
            }
        } else {
            if self.favorites.remove(&entry.preset.uuid)
                && let Err(err) = self.persist_favorites()
            {
                self.favorites.insert(entry.preset.uuid.clone());
                self.refresh();
                return Err(err);
            }
            if self.active_uuid.as_deref() == Some(entry.preset.uuid.as_str()) {
                self.active_uuid = None;
                self.active_baseline_hash = None;
                self.active_current_hash = None;
            }
        }
        self.refresh();
        Ok(())
    }

    /// Returns `true` when `uuid` is marked as a favorite.
    #[must_use]
    pub fn is_favorite(&self, uuid: &str) -> bool {
        self.favorites.contains(uuid)
    }

    /// Set or clear favorite status for `uuid` and persist atomically to
    /// `favorites.json`.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NoUserDirectory`] or [`PresetError::Io`].
    pub fn set_favorite(&mut self, uuid: &str, favorite: bool) -> Result<(), PresetError> {
        if uuid.is_empty() {
            return Err(PresetError::InvalidName);
        }
        let changed = if favorite {
            self.favorites.insert(uuid.to_owned())
        } else {
            self.favorites.remove(uuid)
        };
        if changed {
            if let Err(err) = self.persist_favorites() {
                if favorite {
                    self.favorites.remove(uuid);
                } else {
                    self.favorites.insert(uuid.to_owned());
                }
                return Err(err);
            }
            for entry in &mut self.entries {
                if entry.preset.uuid == uuid {
                    entry.is_favorite = favorite;
                }
            }
        }
        Ok(())
    }

    /// Toggle favorite status for `uuid`, persist atomically, and return the
    /// new favorite state.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::NoUserDirectory`] or [`PresetError::Io`].
    pub fn toggle_favorite(&mut self, uuid: &str) -> Result<bool, PresetError> {
        let next = !self.is_favorite(uuid);
        self.set_favorite(uuid, next)?;
        Ok(next)
    }

    fn persist_favorites(&mut self) -> Result<(), PresetError> {
        if let Some(kind) = self.favorites_io_error {
            return Err(PresetError::Io(io::Error::new(
                kind,
                "favorites file unreadable; refusing to overwrite",
            )));
        }
        let path = self.favorites_path().ok_or(PresetError::NoUserDirectory)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serialize_favorites_json(&self.favorites);
        atomic_write(&path, json.as_bytes())?;
        self.favorites_recovered = false;
        self.favorites_io_error = None;
        Ok(())
    }

    /// Record the active preset and its clean baseline snapshot hash.
    pub fn set_active_baseline(&mut self, uuid: Option<String>, snapshot_bytes: &[u8]) {
        let hash = snapshot_hash(snapshot_bytes);
        self.set_active_baseline_hash(uuid, hash);
    }

    /// Record the active preset and its clean baseline hash directly.
    pub fn set_active_baseline_hash(&mut self, uuid: Option<String>, hash: u64) {
        self.active_uuid = uuid;
        self.active_baseline_hash = Some(hash);
        self.active_current_hash = Some(hash);
    }

    /// Mark the active preset clean at `snapshot_bytes`.
    pub fn mark_clean(&mut self, snapshot_bytes: &[u8]) {
        self.mark_clean_hash(snapshot_hash(snapshot_bytes));
    }

    /// Mark the active preset clean at `hash`.
    pub const fn mark_clean_hash(&mut self, hash: u64) {
        self.active_baseline_hash = Some(hash);
        self.active_current_hash = Some(hash);
    }

    /// Update the tracked live snapshot from `snapshot_bytes` and return
    /// whether the preset is now dirty.
    pub fn update_snapshot(&mut self, snapshot_bytes: &[u8]) -> bool {
        self.update_snapshot_hash(snapshot_hash(snapshot_bytes))
    }

    /// Update the tracked live snapshot hash and return whether the preset
    /// is now dirty.
    pub const fn update_snapshot_hash(&mut self, hash: u64) -> bool {
        self.active_current_hash = Some(hash);
        self.is_dirty()
    }

    /// Returns `true` when the active snapshot differs from the loaded/saved
    /// preset baseline.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        match (self.active_baseline_hash, self.active_current_hash) {
            (Some(base), Some(cur)) => base != cur,
            _ => false,
        }
    }

    /// Non-mutating dirty check comparing `snapshot_bytes` against the active
    /// baseline hash.
    #[must_use]
    pub fn is_dirty_for_snapshot(&self, snapshot_bytes: &[u8]) -> bool {
        self.is_dirty_for_hash(snapshot_hash(snapshot_bytes))
    }

    /// Non-mutating dirty check comparing `hash` against the active baseline
    /// hash. Returns `false` if no baseline has been recorded.
    #[must_use]
    pub const fn is_dirty_for_hash(&self, hash: u64) -> bool {
        match self.active_baseline_hash {
            Some(base) => base != hash,
            None => false,
        }
    }
}

const fn scope_rank(scope: PresetScope) -> u8 {
    match scope {
        PresetScope::Factory => 0,
        PresetScope::User => 1,
        PresetScope::Pack => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::write_preset_file;
    use crate::state::serialize_state;

    const TEST_HASH: u64 = 0x55AA_1234;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "moose-preset-lib-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_preset_on_disk(dir: &Path, rel: &str, meta: &PresetMeta, params: &[(u32, f64)]) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ids: Vec<u32> = params.iter().map(|p| p.0).collect();
        let vals: Vec<f64> = params.iter().map(|p| p.1).collect();
        let blob = serialize_state(TEST_HASH, &ids, &vals, b"", &[]);
        fs::write(path, write_preset_file(meta, &blob)).unwrap();
    }

    fn make_meta(
        uuid: &str,
        name: &str,
        category: &str,
        author: &str,
        tags: &[&str],
    ) -> PresetMeta {
        PresetMeta {
            uuid: uuid.into(),
            name: name.into(),
            category: category.into(),
            author: author.into(),
            comment: String::new(),
            tags: tags.iter().map(|&t| t.into()).collect(),
            default: false,
        }
    }

    #[test]
    fn path_traversal_and_reserved_names_rejected() {
        for bad in [
            "..",
            ".",
            "../secret",
            "a/../b",
            r"a\..\b",
            "/etc/passwd",
            r"\windows\system32",
            "C:/Windows",
            r"C:\Temp",
            "bad\0name",
            "bad\nname",
            "CON",
            "con",
            "PRN.trucepreset",
            "AUX",
            "NUL",
            "nul. ",
            "COM1",
            "lpt9.json",
            "foo:bar",
            "foo?bar",
            "foo*bar",
        ] {
            assert!(
                validate_preset_name(bad).is_err(),
                "validate_preset_name should reject {bad:?}"
            );
        }

        for bad_rel in [
            "../escape",
            "ok/../escape",
            r"ok\..\escape",
            "/abs/path",
            r"\abs\path",
            "C:/drive",
            r"D:\drive",
            "a/NUL/b",
            "a/COM1.dir/b",
            "a/b\0c",
            "a/b:stream",
        ] {
            assert!(
                validate_relative_path(bad_rel).is_err(),
                "validate_relative_path should reject {bad_rel:?}"
            );
        }

        assert_eq!(validate_preset_name("Warm Lead").unwrap(), "Warm Lead");
        assert_eq!(
            validate_preset_name("CONSOLIDATED").unwrap(),
            "CONSOLIDATED"
        );
        assert_eq!(
            validate_relative_path("Synth/Pads").unwrap(),
            PathBuf::from("Synth").join("Pads")
        );
        assert_eq!(validate_relative_path("   ").unwrap(), PathBuf::new());
    }

    #[test]
    fn favorites_json_round_trip_and_hostile_inputs() {
        let mut favs = BTreeSet::new();
        favs.insert("u-1".to_owned());
        favs.insert("quote\"slash\\nl\nuni\u{00E9}".to_owned());
        let json = serialize_favorites_json(&favs);
        assert_eq!(parse_favorites_json(&json), Some(favs));

        // Unknown fields and Unicode surrogate pairs are accepted.
        let with_extra = r#"{
            "version": 1,
            "extra": {"nested": [true, false, null, -1.5e+2]},
            "favorites": ["abc", "\uD83D\uDE00", ""]
        }"#;
        let parsed = parse_favorites_json(with_extra).expect("valid json with extra fields");
        assert!(parsed.contains("abc"));
        assert!(parsed.contains("😀"));
        assert_eq!(parsed.len(), 2);

        // Corrupt, truncated, wrong-version, and deeply nested payloads are rejected.
        for hostile in [
            "",
            "{",
            "{\"version\":1,\"favorites\":[\"a\"",
            "{\"version\":2,\"favorites\":[]}",
            "{\"favorites\":[]}",
            "{\"version\":1,\"favorites\":\"not-an-array\"}",
            "{\"version\":1,\"favorites\":[123]}",
            "{\"version\":1,\"favorites\":[]} trailing",
            "{\"version\":01,\"favorites\":[]}",
            "{\"version\":1,\"extra\":[[[[[[[[[1]]]]]]]]],\"favorites\":[]}",
            "{\"version\":1,\"favorites\":[\"bad\\q\"]}",
            "{\"version\":1,\"favorites\":[\"\u{0007}\"]}",
            "{\"version\":1,\"favorites\":[\"\\uD800\"]}",
        ] {
            assert_eq!(
                parse_favorites_json(hostile),
                None,
                "hostile favorites JSON must be rejected: {hostile:?}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn atomic_write_replaces_cleanly_and_leaves_no_tmp() {
        let dir = temp_dir("atomic");
        let dest = dir.join("state.bin");

        atomic_write(&dest, b"first-version").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"first-version");

        atomic_write(&dest, b"second-version-longer").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"second-version-longer");

        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "temp files leaked: {leftover:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn corrupt_favorites_file_recovers_gracefully() {
        let user = temp_dir("fav-recover-user");
        let factory = temp_dir("fav-recover-factory");
        fs::write(user.join(FAVORITES_FILE_NAME), b"{\"version\":1,\"fav").unwrap();

        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);
        assert!(lib.favorites_recovered());
        assert!(lib.favorites().is_empty());

        // Saving a new favorite atomically overwrites the corrupt file.
        lib.set_favorite("u1", true).unwrap();
        assert!(!lib.favorites_recovered());
        assert!(lib.is_favorite("u1"));

        let reloaded = PresetLibrary::new(
            PresetStore::new("Acme", "Synth", TEST_HASH, None)
                .with_user_root(&user)
                .with_factory_root(&factory),
        );
        assert!(!reloaded.favorites_recovered());
        assert!(reloaded.is_favorite("u1"));

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn factory_shadow_revert_and_readonly_protection() {
        let user = temp_dir("shadow-user");
        let factory = temp_dir("shadow-factory");
        write_preset_on_disk(
            &factory,
            "Lead/init.trucepreset",
            &make_meta("f1", "Bright Lead", "Lead", "Factory", &["bright", "lead"]),
            &[(0, 0.25)],
        );

        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);

        assert_eq!(lib.entries().len(), 1);
        assert!(lib.has_factory_preset("f1"));
        assert!(!lib.is_override("f1"));
        assert!(matches!(
            lib.delete_user("f1"),
            Err(PresetError::ReadOnlyScope)
        ));
        assert!(matches!(
            lib.revert_to_factory("f1"),
            Err(PresetError::ReadOnlyScope)
        ));

        // Star the factory preset, then override it in user scope.
        lib.set_favorite("f1", true).unwrap();
        lib.save_user_override("f1", &[(0, 0.85)], b"override")
            .unwrap();
        assert_eq!(lib.entries().len(), 1);
        assert!(lib.is_override("f1"));
        let entry = lib.find("f1").unwrap();
        assert_eq!(entry.preset.scope, PresetScope::User);
        assert!(entry.overrides_factory);
        assert!(entry.is_favorite);

        let loaded = lib.load("f1").unwrap();
        assert_eq!(loaded.params, vec![(0, 0.85)]);
        assert_eq!(loaded.extra.as_deref(), Some(&b"override"[..]));

        // Reverting removes the user override and reveals the factory preset again.
        lib.revert_to_factory("f1").unwrap();
        assert_eq!(lib.entries().len(), 1);
        assert!(!lib.is_override("f1"));
        let restored = lib.find("f1").unwrap();
        assert_eq!(restored.preset.scope, PresetScope::Factory);
        assert!(restored.is_favorite);
        assert_eq!(lib.load("f1").unwrap().params, vec![(0, 0.25)]);

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn filter_matrix_and_deterministic_natural_order() {
        let user = temp_dir("filter-user");
        let factory = temp_dir("filter-factory");
        write_preset_on_disk(
            &factory,
            "Drums/kick10.trucepreset",
            &make_meta("f10", "Kick 10", "Drums", "Studio", &["punch", "club"]),
            &[(0, 0.5)],
        );
        write_preset_on_disk(
            &factory,
            "Drums/kick2.trucepreset",
            &make_meta("f2", "Kick 2", "Drums", "Studio", &["deep", "club"]),
            &[(0, 0.4)],
        );
        write_preset_on_disk(
            &user,
            "Bass/sub.trucepreset",
            &make_meta("u1", "Warm Sub", "Bass", "Alex", &["warm", "sub"]),
            &[(0, 0.8)],
        );

        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);
        lib.set_favorite("f2", true).unwrap();
        lib.set_favorite("u1", true).unwrap();

        let names = |q: PresetQuery| -> Vec<String> {
            lib.query(&q)
                .into_iter()
                .map(|e| e.preset.name.clone())
                .collect()
        };

        // Natural order within Factory, then User.
        assert_eq!(
            names(PresetQuery::new()),
            vec!["Kick 2", "Kick 10", "Warm Sub"]
        );
        assert_eq!(
            names(PresetQuery::new().with_bank(PresetScope::Factory)),
            vec!["Kick 2", "Kick 10"]
        );
        assert_eq!(
            names(PresetQuery::new().with_bank(PresetScope::User)),
            vec!["Warm Sub"]
        );
        assert_eq!(
            names(PresetQuery::new().favorites_only()),
            vec!["Kick 2", "Warm Sub"]
        );
        assert_eq!(
            names(PresetQuery::new().with_category("drums").with_tag("PUNCH")),
            vec!["Kick 10"]
        );
        assert_eq!(
            names(PresetQuery::new().with_text("club deep")),
            vec!["Kick 2"]
        );
        assert_eq!(
            names(PresetQuery::new().with_text("alex").favorites_only()),
            vec!["Warm Sub"]
        );
        assert_eq!(
            names(PresetQuery::new().with_tag("club").with_tag("warm")),
            Vec::<String>::new()
        );

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn dirty_state_tracking_and_save_rejection() {
        let user = temp_dir("dirty-user");
        let factory = temp_dir("dirty-factory");
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);

        // Hostile save names and categories are rejected without touching disk.
        assert!(matches!(
            lib.save_user(make_meta("", "../evil", "Bass", "", &[]), &[], b""),
            Err(PresetError::InvalidPath)
        ));
        assert!(matches!(
            lib.save_user(make_meta("", "CON", "Bass", "", &[]), &[], b""),
            Err(PresetError::InvalidPath)
        ));
        assert!(matches!(
            lib.save_user(make_meta("", "Valid", "../escape", "", &[]), &[], b""),
            Err(PresetError::InvalidPath)
        ));

        let saved = lib
            .save_user(
                make_meta("", "Clean Patch", "Pads", "User", &["pad"]),
                &[(0, 0.5)],
                b"state-a",
            )
            .unwrap();
        assert_eq!(lib.active_uuid(), Some(saved.uuid.as_str()));
        assert!(!lib.is_dirty());

        // Baseline against caller snapshot bytes.
        lib.load_with_snapshot(&saved.uuid, b"snap-v1").unwrap();
        assert!(!lib.is_dirty());
        assert!(!lib.is_dirty_for_snapshot(b"snap-v1"));
        assert!(lib.is_dirty_for_snapshot(b"snap-v2"));

        assert!(lib.update_snapshot(b"snap-v2"));
        assert!(lib.is_dirty());
        assert!(!lib.update_snapshot(b"snap-v1"));
        assert!(!lib.is_dirty());

        lib.mark_clean(b"snap-v2");
        assert!(!lib.is_dirty_for_snapshot(b"snap-v2"));
        assert!(lib.is_dirty_for_snapshot(b"snap-v1"));

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&factory);
    }

    #[test]
    fn windows_reserved_name_handles_multibyte_utf8_and_space_before_ext() {
        for safe in ["🔥", "🎹", "éé", "Aaä", "CONSOLIDATED", "My Patch"] {
            assert!(
                !is_windows_reserved_name(safe),
                "unexpectedly flagged as reserved: {safe:?}"
            );
            assert!(validate_preset_name(safe).is_ok(), "should accept {safe:?}");
        }
        for reserved in [
            "CON .txt",
            "nul   .trucepreset",
            "com1 .json",
            "LPT9. .bak",
            "PRN",
            "aux",
        ] {
            assert!(
                is_windows_reserved_name(reserved),
                "must detect reserved name: {reserved:?}"
            );
            assert!(
                validate_preset_name(reserved).is_err(),
                "must reject reserved name: {reserved:?}"
            );
        }
    }

    #[test]
    fn favorites_json_rejects_bad_hex_sign_and_duplicate_keys() {
        for bad in [
            r#"{"version":1,"favorites":["\u+041"]}"#,
            r#"{"version":1,"favorites":["\u-041"]}"#,
            r#"{"version":1,"version":1,"favorites":[]}"#,
            r#"{"version":1,"favorites":[],"favorites":["a"]}"#,
        ] {
            assert_eq!(
                parse_favorites_json(bad),
                None,
                "must reject malformed JSON: {bad:?}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn favorites_io_error_preserves_state_and_refuses_overwrite() {
        let user = temp_dir("fav-io-err-user");
        let factory = temp_dir("fav-io-err-factory");
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);
        lib.set_favorite("u1", true).unwrap();
        let fav_path = lib.favorites_path().unwrap();
        #[cfg(unix)]
        let saved_bytes = fs::read(&fav_path).unwrap();
        #[cfg(not(unix))]
        let _ = &fav_path;

        // Simulate transient/permission error on Unix when not running as root.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_mode = fs::metadata(&fav_path).unwrap().permissions().mode();
            let mut perms = fs::metadata(&fav_path).unwrap().permissions();
            perms.set_mode(0o000);
            fs::set_permissions(&fav_path, perms).unwrap();

            // Check whether current user is actually denied read (root bypasses 0o000).
            let read_denied = File::open(&fav_path).is_err();
            if read_denied {
                lib.refresh();
                assert!(lib.favorites_io_error().is_some());
                assert!(!lib.favorites_recovered());
                assert!(lib.is_favorite("u1"));

                // set_favorite must fail AND roll back in-memory state.
                assert!(matches!(
                    lib.set_favorite("u2", true),
                    Err(PresetError::Io(_))
                ));
                assert!(!lib.is_favorite("u2"));
                assert!(lib.is_favorite("u1"));
            }

            let mut restore = fs::metadata(&fav_path).unwrap().permissions();
            restore.set_mode(orig_mode);
            fs::set_permissions(&fav_path, restore).unwrap();

            if read_denied {
                assert_eq!(fs::read(&fav_path).unwrap(), saved_bytes);
                lib.refresh();
                assert_eq!(lib.favorites_io_error(), None);
                assert!(lib.is_favorite("u1"));
            }
        }

        // Unusable destination (directory where file should be) rolls back set_favorite.
        let dir_user = temp_dir("fav-dir-fail-user");
        let dir_factory = temp_dir("fav-dir-fail-factory");
        let dir_fav = dir_user.join(FAVORITES_FILE_NAME);
        let mut dir_lib = PresetLibrary::new(
            PresetStore::new("Acme", "Synth", TEST_HASH, None)
                .with_user_root(&dir_user)
                .with_factory_root(&dir_factory),
        );
        fs::create_dir(&dir_fav).unwrap();
        assert!(matches!(
            dir_lib.set_favorite("x1", true),
            Err(PresetError::Io(_))
        ));
        assert!(!dir_lib.is_favorite("x1"));

        // load_favorites_file flags a directory as non-file corruption (recovered_from_corrupt).
        let dir_load = load_favorites_file(&dir_fav);
        assert!(dir_load.recovered_from_corrupt);
        assert_eq!(dir_load.io_error, None);

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&factory);
        let _ = fs::remove_dir_all(&dir_user);
        let _ = fs::remove_dir_all(&dir_factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn save_user_override_does_not_hijack_existing_user_uuid() {
        let user = temp_dir("override-no-hijack-user");
        let factory = temp_dir("override-no-hijack-factory");
        write_preset_on_disk(
            &factory,
            "Lead/Bright.trucepreset",
            &make_meta("f1", "Bright", "Lead", "Factory", &["lead"]),
            &[(0, 0.2)],
        );
        write_preset_on_disk(
            &user,
            "Lead/Bright.trucepreset",
            &make_meta("u99", "Bright", "Lead", "User", &["custom"]),
            &[(0, 0.6)],
        );

        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);
        assert_eq!(lib.entries().len(), 2);

        let overridden = lib.save_user_override("f1", &[(0, 0.9)], b"ovr").unwrap();
        assert_eq!(overridden.uuid, "f1");
        assert!(lib.is_override("f1"));
        assert!(lib.find("u99").is_some());
        assert_eq!(lib.load("u99").unwrap().params, vec![(0, 0.6)]);
        assert_eq!(lib.load("f1").unwrap().params, vec![(0, 0.9)]);

        // Deleting a user override matching active_uuid clears baseline hashes.
        lib.load_with_snapshot("f1", b"snap-a").unwrap();
        assert!(lib.update_snapshot(b"snap-b"));
        assert!(lib.is_dirty());
        lib.delete_user("f1").unwrap();
        assert!(!lib.is_dirty());
        assert_eq!(lib.active_baseline_hash(), None);
        assert!(lib.find("u99").is_some());

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn rejects_packs_category_and_symlink_escape() {
        let user = temp_dir("containment-user");
        let outside = temp_dir("containment-outside");
        let factory = temp_dir("containment-factory");
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        let mut lib = PresetLibrary::new(store);

        // Leading "packs" category is reserved for read-only third-party packs.
        for cat in ["packs", "Packs", "PACKS/Sub"] {
            assert!(
                matches!(
                    lib.save_user(make_meta("", "Patch", cat, "", &[]), &[], b""),
                    Err(PresetError::InvalidPath)
                ),
                "save_user must reject reserved category {cat:?}"
            );
        }
        let saved = lib
            .save_user(make_meta("", "Safe", "Leads", "", &[]), &[(0, 0.5)], b"")
            .unwrap();
        assert!(matches!(
            lib.recategorise_user(&saved.uuid, "packs/vendor"),
            Err(PresetError::InvalidPath)
        ));

        // Symlink inside user_root pointing outside must be rejected.
        #[cfg(unix)]
        {
            let link = user.join("Escape");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(matches!(
                lib.save_user(make_meta("", "Leak", "Escape", "", &[]), &[], b""),
                Err(PresetError::InvalidPath)
            ));
            assert!(matches!(
                lib.recategorise_user(&saved.uuid, "Escape"),
                Err(PresetError::InvalidPath)
            ));
            assert!(
                fs::read_dir(&outside).unwrap().next().is_none(),
                "nothing may be written outside user_root"
            );
        }

        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&factory);
    }
}
