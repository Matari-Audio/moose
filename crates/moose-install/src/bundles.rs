//! Where this plugin is installed: the bundle that is running, and its other formats.

use std::path::{Path, PathBuf};

const FORMATS: &[&str] = if cfg!(target_os = "macos") {
    &["clap", "vst3", "component"]
} else {
    &["clap", "vst3"]
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub path: PathBuf,
    /// The plugin's name: `SYNTH` in `SYNTH.vst3`.
    pub stem: String,
    pub format: &'static str,
}

impl Bundle {
    fn at(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        let format = FORMATS.iter().find(|f| extension.eq_ignore_ascii_case(f))?;
        Some(Self {
            path: path.into(),
            stem: path.file_stem()?.to_str()?.into(),
            format,
        })
    }

    /// The bundle around the loaded `binary`: the outermost one, because a Windows VST3 is a
    /// `X.vst3` file inside a `X.vst3` folder. `None` for a standalone app or a test.
    pub fn holding(binary: &Path) -> Option<Self> {
        binary
            .ancestors()
            // binary, architecture, Contents, bundle
            .take(4)
            .filter_map(Self::at)
            .last()
    }

    pub fn file_name(&self) -> String {
        format!("{}.{}", self.stem, self.format)
    }

    /// Whether the host reached this bundle through a link inside a plugin folder. The real one
    /// then belongs to a build folder or a package manager. A plugin folder that is itself a link
    /// is just the user's own layout.
    pub fn is_linked(&self) -> bool {
        self.is_linked_from(&usual_folders(self.format))
    }

    pub fn is_linked_from(&self, folders: &[PathBuf]) -> bool {
        // Hosts may resolve links before loading, so look at where each link leads, too.
        let real = self.path.canonicalize().ok();
        let known = folders.iter().any(|folder| self.path.starts_with(folder));
        is_link(&self.path)
            // In a folder only the host knows, any link the user made may lead to a build.
            || (!known && self.path.ancestors().any(is_user_link))
            || folders.iter().any(|folder| {
                self.path
                    .ancestors()
                    .take_while(|part| part.starts_with(folder) && part != folder)
                    .any(is_link)
                    || links_in(folder, LINK_DEPTH).iter().any(|link| {
                        link.canonicalize()
                            .is_ok_and(|to| real.as_ref().is_some_and(|real| real.starts_with(to)))
                    })
            })
    }

    /// Whether this user may replace the bundle and delete the old one.
    pub fn is_writable(&self) -> bool {
        let Some(folder) = self.path.parent() else {
            return false;
        };
        let probe = folder.join(format!(".{}.probe-{}", self.stem, crate::swap::unique()));
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .is_ok();
        created && std::fs::remove_file(&probe).is_ok() && may_empty(&self.path)
    }

    /// This bundle first, then the plugin's other formats: beside it, or in the usual folders of
    /// the same scope. Only what is already installed, and never a link.
    pub fn installed_formats(&self) -> Vec<Self> {
        let mut found = vec![self.clone()];
        for format in FORMATS.iter().filter(|format| **format != self.format) {
            let name = format!("{}.{format}", self.stem);
            let beside = self.path.parent().map(|folder| folder.join(&name));
            let usual = usual_folders(format)
                .into_iter()
                .map(|folder| folder.join(&name));
            found.extend(
                beside
                    .into_iter()
                    .chain(usual)
                    .find(|path| path.exists())
                    .and_then(|path| Self::at(&path))
                    .filter(|bundle| !bundle.is_linked()),
            );
        }
        found
    }
}

/// Hosts look for plugins a few vendor folders deep.
const LINK_DEPTH: usize = 3;

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink())
}

/// Systems link whole trees, such as `/home`; those links belong to root.
#[cfg(unix)]
fn is_user_link(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink() && found.uid() != 0)
}

#[cfg(not(unix))]
fn is_user_link(path: &Path) -> bool {
    is_link(path)
}

/// The links below `folder`, not looking inside bundles.
fn links_in(folder: &Path, depth: usize) -> Vec<PathBuf> {
    let mut links = Vec::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_symlink() {
            links.push(path);
        } else if kind.is_dir() && depth > 1 && Bundle::at(&path).is_none() {
            links.extend(links_in(&path, depth - 1));
        }
    }
    links
}

/// Deleting a folder needs write access to every folder in it. Someone else may own an installed
/// bundle even where this user owns the plugin folder.
#[cfg(unix)]
fn may_empty(path: &Path) -> bool {
    use rustix::fs::{Access, access};
    if !path.is_dir() || is_link(path) {
        return true;
    }
    access(path, Access::WRITE_OK | Access::EXEC_OK).is_ok()
        && std::fs::read_dir(path)
            .is_ok_and(|entries| entries.flatten().all(|entry| may_empty(&entry.path())))
}

#[cfg(not(unix))]
fn may_empty(_: &Path) -> bool {
    true
}

/// Where hosts look for `format`, the user's own folder first, then those in `CLAP_PATH`.
fn usual_folders(format: &str) -> Vec<PathBuf> {
    let under = |variable: &str, rest: &str| {
        std::env::var_os(variable).map(|root| PathBuf::from(root).join(rest))
    };
    let folders = if cfg!(windows) {
        let name = format.to_ascii_uppercase();
        [
            under("LOCALAPPDATA", &format!("Programs/Common/{name}")),
            under("CommonProgramFiles", &name),
        ]
    } else if cfg!(target_os = "macos") {
        let name = match format {
            "component" => "Components".into(),
            other => other.to_ascii_uppercase(),
        };
        let folder = format!("Library/Audio/Plug-Ins/{name}");
        [under("HOME", &folder), Some(Path::new("/").join(folder))]
    } else {
        [under("HOME", &format!(".{format}")), None]
    };
    let chosen = std::env::var_os(format!("{}_PATH", format.to_ascii_uppercase()));
    let chosen = chosen.iter().flat_map(std::env::split_paths);
    folders
        .into_iter()
        .flatten()
        .chain(chosen.filter(|folder| folder.is_absolute()))
        .collect()
}
