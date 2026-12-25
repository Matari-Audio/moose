//! Per-user preferences in a `key = value` text file.
//!
//! One file per plugin per user, shared by every instance and every process.
//! [`PrefsFile`] holds booleans, whole numbers, numbers and text by key.
//! [`Prefs`] is the same file seen through a [`LocalParams`] store, for
//! settings that editors bind like parameters.
//!
//! A save merges per key: under the file's lock it reads the file again,
//! writes the keys this handle changed since it last synced, and takes every
//! other key from the file. So a change that another instance made is picked
//! up, not overwritten, and keys of a newer build stay.
//!
//! File I/O runs on the calling thread. Call it from a host or editor
//! thread, never the audio thread.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use moose_params::Params;

use crate::file;
use crate::local_params::LocalParams;

/// How long a save waits for another instance that saves the same file.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// One preference.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl Value {
    /// `true`, `12`, `0.5` or `"text"`; text escapes `\`, `"` and line ends.
    fn parse(text: &str) -> Option<Self> {
        if let Ok(value) = text.parse() {
            return Some(Self::Bool(value));
        }
        if let Some(quoted) = text.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = quoted.strip_suffix('"')?.chars();
            while let Some(c) = chars.next() {
                out.push(match c {
                    '\\' => match chars.next()? {
                        'n' => '\n',
                        'r' => '\r',
                        other => other,
                    },
                    other => other,
                });
            }
            return Some(Self::Text(out));
        }
        if let Ok(value) = text.parse() {
            return Some(Self::Int(value));
        }
        text.parse()
            .ok()
            .filter(|value: &f64| value.is_finite())
            .map(Self::Float)
    }
}

/// `{}` on `f64` prints the shortest text that parses back to the same value.
impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bool(value) => write!(f, "{value}"),
            Self::Int(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::Text(value) => {
                let text = value
                    .replace('\\', r"\\")
                    .replace('"', "\\\"")
                    .replace('\n', r"\n")
                    .replace('\r', r"\r");
                write!(f, "\"{text}\"")
            }
        }
    }
}

/// Typed preferences by key, backed by one text file.
#[derive(Clone, Debug)]
pub struct PrefsFile {
    path: PathBuf,
    values: BTreeMap<String, Value>,
    /// The keys set here since the last sync with the file.
    changed: BTreeSet<String>,
}

impl PrefsFile {
    /// Preferences kept at `path`. Loads the file when it exists.
    ///
    /// # Errors
    /// The file exists and cannot be read.
    pub fn at(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let values = read(&path)?;
        Ok(Self {
            path,
            values,
            changed: BTreeSet::new(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    /// A boolean; a number is `true` unless it is zero.
    #[must_use]
    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            Value::Bool(value) => Some(*value),
            Value::Int(value) => Some(*value != 0),
            Value::Float(value) => Some(*value != 0.0),
            Value::Text(_) => None,
        }
    }

    #[must_use]
    pub fn int(&self, key: &str) -> Option<i64> {
        match self.get(key)? {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }

    /// A number, whole or not.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "a whole number in the file is the text of a float setting"
    )]
    pub fn float(&self, key: &str) -> Option<f64> {
        match self.get(key)? {
            Value::Int(value) => Some(*value as f64),
            Value::Float(value) => Some(*value),
            _ => None,
        }
    }

    #[must_use]
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Text(value) => Some(value),
            _ => None,
        }
    }

    /// Changes `key` here; [`Self::save`] writes it. `key` holds no `=` and no
    /// line end.
    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        debug_assert!(!key.contains(['=', '\n', '\r']) && !key.starts_with('#'));
        let value = value.into();
        if self.values.get(key) != Some(&value) {
            self.values.insert(key.to_owned(), value);
            self.changed.insert(key.to_owned());
        }
    }

    /// Whether a change made here is not saved yet.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        !self.changed.is_empty()
    }

    /// Takes every value from the file and forgets the changes made here.
    ///
    /// # Errors
    /// The file exists and cannot be read.
    pub fn reload(&mut self) -> io::Result<()> {
        self.values = read(&self.path)?;
        self.changed.clear();
        Ok(())
    }

    /// Merges the changes made here into the file, under its lock.
    ///
    /// # Errors
    /// Another instance kept the lock, or the file cannot be read or written.
    /// The values and the changes stay here, so a later save can write them.
    pub fn save(&mut self) -> io::Result<()> {
        use std::fmt::Write as _;
        let _lock = match file::lock(&self.path, LOCK_WAIT) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(error),
            // A filesystem without locks: the replace is still atomic.
            lock => lock.ok(),
        };
        let mut merged = read(&self.path)?;
        for key in &self.changed {
            merged.remove(key);
        }
        for (key, value) in &self.values {
            merged.entry(key.clone()).or_insert_with(|| value.clone());
        }
        let mut text = String::new();
        for (key, value) in &merged {
            let _ = writeln!(text, "{key} = {value}");
        }
        file::write(&self.path, text)?;
        self.values = merged;
        self.changed.clear();
        Ok(())
    }
}

/// The file's values. Blank lines, `#` comments and lines that are not
/// `key = value` are skipped; a missing file is empty.
fn read(path: &Path) -> io::Result<BTreeMap<String, Value>> {
    let text = match std::fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        text => text?,
    };
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .filter_map(|(key, value)| Some((key.trim().to_owned(), Value::parse(value.trim())?)))
        .collect())
}

/// A [`LocalParams`] store kept in a [`PrefsFile`].
pub struct Prefs<P: Params> {
    store: LocalParams<P>,
    file: Mutex<PrefsFile>,
    path: PathBuf,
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
        let file = PrefsFile::at(path)?;
        let prefs = Self {
            store: LocalParams::default(),
            path: file.path.clone(),
            file: Mutex::new(file),
        };
        prefs.load(&mut prefs.file());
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
    /// the store as it is.
    ///
    /// # Errors
    /// The file exists and cannot be read.
    pub fn reload(&self) -> io::Result<()> {
        let mut file = self.file();
        file.reload()?;
        self.load(&mut file);
        Ok(())
    }

    /// Merge this handle's changes into the file.
    ///
    /// # Errors
    /// As [`PrefsFile::save`]. The store keeps its values.
    pub fn save(&self) -> io::Result<()> {
        let mut file = self.file();
        for (key, value) in self.store.entries() {
            if file.float(&key) != Some(value) {
                file.set(&key, value);
            }
        }
        file.save()?;
        self.load(&mut file);
        Ok(())
    }

    /// Puts the file's values in the store, then notes what the store made of
    /// them (its defaults, its limits) as synced: only an edit is a change.
    fn load(&self, file: &mut PrefsFile) {
        let entries = self.store.entries();
        let numbers = entries
            .into_iter()
            .filter_map(|(key, _)| file.float(&key).map(|value| (key, value)));
        self.store.load(numbers);
        for (key, value) in self.store.entries() {
            if file.float(&key) != Some(value) {
                file.values.insert(key, Value::Float(value));
            }
        }
    }

    fn file(&self) -> MutexGuard<'_, PrefsFile> {
        self.file.lock().unwrap_or_else(PoisonError::into_inner)
    }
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
