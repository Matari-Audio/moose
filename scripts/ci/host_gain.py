"""Exercise the installed Moose Gain VST3 through Pedalboard's JUCE host."""
import os
from pathlib import Path
import sys

import numpy as np
from pedalboard import load_plugin


def installed_bundle():
    if sys.platform == "darwin":
        parent = Path("/Library/Audio/Plug-Ins/VST3")
    elif sys.platform == "win32":
        parent = Path(os.environ["LOCALAPPDATA"]) / "Programs/Common/VST3"
    else:
        parent = Path.home() / ".vst3"
    bundle = parent / "Moose Gain.vst3"
    if sys.platform == "win32":
        # Pedalboard's Windows scanner expects the loadable VST3 file.
        return (bundle / "Contents/x86_64-win" / bundle.name).resolve(strict=True)
    return bundle


def check(bundle):
    audio = np.full((2, 16387), 0.25, dtype=np.float32)
    audio[1] *= -1
    expected = audio * np.array([[0.5], [1.0]]) * 10 ** (-12 / 20)
    plugin = load_plugin(str(bundle))
    settings = {"gain_db": 48 / 66, "pan": 0.75}
    for name, value in settings.items():
        plugin.parameters[name].raw_value = value
    plugin.process(audio, 48000, buffer_size=127)
    saved = plugin.raw_state
    if not saved:
        raise ValueError("empty VST3 state")
    del plugin

    for rate, block in [(44100, 17), (48000, 256), (96000, 1024)]:
        restored = load_plugin(str(bundle))
        restored.raw_state = saved
        for name, value in settings.items():
            np.testing.assert_allclose(restored.parameters[name].raw_value, value, atol=1e-6)
        out = restored.process(audio, rate, buffer_size=block)
        if out.shape != audio.shape or not np.isfinite(out).all():
            raise ValueError(f"invalid render at {rate} Hz, block {block}")
        # Compare the settled tail after gain and pan smoothing, including a short block.
        np.testing.assert_allclose(out[:, -2048:], expected[:, -2048:], atol=2e-6, rtol=0)
        del restored
        print(f"PASS VST3 state and stereo samples at {rate} Hz, block {block}")


if __name__ == "__main__":
    check(Path(sys.argv[1]) if len(sys.argv) > 1 else installed_bundle())
