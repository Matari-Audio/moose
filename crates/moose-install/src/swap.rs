//! Puts a new bundle where the old one is, while hosts may have the old one loaded.
//!
//! **Linux and macOS:** the new copy is written beside the old one, then the two names are
//! switched. The path always holds one complete bundle. A loaded plugin keeps its own files.
//!
//! **Windows:** a folder with a loaded DLL in it can't be renamed, but the DLL itself can. So each
//! file is replaced in turn: the old one is renamed to `<name>.old-<n>`, the new one takes its
//! place. A failure puts every file back. Old files are removed by the next update, once no host
//! holds them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::{InstallError, InstallStage, RollbackStatus, path_shape};

pub fn replace(live: &Path, new: &Path) -> Result<(), InstallError> {
    #[cfg(unix)]
    let _lock = lock_folder(live);
    // Hidden, and with an extension no host scans for.
    let prefix = format!(
        ".{}.next-",
        live.file_name().unwrap_or_default().to_string_lossy()
    );
    // Left by a host that was closed halfway.
    remove_prefixed(live, &prefix);
    let staged = live.with_file_name(format!("{prefix}{}", unique()));
    let result = copy(new, &staged).and_then(|()| {
        if cfg!(windows) {
            replace_files(live, &staged)
        } else {
            exchange(live, &staged)
        }
    });
    // After a switch this is the old version; after a failure, the unused new one.
    let _ = remove(&staged);
    result
}

/// A name part no other host is using. The process id alone isn't enough: hosts in two sandboxes
/// can have the same one.
pub fn unique() -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_nanos());
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{now}-{count}", std::process::id())
}

/// Held while a bundle in this folder is replaced. A host in a sandbox keeps its own state
/// folder, so the lock there doesn't stop it. On Windows all hosts share the state folder.
#[cfg(unix)]
fn lock_folder(live: &Path) -> Option<std::fs::File> {
    let folder = std::fs::File::open(live.parent()?).ok()?;
    folder.lock().ok()?;
    Some(folder)
}

/// Switches two bundles in one step, or in two renames on a file system that can't.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(live: &Path, staged: &Path) -> Result<(), InstallError> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(CWD, live, CWD, staged, RenameFlags::EXCHANGE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => exchange_in_two(live, staged),
        Ok(()) => Ok(()),
        Err(errno) => {
            let io_err = std::io::Error::from(errno);
            Err(InstallError::io(
                InstallStage::Swap,
                "rename_exchange",
                &io_err,
                path_shape(live),
            ))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(live: &Path, staged: &Path) -> Result<(), InstallError> {
    exchange_in_two(live, staged)
}

pub fn exchange_in_two(live: &Path, staged: &Path) -> Result<(), InstallError> {
    let mut old = staged.to_path_buf().into_os_string();
    old.push(".old");
    let old = PathBuf::from(old);
    let live_shape = path_shape(live);
    std::fs::rename(live, &old).map_err(|error| {
        InstallError::io(
            InstallStage::Backup,
            "rename_live_to_old",
            &error,
            live_shape,
        )
    })?;
    if let Err(error) = std::fs::rename(staged, live) {
        let primary = InstallError::io(
            InstallStage::Swap,
            "rename_staged_to_live",
            &error,
            path_shape(live),
        );
        let rollback = match std::fs::rename(&old, live) {
            Ok(()) => RollbackStatus::Ok,
            Err(rb_err) => RollbackStatus::failed(&rb_err),
        };
        return Err(primary.with_rollback(Some(rollback)));
    }
    let _ = remove(&old);
    Ok(())
}

/// Replaces `live` with `staged` file by file, or leaves it as it was.
pub fn replace_files(live: &Path, staged: &Path) -> Result<(), InstallError> {
    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let result: Result<(), InstallError> = (|| {
        let files = files_in(staged)
            .map_err(|error| InstallError::io(InstallStage::Swap, "list_staged", &error, None))?;
        for file in files {
            let relative = file.strip_prefix(staged).unwrap_or(Path::new(""));
            // Joining an empty path would add a separator.
            let target = if relative.as_os_str().is_empty() {
                live.to_path_buf()
            } else {
                live.join(relative)
            };
            if let Some(folder) = target.parent() {
                std::fs::create_dir_all(folder).map_err(|error| {
                    InstallError::io(
                        InstallStage::Swap,
                        "create_parent_dir",
                        &error,
                        path_shape(folder),
                    )
                })?;
                remove_prefixed(&target, &old_prefix(&target));
            }
            let target_shape = path_shape(&target);
            let old = if target.exists() {
                let old = free_old_name(&target);
                std::fs::rename(&target, &old).map_err(|error| {
                    InstallError::io(
                        InstallStage::Backup,
                        "rename_live_to_old",
                        &error,
                        target_shape,
                    )
                })?;
                Some(old)
            } else {
                None
            };
            done.push((target.clone(), old));
            std::fs::rename(&file, &target).map_err(|error| {
                InstallError::io(
                    InstallStage::Swap,
                    "rename_staged_to_live",
                    &error,
                    path_shape(&target),
                )
            })?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            for old in done.iter().filter_map(|(_, old)| old.as_ref()) {
                // Fails while a host has it loaded.
                let _ = std::fs::remove_file(old);
            }
            Ok(())
        }
        Err(error) => {
            let rollback = if done.is_empty() {
                None
            } else {
                let mut first_rollback_err: Option<std::io::Error> = None;
                for (target, old) in done.iter().rev() {
                    let _ = std::fs::remove_file(target);
                    if let Some(old) = old
                        && let Err(rb_err) = std::fs::rename(old, target)
                        && first_rollback_err.is_none()
                    {
                        first_rollback_err = Some(rb_err);
                    }
                }
                Some(match first_rollback_err {
                    None => RollbackStatus::Ok,
                    Some(rb_err) => RollbackStatus::failed(&rb_err),
                })
            };
            Err(error.with_rollback(rollback))
        }
    }
}

fn old_prefix(target: &Path) -> String {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    format!("{name}.old-")
}

fn free_old_name(target: &Path) -> PathBuf {
    let prefix = old_prefix(target);
    (0..=u32::MAX)
        .map(|n| target.with_file_name(format!("{prefix}{n}")))
        .find(|path| !path.exists())
        .unwrap_or_else(|| target.with_file_name(prefix))
}

/// Removes what it can of the files beside `target` whose names start with `prefix`.
fn remove_prefixed(target: &Path, prefix: &str) {
    let folder = target.parent().unwrap_or(target);
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            let _ = remove(&entry.path());
        }
    }
}

fn files_in(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(vec![root.into()]);
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root)? {
        files.extend(files_in(&entry?.path())?);
    }
    Ok(files)
}

/// Copies a file or folder. macOS bundles go through `ditto`, which keeps everything their code
/// signature covers; the copy also drops the quarantine mark a host may have put on our files.
fn copy(from: &Path, to: &Path) -> Result<(), InstallError> {
    let io = |op: &'static str| {
        move |error: std::io::Error| InstallError::io(InstallStage::Stage, op, &error, None)
    };
    if cfg!(target_os = "macos") {
        let run = std::process::Command::new("/usr/bin/ditto")
            .arg("--noqtn")
            .args([from, to])
            .output()
            .map_err(io("spawn_ditto"))?;
        return if run.status.success() {
            Ok(())
        } else {
            Err(InstallError::process(
                InstallStage::Stage,
                "ditto",
                run.status.code(),
                &run.stderr,
            ))
        };
    }
    let found = std::fs::symlink_metadata(from).map_err(io("stat_staged_source"))?;
    if found.is_dir() {
        std::fs::create_dir(to).map_err(io("create_staged_dir"))?;
        for entry in std::fs::read_dir(from).map_err(io("read_staged_dir"))? {
            let entry = entry.map_err(io("read_staged_entry"))?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map_err(io("copy_staged_file"))?;
        // On disk before it takes the old one's name.
        std::fs::File::options()
            .write(true)
            .open(to)
            .and_then(|file| file.sync_all())
            .map_err(io("sync_staged_file"))
    }
}

pub fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(found) if found.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    }
}
