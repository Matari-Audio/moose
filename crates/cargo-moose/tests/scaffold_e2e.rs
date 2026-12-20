//! End-to-end scaffold tests.
//!
//! Each user-visible `cargo moose new` / `cargo moose new --workspace`
//! permutation runs through an actual `cargo check`. Catches
//! cross-file scaffold bugs (workspace-dep vs plugin-dep mismatches,
//! missing `[build-dependencies]`, stale feature-flag lists, etc.)
//! that unit tests can't see because they only exercise one template
//! at a time.
//!
//! Run: `cargo test -p cargo-moose --test scaffold_e2e`
//!
//! A file lock serializes access to the shared target directory, even
//! when nextest runs each test in a separate process. Scaffolding and
//! rewriting still run concurrently.
//!
//! Most tests run `cargo check` only - ~7s warm. `workspace_full_build`
//! does a full `cargo build` on a multi-plugin workspace to catch
//! link-time regressions (format wrapper symbol exports, cdylib link
//! args, etc.) that `check` skips - ~60s cold, ~5-10s warm. Run just
//! that one when iterating on link-related code:
//!
//! ```
//! cargo test -p cargo-moose --test scaffold_e2e workspace_full_build
//! ```

use std::fmt::Write;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use moose_utils::cast::sample_count_usize;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// `<moose-repo-root>/` - this crate's manifest lives at
/// `<moose>/crates/cargo-moose/Cargo.toml`, so two parents up is the
/// workspace root.
fn moose_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("CARGO_MANIFEST_DIR should be <moose>/crates/cargo-moose")
            .to_path_buf()
    })
}

fn cargo_moose_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cargo-moose"))
}

/// Shared cargo target dir across every e2e test in this run. First
/// test compiles moose-* from source (~30s cold); subsequent tests
/// reuse the artifacts (~1–5s each). Use Cargo's selected target
/// directory, including selections made via CLI flags or config.
/// Keep artifacts beside Cargo's integration-test tmp directory,
/// which `Swatinem/rust-cache@v2` excludes.
fn shared_target() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let target_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .parent()
            .expect("Cargo's integration-test tmp directory should have a parent");
        let p = target_root.join("scaffold-e2e-target");
        std::fs::create_dir_all(&p).unwrap();
        p
    })
}

#[test]
fn shared_target_uses_absolute_path() {
    let cargo_tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    assert!(shared_target().is_absolute());
    assert_eq!(
        shared_target().parent(),
        cargo_tmp.parent(),
        "scaffold artifacts should be cached beside Cargo's tmp directory",
    );
}

/// Guard the shared target across both threads and nextest processes.
fn build_lock() -> Result<File, String> {
    let path = shared_target().join("build.lock");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open scaffold build lock {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("acquire scaffold build lock {}: {e}", path.display()))?;
    Ok(file)
}

/// Unique per-test scratch dir. `pid + atomic counter` keeps parallel
/// test runs (and repeated local runs) from stepping on each other.
fn fresh_tempdir(label: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let n = N.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!("moose-scaffold-e2e-{pid}-{n}-{label}"));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Per-test home for the staged-bundles snapshot. Must sit on the same
/// volume as `shared_target()` so `moose_subcommand`'s `rename` stays
/// atomic (the OS temp dir can be another drive, e.g. C: vs D: on
/// Windows CI).
fn snapshot_dir(run_dir: &Path) -> PathBuf {
    shared_target()
        .join("bundle-snapshots")
        .join(run_dir.file_name().expect("fresh_tempdir has a name"))
}

// ---------------------------------------------------------------------------
// Scaffold harness
// ---------------------------------------------------------------------------

struct Scaffold {
    label: String,
    /// Directory the scaffold command runs inside. The generated
    /// project lands as a subdirectory of this.
    run_dir: PathBuf,
    /// `cargo-moose` subcommand + args.
    args: Vec<String>,
    /// Where the generated project lands after `run()`.
    generated: PathBuf,
    /// Per-test snapshot of the staged `bundles/` directory. After
    /// each `moose_subcommand` call, the shared target's `bundles/`
    /// is renamed here while still under `build_lock`, then
    /// assertions read from this path. Decouples test reads from
    /// concurrent tests' wipes of the shared `bundles/`.
    bundles_snapshot: PathBuf,
}

impl Scaffold {
    /// `cargo moose new <name>` → generates `<tmp>/<name>/`.
    fn new(label: &str, name: &str) -> Self {
        let run_dir = fresh_tempdir(label);
        let generated = run_dir.join(name);
        let bundles_snapshot = snapshot_dir(&run_dir);
        Self {
            label: label.into(),
            run_dir,
            args: vec!["new".into(), name.into()],
            generated,
            bundles_snapshot,
        }
    }

    /// `cargo moose new <ws> --workspace <p1> [pN..]` → generates
    /// `<tmp>/<ws>/` with one plugin crate per plugin name.
    fn new_workspace(label: &str, ws: &str, plugins: &[&str]) -> Self {
        let run_dir = fresh_tempdir(label);
        let generated = run_dir.join(ws);
        let bundles_snapshot = snapshot_dir(&run_dir);
        let mut args = vec!["new".into(), ws.into(), "--workspace".into()];
        args.extend(plugins.iter().map(std::string::ToString::to_string));
        Self {
            label: label.into(),
            run_dir,
            args,
            generated,
            bundles_snapshot,
        }
    }

    fn arg(mut self, s: &str) -> Self {
        self.args.push(s.into());
        self
    }

    fn run(&self) -> Result<(), String> {
        let out = Command::new(cargo_moose_bin())
            .args(&self.args)
            .current_dir(&self.run_dir)
            .output()
            .map_err(|e| format!("[{}] exec cargo-moose: {e}", self.label))?;
        if !out.status.success() {
            return Err(format!(
                "[{}] cargo-moose {} failed: {}\nstdout: {}\nstderr: {}",
                self.label,
                self.args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
        if !self.generated.is_dir() {
            return Err(format!(
                "[{}] scaffold succeeded but {} is missing",
                self.label,
                self.generated.display()
            ));
        }
        Ok(())
    }

    /// Walk the generated tree and rewrite every
    /// `{ git = "https://github.com/Matari-Audio/moose", ... }` to
    /// `{ path = "<moose-root>/crates/<name>", ... }`. Keeps `cargo
    /// check` off the network.
    fn rewrite_git_to_path(&self) -> Result<(), String> {
        // Inject path deps with forward slashes even on Windows - TOML
        // basic strings (`path = "..."`) treat backslash as an escape
        // introducer, so a native `D:\a\moose\...` path would break
        // toml parsing with `missing escaped value`. Cargo accepts
        // forward slashes for path deps on Windows.
        let crates_dir = moose_root()
            .join("crates")
            .to_string_lossy()
            .replace('\\', "/");

        let mut files = Vec::new();
        walk_cargo_toml(&self.generated, &mut files);
        for f in files {
            let content =
                std::fs::read_to_string(&f).map_err(|e| format!("read {}: {e}", f.display()))?;
            let rewritten = rewrite_git_refs(&content, &crates_dir);
            if rewritten != content {
                std::fs::write(&f, rewritten).map_err(|e| format!("write {}: {e}", f.display()))?;
            }
        }
        Ok(())
    }

    fn cargo_check(&self) -> Result<(), String> {
        self.run_cargo("check")
    }

    fn cargo_build(&self) -> Result<(), String> {
        self.run_cargo("build")
    }

    /// Run `cargo test --workspace` against the scaffolded project.
    /// Compiles AND executes every `#[test]` block in the templates,
    /// so a broken default test rendered by scaffolding fails here.
    fn cargo_test(&self) -> Result<(), String> {
        self.run_cargo("test")
    }

    /// Run `cargo clippy --workspace --all-targets -- -D warnings` -
    /// the same lint policy CI applies to the moose repo itself, run
    /// against a freshly-scaffolded plugin. Catches templates that
    /// emit lint-noisy boilerplate that would surface in every user's
    /// project.
    fn cargo_clippy(&self) -> Result<(), String> {
        let _guard = build_lock()?;
        let out = Command::new("cargo")
            .args([
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ])
            .env("CARGO_TARGET_DIR", shared_target())
            .current_dir(&self.generated)
            .output()
            .map_err(|e| format!("[{}] exec cargo clippy: {e}", self.label))?;
        if !out.status.success() {
            return Err(format!(
                "[{}] cargo clippy failed: {}\nstdout:\n{}\nstderr:\n{}",
                self.label,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
        Ok(())
    }

    /// `cargo build --package <pkg> --bin <bin> --features <features>`
    /// against the scaffolded project, returning the binary's path on
    /// success. Used by tests that need to build a specific bin with
    /// a non-default feature set (e.g. the standalone runner with the
    /// optional `playback` feature) - `run_cargo` uses `--workspace`
    /// which can't target per-package features.
    fn cargo_build_bin(
        &self,
        package: &str,
        bin: &str,
        features: &[&str],
    ) -> Result<PathBuf, String> {
        let _guard = build_lock()?;
        let mut cmd = Command::new("cargo");
        cmd.arg("build").args(["--package", package, "--bin", bin]);
        if !features.is_empty() {
            cmd.args(["--no-default-features", "--features", &features.join(",")]);
        }
        let out = cmd
            .env("CARGO_TARGET_DIR", shared_target())
            .current_dir(&self.generated)
            .output()
            .map_err(|e| format!("[{}] exec cargo build --bin {bin}: {e}", self.label))?;
        if !out.status.success() {
            return Err(format!(
                "[{}] cargo build --bin {bin} failed: {}\nstdout:\n{}\nstderr:\n{}",
                self.label,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
        // Cargo writes to `<target>/debug/<bin>` on Unix and
        // `<target>\debug\<bin>.exe` on Windows. Use std::env::consts
        // so we don't have to gate on `cfg!(windows)`.
        let bin_path = shared_target()
            .join("debug")
            .join(format!("{bin}{}", std::env::consts::EXE_SUFFIX));
        if !bin_path.is_file() {
            return Err(format!(
                "[{}] cargo build --bin {bin} succeeded but {} is missing",
                self.label,
                bin_path.display(),
            ));
        }
        Ok(bin_path)
    }

    /// Shared body for `cargo check` / `cargo build` / `cargo test`.
    /// All hold `build_lock` (cache safety) and share the target dir.
    fn run_cargo(&self, subcommand: &str) -> Result<(), String> {
        let _guard = build_lock()?;
        let out = Command::new("cargo")
            .arg(subcommand)
            .arg("--workspace")
            // Explicit target dir so our shared cache survives across
            // tests and across test runs.
            .env("CARGO_TARGET_DIR", shared_target())
            .current_dir(&self.generated)
            .output()
            .map_err(|e| format!("[{}] exec cargo {subcommand}: {e}", self.label))?;
        if !out.status.success() {
            return Err(format!(
                "[{}] cargo {subcommand} failed: {}\nstdout:\n{}\nstderr:\n{}",
                self.label,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
        Ok(())
    }

    /// Run a `cargo moose <subcommand>` invocation against the
    /// scaffolded project. Exercises the actual `cargo-moose` binary
    /// (not just bare `cargo build`), so xtask-side regressions -
    /// bundle staging, per-format feature gating, `project_root`
    /// resolution from a child cwd - surface here.
    ///
    /// Sets `CARGO_TARGET_DIR` to the shared cache so artifacts
    /// land alongside the other tests' `cargo check` / `cargo build`
    /// outputs. xtask honors this env var for both inner cargo
    /// invocations and its own staging-path resolution.
    fn moose_subcommand(&self, args: &[&str]) -> Result<(), String> {
        let _guard = build_lock()?;
        // Wipe the staged-bundles dir so this test's assertions don't
        // pick up artifacts from earlier `moose_subcommand` runs.
        // Cargo build artifacts under `release/` survive - that's the
        // whole point of sharing the target dir.
        let _ = std::fs::remove_dir_all(shared_target().join("bundles"));
        let out = Command::new(cargo_moose_bin())
            .args(args)
            .env("CARGO_TARGET_DIR", shared_target())
            .current_dir(&self.generated)
            .output()
            .map_err(|e| format!("[{}] exec cargo-moose {args:?}: {e}", self.label))?;
        if !out.status.success() {
            return Err(format!(
                "[{}] cargo-moose {args:?} failed: {}\nstdout:\n{}\nstderr:\n{}",
                self.label,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
        // Scaffolded builds should be warning-clean. Templates that
        // accumulate `warning:` / `error:` lines in cargo output (rustc
        // warnings, unused-manifest-key, deprecated APIs) get caught
        // here instead of festering until a user files an issue.
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let diagnostics = scan_for_diagnostics(&stdout, &stderr);
        if !diagnostics.is_empty() {
            return Err(format!(
                "[{}] cargo-moose {args:?} succeeded but emitted {} diagnostic(s):\n{}",
                self.label,
                diagnostics.len(),
                diagnostics.join("\n"),
            ));
        }
        // Snapshot the staged bundles to a per-test path before
        // releasing `build_lock`. Stops a concurrent test's wipe of
        // `<shared-target>/bundles` from racing this test's
        // assertions: by the time the lock is released, our copy
        // lives at `self.bundles_snapshot` and no other test touches
        // it. Rename is atomic on the same volume (see `snapshot_dir`).
        let _ = std::fs::remove_dir_all(&self.bundles_snapshot);
        let staged = shared_target().join("bundles");
        if staged.is_dir() {
            if let Some(parent) = self.bundles_snapshot.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::rename(&staged, &self.bundles_snapshot).map_err(|e| {
                format!(
                    "[{}] snapshot bundles {} -> {}: {e}",
                    self.label,
                    staged.display(),
                    self.bundles_snapshot.display()
                )
            })?;
        }
        // Echo cargo-moose output via eprintln so cargo test captures
        // it for the panic dump if a downstream assertion fails. No
        // output unless the test ultimately fails.
        eprintln!(
            "[{}] cargo-moose {args:?} succeeded.\nstdout:\n{stdout}\nstderr:\n{stderr}",
            self.label
        );
        Ok(())
    }

    /// Assert that the per-test bundles snapshot holds exactly
    /// `expected` entries whose name ends with `ext` (e.g. `.clap`,
    /// `.vst3`). Stronger end-to-end check than "cargo-moose exited
    /// 0" - catches silent staging regressions (e.g. format-flag
    /// honored at build time but bundle never materialized).
    ///
    /// Reads from `self.bundles_snapshot`, populated by
    /// `moose_subcommand` while holding `build_lock`. The shared
    /// `<target>/bundles` would race with concurrent tests' wipes.
    fn assert_bundle_count_by_ext(&self, ext: &str, expected: usize) {
        let bundles = &self.bundles_snapshot;
        let names: Vec<String> = std::fs::read_dir(bundles)
            .unwrap_or_else(|e| {
                panic!(
                    "[{}] bundles snapshot missing at {}: {e}\n{}",
                    self.label,
                    bundles.display(),
                    diagnose_target_layout(),
                )
            })
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
            .collect();
        let count = names.iter().filter(|n| n.ends_with(ext)).count();
        assert_eq!(
            count,
            expected,
            "[{}] expected {expected} {ext} bundle(s) in {}, got: {names:?}\n{}",
            self.label,
            bundles.display(),
            diagnose_target_layout(),
        );
    }
}

/// Snapshot the shared target tree - top-level, `release/`,
/// `debug/`, `bundles/` - for inclusion in failure messages. Helps
/// pinpoint whether the build wrote to a different profile dir, the
/// staging step skipped, or cargo silently produced no output.
fn diagnose_target_layout() -> String {
    let target = shared_target();
    let mut out = format!("shared target dir: {}\n", target.display());
    for sub in ["", "release", "debug", "bundles"] {
        let dir = if sub.is_empty() {
            target.to_path_buf()
        } else {
            target.join(sub)
        };
        let label = if sub.is_empty() { "<root>" } else { sub };
        match std::fs::read_dir(&dir) {
            Ok(entries) => {
                let mut names: Vec<_> = entries
                    .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect();
                names.sort();
                let _ = writeln!(out, "  {label}/ ({} entries):", names.len());
                for n in names.iter().take(40) {
                    let _ = writeln!(out, "    {n}");
                }
                if names.len() > 40 {
                    let _ = writeln!(out, "    ... and {} more", names.len() - 40);
                }
            }
            Err(e) => {
                let _ = writeln!(out, "  {label}/: <not readable: {e}>");
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Diagnostic scan
// ---------------------------------------------------------------------------

/// Pluck `warning:` / `error:` lines out of combined cargo output.
///
/// Matches the prefix at the start of a line (after optional ANSI color
/// codes and whitespace). Skips three benign cases:
///
/// - "Compiling …": not a diagnostic, just cargo progress.
/// - rustc's "warnings emitted" / "X warnings emitted" summary lines -
///   redundant with the underlying warnings we're already capturing.
/// - "warning: build failed, waiting for other jobs to finish…":
///   cargo's job-cancellation noise, not a real diagnostic.
fn scan_for_diagnostics(stdout: &str, stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    for stream in [stdout, stderr] {
        for line in stream.lines() {
            // Strip ANSI color escapes that cargo emits.
            let stripped = strip_ansi(line);
            let trimmed = stripped.trim_start();
            let is_warning = trimmed.starts_with("warning:");
            let is_error = trimmed.starts_with("error:");
            if !(is_warning || is_error) {
                continue;
            }
            if trimmed.contains("warnings emitted")
                || trimmed.contains("warning emitted")
                || trimmed.contains("build failed, waiting for other jobs")
            {
                continue;
            }
            out.push(stripped.into_owned());
        }
    }
    out
}

fn strip_ansi(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains('\x1b') {
        return std::borrow::Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // ESC [ ... <letter>
        if chars.next() != Some('[') {
            continue;
        }
        for inner in chars.by_ref() {
            if inner.is_ascii_alphabetic() {
                break;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

// ---------------------------------------------------------------------------
// Git → path rewrite
// ---------------------------------------------------------------------------

fn walk_cargo_toml(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk_cargo_toml(&p, out);
            } else if p.file_name().is_some_and(|n| n == "Cargo.toml") {
                out.push(p);
            }
        }
    }
}

/// Line-based rewrite:
///
/// ```text
/// <key> = { git = "https://github.com/Matari-Audio/moose"[, tag = "..."][, ...] }
///                           ↓
/// <key> = { path = "<crates>/<key>"[, ...] }
/// ```
///
/// `tag = "..."` is stripped because path deps reject the key.
/// Scaffolds emit `tag = "vX.Y.Z"` exclusively (under the default
/// git+tag form; the `--no-github` opt-in form emits a registry
/// pin instead and is not covered by this rewriter — those
/// scaffolds resolve from crates.io directly).
///
/// Skips commented-out lines (so the workspace `[workspace.dependencies]`
/// block's commented "Uncomment to opt in" entries pass through
/// unchanged). Scaffolded Cargo.tomls always use the single-line form,
/// so a regex-less line scan suffices.
fn rewrite_git_refs(content: &str, crates_dir: &str) -> String {
    const GIT_NEEDLE: &str = r#"{ git = "https://github.com/Matari-Audio/moose""#;
    const VERSION_NEEDLE: &str = r#"{ version = ""#;
    let mut out = String::with_capacity(content.len());
    for line in content.lines() {
        let trimmed = line.trim_start();
        // Only rewrite moose-* lines (registry-form deps in scaffold
        // templates that pin published versions on crates.io;
        // unrelated `{ version = ... }` lines for other deps pass
        // through). Comments pass through too so commented opt-in
        // hints stay readable.
        let is_moose_dep = trimmed
            .split_once('=')
            .is_some_and(|(key, _)| key.trim().starts_with("moose"));
        if trimmed.starts_with('#') || !is_moose_dep {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        // Extract the key (the `moose-foo` in `moose-foo = { ... }`).
        let Some(eq_idx) = line.find('=') else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        let key = line[..eq_idx].trim();
        let replacement = format!(r#"{{ path = "{crates_dir}/{key}""#);
        let rewritten = if line.contains(GIT_NEEDLE) {
            let mut rewritten = line.replacen(GIT_NEEDLE, &replacement, 1);
            // Strip `, tag = "..."` if present - invalid on path deps.
            // Scaffolds emit it immediately after the URL.
            let needle = r#", tag = ""#;
            if let Some(start) = rewritten.find(needle) {
                let after = start + needle.len();
                if let Some(end_quote) = rewritten[after..].find('"') {
                    rewritten.replace_range(start..=(after + end_quote), "");
                }
            }
            rewritten
        } else if let Some(start) = line.find(VERSION_NEEDLE) {
            // Registry form: `moose-x = { version = "0.48.10" }`.
            // Strip the `version = "..."` chunk and replace the
            // `{` part with the path form. Path deps reject `version`.
            let after_open = start + VERSION_NEEDLE.len();
            let end_quote = line[after_open..]
                .find('"')
                .map_or(line.len(), |i| after_open + i + 1);
            // Skip trailing comma / whitespace after the closing quote.
            let trim_to = line[end_quote..]
                .chars()
                .take_while(|c| *c == ',' || c.is_whitespace())
                .map(char::len_utf8)
                .sum::<usize>();
            let mut rewritten = String::with_capacity(line.len());
            rewritten.push_str(&line[..start]);
            rewritten.push_str(&replacement);
            // Add `, ` only if the remainder isn't immediately the
            // closing brace (i.e., there are other dep args).
            let tail = &line[end_quote + trim_to..];
            if tail.trim_start().starts_with('}') {
                rewritten.push_str(tail);
            } else {
                rewritten.push_str(", ");
                rewritten.push_str(tail);
            }
            rewritten
        } else {
            line.to_string()
        };
        out.push_str(&rewritten);
        out.push('\n');
    }
    // Preserve trailing-newline state - `lines()` drops the final \n.
    if !content.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// Test matrix
// ---------------------------------------------------------------------------

#[test]
fn single_plugin_effect() {
    let s = Scaffold::new("single-effect", "demo_effect");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn single_plugin_instrument() {
    let s = Scaffold::new("single-inst", "demo_inst").arg("--instrument");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn single_plugin_midi() {
    let s = Scaffold::new("single-midi", "demo_midi").arg("--midi");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn workspace_one_plugin() {
    let s = Scaffold::new_workspace("ws-one", "acme", &["gain"]);
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn workspace_three_plugins() {
    let s = Scaffold::new_workspace("ws-three", "acme", &["gain", "reverb", "delay"]);
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn workspace_mixed_types() {
    let s = Scaffold::new_workspace("ws-mixed", "acme", &["gain", "synth", "arp"])
        .arg("--type:synth=instrument")
        .arg("--type:arp=midi");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn workspace_with_vendor() {
    let s = Scaffold::new_workspace("ws-vendor", "acme", &["gain"])
        .arg("--vendor")
        .arg("Demo Audio")
        .arg("--vendor-id")
        .arg("com.demo");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_check().unwrap();
}

#[test]
fn single_plugin_no_standalone() {
    let s = Scaffold::new("single-no-standalone", "demo_bare").arg("--no-standalone");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    // No `src/main.rs` - the standalone host shouldn't be scaffolded.
    assert!(
        !s.generated.join("src/main.rs").exists(),
        "[single-no-standalone] src/main.rs leaked into a --no-standalone scaffold"
    );
    s.cargo_check().unwrap();
}

#[test]
fn workspace_no_standalone() {
    let s = Scaffold::new_workspace("ws-no-standalone", "acme", &["gain", "reverb"])
        .arg("--no-standalone");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    for p in ["gain", "reverb"] {
        assert!(
            !s.generated
                .join(format!("plugins/{p}/src/main.rs"))
                .exists(),
            "[ws-no-standalone] plugins/{p}/src/main.rs leaked into a --no-standalone scaffold"
        );
    }
    s.cargo_check().unwrap();
}

// Lint-clean check on a fresh single-plugin scaffold. `clippy -D
// warnings` matches the policy CI runs against the moose repo itself
// - if we let a template emit code that triggers a lint, every user
// of `cargo moose new` would inherit it.
#[test]
fn single_plugin_clippy_clean() {
    let s = Scaffold::new("single-clippy", "demo_effect");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_clippy().unwrap();
}

// `--stateful` (the default) emits `impl Plugin` with a separate
// `<Name>Processor` struct built in `activate` (empty for non-effect
// kinds, a gain smoother for an effect). Clippy -D warnings on the result
// guards that path: a scaffold mustn't inherit a warning from the empty
// processor or an unused `_processor`.
#[test]
fn single_plugin_stateful_clippy_clean() {
    let s = Scaffold::new("single-stateful", "demo_stateful").arg("--stateful");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_clippy().unwrap();
}

// `--pure` emits `impl Plugin` with `type Processor = ()` - no processor
// struct, `process` takes `_processor: &mut ()`. The non-default path, so give it its own lint-clean guard.
#[test]
fn single_plugin_pure_clippy_clean() {
    let s = Scaffold::new("single-pure", "demo_pure").arg("--pure");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_clippy().unwrap();
}

// Full `cargo build` of a multi-plugin workspace. Catches link-time
// regressions (format wrapper cdylib symbols, force-load /
// exported-symbol link args, Mach-O / PE export tables) that
// `cargo check` can't see. Cold runtime ~60s; warm ~5-10s if the
// shared target dir is still populated.
#[test]
fn workspace_full_build() {
    let s = Scaffold::new_workspace("ws-full-build", "acme", &["gain", "reverb", "delay"]);
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_build().unwrap();
}

// `cargo test --workspace` on a single-plugin scaffold. The
// scaffolded project ships a default `#[test]` block exercising the
// templated DSP + bus config + state round-trip; compiling the test
// binary AND running the tests catches both compile-time regressions
// and broken assertions that templates accumulate.
#[test]
fn single_plugin_tests_pass() {
    let s = Scaffold::new("single-tests", "demo_effect");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_test().unwrap();
}

// `cargo test --workspace` on a multi-plugin workspace mixing every
// plugin kind (effect + instrument + midi). Doubles as a link-time
// build check - `cargo test` compiles and links every cdylib like
// `cargo build` does - and verifies the per-kind default test
// templates (`render_effect` vs `render_instrument` vs note-effect
// silence assertion) all pass.
#[test]
fn workspace_mixed_types_tests_pass() {
    let s = Scaffold::new_workspace("ws-mixed-tests", "acme", &["gain", "synth", "arp"])
        .arg("--type:synth=instrument")
        .arg("--type:arp=midi");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.cargo_test().unwrap();
}

// `cargo moose build --clap` on a single-plugin scaffold. Exercises
// the actual `cargo-moose` binary (not bare `cargo build`), so
// xtask-side regressions - `project_root` resolution from a child
// cwd, per-format feature gating in `detect_default_features`,
// bundle staging into `target/bundles/` - surface here. Single
// plugin + CLAP only to keep the test under a minute.
#[test]
fn scaffold_cargo_moose_build_clap() {
    let s = Scaffold::new("moose-build-clap", "demo_effect");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.moose_subcommand(&["build", "--clap"]).unwrap();
    s.assert_bundle_count_by_ext(".clap", 1);
}

// `cargo moose build --clap --vst3` on a two-plugin workspace.
// Doubles the matrix coverage of the build integration: workspace
// (vs single plugin), multi-format invocation (vs one format),
// and the VST3 C++ shim compile path (vs CLAP-only). One test
// rather than three so we pay for the moose framework compile once.
#[test]
fn scaffold_cargo_moose_build_workspace_multi_format() {
    let s = Scaffold::new_workspace("moose-build-multi", "acme", &["gain", "reverb"]);
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    s.moose_subcommand(&["build", "--clap", "--vst3"]).unwrap();
    s.assert_bundle_count_by_ext(".clap", 2);
    s.assert_bundle_count_by_ext(".vst3", 2);
}

// `cargo moose screenshot --out <path>` on a fresh scaffold. The
// PNG must land at the explicitly-supplied path inside the
// scaffolded project, not in the moose repo. Catches the regression
// class where the CLI's path resolution mixes up the moose checkout
// with the scaffolded project.
#[test]
fn scaffold_cargo_moose_screenshot() {
    let s = Scaffold::new("moose-screenshot", "demo_effect");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();
    // Fresh scaffolds are headless (`NoEditor`, whose `screenshot()` returns
    // `None` since `moose-morf` lives outside this workspace). Attach a minimal
    // test editor implementing `Editor::screenshot` so this test still covers
    // `__moose_screenshot` FFI, PNG encoding, and `--out` path resolution.
    let lib_rs = s.generated.join("src/lib.rs");
    let mut content = std::fs::read_to_string(&lib_rs)
        .unwrap()
        .replace("\r\n", "\n");
    let anchor = "    fn main_thread(_shared: &Arc<DemoEffectParams>) {}\n";
    let pos = content.find(anchor).unwrap_or_else(|| {
        panic!(
            "[moose-screenshot] couldn't find `fn main_thread` in {}",
            lib_rs.display()
        )
    });
    let editor_method = "\n    fn editor(_shared: Arc<DemoEffectParams>) -> Box<dyn Editor> {\n        Box::new(SmokeEditor)\n    }\n";
    content.insert_str(pos + anchor.len(), editor_method);
    content.push_str(
        "\nstruct SmokeEditor;\n\
         impl Editor for SmokeEditor {\n\
             fn size(&self) -> (u32, u32) { (2, 2) }\n\
             fn open(&mut self, _parent: moose::core::editor::RawWindowHandle, _context: moose::core::editor::PluginContext) {}\n\
             fn is_open(&self) -> bool { false }\n\
             fn close(&mut self) {}\n\
             fn screenshot(&mut self, _params: Arc<dyn moose::params::Params>) -> Option<(Vec<u8>, u32, u32)> {\n\
                 Some((vec![0xFF; 2 * 2 * 4], 2, 2))\n\
             }\n\
         }\n",
    );
    std::fs::write(&lib_rs, content).unwrap();
    // Belt-and-suspenders: ensure no leftover from a prior run in
    // the moose checkout could mask a fresh leak.
    let moose_leak = moose_root().join("target/screenshots/scaffold_smoke.png");
    let _ = std::fs::remove_file(&moose_leak);

    // --out is required and resolved relative to the cargo-moose
    // process's CWD (which is the scaffolded project for this run).
    s.moose_subcommand(&["screenshot", "--out", "screenshots/scaffold_smoke.png"])
        .unwrap();

    let project_pic = s.generated.join("screenshots/scaffold_smoke.png");
    assert!(
        project_pic.exists(),
        "[moose-screenshot] expected PNG at {} but it's missing - \
         did `--out` resolve elsewhere?",
        project_pic.display()
    );
    assert!(
        !moose_leak.exists(),
        "[moose-screenshot] PNG leaked into moose checkout at {} - \
         the CLI mis-resolved the output path against the wrong root",
        moose_leak.display()
    );
}

// Offline WAV-render workflow on a freshly-scaffolded effect plugin:
// turn on the `playback` feature, generate an exponential sweep,
// run the standalone with `--no-playback --input-file --output-file`,
// then bit-exact diff input vs output. The scaffolded effect template
// is a unity-gain passthrough at default settings (the gain param's
// default plain value is 0 dB - see `moose-derive`'s
// `default_plain = a.default.unwrap_or(0.0)`), so input and output
// must agree to within i16 quantization noise. Catches regressions
// in: the `playback` feature wiring, `--no-playback` offline-render
// path, WAV decode/encode, and the scaffolded plugin's process loop.
#[test]
fn scaffold_standalone_offline_render() {
    let s = Scaffold::new("offline-render", "demo_render");
    s.run().unwrap();
    s.rewrite_git_to_path().unwrap();

    // The scaffold doesn't ship a `standalone-playback` feature
    // (most users don't need it), so add one as a real plugin
    // author would: a tiny passthrough that turns on the optional
    // `playback` feature on moose-standalone.
    let plugin_toml = s.generated.join("Cargo.toml");
    let mut content = std::fs::read_to_string(&plugin_toml).unwrap();
    let injection = "standalone-playback = [\"standalone\", \"moose-standalone/playback\"]\n";
    let anchor = "standalone = [\"dep:moose-standalone\"]\n";
    let pos = content.find(anchor).unwrap_or_else(|| {
        panic!(
            "[offline-render] couldn't find `standalone = ...` in {}",
            plugin_toml.display()
        )
    });
    content.insert_str(pos + anchor.len(), injection);
    std::fs::write(&plugin_toml, content).unwrap();

    // Build the standalone bin with the playback feature on.
    let bin_path = s
        .cargo_build_bin(
            "demo_render",
            "demo_render-standalone",
            &["standalone-playback"],
        )
        .unwrap();

    // 1-second exponential sweep, 20 Hz → 20 kHz, stereo i16 PCM
    // @ 48 kHz. Short enough to keep the test fast; long enough
    // that the offline runner exercises multiple blocks (1024-frame
    // default → ~47 blocks per second).
    let sweep_path = s.run_dir.join("sweep.wav");
    let out_path = s.run_dir.join("rendered.wav");
    write_sweep_wav(&sweep_path);

    // Run the offline renderer.
    let out = Command::new(&bin_path)
        .args([
            "--no-playback",
            "--input-file",
            sweep_path.to_str().unwrap(),
            "--output-file",
            out_path.to_str().unwrap(),
        ])
        .output()
        .unwrap_or_else(|e| panic!("[offline-render] exec {}: {e}", bin_path.display()));
    assert!(
        out.status.success(),
        "[offline-render] standalone failed: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        out_path.exists(),
        "[offline-render] standalone exited 0 but {} is missing",
        out_path.display()
    );

    // Decode and diff. Default scaffold: stereo gain at 0 dB
    // (unity), so output must equal input modulo the i16→f32
    // dequant floor.
    let in_samples = decode_to_f32(&sweep_path);
    let out_samples = decode_to_f32(&out_path);
    let cmp_len = in_samples.len().min(out_samples.len());
    assert!(
        cmp_len > 0,
        "[offline-render] zero-length comparison - input/output decoded empty"
    );
    let (max_idx, max_diff) = in_samples
        .iter()
        .zip(out_samples.iter())
        .take(cmp_len)
        .enumerate()
        .map(|(i, (a, b))| (i, (a - b).abs()))
        .fold(
            (0_usize, 0.0_f32),
            |(bi, bd), (i, d)| {
                if d > bd { (i, d) } else { (bi, bd) }
            },
        );
    // 1 / 32768 ≈ 3.05e-5 is the i16 quant floor. Unity-gain
    // passthrough should match exactly when the input was f32
    // and round to within 1 LSB when it was i16. Sweep is i16,
    // so allow 1 LSB of slop.
    let i16_lsb = 1.0 / 32768.0;
    assert!(
        max_diff <= i16_lsb,
        "[offline-render] passthrough diverged: max diff = {max_diff:.3e} \
         at sample {max_idx} (i16 LSB = {i16_lsb:.3e})\n\
         in[{max_idx}] = {:.6}, out[{max_idx}] = {:.6}",
        in_samples[max_idx],
        out_samples[max_idx],
    );

    // Tail past input EOF should be silence (gain has no tail
    // and `mix_into` saturates after the file is consumed).
    let tail = &out_samples[cmp_len..];
    let tail_peak = tail.iter().fold(0.0_f32, |a, &b| a.max(b.abs()));
    // Bit-exact zero is the contract - `mix_into` saturates by
    // returning early, never touching the buffer past EOF.
    #[allow(clippy::float_cmp)]
    {
        assert_eq!(
            tail_peak,
            0.0,
            "[offline-render] post-EOF tail not silent: peak = {tail_peak:.3e} \
             over {} samples",
            tail.len(),
        );
    }
}

/// Generate a 1-second 20 Hz → 20 kHz exponential sweep as
/// stereo i16 PCM @ 48 kHz at the given path. Exponential
/// rather than linear so the test signal exercises the full
/// audible band evenly on a log frequency axis - same shape
/// most measurement tools use.
//
// `i as f64` for the sample-index/time relation; n = 48_000
// is well below 2^52, so no precision is actually lost.
#[allow(clippy::cast_precision_loss, clippy::many_single_char_names)]
fn write_sweep_wav(path: &Path) {
    let sr: u32 = 48_000;
    let duration_secs = 1.0_f64;
    let f0 = 20.0_f64;
    let f1 = 20_000.0_f64;
    let n = sample_count_usize(f64::from(sr) * duration_secs);
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec)
        .unwrap_or_else(|e| panic!("create sweep at {}: {e}", path.display()));
    let k = duration_secs / (f1 / f0).ln();
    for i in 0..n {
        let t = i as f64 / f64::from(sr);
        // Phase for an exp sweep: ∫₀ᵗ 2π f₀ (f₁/f₀)^(τ/T) dτ
        //                       = 2π f₀ K (e^(t/K) − 1)   where K = T / ln(f₁/f₀).
        let phase = 2.0 * std::f64::consts::PI * f0 * k * ((t / k).exp() - 1.0);
        // `phase.sin() ∈ [-1, 1]`; multiplied by `i16::MAX` and 0.5,
        // result is bounded in `[-16383, 16383]`, well within i16.
        #[allow(clippy::cast_possible_truncation)]
        let s = (0.5 * phase.sin() * f64::from(i16::MAX)) as i16;
        w.write_sample(s).unwrap();
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

/// Read a WAV at `path` and return interleaved samples as `f32`
/// in `[-1.0, 1.0]`. Handles the two formats the offline render
/// loop actually emits / consumes: i16 PCM (typical input) and
/// 32-bit float (the standalone's output format).
fn decode_to_f32(path: &Path) -> Vec<f32> {
    let mut r =
        hound::WavReader::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let spec = r.spec();
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 16) => r
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32768.0)
            .collect(),
        (hound::SampleFormat::Float, 32) => r.samples::<f32>().map(|s| s.unwrap()).collect(),
        (fmt, bits) => panic!(
            "decode_to_f32: unexpected format {fmt:?} {bits}-bit at {}",
            path.display()
        ),
    }
}

// ---------------------------------------------------------------------------
// Unit tests for the rewrite helper
// ---------------------------------------------------------------------------

#[test]
fn rewrite_simple_git_ref() {
    let input = r#"moose = { git = "https://github.com/Matari-Audio/moose" }
"#;
    let expected = r#"moose = { path = "/abs/crates/moose" }
"#;
    assert_eq!(rewrite_git_refs(input, "/abs/crates"), expected);
}

#[test]
fn rewrite_preserves_features_and_optional() {
    let input = r#"moose-clap = { git = "https://github.com/Matari-Audio/moose", optional = true }
moose-standalone = { git = "https://github.com/Matari-Audio/moose", features = ["gui"] }
"#;
    let expected = r#"moose-clap = { path = "/abs/crates/moose-clap", optional = true }
moose-standalone = { path = "/abs/crates/moose-standalone", features = ["gui"] }
"#;
    assert_eq!(rewrite_git_refs(input, "/abs/crates"), expected);
}

#[test]
fn rewrite_strips_tag_pin() {
    let input = r#"moose = { git = "https://github.com/Matari-Audio/moose", tag = "v0.15.3" }
moose-clap = { git = "https://github.com/Matari-Audio/moose", tag = "v0.15.3", optional = true }
moose-standalone = { git = "https://github.com/Matari-Audio/moose", tag = "v0.15.3", features = ["gui"], optional = true }
"#;
    let expected = r#"moose = { path = "/abs/crates/moose" }
moose-clap = { path = "/abs/crates/moose-clap", optional = true }
moose-standalone = { path = "/abs/crates/moose-standalone", features = ["gui"], optional = true }
"#;
    assert_eq!(rewrite_git_refs(input, "/abs/crates"), expected);
}

#[test]
fn scan_diagnostics_picks_up_warning_and_error() {
    let stderr = "\
   Compiling foo v0.1.0
warning: unused import: `Foo`
  --> src/lib.rs:3:5
error: cannot find function `bar` in this scope
  --> src/lib.rs:7:5
";
    let got = scan_for_diagnostics("", stderr);
    assert_eq!(got.len(), 2, "got: {got:?}");
    assert!(got[0].contains("warning: unused import"));
    assert!(got[1].contains("error: cannot find function"));
}

#[test]
fn scan_diagnostics_skips_summary_and_cancellation_lines() {
    let stderr = "\
warning: 3 warnings emitted

warning: build failed, waiting for other jobs to finish...
warning: real diagnostic here
";
    let got = scan_for_diagnostics("", stderr);
    assert_eq!(got.len(), 1, "got: {got:?}");
    assert!(got[0].contains("real diagnostic"));
}

#[test]
fn scan_diagnostics_strips_ansi_color() {
    // ESC[33m = yellow, ESC[0m = reset (typical rustc warning coloring).
    let stderr = "\x1b[1m\x1b[33mwarning\x1b[0m: unused variable\n";
    let got = scan_for_diagnostics("", stderr);
    assert_eq!(got.len(), 1, "got: {got:?}");
    assert!(got[0].contains("warning: unused variable"));
}

#[test]
fn scaffold_emits_fast_profiles_readme_and_ci() {
    let single = Scaffold::new("dx-single", "demo_dx");
    single.run().unwrap();
    let cargo_toml = read_scaffold_text(single.generated.join("Cargo.toml"));
    assert!(cargo_toml.contains("[profile.dev]\ndebug = \"line-tables-only\""));
    assert!(cargo_toml.contains("[profile.dev.package.\"*\"]\nopt-level = 1\ndebug = 0"));
    let readme = std::fs::read_to_string(single.generated.join("README.md")).unwrap();
    assert!(readme.contains("# DemoDx"));
    assert!(readme.contains(".github/workflows/ci.yml"));
    let ci = read_scaffold_text(single.generated.join(".github/workflows/ci.yml"));
    assert!(ci.contains("${{ github.workflow }}"));
    assert!(ci.contains("${{ matrix.os }}"));
    assert!(ci.contains("cargo nextest run -p demo_dx --features rt-paranoid --no-tests=pass"));
    assert!(!ci.contains(r"\{"));

    let no_ci = Scaffold::new("dx-no-ci", "demo_no_ci").arg("--no-ci");
    no_ci.run().unwrap();
    assert!(!no_ci.generated.join(".github/workflows/ci.yml").exists());
    let no_ci_readme = std::fs::read_to_string(no_ci.generated.join("README.md")).unwrap();
    assert!(!no_ci_readme.contains("## CI"));

    let ws = Scaffold::new_workspace("dx-ws", "acme", &["gain", "synth"]);
    ws.run().unwrap();
    let ws_toml = read_scaffold_text(ws.generated.join("Cargo.toml"));
    assert!(ws_toml.contains("[profile.dev]\ndebug = \"line-tables-only\""));
    assert!(ws_toml.contains("[profile.dev.package.\"*\"]\nopt-level = 1\ndebug = 0"));
    let ws_ci = read_scaffold_text(ws.generated.join(".github/workflows/ci.yml"));
    assert!(
        ws_ci.contains("cargo nextest run -p acme-gain --features rt-paranoid --no-tests=pass")
    );
    assert!(
        ws_ci.contains("cargo nextest run -p acme-synth --features rt-paranoid --no-tests=pass")
    );
    assert!(!ws_ci.contains(r"\{"));
    assert_ci_well_formed("dx-single", &ci);
    assert_ci_well_formed("dx-ws", &ws_ci);
}

// Templates are embedded as checked out by Git, so their line endings can vary.
fn read_scaffold_text(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap().replace("\r\n", "\n")
}

/// Structural check on a generated workflow without a YAML dep: no
/// template leftovers, no tabs, two-space indentation, the expected
/// top-level keys and jobs, and none of the env overrides that would
/// mask `[target.*].rustflags` / `[profile.dev]`.
fn assert_ci_well_formed(label: &str, ci: &str) {
    for (n, line) in ci.lines().enumerate() {
        let n = n + 1;
        // Every `{{` must open a GitHub `${{ }}` expression.
        assert!(
            !line.replace("${{", "").contains("{{"),
            "[{label}] ci.yml:{n} template artifact: {line}"
        );
        assert!(!line.contains('\t'), "[{label}] ci.yml:{n} has a tab");
        let indent = line.len() - line.trim_start().len();
        assert!(indent % 2 == 0, "[{label}] ci.yml:{n} odd indent: {line}");
        assert_eq!(line, line.trim_end(), "[{label}] ci.yml:{n} trailing space");
    }
    assert_eq!(
        ci.matches("{{").count(),
        ci.matches("}}").count(),
        "[{label}]"
    );
    let top: Vec<&str> = ci
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with([' ', '#']))
        .collect();
    assert_eq!(
        top,
        [
            "name: CI",
            "on:",
            "permissions:",
            "concurrency:",
            "env:",
            "jobs:"
        ],
        "[{label}] top-level keys"
    );
    assert!(
        ci.contains("\non:\n  push:\n    branches: ['**']\n  pull_request:\n"),
        "[{label}] CI must run on every branch push and on pull requests"
    );
    for job in ["\n  check:\n", "\n  test:\n", "\n  build:\n"] {
        assert!(ci.contains(job), "[{label}] missing job {job:?}");
    }
    for banned in ["RUSTFLAGS=", "mold", "CARGO_PROFILE_", "windows-latest"] {
        assert!(!ci.contains(banned), "[{label}] ci.yml still has {banned}");
    }
    assert!(ci.contains("windows-2025"), "[{label}]");
}

#[test]
fn readme_without_standalone_keeps_code_fence_intact() {
    let s = Scaffold::new("readme-no-standalone", "demo_fence").arg("--no-standalone");
    s.run().unwrap();
    let readme = read_scaffold_text(s.generated.join("README.md"));
    assert!(readme.contains("```sh\n# Build & install"), "{readme}");
    assert!(!readme.contains("standalone launch"), "{readme}");
    assert_eq!(
        readme.matches("```").count() % 2,
        0,
        "unbalanced fences: {readme}"
    );

    let with = Scaffold::new("readme-standalone", "demo_fence_sa");
    with.run().unwrap();
    let readme = read_scaffold_text(with.generated.join("README.md"));
    assert!(
        readme.contains("```sh\n# Fast-compile standalone launch"),
        "{readme}"
    );
    assert!(readme.contains("cargo moose run --debug\n\n# Build & install"));
}

#[test]
fn workspace_no_ci_skips_workflow() {
    let ws = Scaffold::new_workspace("ws-no-ci", "acme_noci", &["gain"]).arg("--no-ci");
    ws.run().unwrap();
    assert!(!ws.generated.join(".github").exists());
    let readme = std::fs::read_to_string(ws.generated.join("README.md")).unwrap();
    assert!(!readme.contains("## CI"), "{readme}");
    assert!(readme.contains("## Plugins"), "{readme}");
}

#[test]
fn rewrite_leaves_commented_lines_alone() {
    let input = r#"# moose-lv2 = { git = "https://github.com/Matari-Audio/moose" }
#   moose-au = { git = "https://github.com/Matari-Audio/moose" }
moose = { git = "https://github.com/Matari-Audio/moose" }
"#;
    let got = rewrite_git_refs(input, "/abs/crates");
    assert!(got.contains(r#"# moose-lv2 = { git = "https://github.com/Matari-Audio/moose" }"#));
    assert!(got.contains(r#"#   moose-au = { git = "https://github.com/Matari-Audio/moose" }"#));
    assert!(got.contains(r#"moose = { path = "/abs/crates/moose" }"#));
}
