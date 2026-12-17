//! Populates `MOOSE_BUILD_GIT_SHA` at compile time so diagnostics reports always carry a
//! real commit SHA even when `MOOSE_PLUGIN_GIT_SHA` is not exported at runtime.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=MOOSE_PLUGIN_GIT_SHA");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");

    if let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") {
        emit_git_rerun_hints(Path::new(&manifest_dir));
    }

    let sha = resolve_git_sha().unwrap_or_default();
    println!("cargo:rustc-env=MOOSE_BUILD_GIT_SHA={sha}");
}

fn resolve_git_sha() -> Option<String> {
    if let Ok(sha) = env::var("MOOSE_PLUGIN_GIT_SHA") {
        let trimmed = sha.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Ok(sha) = env::var("GITHUB_SHA") {
        let trimmed = sha.trim();
        if !trimmed.is_empty() {
            let short = trimmed.get(..12).unwrap_or(trimmed);
            return Some(short.to_owned());
        }
    }
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")?;
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?;
    let trimmed = sha.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn emit_git_rerun_hints(start: &Path) {
    let Some(git_dir) = find_git_dir(start) else {
        return;
    };
    let head_path = git_dir.join("HEAD");
    if !head_path.exists() {
        return;
    }
    println!("cargo:rerun-if-changed={}", head_path.display());

    if let Ok(head_contents) = fs::read_to_string(&head_path)
        && let Some(ref_rel) = head_contents.trim().strip_prefix("ref:")
    {
        let ref_rel = ref_rel.trim();
        let ref_path = git_dir.join(ref_rel);
        if ref_path.exists() {
            println!("cargo:rerun-if-changed={}", ref_path.display());
        } else if let Some(common_dir) = resolve_commondir(&git_dir) {
            let common_ref = common_dir.join(ref_rel);
            if common_ref.exists() {
                println!("cargo:rerun-if-changed={}", common_ref.display());
            }
            let packed = common_dir.join("packed-refs");
            if packed.exists() {
                println!("cargo:rerun-if-changed={}", packed.display());
            }
        }
    }
}

fn find_git_dir(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(current) = dir {
        let dot_git = current.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file()
            && let Ok(contents) = fs::read_to_string(&dot_git)
            && let Some(raw) = contents.trim().strip_prefix("gitdir:")
        {
            let target = Path::new(raw.trim());
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                current.join(target)
            };
            if resolved.is_dir() {
                return Some(resolved);
            }
        }
        dir = current.parent();
    }
    None
}

fn resolve_commondir(git_dir: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(git_dir.join("commondir")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        git_dir.join(path)
    })
}
