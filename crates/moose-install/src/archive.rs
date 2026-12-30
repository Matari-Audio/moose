//! Unpacks a verified release archive and finds the bundles in it.

use std::path::{Path, PathBuf};

use crate::bundles::Bundle;
use crate::error::{InstallError, InstallStage};

const MAX_UNPACKED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Unpacks `archive` into the new folder `to`. A macOS release is an installer package inside
/// the archive; the system unpacks that without running it.
pub fn unpack(archive: &Path, to: &Path) -> Result<PathBuf, InstallError> {
    unpack_within(archive, to, MAX_UNPACKED_BYTES)
}

pub fn unpack_within(archive: &Path, to: &Path, limit: u64) -> Result<PathBuf, InstallError> {
    let io = |op: &'static str| {
        move |error: std::io::Error| InstallError::io(InstallStage::Unpack, op, &error, None)
    };
    std::fs::create_dir_all(to).map_err(io("create_unpack_dir"))?;
    let file = std::fs::File::open(archive).map_err(io("open_archive"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| zip_error("read_zip", error))?;
    let mut left = limit;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| zip_error("read_zip_entry", error))?;
        let path = entry
            .enclosed_name()
            .ok_or_else(|| InstallError::message(InstallStage::Unpack, "unsafe_archive_path"))?;
        let target = to.join(path);
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(io("create_entry_dir"))?;
            continue;
        }
        if entry.is_symlink() {
            return Err(InstallError::message(
                InstallStage::Unpack,
                "archive_contains_symlink",
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io("create_entry_parent"))?;
        }
        let mut out = std::fs::File::create_new(&target).map_err(io("create_entry_file"))?;
        // Counted while writing: an archive can lie about its sizes.
        let mut limited = std::io::Read::take(&mut entry, left + 1);
        let written = std::io::copy(&mut limited, &mut out).map_err(io("copy_entry"))?;
        left = left
            .checked_sub(written)
            .ok_or_else(|| InstallError::message(InstallStage::Unpack, "archive_exceeds_limit"))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                &target,
                std::fs::Permissions::from_mode(mode & 0o755 | 0o600),
            )
            .map_err(io("set_permissions"))?;
        }
    }
    if cfg!(target_os = "macos")
        && let Some(package) = package(to)
    {
        let expanded = to.join("expanded");
        let run = std::process::Command::new("/usr/sbin/pkgutil")
            .arg("--expand-full")
            .args([&package, &expanded])
            .output()
            .map_err(io("spawn_pkgutil"))?;
        return if run.status.success() {
            Ok(expanded)
        } else {
            Err(InstallError::process(
                InstallStage::Unpack,
                "pkgutil",
                run.status.code(),
                &run.stderr,
            ))
        };
    }
    Ok(to.into())
}

pub fn package(folder: &Path) -> Option<PathBuf> {
    std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|extension| extension == "pkg"))
}

/// The outermost `name` in the unpacked archive.
pub fn find(root: &Path, name: &str) -> Option<PathBuf> {
    // An expanded package nests bundles as `X.pkg/Payload/Library/Audio/Plug-Ins/CLAP/X.clap`.
    const DEPTH: usize = 8;
    let mut level = vec![root.to_path_buf()];
    for _ in 0..DEPTH {
        let mut next = Vec::new();
        for folder in level {
            for entry in std::fs::read_dir(folder).ok()?.flatten() {
                if entry.file_name() == name {
                    return Some(entry.path());
                }
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    next.push(entry.path());
                }
            }
        }
        level = next;
    }
    None
}

/// The library inside `bundle`, which may be the bundle itself.
pub fn binary_in(bundle: &Path, stem: &str) -> PathBuf {
    if bundle.is_file() {
        bundle.to_path_buf()
    } else if cfg!(windows) {
        bundle.join(format!(
            "Contents/{}-win/{stem}.vst3",
            std::env::consts::ARCH
        ))
    } else if cfg!(target_os = "macos") {
        let folder = bundle.join("Contents/MacOS");
        std::fs::read_dir(&folder)
            .ok()
            .and_then(|mut entries| entries.next()?.ok())
            .map_or(folder, |entry| entry.path())
    } else {
        bundle.join(format!(
            "Contents/{}-linux/{stem}.so",
            std::env::consts::ARCH
        ))
    }
}

/// The new bundle holds a library this system can load, so a wrong upload can't replace a
/// working plugin.
pub fn check_binary(new: &Path, installed: &Bundle) -> Result<(), InstallError> {
    let binary = binary_in(new, &installed.stem);
    let mut head = vec![0; 4096];
    let read = std::fs::File::open(&binary)
        .and_then(|mut file| std::io::Read::read(&mut file, &mut head))
        .map_err(|error| InstallError::io(InstallStage::Verify, "read_binary", &error, None))?;
    if is_loadable(&head[..read]) {
        Ok(())
    } else {
        Err(InstallError::message(
            InstallStage::Verify,
            "binary_not_loadable_for_platform",
        ))
    }
}

pub(crate) fn zip_error(op: &'static str, error: zip::result::ZipError) -> InstallError {
    match error {
        zip::result::ZipError::Io(io_err) => {
            InstallError::io(InstallStage::Unpack, op, &io_err, None)
        }
        zip::result::ZipError::InvalidArchive(_) => {
            InstallError::message(InstallStage::Unpack, "invalid_zip_archive")
        }
        zip::result::ZipError::UnsupportedArchive(_) => {
            InstallError::message(InstallStage::Unpack, "unsupported_zip_archive")
        }
        zip::result::ZipError::FileNotFound => {
            InstallError::message(InstallStage::Unpack, "zip_entry_not_found")
        }
        _ => InstallError::message(InstallStage::Unpack, "zip_error"),
    }
}

fn is_loadable(head: &[u8]) -> bool {
    let u16_at = |at: usize| Some(u16::from_le_bytes(head.get(at..at + 2)?.try_into().ok()?));
    let arm = cfg!(target_arch = "aarch64");
    if cfg!(target_os = "macos") {
        // Universal, or a single 64-bit architecture.
        return [[0xca, 0xfe, 0xba, 0xbe], [0xcf, 0xfa, 0xed, 0xfe]]
            .iter()
            .any(|magic| head.starts_with(magic));
    }
    if cfg!(windows) {
        let Some(pe) = u16_at(0x3c).map(usize::from) else {
            return false;
        };
        return head.starts_with(b"MZ")
            && head.get(pe..pe + 4) == Some(b"PE\0\0")
            && u16_at(pe + 4) == Some(if arm { 0xaa64 } else { 0x8664 });
    }
    head.starts_with(b"\x7fELF\x02\x01") && u16_at(18) == Some(if arm { 183 } else { 62 })
}
