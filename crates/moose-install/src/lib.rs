#![forbid(unsafe_code)]
//! Installs a plugin's new version from inside the running plugin.
//!
//! [`enable`] registers with [`moose_core::updates`], which decides when to install. An install:
//!
//! 1. finds the bundle this code was loaded from, and the plugin's other formats beside it;
//! 2. checks the release record's Ed25519 signature against the keys built into the plugin;
//! 3. downloads the archive and checks its size and SHA-256 against that record;
//! 4. unpacks it next to each installed bundle and swaps it in.
//!
//! A receipt per bundle remembers what was installed over it, so a copy that is still running the
//! old version doesn't install it again.
//!
//! The running copy stays loaded and untouched in memory; the host loads the new one
//! when it next starts.
//! Symlinked bundles belong to a developer or a package manager and are never replaced.
//!
//! Trusted keys come from `MOOSE_DEFAULT_UPDATE_KEYS` at compile time: hex public keys separated
//! by commas. Without one nothing is ever installed.

mod archive;
mod bundles;
mod elevate;
mod error;
mod record;
mod swap;

use std::path::Path;

use moose_core::updates::{self, InstallOutcome, InstallRequest};

use bundles::Bundle;
use error::{InstallError, InstallStage};
use record::{Asset, Record};

const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

/// Lets this plugin install its own signed updates. Does nothing in a build without a key.
pub fn enable() {
    // Standalone executables are not replaceable bundles. Offer Download
    // immediately, even when a plug-in saved a manual-install preference.
    if !trusted_keys().is_empty()
        && moose_core::tasks::own_module_path()
            .and_then(|p| Bundle::holding(&p))
            .is_some()
    {
        updates::set_installer(install);
    }
}

fn trusted_keys() -> Vec<[u8; 32]> {
    // A debug build may trust a test key; a shipped one trusts only what it was built with.
    let chosen = cfg!(debug_assertions)
        .then(|| std::env::var("MOOSE_UPDATE_KEYS").ok())
        .flatten();
    let keys = chosen
        .as_deref()
        .or(option_env!("MOOSE_DEFAULT_UPDATE_KEYS"))
        .unwrap_or_default();
    keys.split(',')
        .filter_map(|key| record::decode_hex(key.trim()))
        .collect()
}

fn install(request: &InstallRequest<'_>) -> InstallOutcome {
    let Some(own) = moose_core::tasks::own_module_path().and_then(|path| Bundle::holding(&path))
    else {
        return InstallOutcome::Unsupported;
    };
    install_over(&own, request, &trusted_keys(), &|url, to| {
        updates::download(url, to, MAX_ARCHIVE_BYTES)
    })
}

type Download<'a> = &'a dyn Fn(&str, &Path) -> std::io::Result<()>;

fn install_over(
    own: &Bundle,
    request: &InstallRequest<'_>,
    keys: &[[u8; 32]],
    download: Download<'_>,
) -> InstallOutcome {
    finish_install(own, try_install(own, request, keys, download))
}

fn finish_install(own: &Bundle, outcome: Result<InstallOutcome, InstallError>) -> InstallOutcome {
    match outcome {
        Ok(outcome) => outcome,
        Err(error) if error.is_cancelled() => {
            moose_core::diagnostics::record_breadcrumb("updates.install", &error.to_string());
            InstallOutcome::NeedsPermission
        }
        Err(error) => {
            moose_core::diagnostics::record_error(
                "updates.install",
                &error.for_bundle(&own.file_name()),
            );
            InstallOutcome::Failed
        }
    }
}

fn try_install(
    own: &Bundle,
    request: &InstallRequest<'_>,
    keys: &[[u8; 32]],
    download: Download<'_>,
) -> Result<InstallOutcome, InstallError> {
    let release = request.release;
    let record = Record::verify(&release.record, &release.signature, keys)?;
    if record.version != release.version {
        return Err(InstallError::message(
            InstallStage::Verify,
            "signed_record_version_mismatch",
        ));
    }
    if record.bundle != own.stem || own.is_linked() {
        return Ok(InstallOutcome::Unsupported);
    }
    let done = Receipt::new(request.work_dir, own);
    if done.matches(&record.version) {
        return Ok(InstallOutcome::Installed);
    }
    let elevated = !own.is_writable();
    if elevated && !elevate::SUPPORTED {
        return Ok(InstallOutcome::Unsupported);
    }
    if elevated && !request.may_ask_permission {
        return Ok(InstallOutcome::NeedsPermission);
    }
    let asset = record.asset()?;

    let io = |stage: InstallStage, op: &'static str| {
        move |error: std::io::Error| InstallError::io(stage, op, &error, None)
    };
    std::fs::create_dir_all(request.work_dir)
        .map_err(io(InstallStage::Prepare, "create_work_dir"))?;
    let lock = std::fs::File::create(request.work_dir.join("lock"))
        .map_err(io(InstallStage::Prepare, "create_lock"))?;
    // Another host may be at it: wait, and use what it installed.
    lock.lock()
        .map_err(io(InstallStage::Prepare, "lock_work_dir"))?;
    if done.matches(&record.version) {
        return Ok(InstallOutcome::Installed);
    }
    let work =
        Workspace::new(request.work_dir).map_err(io(InstallStage::Prepare, "create_workspace"))?;
    let archive = work.0.join("archive.zip");
    download(&format!("{}{}", release.download_base, asset.key), &archive)
        .map_err(io(InstallStage::Download, "download_archive"))?;
    asset.check(&archive)?;

    for installed in install_formats(&own.installed_formats(), asset, &archive, &work.0)? {
        Receipt::new(request.work_dir, &installed).write(&record.version);
    }
    Ok(InstallOutcome::Installed)
}

/// Installs over `targets`, whose first is the bundle that is running, and returns those that were
/// replaced. The first must succeed. Another format may be missing from the archive, sit in a
/// protected folder or fail; it then keeps its version, and updates itself when it is next opened.
fn install_formats(
    targets: &[Bundle],
    asset: &Asset,
    archive: &Path,
    work: &Path,
) -> Result<Vec<Bundle>, InstallError> {
    let (writable, protected): (Vec<_>, Vec<_>) =
        targets.iter().cloned().partition(Bundle::is_writable);
    let own = &targets[0].path;
    let mut replaced = Vec::new();
    if protected.first().is_some_and(|first| first.path == *own) {
        // Only what needs it: an administrator should not write to folders others can change.
        replaced = changed_by(protected, |protected| {
            elevate::install(archive, asset, protected)
        })?;
    }
    if writable.is_empty() {
        return Ok(replaced);
    }
    let unpacked = archive::unpack(archive, &work.join("unpacked"));
    for target in writable {
        let name = target.file_name();
        let result = unpacked.as_ref().map_err(Clone::clone).and_then(|folder| {
            let new = archive::find(folder, &name).ok_or_else(|| {
                InstallError::message(InstallStage::Verify, "bundle_missing_from_archive")
            })?;
            archive::check_binary(&new, &target)?;
            swap::replace(&target.path, &new)
        });
        match result {
            Ok(()) => replaced.push(target),
            Err(error) if target.path == *own => return Err(error),
            Err(error) => {
                moose_core::diagnostics::record_error("updates.install", &error.for_bundle(&name));
            }
        }
    }
    Ok(replaced)
}

/// Runs an install step that only says whether it worked, and returns the bundles it replaced. The
/// first must be one of them; the release may not have the others.
fn changed_by(
    mut targets: Vec<Bundle>,
    step: impl FnOnce(&[Bundle]) -> Result<(), InstallError>,
) -> Result<Vec<Bundle>, InstallError> {
    let state = |target: &Bundle| {
        let binary = archive::binary_in(&target.path, &target.stem);
        (record::sha256(&binary), file_id(&binary))
    };
    let own = targets.first().cloned();
    let before: Vec<_> = targets.iter().map(state).collect();
    step(&targets)?;
    // The Windows step fails unless it replaced the first one.
    let mut known = cfg!(windows);
    let mut before = before.into_iter();
    targets.retain(|target| {
        let replaced = before.next() != Some(state(target));
        std::mem::take(&mut known) || replaced
    });
    if targets.first() == own.as_ref() {
        Ok(targets)
    } else {
        Err(InstallError::message(
            InstallStage::Verify,
            "plugin_not_replaced",
        ))
    }
}

/// Differs once a file was replaced, also by the same content: the release may already be there.
#[cfg(unix)]
fn file_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|file| file.ino())
}

#[cfg(not(unix))]
fn file_id(_: &Path) -> Option<u64> {
    None
}

/// What was last installed over one bundle, kept in the product's state folder.
struct Receipt {
    file: std::path::PathBuf,
    binary: std::path::PathBuf,
}

impl Receipt {
    fn new(dir: &Path, bundle: &Bundle) -> Self {
        use sha2::Digest as _;
        let id = sha2::Sha256::digest(bundle.path.as_os_str().as_encoded_bytes());
        Self {
            file: dir.join(format!("installed-{}", record::encode_hex(&id[..8]))),
            binary: archive::binary_in(&bundle.path, &bundle.stem),
        }
    }

    /// `version`, and enough about the binary to notice when something else replaced it.
    fn text(&self, version: &str) -> Option<String> {
        let found = std::fs::metadata(&self.binary).ok()?;
        let changed = found.modified().ok()?.duration_since(std::time::UNIX_EPOCH);
        Some(format!(
            "{version} {} {}",
            found.len(),
            changed.ok()?.as_nanos()
        ))
    }

    fn matches(&self, version: &str) -> bool {
        std::fs::read_to_string(&self.file).is_ok_and(|saved| Some(saved) == self.text(version))
    }

    /// Best effort: without it, the next copy to open installs the release again.
    fn write(&self, version: &str) {
        if let Some(text) = self.text(version) {
            let _ = std::fs::write(&self.file, text);
        }
    }
}

/// Scratch space, removed however the install ends.
struct Workspace(std::path::PathBuf);

impl Workspace {
    fn new(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join("work");
        swap::remove(&path)?;
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = swap::remove(&self.0);
    }
}

#[cfg(test)]
mod tests;
