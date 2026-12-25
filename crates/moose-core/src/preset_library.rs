//! The preset library of a plugin's editor. See [`crate::presets`].

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use moose_utils::preset_browser::natural_cmp;
use moose_utils::safe_filename;

use crate::file;
use crate::prefs::PrefsFile;
use crate::presets::{PresetError, PresetMeta, PresetScope, is_windows_reserved_name};

/// Folder depth read below a root: `packs/<pack>/<category>/` and some slack.
const MAX_DEPTH: usize = 6;
/// The folder below the user root that holds other people's packs.
const PACKS: &str = "packs";
const MAX_RECENT: usize = 24;

/// A plugin's preset file format.
pub trait PresetCodec {
    /// What the list shows beyond [`PresetMeta`]; `()` when that is enough.
    type Info: Clone;

    /// The extensions read, in any case. Saves use the first.
    const EXTENSIONS: &'static [&'static str];

    /// Whether presets lie in one folder per category. `false` reads and
    /// writes only the root folder.
    const FOLDERS: bool = true;

    /// What the list needs of the file at `path`; `None` skips the file.
    ///
    /// An empty uuid is fine: the library then uses the file's path.
    fn read(&self, path: &Path) -> Option<(PresetMeta, Self::Info)>;

    /// The same preset file with other metadata, for a rename. `None` when
    /// `bytes` is not a preset, or the format cannot do it.
    fn with_meta(&self, bytes: &[u8], meta: &PresetMeta) -> Option<Vec<u8>> {
        let _ = (bytes, meta);
        None
    }

    /// The file or folder name for a preset or category name; `None` when
    /// nothing usable is left of it.
    fn file_stem(&self, name: &str) -> Option<String> {
        let stem = safe_filename(name);
        (!stem.is_empty() && !is_windows_reserved_name(&stem)).then_some(stem)
    }
}

/// One preset in a [`PresetLibrary`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preset<I = ()> {
    /// Unique in the library. Stars and recents refer to it.
    pub uuid: String,
    pub name: String,
    /// From the file, or else the name of its folder.
    pub category: String,
    pub author: String,
    pub comment: String,
    pub tags: Vec<String>,
    pub scope: PresetScope,
    /// Empty for a preset that is part of the plugin's code.
    pub path: PathBuf,
    pub modified: SystemTime,
    pub info: I,
}

impl<I> Preset<I> {
    /// A preset that is part of the plugin's code.
    #[must_use]
    pub fn built_in(meta: PresetMeta, info: I) -> Self {
        Self::new(meta, info, PresetScope::Factory, PathBuf::new())
    }

    fn new(meta: PresetMeta, info: I, scope: PresetScope, path: PathBuf) -> Self {
        Self {
            uuid: meta.uuid,
            name: meta.name,
            category: meta.category,
            author: meta.author,
            comment: meta.comment,
            tags: meta.tags,
            scope,
            modified: fs::metadata(&path)
                .and_then(|file| file.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            path,
            info,
        }
    }

    /// The metadata as a file holds it.
    #[must_use]
    pub fn meta(&self) -> PresetMeta {
        PresetMeta {
            uuid: self.uuid.clone(),
            name: self.name.clone(),
            category: self.category.clone(),
            author: self.author.clone(),
            comment: self.comment.clone(),
            tags: self.tags.clone(),
            default: false,
        }
    }

    /// Only user presets can be renamed, replaced or deleted.
    #[must_use]
    pub fn is_user(&self) -> bool {
        self.scope == PresetScope::User
    }

    #[must_use]
    pub fn is_built_in(&self) -> bool {
        self.path.as_os_str().is_empty()
    }
}

/// What a save does when another preset has the file it would write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clash {
    /// Fail with [`PresetError::Exists`].
    Refuse,
    Replace,
    /// Keep both: `Name-2`, `Name-3` and so on.
    Beside,
}

/// Every preset a plugin can show, and the operations on them.
///
/// File I/O runs on the calling thread. Never call it from the audio thread.
/// A slow scan can run on a clone in a worker; see [`Self::adopt`].
#[derive(Clone, Debug)]
pub struct PresetLibrary<C: PresetCodec> {
    codec: C,
    user_root: Option<PathBuf>,
    folders: Vec<(PathBuf, PresetScope)>,
    presets: Vec<Preset<C::Info>>,
    revision: u64,
    pub marks: Marks,
}

/// An empty library without folders.
impl<C: PresetCodec + Default> Default for PresetLibrary<C> {
    fn default() -> Self {
        Self::new(C::default(), None, Vec::new(), Marks::default())
    }
}

impl<C: PresetCodec> PresetLibrary<C> {
    /// A library that holds only `built_in` until the first [`Self::scan`].
    /// Saves go to `user_root`; without one they fail.
    #[must_use]
    pub fn new(
        codec: C,
        user_root: Option<PathBuf>,
        built_in: Vec<Preset<C::Info>>,
        marks: Marks,
    ) -> Self {
        Self {
            codec,
            user_root,
            folders: Vec::new(),
            presets: built_in,
            revision: 0,
            marks,
        }
    }

    #[must_use]
    pub fn user_root(&self) -> Option<&Path> {
        self.user_root.as_deref()
    }

    /// The folders that the next scan reads besides the user root.
    pub fn set_folders(&mut self, folders: Vec<(PathBuf, PresetScope)>) {
        self.folders = folders;
    }

    /// The built-in presets in their own order, then the files by name.
    #[must_use]
    pub fn presets(&self) -> &[Preset<C::Info>] {
        &self.presets
    }

    #[must_use]
    pub fn find(&self, uuid: &str) -> Option<&Preset<C::Info>> {
        self.presets.iter().find(|preset| preset.uuid == uuid)
    }

    /// The preset `by` places after `current`, round the end of the list.
    /// Without a current preset, the first or the last.
    #[must_use]
    pub fn step(&self, current: Option<&str>, by: isize) -> Option<&Preset<C::Info>> {
        let at = current.and_then(|uuid| self.presets.iter().position(|p| p.uuid == uuid));
        let from = at
            .and_then(|at| isize::try_from(at).ok())
            .unwrap_or(if by > 0 { -1 } else { 0 });
        let len = isize::try_from(self.presets.len()).ok()?;
        let to = (from + by).checked_rem_euclid(len)?;
        self.presets.get(usize::try_from(to).ok()?)
    }

    /// Reads every folder again. Files that are not presets are skipped, and
    /// so is an extra folder that cannot be read: an unplugged drive must not
    /// hide the user's own presets. Takes other instances' marks too.
    ///
    /// A user or pack file hides a factory file with the same uuid.
    ///
    /// # Errors
    /// The user root exists and cannot be read. The list stays as it was.
    pub fn scan(&mut self) -> io::Result<()> {
        let mut found = Vec::new();
        if let Some(root) = &self.user_root {
            self.read_folder(root, root, PresetScope::User, 0, &mut found)?;
        }
        for (root, scope) in &self.folders {
            let _ = self.read_folder(root, root, *scope, 0, &mut found);
        }
        found.sort_by_key(|preset| preset.scope == PresetScope::Factory);
        self.presets.retain(Preset::is_built_in);
        let built_in = self.presets.len();
        for mut preset in found {
            if self.find(&preset.uuid).is_some() {
                if preset.scope == PresetScope::Factory {
                    continue;
                }
                // A copy made in a file manager.
                preset.uuid = path_uuid(&preset.path);
            }
            self.presets.push(preset);
        }
        self.presets[built_in..].sort_by(|a, b| {
            natural_cmp(&a.name, &b.name).then_with(|| a.category.cmp(&b.category))
        });
        self.revision = self.revision.wrapping_add(1);
        self.marks.reload();
        Ok(())
    }

    /// Takes the list from a clone that was scanned elsewhere, unless this
    /// library changed in the meantime. The marks stay this library's.
    pub fn adopt(&mut self, scanned: Self) -> bool {
        let fits = scanned.revision == self.revision.wrapping_add(1)
            && scanned.user_root == self.user_root
            && scanned.folders == self.folders;
        if fits {
            self.presets = scanned.presets;
            self.revision = scanned.revision;
        }
        fits
    }

    fn read_folder(
        &self,
        root: &Path,
        folder: &Path,
        scope: PresetScope,
        depth: usize,
        found: &mut Vec<Preset<C::Info>>,
    ) -> io::Result<()> {
        let entries = match fs::read_dir(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                if C::FOLDERS && depth < MAX_DEPTH {
                    let is_packs = depth == 0
                        && scope == PresetScope::User
                        && path
                            .file_name()
                            .is_some_and(|name| name.eq_ignore_ascii_case(PACKS));
                    let scope = if is_packs { PresetScope::Pack } else { scope };
                    let _ = self.read_folder(root, &path, scope, depth + 1, found);
                }
            } else {
                found.extend(self.read_file(root, &path, scope));
            }
        }
        Ok(())
    }

    fn read_file(&self, root: &Path, path: &Path, scope: PresetScope) -> Option<Preset<C::Info>> {
        let extension = path.extension()?;
        if !C::EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
        {
            return None;
        }
        let (mut meta, info) = self.codec.read(path)?;
        if meta.name.is_empty() {
            return None;
        }
        if meta.uuid.is_empty() {
            meta.uuid = path_uuid(path);
        }
        if meta.category.is_empty()
            && let Some(folder) = path.parent().filter(|folder| *folder != root)
            && let Some(name) = folder.file_name()
        {
            meta.category = name.to_string_lossy().into_owned();
        }
        Some(Preset::new(meta, info, scope, path.to_owned()))
    }

    /// Writes `bytes`, which must hold `meta`, as a user preset. The preset
    /// with that uuid moves to the new name and category.
    ///
    /// # Errors
    /// The uuid is a built-in preset's, the name gives no file name, another
    /// preset has the file ([`Clash::Refuse`]), or the write fails.
    pub fn save(
        &mut self,
        meta: &PresetMeta,
        bytes: &[u8],
        clash: Clash,
    ) -> Result<Preset<C::Info>, PresetError> {
        let old = self.find(&meta.uuid);
        if old.is_some_and(Preset::is_built_in) {
            return Err(PresetError::ReadOnlyScope);
        }
        let old = old.filter(|old| old.is_user()).map(|old| old.path.clone());
        let path = self.path_for(meta, clash)?;
        file::write(&path, bytes)?;
        if let Some(old) = old
            // On a disk that ignores case, `Pad` and `pad` are one file.
            && fs::canonicalize(&old).ok() != fs::canonicalize(&path).ok()
        {
            let _ = fs::remove_file(old);
        }
        self.scan()?;
        self.presets
            .iter()
            .find(|preset| preset.path == path)
            .cloned()
            .ok_or(PresetError::InvalidState)
    }

    fn path_for(&self, meta: &PresetMeta, clash: Clash) -> Result<PathBuf, PresetError> {
        let root = self
            .user_root
            .as_ref()
            .ok_or(PresetError::NoUserDirectory)?;
        let stem = self
            .codec
            .file_stem(&meta.name)
            .ok_or(PresetError::InvalidName)?;
        let mut folder = root.clone();
        if C::FOLDERS
            && let Some(category) = self.codec.file_stem(&meta.category)
        {
            if category.eq_ignore_ascii_case(PACKS) {
                return Err(PresetError::InvalidPath);
            }
            folder.push(category);
        }
        let extension = C::EXTENSIONS[0];
        let mut path = folder.join(format!("{stem}.{extension}"));
        let mut number = 2;
        while clash != Clash::Replace
            && path.symlink_metadata().is_ok()
            && self
                .read_file(root, &path, PresetScope::User)
                .is_none_or(|owner| owner.uuid != meta.uuid)
        {
            if clash == Clash::Refuse {
                return Err(PresetError::Exists(path));
            }
            path = folder.join(format!("{stem}-{number}.{extension}"));
            number += 1;
        }
        Ok(path)
    }

    /// Gives a user preset another name, and another category when one is
    /// given. Its sound and its uuid stay.
    ///
    /// # Errors
    /// As [`Self::save`], or `uuid` is not a user preset.
    pub fn rename(
        &mut self,
        uuid: &str,
        name: &str,
        category: Option<&str>,
        clash: Clash,
    ) -> Result<Preset<C::Info>, PresetError> {
        let path = self.user_file(uuid)?;
        let (mut meta, _) = self.codec.read(&path).ok_or(PresetError::InvalidState)?;
        uuid.clone_into(&mut meta.uuid);
        name.clone_into(&mut meta.name);
        if let Some(category) = category {
            category.clone_into(&mut meta.category);
        }
        let bytes = self
            .codec
            .with_meta(&fs::read(&path)?, &meta)
            .ok_or(PresetError::InvalidState)?;
        self.save(&meta, &bytes, clash)
    }

    /// Deletes a user preset and its marks.
    ///
    /// # Errors
    /// `uuid` is not a user preset, or its file cannot be deleted.
    pub fn delete(&mut self, uuid: &str) -> Result<(), PresetError> {
        fs::remove_file(self.user_file(uuid)?)?;
        self.marks.forget(uuid);
        let _ = self.marks.save();
        Ok(self.scan()?)
    }

    fn user_file(&self, uuid: &str) -> Result<PathBuf, PresetError> {
        let preset = self.find(uuid).ok_or(PresetError::NotFound)?;
        if !preset.is_user() {
            return Err(PresetError::ReadOnlyScope);
        }
        Ok(preset.path.clone())
    }
}

fn path_uuid(path: &Path) -> String {
    format!("path:{}", path.display())
}

/// Stars, recently used presets and the default preset, by uuid.
///
/// They are kept apart from the presets, so a factory preset can have them.
#[derive(Clone, Debug, Default)]
pub struct Marks(Option<PrefsFile>);

impl Marks {
    /// The marks in the file at `path`. While that file does not exist,
    /// `import` fills them from what an older version saved.
    ///
    /// A file that cannot be read gives marks that are never saved, so they
    /// cannot replace it.
    #[must_use]
    pub fn open(path: impl Into<PathBuf>, import: impl FnOnce(&mut Self)) -> Self {
        let mut marks = Self(PrefsFile::at(path).ok());
        if marks.0.as_ref().is_some_and(|file| !file.path().exists()) {
            import(&mut marks);
        }
        marks
    }

    #[must_use]
    pub fn is_favourite(&self, uuid: &str) -> bool {
        self.0.as_ref().and_then(|file| file.bool(&favourite(uuid))) == Some(true)
    }

    pub fn set_favourite(&mut self, uuid: &str, on: bool) {
        if let Some(file) = &mut self.0
            && file.bool(&favourite(uuid)).unwrap_or(false) != on
        {
            file.set(&favourite(uuid), on);
        }
    }

    /// The uuids of the presets used last, newest first.
    pub fn recent(&self) -> impl Iterator<Item = &str> {
        self.text("recent").lines()
    }

    pub fn push_recent(&mut self, uuid: &str) {
        let others = self.recent().filter(|other| *other != uuid);
        let recent: Vec<_> = std::iter::once(uuid)
            .chain(others)
            .take(MAX_RECENT)
            .collect();
        let recent = recent.join("\n");
        self.set_text("recent", &recent);
    }

    #[must_use]
    pub fn default_preset(&self) -> Option<&str> {
        Some(self.text("default")).filter(|uuid| !uuid.is_empty())
    }

    pub fn set_default_preset(&mut self, uuid: Option<&str>) {
        self.set_text("default", uuid.unwrap_or_default());
    }

    fn forget(&mut self, uuid: &str) {
        self.set_favourite(uuid, false);
        let recent: Vec<_> = self.recent().filter(|other| *other != uuid).collect();
        let recent = recent.join("\n");
        self.set_text("recent", &recent);
        if self.default_preset() == Some(uuid) {
            self.set_default_preset(None);
        }
    }

    /// Merges the changes into the file, and takes the marks that other
    /// instances made since.
    ///
    /// # Errors
    /// As [`PrefsFile::save`].
    pub fn save(&mut self) -> io::Result<()> {
        self.0.as_mut().map_or(Ok(()), PrefsFile::save)
    }

    /// Takes the marks that other instances made, unless there are unsaved ones here.
    fn reload(&mut self) {
        if let Some(file) = &mut self.0
            && !file.is_changed()
        {
            let _ = file.reload();
        }
    }

    fn text(&self, key: &str) -> &str {
        self.0
            .as_ref()
            .and_then(|file| file.text(key))
            .unwrap_or_default()
    }

    fn set_text(&mut self, key: &str, text: &str) {
        if self.text(key) != text
            && let Some(file) = &mut self.0
        {
            file.set(key, text);
        }
    }
}

/// The key of a star. A uuid can be a name or a path, and a key has no `=`.
fn favourite(uuid: &str) -> String {
    let uuid = uuid
        .replace('%', "%25")
        .replace('=', "%3D")
        .replace(['\n', '\r'], "%0A");
    format!("favourite/{uuid}")
}
