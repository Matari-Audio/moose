#!/usr/bin/env python3
"""Provision pinned, SHA-256-verified format validators for moose CI.

Environment inputs:
  RUNNER_OS   - Linux | macOS | Windows
  RUNNER_TEMP - writable cache root directory
  GITHUB_ENV  - file receiving PLUGINVAL / CLAP_VALIDATOR / VST3_VALIDATOR
  GITHUB_PATH - optional file receiving validator parent directories

Flags:
  --pluginval-only  Provision pluginval only.
  --no-vst3         Provision pluginval + clap-validator (skip Steinberg SDK build).
"""

import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import zipfile


VST3_SDK_TAG = "v3.8.1_build_84"
SDK_REV = "3cdf9ca5d1f5b1b21e0a86832aa4abe55607bd96"
# Unified across all OSes; upstream #55 fixes drive-qualified preset paths on Windows.
CLAP_VALIDATOR_REV = "6d51e062aa90f99688966f61d95517d7cd78c3f0"
PLUGINVAL_VERSION = "v1.0.4"
PLUGINVAL_RELEASE = f"https://github.com/Tracktion/pluginval/releases/download/{PLUGINVAL_VERSION}"
PLUGINVAL = {
    "Linux": "c01c49d8063965c4c2dea8324468336768f5c9139e0b1caebde14c2400b55352",
    "macOS": "3c4c533bda0c5059eea3ddaea752d757ee2025041f0f47e6bcb0e87f6082b29f",
    "Windows": "c08e61ce3b96db41636f8ec7e76f4c7e2c13ebdac7fa1b5a1f52b4f32ec715ab",
}


def download_zip(url, digest):
    data = subprocess.check_output(["curl", "--retry", "3", "-fsSL", url])
    actual = hashlib.sha256(data).hexdigest()
    if actual != digest:
        raise ValueError(f"SHA-256 mismatch for {url}: expected {digest}, got {actual}")
    return zipfile.ZipFile(io.BytesIO(data))


def install_clap(binary):
    with tempfile.TemporaryDirectory() as work:
        subprocess.run(
            [
                "cargo",
                "install",
                "--locked",
                "--git",
                "https://github.com/free-audio/clap-validator.git",
                "--rev",
                CLAP_VALIDATOR_REV,
                "--root",
                work,
                "clap-validator",
            ],
            check=True,
        )
        shutil.copy2(Path(work) / "bin" / binary.name, binary)


def build_steinberg(binary):
    with tempfile.TemporaryDirectory() as work:
        source = Path(work) / "sdk"
        build = Path(work) / "build"
        subprocess.run(
            [
                "git",
                "clone",
                "--quiet",
                "--depth=1",
                "--branch",
                VST3_SDK_TAG,
                "https://github.com/steinbergmedia/vst3sdk.git",
                source,
            ],
            check=True,
        )
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip()
        if head != SDK_REV:
            raise ValueError(f"Unexpected Steinberg SDK revision: expected {SDK_REV}, got {head}")
        subprocess.run(
            [
                "git",
                "submodule",
                "update",
                "--init",
                "--depth=1",
                "--jobs=4",
                "base",
                "cmake",
                "pluginterfaces",
                "public.sdk",
            ],
            cwd=source,
            check=True,
        )
        subprocess.run(
            [
                "cmake",
                "-S",
                source,
                "-B",
                build,
                "-DCMAKE_BUILD_TYPE=Release",
                "-DSMTG_ENABLE_VSTGUI_SUPPORT=OFF",
                "-DSMTG_ENABLE_VST3_PLUGIN_EXAMPLES=OFF",
                "-DSMTG_ENABLE_VST3_HOSTING_EXAMPLES=OFF",
                "-DSMTG_RUN_VST_VALIDATOR=OFF",
            ],
            check=True,
        )
        subprocess.run(
            [
                "cmake",
                "--build",
                build,
                "--config",
                "Release",
                "--target",
                "validator",
                "--parallel",
                "4",
            ],
            check=True,
        )
        candidates = sorted(p for p in (build / "bin").rglob(binary.name) if p.is_file())
        release = [p for p in candidates if "release" in (part.lower() for part in p.parts)]
        picked = release if release else candidates
        if len(picked) != 1:
            raise FileNotFoundError(
                f"Expected one built validator binary named {binary.name}, found {candidates}"
            )
        shutil.copy2(picked[0], binary)


def write_ci_outputs(tools):
    github_env = os.environ["GITHUB_ENV"]
    github_path = os.environ.get("GITHUB_PATH")
    seen_dirs = set()
    with open(github_env, "a", encoding="utf-8") as env:
        for name, path in tools.items():
            if not path.is_file() or not path.stat().st_size:
                raise FileNotFoundError(path)
            path.chmod(0o755)
            print(f"{name}={path.as_posix()}", file=env)
            print(f"{name} {hashlib.sha256(path.read_bytes()).hexdigest()} {path}")
            seen_dirs.add(str(path.parent))
    if github_path:
        with open(github_path, "a", encoding="utf-8") as path_file:
            for d in sorted(seen_dirs):
                print(d, file=path_file)


def main():
    system = os.environ["RUNNER_OS"]
    if system not in PLUGINVAL:
        raise ValueError(f"Unsupported RUNNER_OS: {system}")
    pluginval_only = "--pluginval-only" in sys.argv
    no_vst3 = "--no-vst3" in sys.argv

    root = Path(os.environ["RUNNER_TEMP"]) / "validators"
    root.mkdir(parents=True, exist_ok=True)
    suffix = ".exe" if system == "Windows" else ""
    pluginval = root / (
        "pluginval.app/Contents/MacOS/pluginval" if system == "macOS" else "pluginval" + suffix
    )
    if not pluginval.is_file():
        url = f"{PLUGINVAL_RELEASE}/pluginval_{system}.zip"
        if system == "macOS":
            # Preserve Unix symlinks and executable bits inside pluginval.app.
            with tempfile.NamedTemporaryFile(suffix=".zip", delete=False) as tmp_zip:
                tmp_path = Path(tmp_zip.name)
            try:
                subprocess.run(["curl", "--retry", "3", "-fsSL", "-o", str(tmp_path), url], check=True)
                actual = hashlib.sha256(tmp_path.read_bytes()).hexdigest()
                if actual != PLUGINVAL[system]:
                    raise ValueError(
                        f"SHA-256 mismatch for {url}: expected {PLUGINVAL[system]}, got {actual}"
                    )
                subprocess.run(["ditto", "-xk", str(tmp_path), str(root)], check=True)
            finally:
                tmp_path.unlink(missing_ok=True)
        else:
            with download_zip(url, PLUGINVAL[system]) as zf:
                zf.extractall(root)

    tools = {"PLUGINVAL": pluginval}
    if not pluginval_only:
        clap = root / ("clap-validator" + suffix)
        if not clap.is_file():
            install_clap(clap)
        tools["CLAP_VALIDATOR"] = clap
        if not no_vst3:
            validator = root / ("validator" + suffix)
            if not validator.is_file():
                build_steinberg(validator)
            tools["VST3_VALIDATOR"] = validator

    write_ci_outputs(tools)


if __name__ == "__main__":
    main()
