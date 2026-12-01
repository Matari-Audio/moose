---
status: in-progress
project: moose
owner: orchestrator
created: 2026-12-01
updated: 2026-12-01
proof_scope: external-api
evidence_freshness_days: 180
---

# Moose v7 Hardening, Hostile FFI Qualification & Unified SIMD System

## Problem & Goal

- **Problem:** Independent static and adversarial audits of `moose` v7.0.0 identified concrete memory-safety, real-time-safety, and spec-compliance defects across format wrappers (`moose-vst3`, `moose-au`, `moose-clap`, `moose-aax`), unguarded host-contract `// SAFETY:` assumptions, an unused/buggy compile-time-only `moose-simd` crate without runtime CPU-tier dispatch, and structural debt (`moose-core` unconditional `png`/`keyboard-types` dependencies, silent no-op `HostSink` defaults, backwards-compat `moose-utils` re-exports, and internal `PluginLogicCore` forwarding duplication).
- **Goal:** Harden `moose` across all four plugin formats, runtime loaders, core primitives, and SIMD math so hostile hosts cannot trigger memory corruption, audio-thread blocking, SPSC races, or silent unlatched corruption after panics; establish one unified zero-bloat runtime-dispatched `moose-simd` system (stable-Rust default + optional `portable-simd` nightly tier); and enforce every fix with merit-checked hostile/ASan/multi-tier tests and mechanical lint gates.
- **Plan Reference:** Advances `frameworks/moose` soundness, RT-safety, and consolidation workstream.

## Primary-Source & Version Proof

| Standard / Vendor API | Pinned Version / Spec Rev | Primary-Source URL | Verified Date | Key Invariants / Deprecations Checked |
|---|---|---|---|---|
| VST3 SDK (`IComponent`, `IAudioProcessor`, `IEditController`, `String128`, `SpeakerArr`) | VST 3.7.x (`vst3` crate `0.3.0`) | https://steinbergmedia.github.io/vst3_doc/vstinterfaces/index.html | 2026-12-01 | `String128` is 128 UTF-16 code units; `setupProcessing`/`setBusArrangements` only valid when inactive; `k50 = 0x37`, `k70 = 0x637`; `kNeedSystemTime = 1 << 0`. |
| Apple Audio Unit v2 (`AudioToolbox` / `AUBase`) | macOS SDK / AudioToolbox | https://developer.apple.com/documentation/audiotoolbox | 2026-12-01 | `kAudioUnitProperty_MaximumFramesPerSlice`, `StreamFormat`, `SampleRate` reject mutation while initialized (`kAudioUnitErr_Initialized`); `ParameterStringFromValue`/`ValueFromString` are read-only; `PreRender`/`PostRender` notifications pair on every render attempt. |
| CLAP Plugin ABI | CLAP 1.2.x | https://github.com/free-audio/clap | 2026-12-01 | All `extern "C"` plugin and extension callbacks must contain Rust panics and preserve host RT contracts. |
| Rust FFI Unwind ABI | Rust 1.92+ (Edition 2024) | https://doc.rust-lang.org/reference/items/external-blocks.html | 2026-12-01 | Unwinding out of `extern "C"`/`"system"` aborts since Rust 1.81; catching panics at FFI must also trip `PanicLatch` so subsequent calls never observe half-mutated plugin state. |

## Pinned Crate & SDK Ground Truth

| Dependency / Tool | Pinned Version | Lockfile / Header Source | Verified Symbols / Features |
|---|---|---|---|
| `vst3` | `0.3.0` | `frameworks/moose/Cargo.lock` | Pure-Rust COM interfaces (`IComponent`, `IAudioProcessor`, `IEditController`, `IProcessContextRequirements`, `String128`) |
| `plist` | `1.10.0` | `frameworks/moose/Cargo.lock` | Upgraded past `quick-xml` 0.39 advisories (`quick-xml` `0.41.0`) |
| `quick-xml` | `0.41.0` | `frameworks/moose/Cargo.lock` | Resolves `RUSTSEC-2026-0194` and `RUSTSEC-2026-0195` |

## Invariants & Non-Goals

### Hard Invariants
- **Audio RT-Safety:** Zero locks, `thread::park`, heap allocations, blocking I/O, or panics on the audio processing thread. Single per-block `PluginCell::try_enter()` acquisition in VST3; flag-based render-drained reset in AU.
- **Host-Contract Enforcement:** Every `// SAFETY:` comment relying on *"host never does X"* must be backed by a runtime check rejecting X (`setupProcessing`/`setBusArrangements` while active; AU `MaximumFramesPerSlice`/`StreamFormat`/`SampleRate` while initialized + render-side `outputBufferSize` bounds).
- **Panic Containment + Latching:** All FFI boundaries (`moose-vst3`, `moose-au`, `moose-clap`, `moose-aax`) contain panics and trip `PanicLatch` on non-trivial state mutations so subsequent host calls cannot run on half-mutated state.
- **Unified SIMD System (`moose-simd`):** Single runtime CPU-tier selector (`Tier::{Baseline, Avx2, Avx512}`, `MOOSE_SIMD` env cap, Skylake-X/Cascade Lake `0x55` ZMM throttle blacklist, zero audio-thread detection/alloc). Stable-Rust default (`MSRV 1.92`) using `core::arch` (`x86_64` SSE4.2/SSE2 + AVX2+FMA + AVX-512F; `aarch64` NEON; scalar fallback) with zero third-party SIMD crates (`wide`/`pulp` removed); optional `portable-simd` nightly feature exposing `dispatch!` + vector types over the same `Tier`.
- **Merit-Checked Tests:** Every regression test must fail if the underlying bug is reintroduced; SIMD tests must cover all available tiers, all edge lengths (`0, 1, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 64, 128, 512`), `NaN` payloads, `±Inf`, `-0.0`, subnormals, and tight ULP bounds without `f32::max` NaN swallowing.
- **Mirror & Stable Compatibility:** Zero private paths or references in `frameworks/moose/**`; default workspace build compiles cleanly on stable Rust `1.92`.

### Non-Goals
- No splitting of user-facing traits (`Plugin`, `Editor`, `Params`) into micro-traits.
- No GoF pattern refactoring, no `SnapshotSlot` triple-buffering (not a per-block hot path), no speculative `SeqCst` sweep, no `shuttle`, no `dylint`, and no `multiple-versions = "deny"`.
- No merging of the layered preset modules (`moose-utils`, `moose-build`, `cargo-moose`).

## API / Data / File Contract

- **Public Types / Traits:** Existing downstream `Plugin`, `Editor`, `Params` signatures remain source-compatible across all plugin crates; `HostSink` removes no-op defaults on mandatory host notifications (internal 4 wrappers only). `moose-simd` exposes `Tier`, `initialize()`, `tier()`, `ops`, `ops64`, `math`, `math64`, plus optional `portable-simd` feature (`dispatch!`, `MulAdd`, lane types).
- **Mechanical Guards:** `frameworks/moose/clippy.toml` adds `disallowed-methods` forbidding `PluginCell::enter` on audio-path modules; `frameworks/moose/deny.toml` drops stale `RUSTSEC-2026-0194` / `RUSTSEC-2026-0195`.

## Verification Matrix

| Check | Tier | Target / OS | Exact Command | Pass Criterion | Status / Observed Evidence |
|---|---|---|---|---|---|
| Spec proof gate | Doc | any | `python3 tools/check-spec-proof.py frameworks/moose/docs/specs/v7-hardening-and-consolidation.md` | Exit 0, zero proof errors | PASS (2026-12-01, linux-x86_64, base 969e575ff0) |
| Baseline & final doctests | Compile/ABI | linux-x86_64 | `cd frameworks/moose && build-slot cargo test --doc --workspace` | Exit 0, 0 failures | PASS (2026-12-01, linux-x86_64, base 969e575ff0) |
| Workspace tests + clippy + fmt (gate) | Validator/Runtime | linux-x86_64 | `matari check origin/main --project moose` | Exit 0, zero warnings/failures | PASS (2026-12-01, CI `verify` gate on PR #428 head 013f23c, merged b782322; lint+test for moose and all 13 plugins) |
| fmt + clippy `-D warnings` | Compile/ABI | linux-x86_64 | `cd frameworks/moose && cargo fmt --all -- --check && build-slot cargo clippy --workspace --all-targets -- -D warnings` | Exit 0, zero warnings | PASS (2026-12-01, linux-x86_64, base 969e575ff0) |
| Workspace nextest | Validator/Runtime | linux-x86_64 | `cd frameworks/moose && build-slot cargo nextest run --workspace --exclude cargo-moose --no-fail-fast` + `build-slot cargo nextest run -p cargo-moose --lib` | 0 failures | PASS (2026-12-01, linux-x86_64, base 969e575ff0, 1164 + 74 passed) |
| W5 property/fuzz merit suites (`tests/property_merit.rs`) | Validator/Runtime | linux-x86_64 | `cd frameworks/moose && build-slot cargo nextest run -p moose-dsp -p moose-core -p moose-params -p moose-utils -E 'binary(property_merit)'` | 0 failures over 3 fresh-seed runs, every available tier | PASS (2026-12-01, linux-x86_64, base 969e575ff0, 23 properties) |
| MSRV 1.92 library check | Compile/ABI | linux-x86_64 | `cd frameworks/moose && cargo +1.92 check --lib -p moose-utils -p moose-params -p moose-simd -p moose-dsp -p moose-core -p moose-plugin -p moose-derive -p moose-loader -p moose-clap -p moose-vst3 -p moose-au -p moose-aax -p moose-driver -p moose-test -p moose-build -p cargo-moose` | Exit 0 | PASS (2026-12-01, linux-x86_64, base 969e575ff0) |
| Licenses & advisories | Validator/Runtime | linux-x86_64 | `cd frameworks/moose && cargo deny --offline check` | advisories, bans, licenses, sources ok | PASS (2026-12-01, linux-x86_64, base 969e575ff0) |
| AU C-shim ASan + UBSan hostile suite | Validator/Runtime | linux-x86_64 | `cd frameworks/moose && build-slot cargo nextest run -p moose-au` + ASan/UBSan C harness | Exit 0, zero sanitizer errors | PASS (2026-12-01, linux-x86_64, base b782322, `cargo nextest run -p moose-au --test au_shim_sanitized`: ASan+UBSan and TSan suites 2/2) |
| RT-paranoid & validator suite | Validator/Runtime | linux-x86_64 | `frameworks/moose/scripts/ci/rt-paranoid.sh` + `vst3validator`/`clap-validator` | Zero RT violations, validators green | PASS (2026-12-01, CI on PR #428 head 013f23c: rt-paranoid, loom, miri, verify-validators (clap + vst3 + linux-portability) green) |
| Stack sync & mirror boundary check | Validator/Runtime | linux-x86_64 | `python3 tools/sync-stack.py --check` | Exit 0 | PASS (2026-12-01, linux-x86_64, base 969e575ff0, 19/19 projects, 4/4 mirrors) |
| Downstream plugins | Validator/Runtime | linux-x86_64 | `matari fast relay` + `matari fast kurv --check-only` | Exit 0 | PASS (2026-12-01, linux-x86_64, base 969e575ff0, relay 35 passed, kurv check exit 0) |
| macOS AUv2/AUv3 + Windows MSVC/MinGW | Hardware/OS-CI | macOS / Windows | GitHub Actions `verify.yml` / public `ci.yml` (`auval`, Retina view retain, MSVC) | Green on real OS-CI | PENDING_OS_CI (macos-15, windows-latest) |

## Unverified Boundaries & Promotion Gate

- Real macOS AppKit `NSView` / Logic Pro cached-view lifecycle (`au_v2_view.m` retain/detach & Retina `context_menu`), `auval -strict`, and Windows MSVC/MinGW ABI require macOS / Windows OS-CI runners (`PENDING_OS_CI`).

**Hard Promotion Rules:**
1. This spec **MUST NOT** move to `status: implemented` while any required row in `## Verification Matrix` is `PENDING`, `PENDING_OS_CI`, or `BLOCKED`.
2. Every wave must pass independent cross-model adversarial review verifying both bug fixes and test merit.

## Task Decomposition

| # | Subtask | Owned Paths | Depends On | Verification |
|---|---|---|---|---|
| 1 | W1-A `moose-vst3` safety, single-guard RT block, COM panic-latch & hostile COM sim | `frameworks/moose/crates/moose-vst3/**` | — | `build-slot cargo nextest run -p moose-vst3` |
| 2 | W1-B `moose-au` safety, retained view lifecycle, flag-reset, `auval` fixes & ASan/UBSan C harness | `frameworks/moose/crates/moose-au/**` | — | `build-slot cargo nextest run -p moose-au` + ASan/UBSan |
| 3 | W1-C `moose-clap` & `moose-aax` panic-latch FFI firewalls, `clap-draft` SAFETY docs & hostile FFI tests | `frameworks/moose/crates/moose-clap/**`, `frameworks/moose/crates/moose-aax/**` | — | `build-slot cargo nextest run -p moose-clap -p moose-aax --all-features` |
| 4 | W2-SIMD unified `moose-simd` runtime-dispatch (`core::arch` stable + `portable-simd` opt-in) & `moose-dsp` wiring | `frameworks/moose/crates/moose-simd/**`, `frameworks/moose/crates/moose-dsp/**` | — | `build-slot cargo nextest run -p moose-simd -p moose-dsp` |
| 5 | W2-Core `HostSink` mandatory coverage, `moose-core` decoupling/hygiene, `deny.toml`, `clippy.toml`, stable 1.92 CI | `frameworks/moose/crates/moose-core/**`, `frameworks/moose/crates/moose-test/**`, `frameworks/moose/deny.toml`, `frameworks/moose/clippy.toml` | — | `matari fast moose` |
| 6 | W3-Loader `moose-loader` (`dlopen`/`dlclose`), `moose-standalone`, `moose-driver`, `moose-morf` hardening & merit tests | `frameworks/moose/crates/moose-loader/**`, `frameworks/moose/crates/moose-standalone/**`, `frameworks/moose/crates/moose-driver/**`, `frameworks/moose/crates/moose-morf/**` | — | `build-slot cargo nextest run -p moose-loader -p moose-standalone -p moose-driver -p moose-morf` |
| 7 | Wave 3 integration: `PluginLogicCore` collapse, `component.rs` split, cross-model adversarial review & full verification | `frameworks/moose/**`, `docs/STACK-OWNERSHIP-PLAN.md` | 1–6 | `matari check origin/main --project moose` + `tools/sync-stack.py --check` |

## Rollout & Affected Dependents

- **Affected Projects:** `frameworks/moose` (direct) + all downstream plugin workspaces consuming `moose`.
- **Mirror Impact:** Exports publicly via Copybara to `Matari-Audio/moose`.
- **Versioning & Changelog:** Update `frameworks/moose/CHANGELOG.md` under `## Unreleased` after integration.
