//! RAII unique temporary directory helper for tests.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory that removes itself on [`Drop`].
///
/// Created under [`std::env::temp_dir`] with the current process ID and a
/// monotonic per-process counter so parallel tests never collide. Cleanup in
/// [`Drop`] is best-effort and never panics; call [`TempDir::close`] if you
/// want to inspect any removal error.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Create a fresh empty directory under [`std::env::temp_dir`].
    ///
    /// `prefix` is sanitized to ASCII alphanumerics, `-`, and `_` so arbitrary
    /// test labels cannot escape the temp root.
    ///
    /// # Panics
    ///
    /// Panics if the directory cannot be created. Use [`TempDir::try_new`]
    /// when a fallible result is preferred.
    #[must_use]
    pub fn new(prefix: &str) -> Self {
        Self::try_new(prefix).expect("failed to create temporary test directory")
    }

    /// Fallible counterpart to [`TempDir::new`].
    ///
    /// # Errors
    ///
    /// Returns any I/O error raised while creating the directory (other than
    /// a name collision, which is retried with a fresh counter).
    pub fn try_new(prefix: &str) -> io::Result<Self> {
        let base = std::env::temp_dir();
        let clean_prefix: String = prefix
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let tag = if clean_prefix.is_empty() {
            "moose-test"
        } else {
            clean_prefix.as_str()
        };
        let pid = std::process::id();

        loop {
            let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{tag}-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Path to the temporary directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Join a relative path onto this temporary directory.
    #[must_use]
    pub fn child(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.path.join(relative)
    }

    /// Write `bytes` to `relative` inside this temporary directory, creating
    /// parent directories as needed, and return the full path.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from creating parent directories or writing the
    /// file.
    pub fn write(
        &self,
        relative: impl AsRef<Path>,
        bytes: impl AsRef<[u8]>,
    ) -> io::Result<PathBuf> {
        let dest = self.child(relative);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, bytes)?;
        Ok(dest)
    }

    /// Remove the directory immediately and surface any I/O error.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from [`fs::remove_dir_all`].
    pub fn close(self) -> io::Result<()> {
        let path = self.path.clone();
        // Prevent `Drop` from running a second `remove_dir_all`.
        std::mem::forget(self);
        fs::remove_dir_all(path)
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_paths_and_drop_cleanup() {
        let a = TempDir::new("moose-temp-a");
        let b = TempDir::new("moose-temp-a");
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir());
        assert!(b.path().is_dir());

        let nested = a.write("sub/file.txt", b"hello").expect("write nested");
        assert_eq!(fs::read(&nested).expect("read nested"), b"hello");

        let a_path = a.path().to_path_buf();
        drop(a);
        assert!(!a_path.exists(), "Drop must remove temporary directory");

        let b_path = b.path().to_path_buf();
        b.close().expect("explicit close");
        assert!(!b_path.exists(), "close must remove temporary directory");
    }

    #[test]
    fn prefix_sanitization_keeps_dir_under_system_temp() {
        let dir = TempDir::new("../escape/weird name");
        assert!(dir.path().starts_with(std::env::temp_dir()));
        assert!(dir.path().is_dir());
    }
}
