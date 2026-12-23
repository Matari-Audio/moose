//! Unpacks a verified release archive and finds the bundles in it.

use std::path::{Path, PathBuf};

use crate::bundles::Bundle;

const MAX_UNPACKED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Unpacks `archive` into the new folder `to`. A macOS release is an installer package inside
/// the archive; the system unpacks that without running it.
pub fn unpack(archive: &Path, to: &Path) -> Result<PathBuf, String> {
    unpack_within(archive, to, MAX_UNPACKED_BYTES)
}

pub fn unpack_within(archive: &Path, to: &Path, limit: u64) -> Result<PathBuf, String> {
    let io = |error: std::io::Error| error.to_string();
    std::fs::create_dir_all(to).map_err(io)?;
    let file = std::fs::File::open(archive).map_err(io)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut left = limit;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|error| error.to_string())?;
        let path = entry
            .enclosed_name()
            .ok_or("the archive has an unsafe path")?;
        let target = to.join(path);
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(io)?;
            continue;
        }
        if entry.is_symlink() {
            return Err("the archive has a link in it".into());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut out = std::fs::File::create_new(&target).map_err(io)?;
        // Counted while writing: an archive can lie about its sizes.
        let mut limited = std::io::Read::take(&mut entry, left + 1);
        let written = std::io::copy(&mut limited, &mut out).map_err(io)?;
        left = left
            .checked_sub(written)
            .ok_or("the archive unpacks to too much")?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                &target,
                std::fs::Permissions::from_mode(mode & 0o755 | 0o600),
            )
            .map_err(io)?;
        }
    }
    if cfg!(target_os = "macos")
        && let Some(package) = package(to)
    {
        let expanded = to.join("expanded");
        let done = std::process::Command::new("/usr/sbin/pkgutil")
            .arg("--expand-full")
            .args([&package, &expanded])
            .output()
            .is_ok_and(|run| run.status.success());
        return done
            .then_some(expanded)
            .ok_or_else(|| "the installer package could not be unpacked".into());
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
pub fn check_binary(new: &Path, installed: &Bundle) -> Result<(), String> {
    let binary = binary_in(new, &installed.stem);
    let mut head = vec![0; 4096];
    let read = std::fs::File::open(&binary)
        .and_then(|mut file| std::io::Read::read(&mut file, &mut head))
        .map_err(|_| {
            format!(
                "the new {} has no binary for this system",
                installed.file_name()
            )
        })?;
    if is_loadable(&head[..read]) {
        Ok(())
    } else {
        Err(format!(
            "the new {} is not for this system",
            installed.file_name()
        ))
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
