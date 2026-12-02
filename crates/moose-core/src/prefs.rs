//! Per-user preferences: a [`LocalParams`] store kept in a text file.
//!
//! One file per plugin per user, shared by every instance and every
//! process. [`Prefs::save`] merges per key: it re-reads the file, writes
//! the keys this handle changed since it last synced, takes every other
//! key from the file (so another instance's change is picked up, not
//! overwritten), and replaces the file atomically (write a temporary file,
//! then rename). Two saves racing on the same key: the last rename wins.
//!
//! File I/O runs on the calling thread. Call it from a host or editor
//! thread, never the audio thread.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use moose_params::Params;

use crate::local_params::{LocalParams, parse_text, write_text};

/// A per-user preferences store backed by one text file.
pub struct Prefs<P: Params> {
    store: LocalParams<P>,
    path: PathBuf,
    /// The values this handle last read from or wrote to the file; a key
    /// whose store value differs from it was changed here.
    synced: Mutex<Vec<(String, f64)>>,
}

impl<P: Params + Default> Prefs<P> {
    /// The prefs of `plugin` from `vendor`, in the user's config directory
    /// (`$XDG_CONFIG_HOME` or `~/.config` on Linux, `~/Library/Application
    /// Support` on macOS, `%APPDATA%` on Windows): `<dir>/<vendor>/<plugin>/prefs.txt`.
    /// Loads the file when it exists.
    ///
    /// # Errors
    /// No user config directory, or the file exists and cannot be read.
    pub fn open(vendor: &str, plugin: &str) -> io::Result<Self> {
        let dir = user_config_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no user config directory"))?;
        Self::at(dir.join(vendor).join(plugin).join("prefs.txt"))
    }

    /// Prefs kept at `path`. Loads the file when it exists.
    ///
    /// # Errors
    /// The file exists and cannot be read.
    pub fn at(path: impl Into<PathBuf>) -> io::Result<Self> {
        let prefs = Self {
            store: LocalParams::default(),
            path: path.into(),
            synced: Mutex::new(Vec::new()),
        };
        prefs.reload()?;
        Ok(prefs)
    }

    /// The store; clone it into editors and bind it with
    /// [`LocalParams::bridge`].
    #[must_use]
    pub fn store(&self) -> &LocalParams<P> {
        &self.store
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replace the store's values with the file's. A missing file leaves
    /// the defaults.
    ///
    /// # Errors
    /// The file exists and cannot be read.
    pub fn reload(&self) -> io::Result<()> {
        let text = read_if_exists(&self.path)?;
        self.store.load_text(&text);
        *self.synced() = self.store.entries();
        Ok(())
    }

    /// Merge this handle's changes into the file and write it atomically.
    ///
    /// # Errors
    /// Reading the current file, creating its directory, or writing and
    /// renaming the temporary file failed. The store keeps its values.
    pub fn save(&self) -> io::Result<()> {
        let mut synced = self.synced();
        let disk = read_if_exists(&self.path)?;
        let changed: Vec<(String, f64)> = self
            .store
            .entries()
            .into_iter()
            .filter(|(key, value)| {
                synced
                    .iter()
                    .find(|(k, _)| k == key)
                    .is_none_or(|(_, old)| old.to_bits() != value.to_bits())
            })
            .collect();
        // Other instances' values first, then ours on top.
        self.store.load_text(&disk);
        for (key, value) in &changed {
            self.store.load_text(&write_text(&[(key.clone(), *value)]));
        }
        let mut entries = self.store.entries();
        // Keep keys this build does not know (a newer build wrote them).
        for (key, value) in parse_text(&disk) {
            if !entries.iter().any(|(k, _)| k == key) {
                entries.push((key.to_owned(), value));
            }
        }
        write_atomic(&self.path, &write_text(&entries))?;
        *synced = self.store.entries();
        Ok(())
    }

    fn synced(&self) -> std::sync::MutexGuard<'_, Vec<(String, f64)>> {
        self.synced.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn read_if_exists(path: &Path) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The per-user config directory, from the environment.
#[must_use]
pub fn user_config_dir() -> Option<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    }
}
