//! Crash-safe files: write a sibling temporary file, sync it, then put it in
//! place in one step. A reader sees the old file or the new one, never half
//! of either, and two writers never share a temporary file.
//!
//! - [`write()`] replaces a file. [`create_new`] never replaces one.
//! - [`lock`] is the advisory lock for a read, change, write sequence that
//!   other instances and other processes also do.
//!
//! File I/O runs on the calling thread. Never call it from the audio thread.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Between a file's name and the `{pid}-{sequence}` of its temporary.
const TEMPORARY: &str = ".tmp-";

/// How a file is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Only this user may read the file (Unix mode `0o600`).
    pub private: bool,
    /// Leave out the sync of the file and its directory. The caller makes a
    /// batch of files durable later, with [`File::sync_data`] and [`sync_dir`].
    pub no_sync: bool,
}

/// Replaces `path` with `bytes`. Creates the directory when it is missing.
///
/// # Errors
/// The directory or the temporary file cannot be written, or the file cannot
/// be replaced. The old file is unchanged and no temporary file is left.
pub fn write(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    write_with(path, Options::default(), |file| {
        file.write_all(bytes.as_ref())
    })
}

/// [`write()`] with [`Options`] and the content streamed by `content`.
///
/// # Errors
/// As [`write()`], or `content` failed.
pub fn write_with(
    path: &Path,
    options: Options,
    content: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let (parent, temporary) = temporary_with(path, options, content)?;
    replace(&temporary.0, path).map_err(|error| at("replace", path, &error))?;
    if options.no_sync {
        return Ok(());
    }
    // Some filesystems cannot sync a directory; the file itself is in place.
    match sync_dir(parent) {
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::InvalidInput | ErrorKind::Unsupported
            ) =>
        {
            Err(at("sync", parent, &error))
        }
        _ => Ok(()),
    }
}

/// Writes `bytes` to `path` only when nothing is there, not even a broken
/// link. The complete file appears in one step where hard links exist.
///
/// # Errors
/// [`ErrorKind::AlreadyExists`] when the name is taken, else as [`write()`].
pub fn create_new(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    let bytes = bytes.as_ref();
    let (_, temporary) = temporary_with(path, Options::default(), |file| file.write_all(bytes))?;
    match std::fs::hard_link(&temporary.0, path) {
        // No hard links here (FAT): create the file itself exclusively.
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            let mut file = File::create_new(path)?;
            let done = file.write_all(bytes).and_then(|()| file.sync_all());
            if done.is_err() {
                drop(file);
                let _ = std::fs::remove_file(path);
            }
            done
        }
        linked => linked,
    }
}

/// Removes its file when it goes out of scope. After a replace there is
/// nothing left to remove.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temporary_with(
    path: &Path,
    options: Options,
    content: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<(&Path, Temporary)> {
    let (parent, name) = split(path)?;
    std::fs::create_dir_all(parent).map_err(|error| at("create", parent, &error))?;
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    if options.private {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    let (temporary, mut file) = loop {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{name}{TEMPORARY}{}-{sequence}",
            std::process::id()
        ));
        match open.open(&candidate) {
            Ok(file) => break (Temporary(candidate), file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(at("create", &candidate, &error)),
        }
    };
    content(&mut file).map_err(|error| at("write", &temporary.0, &error))?;
    if !options.no_sync {
        file.sync_all()
            .map_err(|error| at("sync", &temporary.0, &error))?;
    }
    Ok((parent, temporary))
}

fn split(path: &Path) -> io::Result<(&Path, &str)> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "the path has no usable name"))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    Ok((parent, name))
}

fn at(action: &str, path: &Path, source: &io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        format!("could not {action} {}: {source}", path.display()),
    )
}

/// Waits up to `wait` for the advisory lock that belongs to `path`, held until
/// the returned file is dropped. [`write()`] itself needs no lock.
///
/// # Errors
/// Another holder kept the lock for longer than `wait`
/// ([`ErrorKind::WouldBlock`]), or the lock file cannot be opened.
pub fn lock(path: &Path, wait: Duration) -> io::Result<File> {
    let (parent, name) = split(path)?;
    std::fs::create_dir_all(parent).map_err(|error| at("create", parent, &error))?;
    let lock_path = parent.join(format!(".{name}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| at("open", &lock_path, &error))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(at("lock", &lock_path, &error.into())),
        }
    }
}

/// Makes the renames in `dir` durable. Windows has no such call.
///
/// # Errors
/// The directory cannot be opened or synced.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    File::open(dir)?.sync_all()?;
    #[cfg(windows)]
    let _ = dir;
    Ok(())
}

/// Whether `name` is a temporary file of this module. One that is old was left
/// by a process that died, so no session can still need it.
#[must_use]
pub fn is_temporary(name: &str) -> bool {
    let Some((target, suffix)) = name
        .strip_prefix('.')
        .and_then(|name| name.rsplit_once(TEMPORARY))
    else {
        return false;
    };
    let Some((process, sequence)) = suffix.split_once('-') else {
        return false;
    };
    !target.is_empty() && process.parse::<u32>().is_ok() && sequence.parse::<u64>().is_ok()
}

/// Removes the temporary files that dead processes left in `dir`; how many.
///
/// # Errors
/// The directory exists and cannot be read.
pub fn remove_temporaries(dir: &Path) -> io::Result<usize> {
    let entries = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        entries => entries?,
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_temporary)
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(not(windows))]
fn replace(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::rename(source, destination)
}

/// A write-through move, repeated for about 60 ms while another program has
/// the file open, then a rename with POSIX semantics, then a swap through a
/// backup that goes back when the swap fails.
#[cfg(windows)]
fn replace(source: &Path, destination: &Path) -> io::Result<()> {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    let busy = |error: &io::Error| matches!(error.raw_os_error(), Some(5 | 32 | 33));
    let mut delay = Duration::from_millis(1);
    let error = loop {
        match move_through(source, destination) {
            Ok(()) => return Ok(()),
            Err(error) if busy(&error) && delay <= Duration::from_millis(32) => {
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(error) => break error,
        }
    };
    if !busy(&error) {
        return Err(error);
    }
    if std::fs::rename(source, destination).is_ok() {
        return Ok(());
    }
    if !destination.is_file() {
        return Err(error);
    }
    let mut backup = source.as_os_str().to_owned();
    backup.push(".bak");
    let backup = PathBuf::from(backup);
    std::fs::rename(destination, &backup)?;
    match std::fs::rename(source, destination) {
        Ok(()) => {
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::rename(&backup, destination);
            Err(error)
        }
    }
}

#[cfg(windows)]
fn move_through(source: &Path, destination: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let (source, destination) = (wide(source)?, wide(destination)?);
    // SAFETY: both are NUL-terminated UTF-16 buffers that outlive the call.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `path` as NUL-terminated UTF-16. A long path gets the `\\?\` prefix that
/// lifts the `MAX_PATH` limit.
#[cfg(windows)]
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.len() >= 248 && !path.as_os_str().as_encoded_bytes().starts_with(br"\\?\") {
        // `absolute` also turns `/` into `\` and removes `.` and `..`.
        let full = std::path::absolute(path)?;
        let full = full.as_os_str();
        let (prefix, skip) = match full.as_encoded_bytes() {
            [b'\\', b'\\', b'.' | b'?', b'\\', ..] => (r"\\?\", 4),
            [b'\\', b'\\', ..] => (r"\\?\UNC\", 2),
            _ => (r"\\?\", 0),
        };
        wide = prefix
            .encode_utf16()
            .chain(full.encode_wide().skip(skip))
            .collect();
    }
    if wide.contains(&0) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the path contains a NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}
