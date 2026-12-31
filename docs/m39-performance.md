# M39 — Scale, performance and runtime responsiveness

M39 establishes a reproducible synthetic benchmark harness, records an initial
baseline at 10k/50k/100k tracks, and addresses the largest measured scaling
costs without changing the canonical transaction/recovery model, library
identity rules, import provenance rules or playback lifecycle.

This document separates **executed measurements** from estimates and future
targets. Raw benchmark JSON is committed under [`evidence/m39/`](evidence/m39/).

## Benchmark harness

The harness is the `flux-bench` workspace binary. It never scans or mutates a
user library; every run creates and removes its own fixture under an explicit
work directory (default: a per-process directory under the system temp dir).

```sh
cargo run --release -p flux-bench -- \
  --tracks 10000,50000,100000 --repeats 3 --portable \
  --json-out docs/evidence/m39/after.json
```

The harness reports an explicit failure if any workload violates its expected
result (for example, an import that should publish 50 tracks or a reconcile
that should find relocated candidates).

### Environment and profile

Captured with:

- Linux `7.4.0-6-cachyos` x86_64, 12 logical CPUs, 15 GiB RAM.
- `rustc 1.99.1`, Cargo release profile (`opt-level = 3` by default).
- Work directories on `/tmp` (tmpfs). This measures CPU, allocation, syscall
  and JSON/transaction overhead with warm page cache; it is **not** a
  representative spinning-disk, network-filesystem or cold-cache measurement.
- A shared host: background load varied substantially between captures
  (observed load averages ranged from tens to high double digits). Medians
  and min/max from repeated runs are recorded rather than a single timing.
  Operations with a single logical sample (batch publication, import plan,
  full fingerprint reconcile, backup restore, playlist delete) are marked as
  single-shot workloads and are noisier than repeated operations.

## Deterministic dataset

All values derive from deterministic arithmetic/LCG formulas, never from the
user's music or system randomness.

| Tracks | Artists | Albums | Playlists | Track layout |
|---:|---:|---:|---:|---|
| 10,000 | 100 | 1,000 | 10 | 10 tracks per album |
| 50,000 | 200 | 5,000 | 50 | 10 tracks per album |
| 100,000 | 400 | 10,000 | 100 | 10 tracks per album |

Characteristics:

- Managed 48-byte WAV-shaped audio files with unique per-track bytes and
  matching canonical fingerprints; opaque metadata records (`schema_version`
  2) with titles, credits, track/disc numbers, durations, creation times.
- 20% of tracks have managed LRC lyrics; half the albums have a small PNG
  cover; 30% of tracks have ratings (some favorites); artists/albums include
  aliases, collaborations and participants at deterministic intervals.
- Playlists hold 120 deterministically sampled tracks each.
- Canonical fixtures are written directly in the canonical schema layout
  outside the measured production code so a 100k-track workload can be
  prepared quickly. Fixture generation time is reported separately and is not
  claimed as production creation throughput.
- The portable fixture uses the same deterministic tracks with embedded tag
  snapshots, real files and fingerprints, imported in bulk into segments, then
  measures open, runtime reconstruction, a full size/mtime fingerprint refresh,
  current-state reconciliation, and relocation-candidate discovery for a
  deterministic 10%-capped-at-1,000 subset of files.

## Initial baseline (commit `8159d8d`)

Medians in milliseconds unless noted; sample counts and min/max/p95 are in
`docs/evidence/m39/baseline-*.json`. Single-shot entries have n=1.

| Workload | 10k | 50k | 100k |
|---|---:|---:|---:|
| First canonical open after fixture generation | 710.0 | 2,261.1 | 4,861.1 |
| Canonical reopen (median of repeats) | 529.8 | 2,675.9 | 5,275.5 |
| Controller open (canonical open + runtime/queue/history) | 746.0 | 2,890.4 | 6,100.0 |
| Runtime library reconstruction | 18.1 | 167.9 | 259.9 |
| Controller 500 track lookups | 4.21 | 51.6 | 448.6 |
| Search “midnight” | 3.00 | 12.9 | 37.4 |
| Search rare track ID | 4.27 | 38.4 | 54.9 |
| Smart collection: No Artwork | 6.55 | 19.7 | 52.8 |
| Single canonical metadata update | 686.7 | 2,871.2 | 6,851.7 |
| Single canonical rating update | 44.9 | 161.7 | 493.8 |
| Playlist create / edit / delete | 568.6 / 545.2 / 1,043.0 | 2,843.5 / 3,015.4 / 4,103.0 | 6,917.4 / 8,849.9 / 10,968.8 |
| Backup restore | 1,100.9 | 5,152.5 | 14,052.0 |
| Import plan (50 new files over existing library) | 3,398.0 | 16,846.0 | 34,299.3 |
| Import publication (50 tracks) | 658.8 | 3,295.8 | 5,446.0 |
| Portable open | 101.7 | 326.1 | 897.4 |
| Portable reconcile: refresh all fingerprints | 9,992.5 | 51,830.2 | 128,437.5 |
| Portable reconcile: relocation candidate walk | 1,311.1 | 1,267.4 | 4,777.4 |
| Portable runtime library rebuild | 24.5 | 108.6 | 358.4 |

## Confirmed bottlenecks and implemented changes

### 1. Canonical validation/reconstruction

**Evidence:** canonical open was linear-plus-quadratic in entity counts:
album loading searched `catalog.albums` for each album's owner; track loading
re-scanned album track order; every resource path re-walked all ancestors with
`symlink_metadata`; and per-entity JSON reads ran sequentially.

**Changes:**
- Album owner and membership maps replace nested album scans; redundant album
  order scans were removed.
- `reject_symlink_escape_cached` validates each existing path component once
  per open while still checking every leaf and rejecting symlink escapes.
- Independent entity JSON files are read/parsed with bounded scoped workers
  (up to 8, threshold 64 jobs); results are flattened in input order so the
  first error is deterministic and fail-closed.
- Canonical catalogue/ratings writes use compact JSON (schema unchanged; the
  reader accepts both pretty and compact JSON), reducing publication I/O and
  serialization cost.

**Result (median ms):**

| Workload | 10k before → after | 50k before → after | 100k before → after |
|---|---|---|---|
| Canonical reopen | 529.8 → 124.6 | 2,675.9 → 1,133.2 | 5,275.5 → 1,449.9 |
| First open after generation | 710.0 → 170.3 | 2,261.1 → 666.7 | 4,861.1 → 1,536.4 |
| Controller open | 746.0 → 125.8 | 2,890.4 → 1,460.2 | 6,100.0 → 2,385.2 |
| Runtime reconstruction | 18.1 → 6.1 | 167.9 → 67.7 | 259.9 → 110.9 |

Remaining cost is inherently bounded by validating one metadata file per
entity; no persisted derived cache was introduced.

### 2. Small canonical mutations reopening the whole library

**Evidence:** metadata edits, playlist edits and artist/album changes called
`reopen_after()`, rereading every track record after a one-line change. This
was 6-11 s at 100k even though the transaction itself was much cheaper. The
rating path already skipped a full reopen but reparsed the catalogue after
writing it.

**Changes:**
- `commit_writes_with_cleanup` now updates the in-memory committed
  generation/transaction ID on success.
- Single-entity canonical operations (artist/album metadata and creation,
  album participants/order/cover, track metadata/lyrics/artwork, playlist
  create/edit/delete) update their own in-memory maps after the durable commit
  instead of calling a full reopen. Transaction rollback/crash behavior is
  unchanged because in-memory updates occur only after commit success.
- Rating updates skip the now-redundant catalogue reparse.
- The ratings file is still revalidated after metadata commits to preserve
  the M36/M37 external-corruption guarantee; a failure rolls back the
  in-memory header while preserving the committed disk state.
- Cleanup reference protection (`cleanup_one_path`) checks only the entity
  that could own the candidate path for normal path shapes and falls back to
  the full live-resource set for unfamiliar paths; the committed catalogue is
  passed directly from the transaction rather than reparsed per removed file.
- Backup restore reuses the already validated restored snapshot after the
  transaction commit instead of loading every entity file a second time.

**Result (median ms):**

| Workload | 10k before → after | 50k before → after | 100k before → after |
|---|---|---|---|
| Metadata update | 686.7 → 8.0 | 2,871.2 → 81.6 | 6,851.7 → 313.1 |
| Rating update | 44.9 → 7.7 | 161.7 → 96.3 | 493.8 → 169.7 |
| Playlist create | 568.6 → 7.3 | 2,843.5 → 103.7 | 6,917.4 → 395.4 |
| Playlist edit | 545.2 → 7.3 | 3,015.4 → 87.7 | 8,849.9 → 210.6 |
| Playlist delete | 1,043.0 → 9.6 | 4,103.0 → 100.4 | 10,968.8 → 180.8 |
| Backup restore | 1,100.9 → 133.3 | 5,152.5 → 1,552.4 | 14,052.0 → 3,444.5 |

Playlist create and delete each remain single-shot samples; variations across
runs reflect shared-host noise. Rating/metadata publication still pays the
full catalogue commit, journal and backup write cost; that is the deliberate
correctness boundary.

### 3. Portable reconciliation

**Evidence:** every per-record fingerprint/availability mutation rebuilt the
segment's serialized-size estimate by pretty-serializing every record in the
segment, making a 100k-record refresh effectively quadratic in segment updates
(128 s). Relocation candidate discovery rescanned every unowned file for every
missing record and recomputed extension keys each time.

**Changes:**
- Segment estimate recalculation is lazy (`estimate_dirty`): field mutations
  only mark the segment dirty; placement/repack refresh once when an estimate
  is actually needed.
- Unowned files are indexed once by `(size, mtime, lowercase extension)`, and
  missing records look up matching candidates directly while preserving walk
  order.

**Result (median ms):**

| Workload | 10k before → after | 50k before → after | 100k before → after |
|---|---|---|---|
| Reconcile refresh all fingerprints | 9,992.5 → 10.9 | 51,830.2 → 104.4 | 128,437.5 → 212.9 |
| Reconcile relocation candidate walk | 1,311.1 → 29.2 | 1,267.4 → 252.3 | 4,777.4 → 455.8 |
| Portable open | 101.7 → 23.1 | 326.1 → 167.7 | 897.4 → 389.5 |
| Portable runtime rebuild | 24.5 → 6.1 | 108.6 → 52.5 | 358.4 → 114.2 |

The remaining refresh cost is dominated by one `stat` per file plus store
index updates; the remaining candidate-walk cost is the filesystem walk.

### 4. Import analysis and publication

**Evidence:** plan preparation over 100k existing tracks took 34 s for 50 new
files because every candidate statted and re-normalized every existing track
multiple times during exact/similar/probable/title comparison.

**Changes:**
- Build `ExistingTrackIndex` once per plan: cached file size/duration,
  normalized metadata keys, first-match metadata map, title index, and
  size index.
- Exact duplicate checks hash only existing files of matching size (or all
  existing files when incoming size is unknown), preserving the existing
  fingerprint cache and candidate order semantics.

**Result:** 10k 3,398.0 → 128.1 ms; 50k 16,846.0 → 1,435.5 ms; 100k
34,299.3 → 4,391.0 ms. The remaining 100k plan cost is dominated by hashing
same-size existing audio (the synthetic fixture deliberately gives every file
the same tiny size) plus the request snapshot; the 50-track publication still
uses a synchronous canonical transaction and full validated reopen (658.8 →
162.6 ms at 10k, 5,446.0 → 3,443.4 ms at 100k). Import publication was not
moved off the UI thread because its transaction guarantees were kept
authoritative; that remains a clearly bounded next step.

### 5. Controller lookups, search and frontend row construction

**Evidence:** `Controller::track(id)` linearly scanned the display snapshot
(448 ms for 500 lookups at 100k), every search lowercased every track's fields
on every query, and GUI/TUI reload paths repeatedly cloned albums and
lowercased sort fields inside comparison closures.

**Changes:**
- Controller keeps a derived `TrackId → snapshot index` map and lowercased
  per-track search keys, rebuilt atomically whenever the snapshot is installed
  (open, import, scan, metadata edit, deletion, switch, recovery/reload).
- `Controller::album_ref` provides a borrowed album view; smart collections
  and GUI row filtering avoid cloning album/track-order vectors per row.
- GUI track sorting precomputes one key struct per row before sorting; TUI
  artist/album/playlist/lyrics and detail sorting precompute lowercase keys.
- M38's TUI event/cache invalidation (`LibraryChanged`, `HistoryChanged`,
  `history_generation` cache key) remains in force.

**Result (median ms):**

| Workload | 10k before → after | 50k before → after | 100k before → after |
|---|---|---|---|
| Controller 500 track lookups | 4.21 → 0.01 | 51.6 → 0.01 | 448.6 → 0.03 |
| Search “midnight” | 3.00 → 0.66 | 12.9 → 6.6 | 37.4 → 13.7 |
| Search rare ID | 4.27 → 0.59 | 38.4 → 5.0 | 54.9 → 8.5 |
| Smart No Artwork | 6.55 → 1.20 | 19.7 → 11.8 | 52.8 → 19.1 |

GUI/TUI rendering frame times were not profiled directly in this run; the
shared Controller primitives and deterministic sort/cache behavior are
measured/tested, while actual frame timing remains a manual/native check.

## Memory and temporary allocations

Final per-size runs measured `/proc/self/status` in separate processes:

| Tracks | Peak RSS | RSS after benchmark |
|---:|---:|---:|
| 10,000 | 54,900 KiB | 54,900 KiB |
| 50,000 | 236,988 KiB | 190,520 KiB |
| 100,000 | 440,088 KiB | 360,100 KiB |

These figures include the synthetic fixture, both canonical and portable
runtime structures, benchmark controller and temporary operation data; the
baseline harness predates RSS capture, so no baseline peak-RSS comparison is
claimed. The lowercase search-key cache is the main added persistent memory
(three optional owned lowercase strings per track, roughly an estimated
8–12 MiB of string data/headers at 100k before allocator overhead); it is
rebuilt with the snapshot and bounded by the live track count. GUI sort keys
are transient per row rebuild. Import plan indexes are transient and freed
with the plan.

## Correctness and regression coverage

New/updated regression coverage includes:

- `incremental_mutations_match_reopened_canonical_state` verifies in-memory
  state after artist/album/track/playlist/rating mutations equals a fresh
  reopen, including catalogue generation and JSON state.
- `parallel_entity_open_fails_closed_on_a_corrupt_record_and_clean_open_succeeds`
  exercises the parallel reader path (70 tracks), clean open and a corrupted
  entity failing without rewriting it.
- `controller_track_and_search_indexes_follow_import_and_metadata_edits`
  verifies lookup/search index rebuilds and album borrowing after import and
  metadata mutation.
- Existing transaction/failure-injection, recovery, backup restore, cleanup
  protection, portable reconciliation/relink, import duplicate/decision,
  queue/history identity, GUI sort/filter and TUI cache/event suites remain
  green, including the M36 external-corruption ratings test and the M38 draft
  provenance/replay tests.

## Limitations and next priorities

> **M40 follow-up:** background import publication and backup restoration are
> implemented on the shared Controller with explicit lifecycle/cancellation and
> frontend integration in [`m40-responsiveness.md`](m40-responsiveness.md).

- Canonical open still validates one entity file per track; at 100k this is
  about 1.4–1.5 s under the captured release run. A persisted, versioned
  derived index would be a schema/consistency project and was not added.
- Canonical batch publication and backup restore remain synchronous and fully
  validated. Small-mutation paths avoid reopens, but large imports still pay a
  validated reopen after commit (~3.4 s total for 50 new tracks at 100k).
- The synthetic audio/artwork files are tiny and all canonical audio files
  share the same byte length, which intentionally stresses size-equal
  fingerprint checking; real libraries with varied file sizes may see lower
  import-plan duplicate cost and different disk/page-cache behavior.
- Measurements ran on tmpfs on a shared host with substantial load variance;
  repeated medians/min/max are recorded, but cross-run wall-clock differences
  of small magnitude should not be over-interpreted. No real spinning disk,
  network share, Windows/macOS filesystem, or GUI frame timing was measured.
- No persisted cache or background publication worker was introduced; the
  canonical journal/transaction remains the sole commit authority.

Recommended next priorities:

1. Profile GUI/TUI frame time on a 100k fixture and measure artwork decode/cache
   retention directly.
2. Investigate a safely versioned, rebuildable persisted read index for
   canonical opening if startup at 100k remains a user-visible bottleneck.
3. Move large import publication and backup restore off the interactive
   message thread behind an explicit progress/cancel protocol while preserving
   synchronous catalogue commit semantics.
4. Add native-platform large-library manual runs (spinning disk/SSD, Windows
   junctions, macOS case-insensitive volumes) and compare against this
   tmpfs baseline.
