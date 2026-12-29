# cargo-moose

Cargo subcommand for building moose audio plugins.

## Overview

The `cargo moose` CLI. Handles scaffolding new plugin projects,
building and bundling for all supported formats, code signing,
installing into the host's plug-in directories, and validating with
host-specific tools.

## Installation

```sh
cargo install cargo-moose
```

## Commands

```sh
cargo moose new my-plugin                      # scaffold a plugin (CLAP + VST3 + AU + standalone + CI)
cargo moose new my-plugin --no-standalone      # ... without the standalone host bin
cargo moose new my-plugin --no-ci              # ... without .github/workflows/ci.yml
cargo moose new my-ws --workspace gain reverb  # scaffold a multi-plugin workspace
cargo moose install                            # build + bundle + sign + install (per-user by default)
cargo moose install --system                   # install for all users (sudo / admin)
cargo moose install --clap                     # single format only
cargo moose build                              # bundle into target/bundles/ without installing
cargo moose package                            # build a signed .pkg / .exe in target/dist/
cargo moose uninstall                          # remove installed plugins (mirrors install scope flags)
cargo moose validate                           # run auval (AU) + pluginval (VST3) + clap-validator
cargo moose doctor                             # check toolchain, SDKs, signing certs, install paths
cargo moose run --debug                        # fast-compile standalone launch
cargo moose screenshot                         # render every plugin's GUI to target/screenshots/
cargo moose status                             # show installed plugin versions
```

## Inspect controls before scripting

Run this only on a trusted native Moose library for the current platform.
Loading executes its initializers. Pass the library file inside a CLAP or VST3
bundle. For an AAX product inspect the corresponding CLAP or VST3 build.
The signed AAX wrapper has its own export surface.

```sh
cargo moose controls ./Gain.clap > controls.json
jq '.controls[] | select(.available and .automatable and (.hidden or .read_only | not)) | {id,key,name,description,min,max,unit,taper,choices}' controls.json
```

Schema 1 reports the plugin ID, version, automation mode, presentation revision
and a fresh parameter store. No processor starts. For a running instance,
query `moose_core::controls::controls_json` on the main thread with edits
paused and refresh after a presentation change. Resolve numeric IDs within
the plugin. Prefer a stable string key when supplied. Missing descriptions
mean the author provided no hint.

Values, bounds, defaults, detents and `step` use plain units. `normalized`
uses the active range, including any reversal. `steps` counts intervals.
Follow the reported taper when converting between domains. Use
`Script::set_param_plain` for plain values or `Script::set_param` for
normalized values. A block-split minimum above one sample limits timing
resolution.

## Supported formats

CLAP, VST3, and standalone on macOS, Windows, and Linux, plus Audio
Unit v2 (`.component`) and v3 (`.appex`) on macOS.

## Library API

cargo-moose ships as both a binary and a library (`cargo_moose` crate).
The library half (`cargo_moose::run`, `cargo_moose::scaffold::*`) is the
engine for the build/install/package pipelines; the binary is a thin
arg-parsing shell that drives it. Embedding the engine in your own
tooling is supported but mostly intended for internal use - most
plugin authors only need the `cargo moose` CLI.

Part of [moose](https://github.com/Matari-Audio/moose).

## Pack factory presets

Run `cargo moose pack-presets MySynth.presets MySynth.zip` on an installed
or staged factory folder. Extract the ZIP beside the single-file plugin to
restore `MySynth.presets/` with the original files and product extensions.
Use portable ASCII paths and one product per bank. The command rejects
symlinks, unrelated files, case collisions and existing output files.
