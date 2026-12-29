//! Presets: where they live, what a host discovers, and the plugin's library.
//!
//! [`PresetLibrary`] is what an editor uses: one list over the presets in the
//! plugin and the files in its folders, with stars, recents, save, rename and
//! delete. A [`PresetCodec`] teaches it a plugin's file format.
//!
//! The rest serves hosts and `cargo moose preset`, which know a plugin only
//! by its identity. Those files are `.moosepreset` containers (with
//! `.trucepreset` accepted as a legacy read fallback; see
//! [`moose_utils::preset`]): metadata, then the canonical state envelope.
//! [`PresetStore`] manages them without an editor.
//!
//! Factory presets live inside the installed plugin bundle (the
//! wrapper derives that root from its own on-disk location, which is
//! format- and OS-specific). User and pack presets live under the
//! per-OS root returned by [`user_preset_root`], shared by every
//! format so one library serves them all.

use std::fs;
use std::path::{Path, PathBuf};

use moose_utils::safe_filename;
use moose_utils::state::{
    DeserializedState, StateParse, deserialize_state, parse_state, serialize_state_for_schema,
};

pub use crate::preset_library::{Clash, Marks, Preset, PresetCodec, PresetLibrary};
pub use moose_utils::preset::{
    LEGACY_PRESET_FILE_EXT, PRESET_FILE_EXT, PresetMeta, mint_uuid, parse_preset_file,
    write_preset_file,
};

/// Canonical install path for a binary, whether or not the bank exists yet.
/// Bundled binaries sit in `Contents/<platform>/`. A bare library or executable
/// has a sibling directory named after its file stem. Pass a binary path,
/// not the directory containing the bundle.
#[must_use]
pub fn factory_path(binary: &Path) -> Option<PathBuf> {
    if let Some(contents) = binary.parent()?.parent()
        && contents.file_name().is_some_and(|s| s == "Contents")
    {
        return Some(contents.join("Resources/Presets"));
    }
    let dir = binary.parent()?;
    if dir.extension().is_some_and(|ext| ext == "framework") {
        return Some(dir.join("Presets"));
    }
    if dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|s| s == "Versions")
        && dir
            .parent()?
            .parent()?
            .extension()
            .is_some_and(|s| s == "framework")
    {
        return Some(dir.join("Resources/Presets"));
    }
    let mut name = binary.file_stem()?.to_owned();
    name.push(".presets");
    Some(binary.with_file_name(name))
}

/// Locate the installed bank beside this executable. A standalone can also
/// share a plugin's bank when both are staged in the same directory.
#[must_use]
pub fn standalone_factory_root(exe: &Path, plugin_name: &str) -> Option<PathBuf> {
    factory_path(exe).filter(|p| p.is_dir()).or_else(|| {
        let name = format!("{}.presets", safe_filename(plugin_name));
        let shared = exe.parent()?.join(name);
        shared.is_dir().then_some(shared)
    })
}

/// Where a preset lives. `Factory` presets sit inside the plugin
/// bundle, written at install time; `User` presets live in the
/// per-OS user directory; `Pack` presets came from a third-party
/// drop-in under the user root's `packs/` subdirectory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetScope {
    Factory,
    User,
    Pack,
}

/// One discovered preset: display metadata plus where to load it
/// from. The state blob is *not* held here - hosts enumerate far
/// more presets than they load, so the file is re-read lazily at
/// load time via [`load_preset_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetRef {
    /// Stable identity from the preset's metadata. Survives file
    /// rename, move, and recategorise; empty for files authored
    /// without one.
    pub uuid: String,
    /// `moose-preset://<vendor>/<plugin>/<uuid>` - see [`preset_uri`].
    pub uri: String,
    /// Human-readable name (from metadata, not the filename).
    pub name: String,
    /// Explicit metadata category, falling back to the preset's
    /// parent directory name within its scope root. `None` when
    /// neither exists.
    pub category: Option<String>,
    pub author: Option<String>,
    pub comment: Option<String>,
    pub tags: Vec<String>,
    /// The library's "init sound" marker from the metadata.
    pub default: bool,
    pub scope: PresetScope,
    /// Absolute path to the on-disk file.
    pub path: PathBuf,
}

/// Top-level folder name for user presets; see [`user_preset_root`].
const USER_PRESET_DIR: &str = "moose";

/// Legacy top-level folder name for user presets read as a fallback; see
/// [`legacy_user_preset_roots`].
const LEGACY_USER_PRESET_DIR: &str = "truce";

/// The per-OS user-scope preset root for a plugin. One directory
/// serves every plugin format; third-party packs drop into a
/// `packs/<pack-name>/` subdirectory of it.
///
/// `user_dir` is the optional `[plugin.presets]` `user_dir`
/// override from `moose.toml`. When `None` (or unusable - see
/// [`sanitize_preset_user_dir`]), the default subpath is
/// `moose/<vendor>/<plugin>`, with a trailing `presets` directory
/// on Windows / Linux. Where the path resolves per OS:
///
/// | OS | default | with `user_dir = "Acme/MySynth"` |
/// |---|---|---|
/// | macOS | `~/Library/Audio/Presets/moose/<vendor>/<plugin>/` | `~/Library/Audio/Presets/Acme/MySynth/` |
/// | Windows | `%APPDATA%\moose\<vendor>\<plugin>\presets\` | `%APPDATA%\Acme\MySynth\` |
/// | Linux | `$XDG_DATA_HOME/moose/<vendor>/<plugin>/presets/` | `$XDG_DATA_HOME/moose/Acme/MySynth/` |
///
/// (`$XDG_DATA_HOME` falls back to `~/.local/share` when unset.)
/// The override replaces the whole default subpath and no `presets`
/// suffix is appended - except on Linux, where it stays under the
/// `moose/` namespace: `$XDG_DATA_HOME` is a flat root shared by
/// every app, unlike macOS's preset-specific directory or the
/// per-vendor `%APPDATA%` convention.
///
/// Returns `None` when the relevant home / app-data environment
/// variable is missing (sandboxed or otherwise degenerate hosts);
/// callers skip the user scope in that case.
#[must_use]
pub fn user_preset_root(
    vendor: &str,
    plugin_name: &str,
    user_dir: Option<&str>,
) -> Option<PathBuf> {
    user_preset_root_with_namespace(USER_PRESET_DIR, vendor, plugin_name, user_dir)
}

/// Legacy per-OS user-scope preset roots to scan as read fallbacks.
///
/// Covers presets saved before migrating from the `truce/` folder to
/// `moose/` or before adopting an explicit `[plugin.presets] user_dir`
/// override:
///
/// 1. The `truce/` equivalent of [`user_preset_root`] (on Linux this covers
///    `$XDG_DATA_HOME/truce/<user_dir>` when `user_dir` is set, and on all
///    OSes covers the default `truce/<vendor>/<plugin>[/presets]` when
///    `user_dir` is `None`).
/// 2. When `user_dir` is a valid override, also includes the legacy
///    no-override default `truce/<vendor>/<plugin>[/presets]` path.
///
/// Returned paths are deduplicated and never include the primary
/// [`user_preset_root`] itself.
#[must_use]
pub fn legacy_user_preset_roots(
    vendor: &str,
    plugin_name: &str,
    user_dir: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let primary = user_preset_root(vendor, plugin_name, user_dir);
    let mut push_unique = |candidate: Option<PathBuf>| {
        if let Some(path) = candidate
            && primary.as_ref() != Some(&path)
            && !roots.contains(&path)
        {
            roots.push(path);
        }
    };
    push_unique(user_preset_root_with_namespace(
        LEGACY_USER_PRESET_DIR,
        vendor,
        plugin_name,
        user_dir,
    ));
    if user_dir.and_then(sanitize_preset_user_dir).is_some() {
        push_unique(user_preset_root_with_namespace(
            LEGACY_USER_PRESET_DIR,
            vendor,
            plugin_name,
            None,
        ));
    }
    roots
}

fn user_preset_root_with_namespace(
    namespace: &str,
    vendor: &str,
    plugin_name: &str,
    user_dir: Option<&str>,
) -> Option<PathBuf> {
    let override_subpath = user_dir.and_then(sanitize_preset_user_dir);
    let has_override = override_subpath.is_some();
    let subpath = override_subpath.unwrap_or_else(|| {
        PathBuf::from(namespace)
            .join(safe_filename(vendor))
            .join(safe_filename(plugin_name))
    });

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        let _ = has_override;
        Some(
            PathBuf::from(home)
                .join("Library/Audio/Presets")
                .join(subpath),
        )
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var_os("APPDATA")?;
        let mut root = PathBuf::from(appdata).join(subpath);
        if !has_override {
            root.push("presets");
        }
        Some(root)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
        let mut root = data_home;
        if has_override {
            root.push(namespace);
        }
        root.push(subpath);
        if !has_override {
            root.push("presets");
        }
        Some(root)
    }
}

/// Sanitize a `[plugin.presets]` `user_dir` override into a safe
/// relative subpath. The value is author-controlled text that lands
/// in filesystem paths, so it's interpreted strictly:
///
/// - split on `/` and `\`, each segment run through
///   [`safe_filename`] (drive colons, reserved characters, leading /
///   trailing dots all collapse);
/// - empty and `.` segments are dropped, which also neutralises
///   leading separators (absolute paths);
/// - any `..` segment rejects the whole override.
///
/// Returns `None` for an unusable value - resolvers fall back to
/// the default subpath, and `cargo moose` validates the field
/// loudly at install / preset time.
#[must_use]
pub fn sanitize_preset_user_dir(raw: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for segment in raw.split(['/', '\\']) {
        let segment = segment.trim();
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        let safe = safe_filename(segment);
        if !safe.is_empty() {
            out.push(safe);
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// Build the stable preset URI:
/// `moose-preset://<vendor>/<plugin>/<uuid>`.
///
/// Built from the metadata UUID (not the file path) so rename /
/// move / recategorise never breaks a host-side reference. Vendor
/// and plugin segments are sanitized the same way the on-disk
/// preset directories are, keeping URI and path derivation in sync.
#[must_use]
pub fn preset_uri(vendor: &str, plugin_name: &str, uuid: &str) -> String {
    format!(
        "moose-preset://{}/{}/{uuid}",
        safe_filename(vendor),
        safe_filename(plugin_name)
    )
}

/// Parse a [`preset_uri`]-shaped string into
/// `(vendor, plugin, uuid)`. Accepts both `moose-preset://` and the
/// legacy `truce-preset://` scheme; returns `None` for anything else
/// or fewer than three non-empty segments.
#[must_use]
pub fn parse_preset_uri(uri: &str) -> Option<(&str, &str, &str)> {
    let rest = uri
        .strip_prefix("moose-preset://")
        .or_else(|| uri.strip_prefix("truce-preset://"))?;
    let mut segments = rest.splitn(3, '/');
    let vendor = segments.next().filter(|s| !s.is_empty())?;
    let plugin = segments.next().filter(|s| !s.is_empty())?;
    let uuid = segments.next().filter(|s| !s.is_empty())?;
    Some((vendor, plugin, uuid))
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
fn reject_reserved_packs_category(relative: &Path) -> Result<(), PresetError> {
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
fn ensure_within_root(root: &Path, target: &Path) -> Result<(), PresetError> {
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

/// Return `true` when both `root` and `target` exist and canonicalize
/// such that `target` resolves inside `root` (blocking symlink escapes).
fn is_within_existing_root(root: &Path, target: &Path) -> bool {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(canon_target) = fs::canonicalize(target) else {
        return false;
    };
    canon_target.starts_with(&canon_root)
}

/// Recursively walk one scope root for preset files (`*.<extension>`,
/// normally [`PRESET_FILE_EXT`]) and parse each file's metadata block.
///
/// Files that fail to read or parse are skipped - a corrupt preset
/// shouldn't take down the host's scan, and the load path re-reports
/// failures for anything a user actually selects. A missing root
/// yields an empty list (the user scope doesn't exist until
/// something writes to it).
#[must_use]
pub fn enumerate_scope(
    root: &Path,
    scope: PresetScope,
    vendor: &str,
    plugin_name: &str,
    plugin_id_hash: u64,
    extension: &str,
) -> Vec<PresetRef> {
    enumerate_scope_extensions(
        root,
        scope,
        vendor,
        plugin_name,
        plugin_id_hash,
        &[extension],
    )
}

/// Recursively walk one scope root once for preset files matching any
/// extension in `extensions` and parse each file's metadata block.
///
/// Results are grouped in `extensions` priority order (and
/// filename-sorted within each extension) so callers deduplicating by
/// UUID deterministically prefer earlier extensions (e.g., primary over
/// legacy) regardless of filenames.
#[must_use]
pub fn enumerate_scope_extensions(
    root: &Path,
    scope: PresetScope,
    vendor: &str,
    plugin_name: &str,
    plugin_id_hash: u64,
    extensions: &[&str],
) -> Vec<PresetRef> {
    if extensions.is_empty() {
        return Vec::new();
    }
    let ctx = WalkScope {
        scope,
        vendor,
        plugin_name,
        plugin_id_hash,
        extensions,
    };
    let mut buckets: Vec<Vec<PresetRef>> = vec![Vec::new(); extensions.len()];
    walk(root, root, &ctx, &mut buckets, 0);
    buckets.into_iter().flatten().collect()
}

/// The per-walk constants every visited file is classified against.
struct WalkScope<'a> {
    scope: PresetScope,
    vendor: &'a str,
    plugin_name: &'a str,
    plugin_id_hash: u64,
    extensions: &'a [&'a str],
}

/// Directory-recursion ceiling for the preset walk. Preset libraries
/// are at most `packs/<pack>/<category>/` deep; anything deeper is a
/// mis-drop or a filesystem cycle via symlinks, and bailing beats
/// hanging the host's scan.
pub const MAX_WALK_DEPTH: usize = 6;

fn walk(
    root: &Path,
    dir: &Path,
    ctx: &WalkScope<'_>,
    buckets: &mut [Vec<PresetRef>],
    depth: usize,
) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    // Deterministic enumeration order regardless of filesystem.
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, ctx, buckets, depth + 1);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && let Some(ext_idx) = ctx
                .extensions
                .iter()
                .position(|candidate| *candidate == ext)
            && let Some(preset) = read_preset_ref(
                Some(root),
                &path,
                ctx.scope,
                ctx.vendor,
                ctx.plugin_name,
                ctx.plugin_id_hash,
            )
        {
            buckets[ext_idx].push(preset);
        }
    }
}

/// Parse one preset file's metadata into a [`PresetRef`]. `root` is
/// the scope root the directory-derived category is computed against;
/// pass `None` (or the file's own parent) for a standalone file query
/// to suppress the fallback.
///
/// Only presets this plugin can actually load are returned: the
/// payload envelope must carry `plugin_id_hash`. The preset folders
/// are keyed by display name, so they can hold files a load would
/// refuse - another plugin's exports copied in, or a pre-identity-
/// change build's saves - and listing those (in host preset browsers,
/// factory menus, CLAP discovery) only to fail the load is worse than
/// leaving them invisible.
#[must_use]
pub fn read_preset_ref(
    root: Option<&Path>,
    path: &Path,
    scope: PresetScope,
    vendor: &str,
    plugin_name: &str,
    plugin_id_hash: u64,
) -> Option<PresetRef> {
    let bytes = std::fs::read(path).ok()?;
    let (meta, blob) = parse_preset_file(&bytes)?;
    if !matches!(parse_state(&blob, plugin_id_hash), StateParse::Ok(_)) {
        return None;
    }

    // Explicit metadata category wins; otherwise the parent directory
    // name within the scope root (a file at the root itself has no
    // directory-derived category).
    let category = if meta.category.is_empty() {
        path.parent()
            .filter(|parent| Some(*parent) != root)
            .and_then(|parent| parent.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string)
    } else {
        Some(meta.category)
    };

    let none_if_empty = |s: String| if s.is_empty() { None } else { Some(s) };
    Some(PresetRef {
        uri: preset_uri(vendor, plugin_name, &meta.uuid),
        uuid: meta.uuid,
        name: meta.name,
        category,
        author: none_if_empty(meta.author),
        comment: none_if_empty(meta.comment),
        tags: meta.tags,
        default: meta.default,
        scope,
        path: path.to_path_buf(),
    })
}

/// Read a preset file and extract its state, validating the embedded
/// envelope against this plugin's identity hash. Returns `None` for
/// unreadable / malformed files and for presets saved by a different
/// plugin (a pack dropped into the wrong directory).
#[must_use]
pub fn load_preset_file(path: &Path, plugin_id_hash: u64) -> Option<DeserializedState> {
    let bytes = std::fs::read(path).ok()?;
    let (_, blob) = parse_preset_file(&bytes)?;
    deserialize_state(&blob, plugin_id_hash)
}

// ---------------------------------------------------------------------------
// Management (CRUD)
// ---------------------------------------------------------------------------

/// Why a [`PresetStore`] operation failed.
#[derive(Debug)]
pub enum PresetError {
    /// No preset with that URI / uuid exists in any scope.
    NotFound,
    /// The operation mutates, but the preset lives in the factory
    /// or pack scope - both are read-only from the runtime's
    /// perspective (`cargo moose install` owns factory; pack files
    /// belong to their distributor).
    ReadOnlyScope,
    /// The per-OS user preset directory could not be resolved
    /// (missing home / app-data environment).
    NoUserDirectory,
    /// The preset's embedded state envelope doesn't parse or belongs
    /// to a different plugin.
    InvalidState,
    /// The display name is empty after sanitization.
    InvalidName,
    /// A preset name or category path contains path traversal, absolute
    /// prefixes, control/NUL characters, or a Windows reserved device name.
    InvalidPath,
    /// Another preset already has the file that this one would be saved to.
    Exists(PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for PresetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("preset not found"),
            Self::ReadOnlyScope => f.write_str("factory / pack presets are read-only"),
            Self::NoUserDirectory => f.write_str("user preset directory could not be resolved"),
            Self::InvalidState => f.write_str("preset state is malformed or from another plugin"),
            Self::InvalidName => f.write_str("preset name is empty"),
            Self::InvalidPath => f.write_str("preset path is invalid or unsafe"),
            Self::Exists(path) => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                write!(f, "{} already exists", name.display())
            }
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PresetError {}

impl From<std::io::Error> for PresetError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// One plugin's preset library across all three scopes, with the
/// management operations layered on top of the discovery walk.
///
/// `enumerate` applies the identity rule: two presets with the same
/// uuid in different scopes are the same logical preset, and the
/// more user-proximate copy wins (User over Pack over Factory) so a
/// user "override" of a factory preset shows once, not twice.
/// Mutations only ever touch the user scope.
pub struct PresetStore {
    vendor: String,
    plugin_name: String,
    plugin_id_hash: u64,
    factory_root: Option<PathBuf>,
    user_root: Option<PathBuf>,
    legacy_user_roots: Vec<PathBuf>,
    extension: String,
    legacy_extensions: Vec<String>,
}

impl PresetStore {
    /// A store for the given plugin identity. The user root resolves
    /// from the per-OS environment, honouring the optional
    /// `[plugin.presets]` `user_dir` override (see
    /// [`user_preset_root`] for where the path lands per OS); legacy
    /// user roots ([`legacy_user_preset_roots`]) and the legacy
    /// [`LEGACY_PRESET_FILE_EXT`] extension are configured as read
    /// fallbacks. The factory root (inside the installed bundle) is
    /// format-specific, so callers that have one add it via
    /// [`Self::with_factory_root`].
    #[must_use]
    pub fn new(
        vendor: &str,
        plugin_name: &str,
        plugin_id_hash: u64,
        user_dir: Option<&str>,
    ) -> Self {
        Self {
            vendor: vendor.to_string(),
            plugin_name: plugin_name.to_string(),
            plugin_id_hash,
            factory_root: None,
            user_root: user_preset_root(vendor, plugin_name, user_dir),
            legacy_user_roots: legacy_user_preset_roots(vendor, plugin_name, user_dir),
            extension: PRESET_FILE_EXT.to_string(),
            legacy_extensions: vec![LEGACY_PRESET_FILE_EXT.to_string()],
        }
    }

    /// Use `extension` (no dot; `PluginInfo::preset_extension`) instead
    /// of [`PRESET_FILE_EXT`] for saves and as the primary enumeration
    /// extension.
    #[must_use]
    pub fn with_extension(mut self, extension: &str) -> Self {
        self.extension = extension.to_string();
        self
    }

    /// Replace the legacy read-fallback file extensions (defaults to
    /// `[LEGACY_PRESET_FILE_EXT]`).
    #[must_use]
    pub fn with_legacy_extensions(
        mut self,
        exts: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.legacy_extensions = exts
            .into_iter()
            .map(Into::into)
            .filter(|e| !e.is_empty())
            .collect();
        self
    }

    /// Add a legacy user-scope preset root to scan as a read fallback
    /// after the primary `user_root`.
    #[must_use]
    pub fn with_legacy_user_root(mut self, root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        if self.user_root.as_ref() != Some(&root) && !self.legacy_user_roots.contains(&root) {
            self.legacy_user_roots.push(root);
        }
        self
    }

    #[must_use]
    pub fn with_factory_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.factory_root = Some(root.into());
        self
    }

    /// Override the user root (tests, tools operating on a staged
    /// library). Clears any default `legacy_user_roots` so callers using
    /// an isolated root never accidentally read real user presets; add
    /// explicit legacy roots afterwards via [`Self::with_legacy_user_root`].
    #[must_use]
    pub fn with_user_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.user_root = Some(root.into());
        self.legacy_user_roots.clear();
        self
    }

    #[must_use]
    pub fn user_root(&self) -> Option<&Path> {
        self.user_root.as_deref()
    }

    #[must_use]
    pub fn legacy_user_roots(&self) -> &[PathBuf] {
        &self.legacy_user_roots
    }

    #[must_use]
    pub fn factory_root(&self) -> Option<&Path> {
        self.factory_root.as_deref()
    }

    #[must_use]
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    #[must_use]
    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }

    #[must_use]
    pub const fn plugin_id_hash(&self) -> u64 {
        self.plugin_id_hash
    }

    #[must_use]
    pub fn extension(&self) -> &str {
        &self.extension
    }

    /// Primary extension followed by any distinct non-empty legacy
    /// extensions, in precedence order.
    fn all_extensions(&self) -> Vec<&str> {
        let mut exts = Vec::with_capacity(1 + self.legacy_extensions.len());
        exts.push(self.extension.as_str());
        for ext in &self.legacy_extensions {
            if !ext.is_empty() && !exts.contains(&ext.as_str()) {
                exts.push(ext.as_str());
            }
        }
        exts
    }

    fn scan_user_root(
        &self,
        root: &Path,
        exts: &[&str],
        stamp_missing_uuids: bool,
        user_out: &mut Vec<PresetRef>,
        packs_out: &mut Vec<PresetRef>,
    ) {
        for mut preset in enumerate_scope_extensions(
            root,
            PresetScope::User,
            &self.vendor,
            &self.plugin_name,
            self.plugin_id_hash,
            exts,
        ) {
            if stamp_missing_uuids && preset.uuid.is_empty() {
                self.stamp_uuid(&mut preset);
            }
            if is_under_packs_dir(root, &preset.path) {
                preset.scope = PresetScope::Pack;
                packs_out.push(preset);
            } else {
                user_out.push(preset);
            }
        }
    }

    /// Every preset across factory, user, and pack scopes, deduped
    /// by uuid (primary User > legacy User > primary Pack > legacy
    /// Pack > Factory, with primary extension beating legacy
    /// extensions within the same scope), ordered factory-first then
    /// by category / name within each scope.
    ///
    /// User / pack files that arrived without a uuid (hand-assembled
    /// packs, pre-tool files) get one minted and written back on
    /// first read, so their identity is stable from then on;
    /// write-back failures degrade to an empty uuid rather than
    /// hiding the preset.
    #[must_use]
    pub fn enumerate(&self) -> Vec<PresetRef> {
        let exts = self.all_extensions();
        let mut primary_user: Vec<PresetRef> = Vec::new();
        let mut primary_packs: Vec<PresetRef> = Vec::new();
        if let Some(root) = &self.user_root {
            self.scan_user_root(root, &exts, true, &mut primary_user, &mut primary_packs);
        }
        let mut legacy_user: Vec<PresetRef> = Vec::new();
        let mut legacy_packs: Vec<PresetRef> = Vec::new();
        for legacy_root in &self.legacy_user_roots {
            if legacy_root.is_dir() {
                self.scan_user_root(
                    legacy_root,
                    &exts,
                    true,
                    &mut legacy_user,
                    &mut legacy_packs,
                );
            }
        }
        let factory = self.factory_root.as_ref().map_or_else(Vec::new, |root| {
            enumerate_scope_extensions(
                root,
                PresetScope::Factory,
                &self.vendor,
                &self.plugin_name,
                self.plugin_id_hash,
                &exts,
            )
        });

        // Precedence order for the dedup pass:
        // primary User > legacy User > primary Pack > legacy Pack > Factory.
        // Within each bucket, `enumerate_scope_extensions` already ordered
        // primary extension before legacy extensions. Presentation order is
        // re-sorted below.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out: Vec<PresetRef> = Vec::new();
        for preset in primary_user
            .into_iter()
            .chain(legacy_user)
            .chain(primary_packs)
            .chain(legacy_packs)
            .chain(factory)
        {
            if !preset.uuid.is_empty() && !seen.insert(preset.uuid.clone()) {
                continue;
            }
            out.push(preset);
        }
        out.sort_by(|a, b| {
            scope_rank(a.scope)
                .cmp(&scope_rank(b.scope))
                .then_with(|| a.category.cmp(&b.category))
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }

    /// Mint and persist a uuid for a user / pack preset that has
    /// none. Best-effort: on any failure the preset keeps its empty
    /// uuid for this enumeration.
    fn stamp_uuid(&self, preset: &mut PresetRef) {
        let Ok(bytes) = std::fs::read(&preset.path) else {
            return;
        };
        let Some((mut meta, blob)) = parse_preset_file(&bytes) else {
            return;
        };
        meta.uuid = mint_uuid();
        if crate::file::write(&preset.path, write_preset_file(&meta, &blob)).is_ok() {
            preset.uri = preset_uri(&self.vendor, &self.plugin_name, &meta.uuid);
            preset.uuid = meta.uuid;
        }
    }

    /// Resolve a preset by `moose-preset://` (or legacy `truce-preset://`)
    /// URI, bare uuid, or display name. A URI for a different vendor /
    /// plugin returns `None`. Name matching is a fallback after uuid
    /// (names are unique per category by library validation; on a
    /// cross-category name clash the first in enumeration order wins).
    #[must_use]
    pub fn find(&self, sel: &str) -> Option<PresetRef> {
        let uuid = if let Some((vendor, plugin, uuid)) = parse_preset_uri(sel) {
            if vendor != safe_filename(&self.vendor) || plugin != safe_filename(&self.plugin_name) {
                return None;
            }
            uuid
        } else {
            sel
        };
        if uuid.is_empty() {
            return None;
        }
        let presets = self.enumerate();
        presets
            .iter()
            .find(|p| p.uuid == uuid)
            .or_else(|| presets.iter().find(|p| p.name == sel))
            .cloned()
    }

    /// Load a preset's state, validating it against this plugin's
    /// identity hash.
    ///
    /// # Errors
    ///
    /// [`PresetError::NotFound`] for an unknown URI;
    /// [`PresetError::InvalidState`] when the file's envelope doesn't
    /// parse or belongs to a different plugin.
    pub fn load(&self, uri_or_uuid: &str) -> Result<DeserializedState, PresetError> {
        let preset = self.find(uri_or_uuid).ok_or(PresetError::NotFound)?;
        load_preset_file(&preset.path, self.plugin_id_hash).ok_or(PresetError::InvalidState)
    }

    /// Save a preset into the user scope.
    ///
    /// A user preset with the same `(category, name)` is overwritten
    /// in place, keeping its uuid - the natural "Save" gesture.
    /// Otherwise a new file is created with a minted uuid (or
    /// `meta.uuid` when the caller pre-assigned one). `meta.name` is
    /// the display name; the file lands at
    /// `<user root>/<category>/<name>.<extension>`.
    ///
    /// # Errors
    ///
    /// [`PresetError::NoUserDirectory`] when the per-OS root can't be
    /// resolved, [`PresetError::InvalidName`] for a name that
    /// sanitizes to nothing, [`PresetError::Io`] on write failure.
    pub fn save(
        &self,
        meta: PresetMeta,
        params: &[(u32, f64)],
        extra: &[u8],
    ) -> Result<PresetRef, PresetError> {
        let entries: Vec<(&str, u32, f64)> =
            params.iter().map(|&(id, value)| ("", id, value)).collect();
        self.save_for_schema(meta, 0, &entries, extra)
    }

    /// [`Self::save`] writing the envelope `schema_version` calls for (see
    /// [`serialize_state_for_schema`]): OAST v1 for `0`, OAST v2 carrying the
    /// schema version and each entry's `(string_id, numeric_id, value)`
    /// otherwise. Plugin-aware callers go through
    /// `moose_core::state::save_user_preset`, which fills these in from the
    /// plugin's schema and parameter catalog.
    ///
    /// Always writes into the primary `user_root` with the primary
    /// `extension`. If an existing user preset with the same UUID lived
    /// at a different path (for example a legacy `.trucepreset` or a
    /// file in a legacy user root), the old copy is removed after the
    /// new file is safely written.
    ///
    /// # Errors
    ///
    /// As [`Self::save`].
    pub fn save_for_schema(
        &self,
        mut meta: PresetMeta,
        schema_version: u32,
        entries: &[(&str, u32, f64)],
        extra: &[u8],
    ) -> Result<PresetRef, PresetError> {
        let user_root = self
            .user_root
            .as_ref()
            .ok_or(PresetError::NoUserDirectory)?;
        let file_stem = safe_filename(&meta.name);
        if file_stem.is_empty() {
            return Err(PresetError::InvalidName);
        }
        if is_windows_reserved_name(&file_stem) {
            return Err(PresetError::InvalidPath);
        }

        let category_subpath = validate_relative_path(&meta.category)?;
        reject_reserved_packs_category(&category_subpath)?;
        let existing = self.enumerate().into_iter().find(|p| {
            if p.scope != PresetScope::User {
                return false;
            }
            if meta.uuid.is_empty() {
                p.name == meta.name
                    && p.category.as_deref().unwrap_or_default()
                        == if meta.category.is_empty() {
                            ""
                        } else {
                            meta.category.as_str()
                        }
            } else {
                p.uuid == meta.uuid
            }
        });
        let dir = if category_subpath.as_os_str().is_empty() {
            user_root.clone()
        } else {
            user_root.join(&category_subpath)
        };
        ensure_within_root(user_root, &dir)?;

        let path = if let Some(existing) = &existing {
            meta.uuid.clone_from(&existing.uuid);
            if meta.uuid.is_empty() {
                meta.uuid = mint_uuid();
            }
            if self.is_canonical_primary_path(&existing.path) {
                existing.path.clone()
            } else {
                disambiguate_preset_path(&dir, &file_stem, &self.extension, &meta.uuid)
            }
        } else {
            if meta.uuid.is_empty() {
                meta.uuid = mint_uuid();
            }
            disambiguate_preset_path(&dir, &file_stem, &self.extension, &meta.uuid)
        };

        let mut stale_paths = self.user_paths_for_uuid(&meta.uuid);
        if let Some(existing) = &existing
            && !stale_paths.contains(&existing.path)
        {
            stale_paths.push(existing.path.clone());
        }

        // Presets carry params + custom state only; `#[persist]` (window
        // size, file paths) belongs to the session, not the sound.
        let blob =
            serialize_state_for_schema(self.plugin_id_hash, schema_version, entries, extra, &[]);

        if let Some(parent) = path.parent() {
            ensure_within_root(user_root, parent)?;
            std::fs::create_dir_all(parent)?;
            ensure_within_root(user_root, parent)?;
        }
        crate::file::write(&path, write_preset_file(&meta, &blob))?;
        self.remove_stale_user_files(&path, &stale_paths)?;
        read_preset_ref(
            self.user_root.as_deref(),
            &path,
            PresetScope::User,
            &self.vendor,
            &self.plugin_name,
            self.plugin_id_hash,
        )
        .ok_or(PresetError::InvalidState)
    }

    /// Rename a user preset's display name. The uuid (and therefore
    /// the URI and any host-side reference) is unchanged; when the
    /// file is already in the primary `user_root` with the primary
    /// extension it keeps its on-disk name, and legacy files are
    /// migrated cleanly into the primary `user_root` with the primary
    /// extension.
    ///
    /// # Errors
    ///
    /// [`PresetError::NotFound`], [`PresetError::ReadOnlyScope`] for
    /// factory / pack presets, [`PresetError::InvalidState`] for a
    /// file that no longer parses, [`PresetError::NoUserDirectory`] if
    /// migrating a legacy file without a primary user root,
    /// [`PresetError::Io`].
    pub fn rename(&self, uri_or_uuid: &str, new_name: &str) -> Result<(), PresetError> {
        let preset = self.user_preset(uri_or_uuid)?;
        let stale_paths = self.user_paths_for_uuid_and_primary(&preset);
        if self.is_canonical_primary_path(&preset.path) {
            rewrite_meta(&preset.path, |meta| new_name.clone_into(&mut meta.name))?;
            self.remove_stale_user_files(&preset.path, &stale_paths)?;
            return Ok(());
        }

        let user_root = self
            .user_root
            .as_ref()
            .ok_or(PresetError::NoUserDirectory)?;
        let bytes = std::fs::read(&preset.path)?;
        let (mut meta, blob) = parse_preset_file(&bytes).ok_or(PresetError::InvalidState)?;
        new_name.clone_into(&mut meta.name);

        let category_subpath = preset
            .category
            .as_deref()
            .and_then(|c| validate_relative_path(c).ok())
            .filter(|rel| reject_reserved_packs_category(rel).is_ok())
            .unwrap_or_default();
        let dir = if category_subpath.as_os_str().is_empty() {
            user_root.clone()
        } else {
            user_root.join(&category_subpath)
        };
        ensure_within_root(user_root, &dir)?;

        let stem = preset_file_stem(&preset.path, new_name)?;
        let dest = disambiguate_preset_path(&dir, &stem, &self.extension, &meta.uuid);
        std::fs::create_dir_all(&dir)?;
        ensure_within_root(user_root, &dir)?;
        crate::file::write(&dest, write_preset_file(&meta, &blob))?;
        self.remove_stale_user_files(&dest, &stale_paths)?;
        Ok(())
    }

    /// Move a user preset to a different category. Rewrites the
    /// explicit `category` metadata *and* places the file into the
    /// matching directory under the primary `user_root` using the
    /// primary `extension` so the on-disk layout stays readable and
    /// legacy presets migrate cleanly. The uuid is unchanged.
    ///
    /// # Errors
    ///
    /// Same surface as [`Self::rename`], plus
    /// [`PresetError::NoUserDirectory`].
    pub fn recategorise(&self, uri_or_uuid: &str, new_category: &str) -> Result<(), PresetError> {
        let user_root = self
            .user_root
            .as_ref()
            .ok_or(PresetError::NoUserDirectory)?;
        let safe_cat = validate_relative_path(new_category)?;
        reject_reserved_packs_category(&safe_cat)?;
        let preset = self.user_preset(uri_or_uuid)?;
        let stale_paths = self.user_paths_for_uuid_and_primary(&preset);

        let dir = if safe_cat.as_os_str().is_empty() {
            user_root.clone()
        } else {
            user_root.join(&safe_cat)
        };
        ensure_within_root(user_root, &dir)?;

        let bytes = std::fs::read(&preset.path)?;
        let (mut meta, blob) = parse_preset_file(&bytes).ok_or(PresetError::InvalidState)?;
        new_category.clone_into(&mut meta.category);

        let stem = preset_file_stem(&preset.path, &meta.name)?;
        let direct = dir.join(format!("{stem}.{}", self.extension));
        let dest = if self.is_canonical_primary_path(&preset.path)
            && paths_refer_to_same_file(&direct, &preset.path)
        {
            preset.path.clone()
        } else {
            disambiguate_preset_path(&dir, &stem, &self.extension, &meta.uuid)
        };

        std::fs::create_dir_all(&dir)?;
        ensure_within_root(user_root, &dir)?;
        crate::file::write(&dest, write_preset_file(&meta, &blob))?;
        self.remove_stale_user_files(&dest, &stale_paths)?;
        Ok(())
    }

    /// Delete a user preset across the primary `user_root` and any
    /// `legacy_user_roots` (removing all user-scope copies sharing its
    /// UUID so a legacy copy can never resurrect).
    ///
    /// # Errors
    ///
    /// [`PresetError::NotFound`], [`PresetError::ReadOnlyScope`] for
    /// factory / pack presets, [`PresetError::InvalidPath`],
    /// [`PresetError::Io`].
    pub fn delete(&self, uri_or_uuid: &str) -> Result<(), PresetError> {
        let preset = self.user_preset(uri_or_uuid)?;
        let paths = self.user_paths_for_uuid_and_primary(&preset);
        for path in &paths {
            self.ensure_within_any_user_root(path)?;
        }
        for path in paths {
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        Ok(())
    }

    fn user_preset(&self, uri_or_uuid: &str) -> Result<PresetRef, PresetError> {
        let preset = self.find(uri_or_uuid).ok_or(PresetError::NotFound)?;
        if preset.scope != PresetScope::User {
            return Err(PresetError::ReadOnlyScope);
        }
        Ok(preset)
    }

    fn is_canonical_primary_path(&self, path: &Path) -> bool {
        self.user_root
            .as_deref()
            .is_some_and(|root| is_within_existing_root(root, path))
            && path.extension().and_then(|e| e.to_str()) == Some(self.extension.as_str())
    }

    fn ensure_within_any_user_root(&self, target: &Path) -> Result<(), PresetError> {
        let allowed = self
            .user_root
            .iter()
            .chain(self.legacy_user_roots.iter())
            .any(|root| is_within_existing_root(root, target));
        if allowed {
            Ok(())
        } else {
            Err(PresetError::InvalidPath)
        }
    }

    /// Every user-scope file path (excluding `packs/`) across the primary
    /// and legacy user roots carrying `uuid`.
    fn user_paths_for_uuid(&self, uuid: &str) -> Vec<PathBuf> {
        if uuid.is_empty() {
            return Vec::new();
        }
        let exts = self.all_extensions();
        let mut users = Vec::new();
        let mut packs = Vec::new();
        if let Some(root) = &self.user_root {
            self.scan_user_root(root, &exts, false, &mut users, &mut packs);
        }
        for legacy_root in &self.legacy_user_roots {
            if legacy_root.is_dir() {
                self.scan_user_root(legacy_root, &exts, false, &mut users, &mut packs);
            }
        }
        let mut paths = Vec::new();
        for preset in users {
            if preset.uuid == uuid && !paths.contains(&preset.path) {
                paths.push(preset.path);
            }
        }
        paths
    }

    fn user_paths_for_uuid_and_primary(&self, preset: &PresetRef) -> Vec<PathBuf> {
        let mut paths = self.user_paths_for_uuid(&preset.uuid);
        if !paths.contains(&preset.path) {
            paths.push(preset.path.clone());
        }
        paths
    }

    fn remove_stale_user_files(
        &self,
        keep: &Path,
        candidates: &[PathBuf],
    ) -> Result<(), PresetError> {
        for old_path in candidates {
            if paths_refer_to_same_file(keep, old_path) {
                continue;
            }
            self.ensure_within_any_user_root(old_path)?;
            let in_primary = self
                .user_root
                .as_deref()
                .is_some_and(|root| is_within_existing_root(root, old_path));
            if let Err(e) = std::fs::remove_file(old_path)
                && e.kind() != std::io::ErrorKind::NotFound
                && (in_primary || e.kind() != std::io::ErrorKind::PermissionDenied)
            {
                return Err(e.into());
            }
        }
        Ok(())
    }
}

fn is_under_packs_dir(root: &Path, path: &Path) -> bool {
    path.parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
        .and_then(|rel| rel.components().next())
        .and_then(|first| first.as_os_str().to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("packs"))
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn preset_file_stem(path: &Path, fallback_name: &str) -> Result<String, PresetError> {
    let from_path = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(safe_filename)
        .filter(|s| !s.is_empty() && !is_windows_reserved_name(s));
    if let Some(stem) = from_path {
        return Ok(stem);
    }
    let from_name = safe_filename(fallback_name);
    if from_name.is_empty() {
        return Err(PresetError::InvalidName);
    }
    if is_windows_reserved_name(&from_name) {
        return Err(PresetError::InvalidPath);
    }
    Ok(from_name)
}

fn disambiguate_preset_path(dir: &Path, stem: &str, ext: &str, uuid: &str) -> PathBuf {
    let direct = dir.join(format!("{stem}.{ext}"));
    if !direct.exists() {
        return direct;
    }
    let short_id: String = uuid
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    if !short_id.is_empty() {
        let tagged = dir.join(format!("{stem}-{short_id}.{ext}"));
        if !tagged.exists() {
            return tagged;
        }
    }
    for n in 2..10_000u32 {
        let candidate = dir.join(format!("{stem}-{n}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}.{ext}", mint_uuid()))
}

fn rewrite_meta(path: &Path, edit: impl FnOnce(&mut PresetMeta)) -> Result<(), PresetError> {
    let bytes = std::fs::read(path)?;
    let (mut meta, blob) = parse_preset_file(&bytes).ok_or(PresetError::InvalidState)?;
    edit(&mut meta);
    crate::file::write(path, write_preset_file(&meta, &blob))?;
    Ok(())
}

fn scope_rank(scope: PresetScope) -> u8 {
    match scope {
        PresetScope::Factory => 0,
        PresetScope::User => 1,
        PresetScope::Pack => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moose_utils::state::{STATE_VERSION_V1, STATE_VERSION_V2, serialize_state};

    /// Hash every test fixture's payload is written under.
    const TEST_HASH: u64 = 42;

    fn write_sample(dir: &Path, rel: &str, meta: &PresetMeta, hash: u64) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let blob = serialize_state(hash, &[0], &[0.5], b"", &[]);
        std::fs::write(path, write_preset_file(meta, &blob)).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("moose-presets-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn store(name: &str) -> (PresetStore, PathBuf, PathBuf) {
        let user = temp_dir(&format!("{name}-user"));
        let factory = temp_dir(&format!("{name}-factory"));
        let store = PresetStore::new("Acme", "Synth", 42, None)
            .with_user_root(&user)
            .with_factory_root(&factory);
        (store, user, factory)
    }

    fn meta(uuid: &str, name: &str, category: &str) -> PresetMeta {
        PresetMeta {
            uuid: uuid.into(),
            name: name.into(),
            category: category.into(),
            ..PresetMeta::default()
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn enumerates_with_directory_category_fallback() {
        let tmp = temp_dir("enum");
        write_sample(
            &tmp,
            "pad/a.moosepreset",
            &meta("u1", "A", "Lead"),
            TEST_HASH,
        );
        write_sample(&tmp, "pad/b.moosepreset", &meta("u2", "B", ""), TEST_HASH);
        write_sample(&tmp, "c.moosepreset", &meta("u3", "C", ""), TEST_HASH);
        // Non-preset files are ignored.
        std::fs::write(tmp.join("pad/readme.txt"), "x").unwrap();
        // A foreign plugin's preset (wrong payload hash) is invisible:
        // listing it would only set up a load failure.
        write_sample(
            &tmp,
            "pad/foreign.moosepreset",
            &meta("u4", "F", ""),
            TEST_HASH ^ 1,
        );

        let refs = enumerate_scope(
            &tmp,
            PresetScope::Factory,
            "Acme",
            "Synth",
            TEST_HASH,
            PRESET_FILE_EXT,
        );
        assert_eq!(refs.len(), 3);
        let by_uuid = |u: &str| refs.iter().find(|r| r.uuid == u).unwrap();
        assert_eq!(by_uuid("u1").category.as_deref(), Some("Lead"));
        assert_eq!(by_uuid("u2").category.as_deref(), Some("pad"));
        assert_eq!(by_uuid("u3").category, None);
        assert_eq!(by_uuid("u1").uri, "moose-preset://Acme/Synth/u1");
        assert_eq!(by_uuid("u1").scope, PresetScope::Factory);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn missing_root_is_empty() {
        let refs = enumerate_scope(
            Path::new("/nonexistent/moose-presets"),
            PresetScope::User,
            "V",
            "P",
            TEST_HASH,
            PRESET_FILE_EXT,
        );
        assert_eq!(refs, Vec::<PresetRef>::new());
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn load_validates_plugin_hash() {
        let tmp = temp_dir("load");
        let hash = moose_utils::state::hash_plugin_id("com.acme.synth");
        let blob = serialize_state(hash, &[0, 1], &[0.25, 8200.0], b"xs", &[]);
        let path = tmp.join("loadable.moosepreset");
        std::fs::write(&path, write_preset_file(&meta("u9", "Loadable", ""), &blob)).unwrap();

        let state = load_preset_file(&path, hash).unwrap();
        assert_eq!(state.params, vec![(0, 0.25), (1, 8200.0)]);
        assert_eq!(state.extra.as_deref(), Some(&b"xs"[..]));
        assert!(load_preset_file(&path, hash ^ 1).is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sanitize_user_dir_rules() {
        let ok = |raw: &str, want: &str| {
            assert_eq!(
                sanitize_preset_user_dir(raw),
                Some(PathBuf::from(want)),
                "{raw}"
            );
        };
        ok("Acme/MySynth", "Acme/MySynth");
        ok("Acme\\MySynth", "Acme/MySynth"); // windows separators
        ok("/Acme/MySynth/", "Acme/MySynth"); // absolute neutralised
        ok("Acme/./MySynth", "Acme/MySynth"); // `.` dropped
        ok("C:/Acme", "C/Acme"); // drive colon collapses
        ok(" Acme / My Synth ", "Acme/My Synth"); // trimmed, spaces kept

        assert_eq!(sanitize_preset_user_dir("../escape"), None);
        assert_eq!(sanitize_preset_user_dir("a/../b"), None);
        assert_eq!(sanitize_preset_user_dir(""), None);
        assert_eq!(sanitize_preset_user_dir("///"), None);
        // `safe_filename` trims dot runs, leaving no usable segment.
        assert_eq!(sanitize_preset_user_dir("..."), None);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "resolves the real home dir; absent in Miri's isolated env"
    )]
    fn user_root_honours_override() {
        let default = user_preset_root("Acme", "My Synth", None).unwrap();
        let overridden = user_preset_root("Acme", "My Synth", Some("AcmeAudio/Synth")).unwrap();
        let unusable = user_preset_root("Acme", "My Synth", Some("../nope")).unwrap();

        assert!(
            default.ends_with("moose/Acme/My Synth")
                || default.ends_with("moose/Acme/My Synth/presets")
        );
        assert!(overridden.to_string_lossy().contains("AcmeAudio"));
        assert!(overridden.ends_with("AcmeAudio/Synth"));
        // Unusable override falls back to the default path.
        assert_eq!(unusable, default);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "resolves the real home dir; absent in Miri's isolated env"
    )]
    fn legacy_user_roots_cover_truce_defaults_and_overrides_without_duplicating_primary() {
        let primary_default = user_preset_root("Acme", "My Synth", None).unwrap();
        let legacy_default = legacy_user_preset_roots("Acme", "My Synth", None);
        assert_eq!(legacy_default.len(), 1);
        assert!(!legacy_default.contains(&primary_default));
        assert!(
            legacy_default[0].ends_with("truce/Acme/My Synth")
                || legacy_default[0].ends_with("truce/Acme/My Synth/presets")
        );

        let primary_override = user_preset_root("Acme", "My Synth", Some("Vendor/Plugin")).unwrap();
        let legacy_override = legacy_user_preset_roots("Acme", "My Synth", Some("Vendor/Plugin"));
        assert!(!legacy_override.contains(&primary_override));
        // Always includes the legacy no-override `truce/<vendor>/<plugin>[/presets]` default.
        assert!(legacy_override.iter().any(|p| {
            p.ends_with("truce/Acme/My Synth") || p.ends_with("truce/Acme/My Synth/presets")
        }));
        // On Linux, also includes `$XDG_DATA_HOME/truce/<user_dir>`.
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert_eq!(legacy_override.len(), 2);
            assert!(
                legacy_override
                    .iter()
                    .any(|p| p.ends_with("truce/Vendor/Plugin"))
            );
        }
        // Unusable override matches the `None` fallback set without duplicates.
        assert_eq!(
            legacy_user_preset_roots("Acme", "My Synth", Some("../escape")),
            legacy_default
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "resolves the real home dir; absent in Miri's isolated env"
    )]
    fn with_user_root_clears_default_legacy_user_roots_for_test_isolation() {
        let default_store = PresetStore::new("Acme", "My Synth", TEST_HASH, None);
        assert_ne!(default_store.legacy_user_roots(), &[] as &[PathBuf]);

        let tmp = temp_dir("hermetic-user");
        let isolated = default_store.with_user_root(&tmp);
        assert_eq!(isolated.legacy_user_roots(), &[] as &[PathBuf]);

        let legacy = temp_dir("hermetic-legacy");
        let with_explicit_legacy = isolated.with_legacy_user_root(&legacy);
        assert_eq!(
            with_explicit_legacy.legacy_user_roots(),
            std::slice::from_ref(&legacy)
        );

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&legacy);
    }

    #[test]
    fn uri_round_trips() {
        let uri = preset_uri("Acme Co", "My Synth", "u-1");
        assert_eq!(uri, "moose-preset://Acme Co/My Synth/u-1");
        assert_eq!(parse_preset_uri(&uri), Some(("Acme Co", "My Synth", "u-1")));
        assert_eq!(
            parse_preset_uri("truce-preset://Acme Co/My Synth/u-1"),
            Some(("Acme Co", "My Synth", "u-1"))
        );
        assert_eq!(parse_preset_uri("nope://x/y/z"), None);
        assert_eq!(parse_preset_uri("moose-preset://only/two"), None);
        assert_eq!(parse_preset_uri("truce-preset://only/two"), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads the realtime clock; Miri isolation rejects it")]
    fn mint_uuid_is_v4_shaped_and_distinct() {
        let a = mint_uuid();
        let b = mint_uuid();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert_ne!(a, b);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn user_overrides_factory_and_packs_classify() {
        let (store, user, factory) = store("dedup");
        write_sample(
            &factory,
            "lead/a.moosepreset",
            &meta("u1", "A", ""),
            TEST_HASH,
        );
        write_sample(
            &factory,
            "lead/b.moosepreset",
            &meta("u2", "B", ""),
            TEST_HASH,
        );
        // User override of u1 + a pack drop-in.
        write_sample(
            &user,
            "my/a2.moosepreset",
            &meta("u1", "A edited", ""),
            TEST_HASH,
        );
        write_sample(
            &user,
            "packs/edm/lead/p.moosepreset",
            &meta("u4", "P", ""),
            TEST_HASH,
        );

        let refs = store.enumerate();
        assert_eq!(refs.len(), 3);
        let a = refs.iter().find(|r| r.uuid == "u1").unwrap();
        assert_eq!(a.scope, PresetScope::User);
        assert_eq!(a.name, "A edited");
        assert_eq!(
            refs.iter().find(|r| r.uuid == "u4").unwrap().scope,
            PresetScope::Pack
        );

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn stamps_missing_uuid_on_user_files() {
        let (store, user, factory) = store("stamp");
        write_sample(&user, "x.moosepreset", &meta("", "Handmade", ""), TEST_HASH);

        let refs = store.enumerate();
        let stamped = &refs[0];
        assert_eq!(stamped.uuid.len(), 36);
        // Persisted: a second enumeration sees the same identity.
        let again = store.enumerate();
        assert_eq!(again[0].uuid, stamped.uuid);

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn save_load_rename_recategorise_delete() {
        let (store, user, factory) = store("crud");

        let saved = store
            .save(meta("", "My Lead", "lead"), &[(0, 0.5), (1, 440.0)], b"x")
            .unwrap();
        assert_eq!(saved.scope, PresetScope::User);
        assert!(saved.path.starts_with(user.join("lead")));
        assert_eq!(
            saved.path.extension().and_then(|e| e.to_str()),
            Some(PRESET_FILE_EXT)
        );
        assert!(saved.uri.starts_with("moose-preset://Acme/Synth/"));
        assert_eq!(saved.uuid.len(), 36);

        let state = store.load(&saved.uri).unwrap();
        assert_eq!(state.params, vec![(0, 0.5), (1, 440.0)]);
        // Legacy `truce-preset://` URI resolves the same preset.
        let legacy_uri = format!("truce-preset://Acme/Synth/{}", saved.uuid);
        assert_eq!(store.find(&legacy_uri).unwrap().uuid, saved.uuid);

        // find resolves by uri, uuid, and display name.
        assert_eq!(store.find(&saved.uri).unwrap().uuid, saved.uuid);
        assert_eq!(store.find(&saved.uuid).unwrap().uuid, saved.uuid);
        assert_eq!(store.find("My Lead").unwrap().uuid, saved.uuid);
        assert!(store.find("nonexistent").is_none());

        // Same (category, name) saves in place, keeping the uuid.
        let resaved = store
            .save(meta("", "My Lead", "lead"), &[(0, 0.9)], &[])
            .unwrap();
        assert_eq!(resaved.uuid, saved.uuid);
        assert_eq!(store.enumerate().len(), 1);

        store.rename(&saved.uuid, "Better Lead").unwrap();
        let renamed = store.find(&saved.uuid).unwrap();
        assert_eq!(renamed.name, "Better Lead");
        assert_eq!(renamed.uri, saved.uri);

        store.recategorise(&saved.uuid, "bass").unwrap();
        let moved = store.find(&saved.uuid).unwrap();
        assert_eq!(moved.category.as_deref(), Some("bass"));
        assert!(moved.path.starts_with(user.join("bass")));

        store.delete(&saved.uuid).unwrap();
        assert!(store.find(&saved.uuid).is_none());
        assert!(matches!(
            store.delete(&saved.uuid),
            Err(PresetError::NotFound)
        ));

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn discovers_legacy_extensions_and_legacy_user_roots_including_packs() {
        let user = temp_dir("legacy-disc-user");
        let legacy = temp_dir("legacy-disc-legacy");
        let factory = temp_dir("legacy-disc-factory");
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_legacy_user_root(&legacy)
            .with_factory_root(&factory);

        write_sample(
            &user,
            "lead/in-primary.trucepreset",
            &meta("u-prim-leg-ext", "Primary Legacy Ext", "lead"),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "pad/old.trucepreset",
            &meta("u-leg-truce", "Legacy Truce", "pad"),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "bass/new-ext-in-legacy.moosepreset",
            &meta("u-leg-moose", "Legacy Moose", "bass"),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "packs/retro/keys/pack-p.trucepreset",
            &meta("u-leg-pack", "Legacy Pack", ""),
            TEST_HASH,
        );
        write_sample(
            &factory,
            "init/old-factory.trucepreset",
            &meta("u-fac-leg", "Factory Legacy", ""),
            TEST_HASH,
        );

        let refs = store.enumerate();
        assert_eq!(refs.len(), 5);
        let by_uuid = |u: &str| refs.iter().find(|r| r.uuid == u).unwrap();
        assert_eq!(by_uuid("u-prim-leg-ext").scope, PresetScope::User);
        assert_eq!(by_uuid("u-leg-truce").scope, PresetScope::User);
        assert_eq!(by_uuid("u-leg-moose").scope, PresetScope::User);
        assert_eq!(by_uuid("u-leg-pack").scope, PresetScope::Pack);
        assert_eq!(by_uuid("u-fac-leg").scope, PresetScope::Factory);

        // Every discovered preset is loadable by URI or UUID.
        for r in &refs {
            assert!(store.load(&r.uri).is_ok(), "failed loading {}", r.uuid);
        }

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&legacy);
        let _ = std::fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn precedence_primary_root_and_primary_ext_beat_legacy() {
        let user = temp_dir("prec-user");
        let legacy = temp_dir("prec-legacy");
        let factory = temp_dir("prec-factory");
        // Use a custom primary extension (`zpreset`) that sorts AFTER `trucepreset`
        // alphabetically, proving primary extension wins deterministically regardless
        // of filename or extension sort order.
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_extension("zpreset")
            .with_user_root(&user)
            .with_legacy_user_root(&legacy)
            .with_factory_root(&factory);

        // Same UUID in primary user root vs legacy user root: primary User wins.
        write_sample(
            &legacy,
            "a.zpreset",
            &meta("u-root", "From Legacy Root", "lead"),
            TEST_HASH,
        );
        write_sample(
            &user,
            "z.trucepreset",
            &meta("u-root", "From Primary Root", "lead"),
            TEST_HASH,
        );

        // Same UUID in same dir with primary ext (`zpreset`) vs legacy ext (`trucepreset`):
        // even though `a.trucepreset` sorts before `z.zpreset`, primary ext MUST win.
        write_sample(
            &user,
            "a.trucepreset",
            &meta("u-ext", "Legacy Ext", "pad"),
            TEST_HASH,
        );
        write_sample(
            &user,
            "z.zpreset",
            &meta("u-ext", "Primary Ext", "pad"),
            TEST_HASH,
        );

        // Legacy User beats Primary Pack; Primary Pack beats Legacy Pack; Legacy Pack beats Factory.
        write_sample(
            &user,
            "packs/p1/x.zpreset",
            &meta("u-lu-vs-pp", "Primary Pack", ""),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "x.trucepreset",
            &meta("u-lu-vs-pp", "Legacy User", ""),
            TEST_HASH,
        );

        write_sample(
            &legacy,
            "packs/p1/y.zpreset",
            &meta("u-pp-vs-lp", "Legacy Pack", ""),
            TEST_HASH,
        );
        write_sample(
            &user,
            "packs/p1/y.trucepreset",
            &meta("u-pp-vs-lp", "Primary Pack Wins", ""),
            TEST_HASH,
        );

        write_sample(
            &factory,
            "f.zpreset",
            &meta("u-lp-vs-fac", "Factory", ""),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "packs/p2/f.trucepreset",
            &meta("u-lp-vs-fac", "Legacy Pack Wins", ""),
            TEST_HASH,
        );

        let refs = store.enumerate();
        let by_uuid = |u: &str| refs.iter().find(|r| r.uuid == u).unwrap();
        assert_eq!(by_uuid("u-root").name, "From Primary Root");
        assert_eq!(by_uuid("u-ext").name, "Primary Ext");
        assert_eq!(by_uuid("u-lu-vs-pp").name, "Legacy User");
        assert_eq!(by_uuid("u-lu-vs-pp").scope, PresetScope::User);
        assert_eq!(by_uuid("u-pp-vs-lp").name, "Primary Pack Wins");
        assert_eq!(by_uuid("u-pp-vs-lp").scope, PresetScope::Pack);
        assert_eq!(by_uuid("u-lp-vs-fac").name, "Legacy Pack Wins");
        assert_eq!(by_uuid("u-lp-vs-fac").scope, PresetScope::Pack);

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&legacy);
        let _ = std::fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn legacy_save_rename_recategorise_migrate_cleanly_and_delete_prevents_resurrection() {
        let user = temp_dir("mig-user");
        let legacy = temp_dir("mig-legacy");
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_legacy_user_root(&legacy);

        // 1. Overwrite (`save`) of a preset in `legacy_user_root` writes `.moosepreset`
        //    in primary `user_root` and removes the legacy `.trucepreset`.
        let legacy_save_path = legacy.join("lead/SaveMe.trucepreset");
        write_sample(
            &legacy,
            "lead/SaveMe.trucepreset",
            &meta("u-save", "SaveMe", "lead"),
            TEST_HASH,
        );
        let saved = store
            .save(meta("", "SaveMe", "lead"), &[(0, 0.9)], b"v2")
            .expect("overwriting legacy preset must succeed");
        assert_eq!(saved.uuid, "u-save");
        assert!(saved.path.starts_with(user.join("lead")));
        assert_eq!(
            saved.path.extension().and_then(|e| e.to_str()),
            Some(PRESET_FILE_EXT)
        );
        assert!(!legacy_save_path.exists(), "legacy file must be removed");

        // 2. `rename` of a preset in `legacy_user_root` migrates to primary `user_root`
        //    with `.moosepreset` and deletes the old legacy file.
        let legacy_rename_path = legacy.join("pad/OldPad.trucepreset");
        write_sample(
            &legacy,
            "pad/OldPad.trucepreset",
            &meta("u-ren", "OldPad", "pad"),
            TEST_HASH,
        );
        store
            .rename("u-ren", "NewPad")
            .expect("renaming legacy preset must migrate cleanly");
        let renamed = store.find("u-ren").unwrap();
        assert_eq!(renamed.name, "NewPad");
        assert!(renamed.path.starts_with(user.join("pad")));
        assert_eq!(
            renamed.path.extension().and_then(|e| e.to_str()),
            Some(PRESET_FILE_EXT)
        );
        assert!(
            !legacy_rename_path.exists(),
            "old legacy file must be removed after rename"
        );

        // 3. `recategorise` of a preset in `legacy_user_root` moves to primary `user_root`
        //    with `.moosepreset` and deletes the old legacy file.
        let legacy_recat_path = legacy.join("keys/OldKey.trucepreset");
        write_sample(
            &legacy,
            "keys/OldKey.trucepreset",
            &meta("u-recat", "OldKey", "keys"),
            TEST_HASH,
        );
        store
            .recategorise("u-recat", "synth")
            .expect("recategorising legacy preset must migrate cleanly");
        let recat = store.find("u-recat").unwrap();
        assert_eq!(recat.category.as_deref(), Some("synth"));
        assert!(recat.path.starts_with(user.join("synth")));
        assert_eq!(
            recat.path.extension().and_then(|e| e.to_str()),
            Some(PRESET_FILE_EXT)
        );
        assert!(
            !legacy_recat_path.exists(),
            "old legacy file must be removed after recategorise"
        );

        // 4. `delete` of a preset with duplicate files across primary + legacy roots/exts
        //    removes ALL user copies so it can never resurrect on re-enumerate.
        let dup_prim_moose = user.join("dup/Ghost.moosepreset");
        let dup_prim_truce = user.join("dup/Ghost.trucepreset");
        let dup_leg_truce = legacy.join("dup/Ghost.trucepreset");
        write_sample(
            &user,
            "dup/Ghost.moosepreset",
            &meta("u-ghost", "Ghost", "dup"),
            TEST_HASH,
        );
        write_sample(
            &user,
            "dup/Ghost.trucepreset",
            &meta("u-ghost", "Ghost", "dup"),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "dup/Ghost.trucepreset",
            &meta("u-ghost", "Ghost", "dup"),
            TEST_HASH,
        );
        store
            .delete("u-ghost")
            .expect("deleting preset with legacy duplicates must succeed");
        assert!(!dup_prim_moose.exists());
        assert!(!dup_prim_truce.exists());
        assert!(!dup_leg_truce.exists());
        assert!(
            store.find("u-ghost").is_none(),
            "deleted preset must never resurrect"
        );

        // 5. `delete` of a preset existing ONLY in `legacy_user_root` succeeds cleanly.
        let only_legacy = legacy.join("solo/OnlyLegacy.trucepreset");
        write_sample(
            &legacy,
            "solo/OnlyLegacy.trucepreset",
            &meta("u-solo", "OnlyLegacy", "solo"),
            TEST_HASH,
        );
        store
            .delete("u-solo")
            .expect("deleting legacy-only user preset must succeed");
        assert!(!only_legacy.exists());
        assert!(store.find("u-solo").is_none());

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&legacy);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn packs_directory_classification_is_ascii_case_insensitive() {
        let user = temp_dir("packs-case-user");
        let legacy = temp_dir("packs-case-legacy");
        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_legacy_user_root(&legacy);

        write_sample(
            &user,
            "Packs/synthwave/lead/a.moosepreset",
            &meta("u-packs-title", "Title Packs", ""),
            TEST_HASH,
        );
        write_sample(
            &legacy,
            "PACKS/retro/b.trucepreset",
            &meta("u-packs-upper", "Upper Packs", ""),
            TEST_HASH,
        );
        write_sample(
            &user,
            "lead/Packs/nested.moosepreset",
            &meta("u-nested", "Nested Under Lead", ""),
            TEST_HASH,
        );

        let refs = store.enumerate();
        let by_uuid = |u: &str| refs.iter().find(|r| r.uuid == u).unwrap();
        assert_eq!(by_uuid("u-packs-title").scope, PresetScope::Pack);
        assert_eq!(by_uuid("u-packs-upper").scope, PresetScope::Pack);
        assert_eq!(by_uuid("u-nested").scope, PresetScope::User);
        // Case-insensitive Pack entries are read-only like lowercase `packs/`.
        assert!(matches!(
            store.delete("u-packs-title"),
            Err(PresetError::ReadOnlyScope)
        ));
        assert!(matches!(
            store.delete("u-packs-upper"),
            Err(PresetError::ReadOnlyScope)
        ));

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&legacy);
    }

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn overwriting_uuidless_preset_in_readonly_legacy_dir_mints_uuid() {
        use std::os::unix::fs::PermissionsExt as _;

        let user = temp_dir("ro-legacy-user");
        let legacy = temp_dir("ro-legacy-src");
        let legacy_cat = legacy.join("lead");
        write_sample(
            &legacy,
            "lead/NoUuid.trucepreset",
            &meta("", "NoUuid", "lead"),
            TEST_HASH,
        );
        std::fs::set_permissions(&legacy_cat, std::fs::Permissions::from_mode(0o555)).unwrap();

        let store = PresetStore::new("Acme", "Synth", TEST_HASH, None)
            .with_user_root(&user)
            .with_legacy_user_root(&legacy);

        // Verify the directory is genuinely non-writable (skipped if running as root).
        let is_readonly = std::fs::File::create(legacy_cat.join(".probe")).is_err();
        if is_readonly {
            let before = store.enumerate();
            assert_eq!(before.len(), 1);
            assert_eq!(before[0].uuid, "");
        }

        let saved = store
            .save(meta("", "NoUuid", "lead"), &[(0, 0.75)], b"migrated")
            .expect("overwriting UUID-less preset from read-only legacy dir must succeed");
        assert_eq!(saved.uuid.len(), 36, "must mint a v4 UUID instead of empty");
        assert_eq!(
            saved.uri,
            format!("moose-preset://Acme/Synth/{}", saved.uuid)
        );
        assert!(saved.path.starts_with(user.join("lead")));
        assert_eq!(
            saved.path.extension().and_then(|e| e.to_str()),
            Some(PRESET_FILE_EXT)
        );
        let (parsed_meta, _) =
            parse_preset_file(&std::fs::read(&saved.path).unwrap()).expect("valid preset file");
        assert_eq!(parsed_meta.uuid, saved.uuid);

        let _ = std::fs::set_permissions(&legacy_cat, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&legacy);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn factory_presets_are_read_only() {
        let (store, user, factory) = store("readonly");
        write_sample(&factory, "a.moosepreset", &meta("u1", "A", ""), TEST_HASH);

        assert!(matches!(
            store.rename("u1", "B"),
            Err(PresetError::ReadOnlyScope)
        ));
        assert!(matches!(
            store.delete("u1"),
            Err(PresetError::ReadOnlyScope)
        ));

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&factory);
    }

    #[test]
    #[cfg_attr(miri, ignore = "real file I/O; Miri isolation rejects it")]
    fn save_writes_v1_for_schema_zero_and_v2_otherwise() {
        let (store, user, factory) = store("schema");
        let envelope_version = |preset: &PresetRef| {
            let (_, blob) = parse_preset_file(&std::fs::read(&preset.path).unwrap()).unwrap();
            u32::from_le_bytes(blob[4..8].try_into().unwrap())
        };

        // Legacy `save` and schema 0 both write v1, byte for byte.
        let legacy = store
            .save(meta("", "Legacy", ""), &[(0, 0.5)], b"x")
            .unwrap();
        assert_eq!(envelope_version(&legacy), STATE_VERSION_V1);
        let (_, legacy_blob) = parse_preset_file(&std::fs::read(&legacy.path).unwrap()).unwrap();
        assert_eq!(legacy_blob, serialize_state(42, &[0], &[0.5], b"x", &[]));
        let zero = store
            .save_for_schema(meta("", "Zero", ""), 0, &[("gain", 0, 0.5)], b"x")
            .unwrap();
        assert_eq!(envelope_version(&zero), STATE_VERSION_V1);
        assert_eq!(store.load(&zero.uri).unwrap().named_params, Vec::new());

        // Schema >= 1 writes v2 with string IDs and the schema version.
        let v2 = store
            .save_for_schema(meta("", "Versioned", ""), 3, &[("gain", 0, 0.25)], b"y")
            .unwrap();
        assert_eq!(envelope_version(&v2), STATE_VERSION_V2);
        let state = store.load(&v2.uri).unwrap();
        assert_eq!(state.schema_version, 3);
        assert_eq!(
            state.named_params,
            vec![moose_utils::state::NamedParam {
                key: "gain".to_owned(),
                fallback_id: Some(0),
                value: 0.25,
            }]
        );
        assert_eq!(state.params, Vec::new());
        assert_eq!(state.extra.as_deref(), Some(&b"y"[..]));

        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&factory);
    }
}
