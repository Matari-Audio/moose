//! Builds the real AU v2 C shim (`shim/au_v2_shim.c`) against
//! `shim/fake_audiotoolbox.h` together with the hostile-host driver in
//! `tests/c/au_shim_hostile.c`, once under the address and undefined-behaviour
//! sanitizers and once under the thread sanitizer (the two cannot share a
//! binary), runs each, and fails on any failed check or sanitizer report.
//!
//! Set `CC` to pick the compiler (GCC and Clang both work).

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

/// Build the hostile driver with `sanitize` and run it with `env`.
fn run_hostile_suite(name: &str, sanitize: &str, env: &[(&str, &str)]) {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let shim = crate_dir.join("shim");
    let binary = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());

    let build = Command::new(&cc)
        .args([
            "-std=gnu11",
            "-g",
            "-O1",
            "-fno-omit-frame-pointer",
            sanitize,
            "-fno-sanitize-recover=all",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-DMOOSE_AU_FAKE_AUDIOTOOLBOX",
        ])
        .arg("-I")
        .arg(&shim)
        .arg("-I")
        .arg(moose_shim_types::include_dir())
        .arg(crate_dir.join("tests/c/au_shim_hostile.c"))
        .arg(shim.join("au_shim_common.c"))
        .arg(shim.join("fake_audiotoolbox.c"))
        .args(["-lpthread", "-lm", "-o"])
        .arg(&binary)
        .output()
        .unwrap_or_else(|e| panic!("failed to run C compiler `{cc}`: {e}"));
    assert!(
        build.status.success(),
        "{sanitize} shim build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let run = Command::new(&binary)
        .envs(env.iter().copied())
        .output()
        .expect("run sanitized shim driver");
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    print!("{stdout}");
    eprint!("{stderr}");
    assert!(
        run.status.success(),
        "hostile AU shim suite failed under {sanitize}"
    );
    assert!(
        !stderr.contains("Sanitizer") && !stderr.contains("runtime error"),
        "sanitizer report on a passing run under {sanitize}"
    );
    assert!(stdout.contains("0 failure(s)"), "driver did not finish");
    assert!(!stdout.contains("FAIL "), "a case failed under {sanitize}");
}

#[test]
fn au_v2_shim_hostile_suite_is_clean_under_asan_and_ubsan() {
    run_hostile_suite(
        "au_shim_hostile_asan",
        "-fsanitize=address,undefined",
        &[
            ("ASAN_OPTIONS", "detect_leaks=1:halt_on_error=1"),
            ("UBSAN_OPTIONS", "print_stacktrace=1:halt_on_error=1"),
        ],
    );
}

/// The reset flag, MPSC ring, render-notify slots and listener table are
/// shared across the render, control and `CoreMIDI` threads the suite spawns;
/// `TSan` proves every cross-thread access is ordered.
#[test]
fn au_v2_shim_hostile_suite_is_clean_under_tsan() {
    run_hostile_suite(
        "au_shim_hostile_tsan",
        "-fsanitize=thread",
        &[("TSAN_OPTIONS", "halt_on_error=1:second_deadlock_stack=1")],
    );
}
