//! Presets: where they live, what a host discovers, and the plugin's library.
//!
//! [`PresetLibrary`] is what an editor uses: one list over the presets in the
//! plugin and the files in its folders, with stars, recents, save, rename and
//! delete. A [`PresetCodec`] teaches it a plugin's file format.
//!
//! The rest serves hosts and `cargo moose preset`, which know a plugin only
//! by its identity. Those files are `.trucepreset` containers
//! ([`moose_utils::preset`]): metadata, then the canonical state envelope.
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
    PRESET_FILE_EXT, PresetMeta, mint_uuid, parse_preset_file, write_preset_file,
};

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
    /// `truce-preset://<vendor>/<plugin>/<uuid>` - see [`preset_uri`].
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

/// Top-level folder name for user presets. Inherited from truce, see
/// [`user_preset_root`].
const USER_PRESET_DIR: &str = "truce";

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
    let override_subpath = user_dir.and_then(sanitize_preset_user_dir);
    let has_override = override_subpath.is_some();
    // The default folder keeps truce's `truce/` name on purpose: it is
    // user data, and renaming it would hide every preset saved by a
    // plugin built on truce before it moved to moose.
    let subpath = override_subpath.unwrap_or_else(|| {
        PathBuf::from(USER_PRESET_DIR)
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
            root.push(USER_PRESET_DIR);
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
/// `truce-preset://<vendor>/<plugin>/<uuid>`.
///
/// Built from the metadata UUID (not the file path) so rename /
/// move / recategorise never breaks a host-side reference. Vendor
/// and plugin segments are sanitized the same way the on-disk
/// preset directories are, keeping URI and path derivation in sync.
#[must_use]
pub fn preset_uri(vendor: &str, plugin_name: &str, uuid: &str) -> String {
    format!(
        "truce-preset://{}/{}/{uuid}",
        safe_filename(vendor),
        safe_filename(plugin_name)
    )
}

/// Parse a [`preset_uri`]-shaped string into
/// `(vendor, plugin, uuid)`. Returns `None` for anything that isn't
/// a three-segment `truce-preset://` URI.
#[must_use]
pub fn parse_preset_uri(uri: &str) -> Option<(&str, &str, &str)> {
    let rest = uri.strip_prefix("truce-preset://")?;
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
    let ctx = WalkScope {
        scope,
        vendor,
        plugin_name,
        plugin_id_hash,
        extension,
    };
    let mut out = Vec::new();
    walk(root, root, &ctx, &mut out, 0);
    out
}

/// The per-walk constants every visited file is classified against.
struct WalkScope<'a> {
    scope: PresetScope,
    vendor: &'a str,
    plugin_name: &'a str,
    plugin_id_hash: u64,
    extension: &'a str,
}

/// Directory-recursion ceiling for the preset walk. Preset libraries
/// are at most `packs/<pack>/<category>/` deep; anything deeper is a
/// mis-drop or a filesystem cycle via symlinks, and bailing beats
/// hanging the host's scan.
const MAX_WALK_DEPTH: usize = 6;

fn walk(root: &Path, dir: &Path, ctx: &WalkScope<'_>, out: &mut Vec<PresetRef>, depth: usize) {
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
            walk(root, &path, ctx, out, depth + 1);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ctx.extension)
            && let Some(preset) = read_preset_ref(
                Some(root),
                &path,
                ctx.scope,
                ctx.vendor,
                ctx.plugin_name,
                ctx.plugin_id_hash,
            )
        {
            out.push(preset);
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
    extension: String,
}

impl PresetStore {
    /// A store for the given plugin identity. The user root resolves
    /// from the per-OS environment, honouring the optional
    /// `[plugin.presets]` `user_dir` override (see
    /// [`user_preset_root`] for where the path lands per OS); the
    /// factory root (inside the installed bundle) is format-specific,
    /// so callers that have one add it via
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
            extension: PRESET_FILE_EXT.to_string(),
        }
    }

    /// Use `extension` (no dot; `PluginInfo::preset_extension`) instead
    /// of [`PRESET_FILE_EXT`] for enumeration and saves.
    #[must_use]
    pub fn with_extension(mut self, extension: &str) -> Self {
        self.extension = extension.to_string();
        self
    }

    #[must_use]
    pub fn with_factory_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.factory_root = Some(root.into());
        self
    }

    /// Override the user root (tests, tools operating on a staged
    /// library).
    #[must_use]
    pub fn with_user_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.user_root = Some(root.into());
        self
    }

    #[must_use]
    pub fn user_root(&self) -> Option<&Path> {
        self.user_root.as_deref()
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

    /// Every preset across factory, user, and pack scopes, deduped
    /// by uuid (User wins over Pack wins over Factory), ordered
    /// factory-first then by category / name within each scope.
    ///
    /// User / pack files that arrived without a uuid (hand-assembled
    /// packs, pre-tool files) get one minted and written back on
    /// first read, so their identity is stable from then on;
    /// write-back failures degrade to an empty uuid rather than
    /// hiding the preset.
    #[must_use]
    pub fn enumerate(&self) -> Vec<PresetRef> {
        let mut user: Vec<PresetRef> = Vec::new();
        let mut packs: Vec<PresetRef> = Vec::new();
        if let Some(root) = &self.user_root {
            let packs_root = root.join("packs");
            for mut preset in enumerate_scope(
                root,
                PresetScope::User,
                &self.vendor,
                &self.plugin_name,
                self.plugin_id_hash,
                &self.extension,
            ) {
                if preset.uuid.is_empty() {
                    self.stamp_uuid(&mut preset);
                }
                if preset.path.starts_with(&packs_root) {
                    preset.scope = PresetScope::Pack;
                    packs.push(preset);
                } else {
                    user.push(preset);
                }
            }
        }
        let factory = self.factory_root.as_ref().map_or_else(Vec::new, |root| {
            enumerate_scope(
                root,
                PresetScope::Factory,
                &self.vendor,
                &self.plugin_name,
                self.plugin_id_hash,
                &self.extension,
            )
        });

        // Precedence order for the dedup pass; presentation order is
        // re-sorted below.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out: Vec<PresetRef> = Vec::new();
        for preset in user.into_iter().chain(packs).chain(factory) {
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
        if crate::file::write(&preset.path, &write_preset_file(&meta, &blob)).is_ok() {
            preset.uri = preset_uri(&self.vendor, &self.plugin_name, &meta.uuid);
            preset.uuid = meta.uuid;
        }
    }

    /// Resolve a preset by `truce-preset://` URI, bare uuid, or
    /// display name. A URI for a different vendor / plugin returns
    /// `None`. Name matching is a fallback after uuid (names are
    /// unique per category by library validation; on a cross-category
    /// name clash the first in enumeration order wins).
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
    /// `<user root>/<category>/<name>.trucepreset`.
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
        let path = if let Some(existing) = &existing {
            meta.uuid.clone_from(&existing.uuid);
            existing.path.clone()
        } else {
            if meta.uuid.is_empty() {
                meta.uuid = mint_uuid();
            }
            let dir = if category_subpath.as_os_str().is_empty() {
                user_root.clone()
            } else {
                user_root.join(&category_subpath)
            };
            ensure_within_root(user_root, &dir)?;
            disambiguate_preset_path(&dir, &file_stem, &self.extension, &meta.uuid)
        };

        // Presets carry params + custom state only; `#[persist]` (window
        // size, file paths) belongs to the session, not the sound.
        let blob =
            serialize_state_for_schema(self.plugin_id_hash, schema_version, entries, extra, &[]);

        if let Some(parent) = path.parent() {
            ensure_within_root(user_root, parent)?;
            std::fs::create_dir_all(parent)?;
            ensure_within_root(user_root, parent)?;
        }
        crate::file::write(&path, &write_preset_file(&meta, &blob))?;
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
    /// the URI and any host-side reference) is unchanged; the file
    /// keeps its on-disk name.
    ///
    /// # Errors
    ///
    /// [`PresetError::NotFound`], [`PresetError::ReadOnlyScope`] for
    /// factory / pack presets, [`PresetError::InvalidState`] for a
    /// file that no longer parses, [`PresetError::Io`].
    pub fn rename(&self, uri_or_uuid: &str, new_name: &str) -> Result<(), PresetError> {
        let preset = self.user_preset(uri_or_uuid)?;
        rewrite_meta(&preset.path, |meta| new_name.clone_into(&mut meta.name))
    }

    /// Move a user preset to a different category. Rewrites the
    /// explicit `category` metadata *and* moves the file into the
    /// matching directory so the on-disk layout stays readable. The
    /// uuid is unchanged.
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

        let dir = if safe_cat.as_os_str().is_empty() {
            user_root.clone()
        } else {
            user_root.join(&safe_cat)
        };
        ensure_within_root(user_root, &dir)?;

        rewrite_meta(&preset.path, |meta| {
            new_category.clone_into(&mut meta.category);
        })?;

        let file_name = preset
            .path
            .file_name()
            .ok_or(PresetError::InvalidState)?
            .to_os_string();
        let dest = dir.join(file_name);
        if dest != preset.path {
            std::fs::create_dir_all(&dir)?;
            ensure_within_root(user_root, &dir)?;
            std::fs::rename(&preset.path, &dest)?;
        }
        Ok(())
    }

    /// Delete a user preset.
    ///
    /// # Errors
    ///
    /// [`PresetError::NotFound`], [`PresetError::ReadOnlyScope`] for
    /// factory / pack presets, [`PresetError::Io`].
    pub fn delete(&self, uri_or_uuid: &str) -> Result<(), PresetError> {
        let preset = self.user_preset(uri_or_uuid)?;
        std::fs::remove_file(&preset.path)?;
        Ok(())
    }

    fn user_preset(&self, uri_or_uuid: &str) -> Result<PresetRef, PresetError> {
        let preset = self.find(uri_or_uuid).ok_or(PresetError::NotFound)?;
        if preset.scope != PresetScope::User {
            return Err(PresetError::ReadOnlyScope);
        }
        Ok(preset)
    }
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
    crate::file::write(path, &write_preset_file(&meta, &blob))?;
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
            "pad/a.trucepreset",
            &meta("u1", "A", "Lead"),
            TEST_HASH,
        );
        write_sample(&tmp, "pad/b.trucepreset", &meta("u2", "B", ""), TEST_HASH);
        write_sample(&tmp, "c.trucepreset", &meta("u3", "C", ""), TEST_HASH);
        // Non-preset files are ignored.
        std::fs::write(tmp.join("pad/readme.txt"), "x").unwrap();
        // A foreign plugin's preset (wrong payload hash) is invisible:
        // listing it would only set up a load failure.
        write_sample(
            &tmp,
            "pad/foreign.trucepreset",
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
        assert_eq!(by_uuid("u1").uri, "truce-preset://Acme/Synth/u1");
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
        let path = tmp.join("loadable.trucepreset");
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
            default.ends_with("truce/Acme/My Synth")
                || default.ends_with("truce/Acme/My Synth/presets")
        );
        assert!(overridden.to_string_lossy().contains("AcmeAudio"));
        assert!(overridden.ends_with("AcmeAudio/Synth"));
        // Unusable override falls back to the default path.
        assert_eq!(unusable, default);
    }

    #[test]
    fn uri_round_trips() {
        let uri = preset_uri("Acme Co", "My Synth", "u-1");
        assert_eq!(parse_preset_uri(&uri), Some(("Acme Co", "My Synth", "u-1")));
        assert_eq!(parse_preset_uri("nope://x/y/z"), None);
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
            "lead/a.trucepreset",
            &meta("u1", "A", ""),
            TEST_HASH,
        );
        write_sample(
            &factory,
            "lead/b.trucepreset",
            &meta("u2", "B", ""),
            TEST_HASH,
        );
        // User override of u1 + a pack drop-in.
        write_sample(
            &user,
            "my/a2.trucepreset",
            &meta("u1", "A edited", ""),
            TEST_HASH,
        );
        write_sample(
            &user,
            "packs/edm/lead/p.trucepreset",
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
        write_sample(&user, "x.trucepreset", &meta("", "Handmade", ""), TEST_HASH);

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
        assert_eq!(saved.uuid.len(), 36);

        let state = store.load(&saved.uri).unwrap();
        assert_eq!(state.params, vec![(0, 0.5), (1, 440.0)]);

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
    fn factory_presets_are_read_only() {
        let (store, user, factory) = store("readonly");
        write_sample(&factory, "a.trucepreset", &meta("u1", "A", ""), TEST_HASH);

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
