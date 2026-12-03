---
status: in-progress
project: frameworks/moose
owner: moose
created: 2026-12-03
updated: 2026-12-03
proof_scope: internal
evidence_freshness_days: 180
---

# moose task pool: one-shot jobs and fork-join

## Problem & Goal

- **Problem:** `moose_core::tasks` is a process-wide pool (`available_parallelism() - 1` workers, one notifier), but it only runs typed per-instance `BackgroundTask` handlers on preallocated lanes. A plug-in that also needs ad-hoc off-thread work (analysis jobs, export renders, fork-join over channels) builds its own pool. One commercial plug-in does today: its own lazy 2-worker pool (`submit`, `run_all`) runs next to the moose pool in the same process. That is two pools, two thread sets and two lifecycles.
- **Goal:** the moose pool runs one-shot jobs and fork-join batches, so a plug-in needs no pool of its own. That plug-in then deletes its own pool.

## What exists, and what is missing

Read from `crates/moose-core/src/tasks.rs` on origin/main 8c4593b.

| Need (plug-in call sites) | moose today | Gap |
|---|---|---|
| Spawn a boxed closure from the editor, a job or `init`, with no instance context (24 call sites in one plug-in) | `TaskSpawner<T>` per instance, reached through `InitContext`/`ProcessContext` | No process-wide, type-erased entry point |
| Several jobs run in parallel | A concurrent lane drains one task per turn and defers itself to the same worker's local queue; a second worker joins only on a mid-drain re-arm | One lane is about one worker. Parallel jobs need one lane per worker |
| `run_all(tasks) -> Vec<T>` in order, a task's panic resumed on the caller, safe to call from a pool worker (FX calls it from inside an analysis job) | None | Fork-join with caller participation, so a batch finishes even when every worker is busy |
| Jobs that run for seconds (FX analysis 2.5 to 4.7 s, A2MIDI, Smart Quantize) | The module doc asks handlers to be short; one long handler holds a worker | A cap, so long jobs never hold every worker and instance `BackgroundTask` lanes keep a worker |
| 0 wakeups when idle | Workers park with no timeout; the notifier parks too when every lane is a waking lane | None, if job lanes are waking lanes |
| No thread outlives host unload | Static modules are pinned (`pin_current_module`); hot generations quiesce, close lanes and join | Job lanes must close with the generation, like instance lanes |
| 0 threads before first use | The pool starts at `warm_pool()`, off-thread | The first job warms the pool (callers are never the audio thread) |

Not needed: disk I/O jobs. Blocking work stays off the pool (module doc) and goes to a plug-in's own I/O thread.

## Design

Three options were weighed:

1. **A second, job-only pool in moose.** Simple and isolated, but it keeps two thread sets: the duplicate this spec removes.
2. **One global job lane on the existing pool.** Smallest change, but a lane is about one worker (above), so `run_all` and parallel jobs would serialise.
3. **One job lane per pool worker, on the existing pool (chosen).** Jobs go round-robin over the lanes; each lane is a concurrent waking `Sink<Job>`; the cap below bounds how many run at once.

API (`moose_core::tasks`, off the audio thread only):

```rust
pub type Job = Box<dyn FnOnce() + Send + 'static>;

/// Runs `job` on the shared pool. Warms the pool on first use.
pub fn spawn_job(job: impl FnOnce() + Send + 'static) -> Result<(), JobRejected>;

/// Runs every task, the caller included, and returns the results in order.
/// A task's panic resumes on the caller.
pub fn run_all<T: Send + 'static>(tasks: Vec<Box<dyn FnOnce() -> T + Send>>) -> Vec<T>;
```

- **Lanes (as built, `tasks/jobs.rs`):** `job_slots() = max(1, workers - 1)` lanes, created with the pool and registered for the retry scan. A lane is a waking lane: injection unparks the notifier, so nothing polls. Queue capacity `TASK_QUEUE_PREALLOC` each; a full lane returns `JobRejected`. `spawn_job` takes the first idle lane from a rotating cursor, so a free slot never waits behind a busy one.
- **Cap (as built):** a lane runs one job at a time. Its `scheduled` flag stays set from injection until its job returns (the same SeqCst store / fence / swap handshake as `Sink::drain`), so no second worker can drain it. The lane count is the cap; no counter and no `Busy` spin. A lane with more queued jobs re-enters the global injector, not the worker's local deferred queue, so a long job never holds another lane's work.
- **Idle-aware wake (found while building this):** the notifier woke `injector.len()` workers round-robin, busy or not. With second-long jobs, a wake could land on a worker held by a job while the free worker slept, and an instance lane then waited for the job. Each worker now sets an `idle` flag, fences and re-checks the injector before it parks; the notifier fences and unparks only flagged workers.
- **Fork-join:** `run_all` puts tasks into a shared claim list, spawns `min(n - 1, job_slots)` helper jobs that pull from it, and the caller pulls too. Called from a pool worker, the caller drains the batch itself, so it cannot deadlock. Results arrive with their index; after every task ran, the lowest-index panic resumes on the caller.
- **Audio thread:** `spawn_job` boxes a closure, so it allocates. It is not for `process`; the rt-paranoid allocator traps it there. Instance `TaskSpawner`s stay the audio-thread path.
- **Hot reload:** job lanes belong to the generation's pool. `shutdown_hot_reload_pool` closes them first (a write lock that waits out producers inside a push), then waits for running handlers as before. A running multi-second job delays quiesce and shutdown; quiesce times out and the reload is deferred.

## Invariants & Non-Goals

### Hard Invariants
- **Audio RT-Safety:** no change to `TaskSpawner::try_spawn`/`spawn_coalescing`, the injector or `schedule`; the audio-thread path stays wait-free.
- **Idle:** 0 wakeups per second with only job lanes registered (notifier and workers parked).
- **Order and panics:** `run_all` returns results in task order and resumes the first panicking task's payload on the caller.

### Non-Goals
- Work stealing, priorities, async.
- Moving a plug-in's I/O jobs onto the pool.

## Task Decomposition

| # | PR | Subtask | Owned Paths | Verification |
|---|---|---|---|---|
| 1 | moose | This spec; job lanes, `spawn_job`, `run_all`, the cap | `frameworks/moose/crates/moose-core/src/tasks.rs` (or `tasks/jobs.rs`), `frameworks/moose/docs/specs/` | unit tests below; loom model of the batch claim; existing `tasks` tests green |
| 2 | plug-in | Switch the plug-in's own pool callers to `spawn_job` / `run_all` and delete its pool | the plug-in | its scoped suites and rt-paranoid |

## Verification Matrix

Machine: linux-x86_64, 16 cores; `build-slot` gives the test process 4 CPUs, so the pool has 3 workers and 2 job slots.

| Check | Tier | Target / OS | Exact Command | Pass Criterion | Status / Observed Evidence |
|---|---|---|---|---|---|
| Spec proof gate | Doc | any | `python3 tools/check-spec-proof.py frameworks/moose/docs/specs/task-jobs.md` | Exit 0 | PASS (2026-12-03, linux-x86_64, exit 0) |
| `run_all` order and panics | Compile/ABI | linux-x86_64 | `BUILD_SLOT_NO_BLAZE=1 build-slot cargo nextest run -p moose-core tasks` | Results in order for 0 to 64 tasks; the first panic resumes on the caller after all ran; finishes on the caller alone while every slot is blocked; finishes when called from a job | PASS (2026-12-03, linux-x86_64, 21/21 tasks tests incl. 8 in tasks::jobs, 3 runs) |
| Parallelism and cap | Compile/ABI | linux-x86_64 | same | Peak jobs in flight equals `job_slots()` with 3x as many 300 ms jobs | PASS (2026-12-03, linux-x86_64, peak 2 of 2; mutant that clears `scheduled` before the job runs gives peak 3 and fails) |
| Instance lanes keep a worker | Compile/ABI | linux-x86_64 | same | With every slot held, 200 instance tasks each run within 2 s | PASS (2026-12-03, linux-x86_64, 200/200; mutants with one lane per worker, or with the old wake of any N workers, both fail at 2 s) |
| Idle | Validator/Runtime | linux-x86_64 | same, `/proc/self/task/*/status` context switches of `moose-task-*` threads over 500 ms | 0 pool context switches with only job lanes | PASS (2026-12-03, linux-x86_64, 0 switches) |
| Loom job-lane handshake | Compile/ABI | linux-x86_64 | `BUILD_SLOT_NO_BLAZE=1 build-slot cargo test -p moose-core --features loom --lib loom` | No two runners in a lane, no stranded job | PASS (2026-12-03, linux-x86_64, 12/12 loom models; dropping the drain fence makes loom report "job stranded") |
| Long jobs in a real host | Validator/Runtime | linux-x86_64 | a host running two plug-ins: one holding `job_slots()` multi-second jobs, one scheduling `BackgroundTask` work | The second plug-in's tasks keep their latency | PENDING (needs the first adopter's long jobs in a host) |
| Realtime contract | Validator/Runtime | linux-x86_64 | `BUILD_SLOT_NO_BLAZE=1 build-slot cargo nextest run -p moose-core --features rt-paranoid` | Green; `try_spawn`, `spawn_coalescing` and `schedule` unchanged | PASS (2026-12-03, linux-x86_64, 284/284 moose-core tests with rt-paranoid; the audio-thread functions are untouched in the diff) |

## Unverified Boundaries & Promotion Gate

- Whether 2+ concurrent multi-second jobs under the cap delay another plug-in's `BackgroundTask` work in a real host is not measured here.
- The idle-aware wake handshake has no loom proof. A loom model of it reported a deadlock in which a SeqCst swap read a value older than a store already executed, which C11 forbids; an RMW-only variant did the same. Two rounds did not explain it, so the model was dropped. The real-pool test above covers it: 200 wakes against a parked idle worker, and the old wake fails it.

**Hard Promotion Rules:**
1. This spec **MUST NOT** move to `status: implemented` while any required row in `## Verification Matrix` is `PENDING`, `PENDING_OS_CI`, or `BLOCKED`.

## Rollout & Affected Dependents

- **Affected Projects:** moose (public mirror: commodity infra, no plug-in names), then the plug-in that drops its own pool.
- **Mirror Impact:** moose-core API addition, mirrored by Copybara.
- **Versioning & Changelog:** `CHANGELOG.md` Unreleased entry; the minor bump (new public API) lands with the next moose release, since a bump rewrites every project lockfile.
