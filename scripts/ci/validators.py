"""Install pinned native format validators in a job-local Actions cache."""

import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile


SDK_REV = "9fad9770f2ae8542ab1a548a68c1ad1ac690abe0"
CLAP_RELEASE = "https://github.com/free-audio/clap-validator/releases/download/0.4.1"
PLUGINVAL_RELEASE = "https://github.com/Tracktion/pluginval/releases/download/v1.0.4"
CLAP = {
    "Linux": ("ubuntu-22.04", "49edadcfb407ea0dd946ce418300e853fbd2660fa4b0d00e4f19ff8eef24ad90"),
    "macOS": ("macos-universal", "bbec8cd7d18274e549d5d8c12ece3cec54be966129388dd2e742b9957f2ba9f1"),
    "Windows": ("windows", "d935c3af0a45c3911ea2e900f4aa5d6709dac82bb485f0c4ce28648ab2cd0c10"),
}
PLUGINVAL = {
    "Linux": "c01c49d8063965c4c2dea8324468336768f5c9139e0b1caebde14c2400b55352",
    "macOS": "3c4c533bda0c5059eea3ddaea752d757ee2025041f0f47e6bcb0e87f6082b29f",
    "Windows": "c08e61ce3b96db41636f8ec7e76f4c7e2c13ebdac7fa1b5a1f52b4f32ec715ab",
}


def download(url, digest):
    data = subprocess.check_output(["curl", "--retry", "3", "-fsSL", url])
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"SHA-256 mismatch for {url}")
    return zipfile.ZipFile(io.BytesIO(data))


def install_clap(system, binary):
    platform, digest = CLAP[system]
    url = f"{CLAP_RELEASE}/clap-validator-0.4.1-127-g152b982-{platform}.zip"
    with download(url, digest) as archive:
        if system == "Windows":
            binary.write_bytes(archive.read("clap-validator.exe"))
        else:
            # The Unix assets contain a tarball whose internal version differs.
            (name,) = archive.namelist()
            with tarfile.open(fileobj=archive.open(name), mode="r:gz") as inner:
                member = "binaries/clap-validator" if system == "macOS" else "clap-validator"
                binary.write_bytes(inner.extractfile(member).read())


def build_steinberg(binary):
    with tempfile.TemporaryDirectory() as work:
        source = Path(work) / "sdk"
        build = Path(work) / "build"
        subprocess.run(["git", "clone", "--quiet", "--depth=1", "--branch", "v3.8.0_build_66",
                        "https://github.com/steinbergmedia/vst3sdk.git", source], check=True)
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True)
        if head.strip() != SDK_REV:
            raise ValueError("Unexpected Steinberg SDK revision")
        subprocess.run(["git", "submodule", "update", "--init", "--depth=1", "--jobs=4",
                        "base", "cmake", "pluginterfaces", "public.sdk"], cwd=source, check=True)
        subprocess.run(["cmake", "-S", source, "-B", build, "-DCMAKE_BUILD_TYPE=Release",
                        "-DSMTG_ENABLE_VSTGUI_SUPPORT=OFF", "-DSMTG_ENABLE_VST3_PLUGIN_EXAMPLES=OFF",
                        "-DSMTG_ENABLE_VST3_HOSTING_EXAMPLES=OFF", "-DSMTG_RUN_VST_VALIDATOR=OFF"],
                       check=True)
        subprocess.run(["cmake", "--build", build, "--config", "Release",
                        "--target", "validator", "--parallel", "4"], check=True)
        (validator,) = (build / "bin").rglob(binary.name)
        shutil.copy2(validator, binary)


def main():
    system = os.environ["RUNNER_OS"]
    root = Path(os.environ["RUNNER_TEMP"]) / "validators"
    root.mkdir(exist_ok=True)
    suffix = ".exe" if system == "Windows" else ""
    pluginval = root / ("pluginval.app/Contents/MacOS/pluginval" if system == "macOS"
                        else "pluginval" + suffix)
    if not pluginval.is_file():
        with download(f"{PLUGINVAL_RELEASE}/pluginval_{system}.zip", PLUGINVAL[system]) as archive:
            archive.extractall(root)
    tools = {"PLUGINVAL": pluginval}
    if "--pluginval-only" not in sys.argv:
        clap = root / ("clap-validator" + suffix)
        validator = root / ("validator" + suffix)
        if not clap.is_file():
            install_clap(system, clap)
        if not validator.is_file():
            build_steinberg(validator)
        tools.update(CLAP_VALIDATOR=clap, VST3_VALIDATOR=validator)

    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as env:
        for name, path in tools.items():
            if not path.is_file() or not path.stat().st_size:
                raise FileNotFoundError(path)
            path.chmod(0o755)
            print(f"{name}={path.as_posix()}", file=env)
            print(f"{name} {hashlib.sha256(path.read_bytes()).hexdigest()} {path}")


if __name__ == "__main__":
    main()
