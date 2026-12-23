//! Installs into a folder only an administrator can write, after the user pressed Update.
//!
//! The system shows its own permission prompt. Everything after it runs as administrator, so
//! that step trusts nothing this process says about the archive: it copies the file to a folder
//! only administrators can write, checks the SHA-256 from the signed record on that copy, and
//! installs from there. Linux system folders belong to the package manager and are left alone.

use std::path::Path;

use crate::bundles::Bundle;
use crate::record::{Asset, encode_hex};

pub const SUPPORTED: bool = cfg!(any(windows, target_os = "macos"));

pub fn install(archive: &Path, asset: &Asset, targets: &[Bundle]) -> Result<(), String> {
    let hash = encode_hex(&asset.sha256);
    if cfg!(windows) {
        windows(archive, &hash, targets)
    } else {
        macos(archive, &hash, targets)
    }
}

/// Runs the release's own notarized installer package.
fn macos(archive: &Path, hash: &str, targets: &[Bundle]) -> Result<(), String> {
    // Where that package installs. A copy anywhere else would stay old.
    if !targets
        .first()
        .is_some_and(|own| own.path.starts_with("/Library/Audio/Plug-Ins"))
    {
        return Err("the installer package doesn't cover this folder".into());
    }
    let archive = archive.to_str().ok_or("the download path is not text")?;
    let run = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", "on run argv"])
        .args([
            "-e",
            "do shell script (item 1 of argv) with administrator privileges",
        ])
        .args(["-e", "end run"])
        .arg(macos_script(archive, hash))
        .output()
        .map_err(|error| error.to_string())?;
    if run.status.success() {
        Ok(())
    } else {
        Err("the installer package was not installed".into())
    }
}

pub fn macos_script(archive: &str, hash: &str) -> String {
    let archive = archive.replace('\'', r"'\''");
    format!(
        "set -e; export PATH=/usr/bin:/bin:/usr/sbin:/sbin; umask 077; \
         d=$(mktemp -d /private/tmp/plugin-update.XXXXXXXX); trap 'rm -rf \"$d\"' EXIT; \
         cp '{archive}' \"$d/a.zip\"; echo \"{hash}  $d/a.zip\" | shasum -a 256 -c - >/dev/null; \
         unzip -q \"$d/a.zip\" -d \"$d/x\"; installer -pkg \"$d\"/x/*.pkg -target / >/dev/null"
    )
}

/// The same file-by-file replacement as [`crate::swap::replace_files`], as administrator.
fn windows(archive: &Path, hash: &str, targets: &[Bundle]) -> Result<(), String> {
    let script = windows_script(archive, hash, targets)?;
    let file = archive.with_file_name("install.ps1");
    std::fs::write(&file, &script).map_err(|error| error.to_string())?;
    let digest = {
        use sha2::Digest as _;
        encode_hex(&sha2::Sha256::digest(script.as_bytes()))
    };
    // A command line through the permission prompt holds about 2000 characters. So it carries only
    // the script's hash, and runs the script from the one read that matched it.
    let start = format!(
        "$b=[IO.File]::ReadAllBytes({});\
         $h=[BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($b));\
         if($h.Replace('-','').ToLower() -ne '{digest}'){{exit 1}};\
         & ([ScriptBlock]::Create([Text.Encoding]::UTF8.GetString($b)))",
        text(&file)?
    );
    let launch = format!(
        "$ErrorActionPreference='Stop';\
         $p=Start-Process -FilePath \"$PSHOME\\powershell.exe\" -Verb RunAs -WindowStyle Hidden \
         -Wait -PassThru -ArgumentList '-NoProfile -NonInteractive -Command \"{}\"';\
         exit $p.ExitCode",
        start.replace('\'', "''")
    );
    let root = std::env::var_os("SystemRoot").ok_or("Windows has no system folder")?;
    let mut shell = std::process::Command::new(
        Path::new(&root).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
    );
    shell.args(["-NoProfile", "-NonInteractive", "-EncodedCommand"]);
    shell.arg(base64(
        &launch
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    ));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        shell.creation_flags(CREATE_NO_WINDOW);
    }
    let run = shell.output().map_err(|error| error.to_string())?;
    if run.status.success() {
        Ok(())
    } else {
        Err("the update was not allowed, or could not be installed".into())
    }
}

pub fn windows_script(archive: &Path, hash: &str, targets: &[Bundle]) -> Result<String, String> {
    let list = targets
        .iter()
        .map(|target| text(&target.path))
        .collect::<Result<Vec<_>, _>>()?
        .join(",");
    Ok(include_str!("elevated.ps1")
        .replace("@ARCHIVE@", &text(archive)?)
        .replace("@HASH@", hash)
        .replace("@TARGETS@", &list))
}

/// A PowerShell expression for `path`. Encoded, because PowerShell also ends a quoted string at
/// typographic quotes, which a folder name may have.
fn text(path: &Path) -> Result<String, String> {
    let path = path.to_str().ok_or("a path is not text")?;
    Ok(format!(
        "([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))",
        base64(path.as_bytes())
    ))
}

pub fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let group = at(0) << 16 | at(1) << 8 | at(2);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                char::from(DIGITS[(group >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
    out
}
