# M40 — Runtime responsiveness and background operations

M40 moves canonical import publication and catalogue-backup restoration off the
interactive GUI/TUI thread while preserving the M36–M39 transaction, recovery,
draft, identity and import-integrity contracts.

This document separates executed measurements from limitations and future
targets. Raw evidence is under [`evidence/m40/`](evidence/m40/); the M39
baseline and harness description remain in
[`m39-performance.md`](m39-performance.md).

## Starting point and profiling findings

Starting HEAD was `c359bb172eaaf719ec0f7de683f4be08e43722fd` (M39).

M39 had already removed the large algorithmic regressions in canonical opening,
reconciliation, lookup/search and import analysis. The remaining interactive
blocking paths were:

- **Import publication:** both frontends ran `Controller::apply_import_plan`
  synchronously after the background copy/preparation phase. M39 measured
  ~1.58 s at 100k under the M40 test load (and ~3.4 s in the M39 capture).
- **Catalogue backup restore:** `CanonicalLibrary::restore_catalogue_backup`
  validates the retained generation against every entity record and then
  publishes through the normal transaction. M39 measured 3.4 s at 100k; the
  M40 same-run synchronous control measured ~1.50 s under lighter load.
- **Frontend polling:** GUI `Message::Tick` polled the Controller every 150 ms
  and discarded the event list; TUI polled every 120 ms and handled only cache
  invalidation. Neither exposed shared background-operation progress or a
  cancellation path for publication/restoration.
- **Busy-operation interaction:** there was no shared boundary preventing a
  user mutation from racing an asynchronous publisher, and no defined ownership
  for a worker that needed to write the canonical library.

The architecture chosen therefore keeps the authoritative transaction in the
library layer and moves only the *execution* to a worker, with the Controller
owning operation lifecycle, exclusivity, result adoption and frontend
notification.

## Shared background-operation architecture

`Controller` owns at most one background operation at a time:

- `BackgroundOperationKind`: `ImportPublication` or `CatalogueBackupRestore`.
- `BackgroundOperationState`: `Running`, `Cancelling`, `Succeeded`, `Failed`,
  `Cancelled`.
- `BackgroundOperationStatus`: operation id, kind, state, phase, message,
  done/total units and whether cancellation is still safe.
- `BackgroundTaskResult<T>`: `Completed(T)`, `Cancelled`, or `Failed(String)`.
- Results are retained until consumed with
  `take_background_import_result()` / `take_background_restore_result()`.
- `ControllerEvent::BackgroundOperationChanged` announces start, cancellation
  request and completion; the Controller also emits `LibraryChanged`,
  `QueueChanged`, `HistoryChanged` / `PlaybackChanged` as appropriate and
  mirrors success/failure messages through `last_status`/`last_error`.

### Worker ownership and exclusivity

A background job receives:

- a clone of the active `LibraryLock` lease so process ownership remains held
  even if the UI object is dropped while a worker is finishing;
- the canonical root and expected library ID;
- a cancellation flag and progress handle;
- for import, the already-reviewed canonical import requests/updates and
  expected generation.

The worker opens its own `CanonicalLibrary`, verifies the expected library ID,
checks cancellation at safe checkpoints, and invokes the existing transactional
API:

- `CanonicalLibrary::import_review_batch_cancellable` for publication;
- `CanonicalLibrary::restore_catalogue_backup_cancellable` for restore.

Both methods keep the transaction/journal/copy/verification/publication path
unchanged. Cancellable variants add checks **before** the final commit begins:
`Ok(None)` means nothing was written; once commit begins, the atomic transaction
completes normally (the operation status reports `cancellable: false` during
this phase). The worker returns the opened/committed store and a runtime
snapshot to the Controller; the Controller adopts them only when `poll()` runs
on the UI thread. On error after a possible commit, the worker reopens the root
so the Controller can adopt the authoritative disk state rather than retaining
a stale store.

While a background job is active:

- **Allowed:** playback, queue interaction, navigation, search, track/album/
  artist/rating reads, history updates, queue persistence.
- **Refused with an explicit busy error:** canonical catalogue mutations
  (ratings/favorites, playlists, metadata/artwork/lyrics, deletion/moves/
  imports, playlist edits), refresh/scan, library switches, backup restore
  start, and a second background operation. The guards use the shared
  `background_mutation_guard` and cover both Controller methods that use
  `portable_maintenance_guard` and the direct canonical mutators.
- **Adoption:** import publication installs the committed store/snapshot and
  updates the runtime view; restore additionally prunes queue entries/history
  for TrackIds absent from the restored catalogue, stops playback if its
  current Track disappeared, and emits the corresponding invalidation events.
- **Overlap:** a second operation is rejected with a named busy error; there is
  no unbounded queue of pending workers.
- **Shutdown:** `shutdown_in_place` requests cancellation, waits up to a bounded
  five seconds for the worker result, then joins a finished worker. A detached
  worker keeps its cloned lease until it exits; an in-progress atomic commit is
  left recoverable by the normal journal rules.

### Frontend integration

- **GUI:** `ImportPrepared` starts `Controller::start_import_publication` and
  enters `ImportUiStage::Importing` with the shared `background_operation_id`.
  `Message::Tick` drains Controller events, invalidates search/dashboard caches
  on `LibraryChanged`/`HistoryChanged`, polls shared status/progress and
  consumes the result. Cancel requests call
  `Controller::cancel_background_operation`; the final report updates the
  existing result screen. Pre-commit cancellation shows the cancelled screen
  and preserves the reviewed draft; failure preserves the draft and existing
  retry/organize actions. Non-canonical portable compatibility publication
  keeps its existing synchronous path.
- **TUI:** `Mode::ImportPublishing` runs while the Controller worker owns
  publication. The event loop polls the Controller and calls
  `poll_background_import`; `ImportProgress` snapshots derive stage/message/
  progress from `Controller::background_operation`. `Esc` requests
  cancellation; before commit this returns to the review with the plan
  intact, after commit it reports the committed result. Preparation/scanning
  workers keep their existing bounded join behavior.
- **Backup restore:** the shared Controller API, status, events and result
  channel are implemented and tested. There was no pre-existing GUI/TUI backup
  restore surface; M40 did not add a new visual workflow for it.

## Lifecycle behavior summary

| Situation | Behavior |
|---|---|
| Start import publication | Preflight/preparation runs synchronously (typically small), then canonical open/transaction runs on worker. |
| Start restore | Validates operation preconditions, then opens/validates/restores on worker. |
| Cancel before final commit | Worker returns `Cancelled`; no catalogue write; import draft/review remains available. |
| Cancel during final commit | Request is recorded but ignored for atomicity; status message explains the commit is finishing; result is committed. |
| Worker/transaction failure | Result/error is surfaced, any authoritative reopened state is adopted, old library stays intact if nothing committed. |
| Overlapping request / conflicting mutation | Rejected with explicit busy error; no concurrent canonical writer. |
| Shutdown with active operation | Cancellation requested, bounded wait/join; lease clone prevents another process acquiring the library while the worker exits. |
| Result notification | Retained in bounded result queue (last 8) and announced via `BackgroundOperationChanged`; frontends consume and update state. |

## Benchmark methodology and results

The M39 harness was extended with `--background` (`flux-bench`):

```sh
cargo run --release -p flux-bench -- \
  --tracks 10000,50000,100000 --repeats 2 --background \
  --json-out docs/evidence/m40/background-100k.json
```

The same deterministic 10k/50k/100k fixtures are used (10 tracks/album, 400
artists / 10k albums / 100 playlists at 100k; ratings, lyrics, covers and
playlists). After the M39 workloads, the background probe starts a 50-track
canonical import and a retained-backup restore. During each operation the main
thread polls every ~2 ms, performs 50 track lookups per poll, searches every
20 ms, and performs one queue interaction during import. The reported poll
latency includes the final adoption tick. Each size runs in a separate process.
Results are medians unless noted; raw JSON has all samples.

### Synchronous control vs background operation (same run)

| Tracks | Sync import apply | BG import total | BG start block | BG poll median / p95 / max | Sync restore | BG restore total | BG start block | BG poll median / p95 / max |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 10,000 | 139.1 | 266.3 | 0.95 | 0.001 / 0.004 / 9.4 | 122.8 | 272.0 | 0.04 | 0.001 / 0.004 / 11.6 |
| 50,000 | 963.6 | 1,513.2 | 1.62 | 0.002 / 0.005 / 55.8 | 675.6 | 1,560.3 | 0.04 | 0.001 / 0.004 / 70.6 |
| 100,000 | 1,583.9 | 3,178.9 | 3.86 | 0.003 / 0.005 / 114.5 | 1,504.3 | 3,495.7 | 0.04 | 0.002 / 0.005 / 193.8 |

All times are milliseconds. Background totals are **not** claimed faster than
synchronous publication: opening a second store and concurrent foreground work
make total wall time longer. The responsiveness improvement is that the UI
thread no longer blocks for the whole operation: at 100k the synchronous apply
blocked for ~1.58 s and restore for ~1.50 s, while background start blocks for
4 ms / 0.04 ms and poll stays sub-millisecond except for one completion adoption
tick (~114 ms import, ~194 ms restore).

Foreground interactions during 100k background import/restore:

| Probe | During BG import | During BG restore |
|---|---:|---:|
| Search median | 16.0 ms | 8.6 ms |
| 50 track lookups median | 0.007 ms | 0.006 ms |
| Queue interaction | 0.40 ms | not exercised |

Search under background load is slower than the idle M39 100k search (~7–14 ms)
because the worker competes for CPU, but remains interactive and never waits
for the full transaction. Note that the background probe removes the 50-track
plan/prepare from the start-block number by preparing it beforehand (the plan/
prepare cost at 100k was ~1.28 s, same as the M39 analysis stage); publication
itself starts in 3.9 ms.

### Memory observation

Peak RSS in the M40 runs (includes fixture, plan/prepared data, Controller old
store/snapshot and worker store):

| Tracks | M39 peak RSS | M40 background peak RSS |
|---:|---:|---:|
| 10,000 | 54,900 KiB | 99,868 KiB |
| 50,000 | 236,988 KiB | 458,348 KiB |
| 100,000 | 440,088 KiB | 897,980 KiB |

The background design intentionally keeps the old canonical store/snapshot
readable while the worker opens/validates its own store, so peak memory is
roughly double during the worker phase and remains linear in library size.
RSS after completion remained near the peak in these runs because the
allocator retained freed pages; no unbounded growth or leak is observed across
operations. Reducing worker/store duplication (for example a lightweight
transaction view or moving snapshot construction into the worker) is a future
memory optimization.

## Correctness and regression validation

M40 adds deterministic Controller tests for:

- background import publication with readable library state, queue interaction,
  busy mutation refusal, overlapping-operation refusal, shared status/event
  delivery, successful commit, and reopen persistence;
- pre-commit cancellation returning `Cancelled`, leaving generation/tracks
  unchanged, and allowing a synchronous retry of the same plan;
- source-changed worker failure rolling back with itemized failure and no
  partial track/entity publication;
- backup restore success with queue/history pruning, current-track stop when
  absent, search/snapshot updates, invalid-generation failure, and pre-commit
  cancellation;
- shutdown cancelling/joining an active background publication without a
  partial write.

GUI tests drive the shared asynchronous path through Tick polling (including a
test that asserts the background stage/status before completion) and retain the
new-recorded draft on failure/cancellation. TUI tests drive the same worker
through `ImportPublishing` and the existing import completion/cancel helpers.
Existing M36–M39 transaction-failure/recovery, backup, import-integrity, draft,
identity and frontend-cache suites remain in the workspace validation.

## Limitations

- Background publication/restore applies to canonical libraries. The legacy/
  portable compatibility import path keeps its existing synchronous publication
  because that compatibility backend is not the 100k production workload.
- Restore has no new GUI/TUI command surface; the shared Controller API and
  events are ready for a future restore workflow.
- Cancellation is cooperative before the final atomic commit; it cannot abort
  an in-progress commit (which would violate atomicity).
- The worker opens a second `CanonicalLibrary`; peak memory is roughly 2x during
  the operation. See the memory table and next priorities.
- Completion adoption still runs on the polling/UI thread: measured max poll
  spikes of ~114–194 ms at 100k include snapshot/search-index rebuild and
  restore queue/history reconciliation.
- Shutdown waits at most five seconds for an active worker; a blocked commit
  still relies on the normal journal recovery on next open, and a detached
  worker retains the ownership lease until it exits.
- All measurements ran on tmpfs on a shared host with variable background load;
  no native spinning-disk, Windows/macOS filesystem or physical audio-device
  validation was performed. GUI/TUI frame paint time was not profiled directly.

## Recommended next priorities

1. Move completion snapshot/search-key construction and restore queue/history
   reconciliation into the background result (or chunk it) to cut the one-time
   100–200 ms adoption spike and evaluate the memory tradeoff.
2. Reduce duplicate canonical-store memory during background operations or add
   a bounded lightweight worker transaction view if 2x peak RSS becomes a
   product constraint.
3. Add a restore/library-backup workflow using the shared background API once
   product UI scope allows it.
4. Profile GUI/TUI paint and artwork-decode latency on 100k fixtures and native
   filesystems, then run the manual release-readiness matrix.
