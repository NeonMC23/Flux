# M37 backend reliability and recovery

M37 hardens persistence and audio recovery after the six M36 P0 fixes. It keeps
the canonical transaction/recovery model, queue identity contract, M36
crossfade lifecycle and decoder timing guarantees intact. All work is local,
offline and non-destructive; physical-device and native-platform checks remain
manual.

## Implemented contracts

### Canonical transaction crash window

- The prepared canonical journal is now written **before** target backups,
  staging or publication. A transaction directory without a final journal can
  therefore only contain known pre-publication setup artifacts (`backup-*` and
  possibly `journal.flux.tmp`); no live target has changed.
- Recovery deterministically discards empty/known pre-journal directories,
  including an interrupted atomic journal temp write. A directory containing
  unknown files without a journal still fails closed and is preserved.
- A truncated/malformed **final** journal is not treated as an ordinary
  interrupted write (the journal is atomically renamed): it fails closed and is
  preserved.
- Setup errors before staging/publication remove only the private transaction
  directory. `AfterJournal` and `AfterBackups` interruptions leave a valid
  journal for normal open recovery. `Prepared` rollback tolerates backups not
  yet copied; every later state requires its backups.
- Rollback restores targets through synced sibling temp files and leaves the
  journal backup intact until the whole rollback succeeds. A blocked rollback is
  retryable after permissions/filesystem availability recover without losing
  the only old copy.
- `catalog.flux` containing the transaction ID remains the sole commit records;
  committed journals never roll back.

Regression coverage includes no-journal/setup-temp/backup-only directories,
unknown no-journal files, truncated final journals, prepared journals with
missing backups, every metadata journal stage, readonly blocked rollback/retry,
and existing child-process aborts.

### Portable recovery classification

- `PortableStore::open` uses fallible existence checks (`try_exists`) so a
  permission/availability failure is surfaced as `PortableStoreError::Io`
  rather than misreported as `StoreNotFound`.
- Backup fallback is allowed only for missing primary data or validation
  failure. `PermissionDenied`, availability, and other non-`NotFound` I/O errors
  from the primary or backup are surfaced for retry and never trigger rollback
  or rewrite.
- `acknowledge_recovery` revalidates the backup (schema, segments, library ID,
  generation) before replacing the primary; a backup that changed or became
  invalid/unreadable after open fails without promoting it.
- Missing primary with a valid backup continues to recover read-only until
  explicit acknowledgement; corrupt primary/backup combinations remain explicit
  errors.

Regression tests cover transient primary permission failure, transient backup
permission failure, validated acknowledgement, and the existing missing/corrupt
recovery matrix.

### Same-root history write protection

- Library installation now suppresses the outgoing session's final history save
  when the candidate load of the same path reports malformed/unreadable history,
  then installs the freshly loaded protected state.
- A protected state therefore cannot be lost by reopening the same root, and
  malformed `history.flux` bytes survive reopen, explicit save attempts and
  shutdown.
- A valid same-path reopen retains the just-persisted final in-memory aggregate
  as a writable baseline; library switches still replace history with the target
  library's state.

### Canonical backup lifecycle

- Generation-specific backups are bounded to `CANONICAL_BACKUP_RETENTION = 5`.
  `catalog.flux.bak`, the live catalogue, and unrelated files are never pruned.
- Pruning runs deterministically after successful commit/open when no
  transaction directory exists, removes oldest generations first, is idempotent,
  and syncs the backup directory. It refuses while any transaction directory is
  active, preserving backups associated with recoverable transactions.
- `CanonicalLibrary::catalogue_backup_generations` lists snapshots;
  `prune_catalogue_backups` exposes retention explicitly; and
  `restore_catalogue_backup(generation)` validates header/schema/library/generation,
  entity records, references and counters before publishing through the normal
  canonical transaction. Failed validation leaves the active library untouched;
  a successful restore backs up the current catalogue first and is reversible.
- Restore leaves newer unreferenced entity files on disk rather than deleting
  them implicitly.

### Audio output recovery and engine reinitialization

- `EngineHandle::reinitialize` stops and joins the failed worker, opens a fresh
  backend, and preserves volume, crossfade and monotonic load-session state. A
  failed replacement leaves the old stream stopped but allows another attempt.
- Exhausting bounded automatic recovery in the Controller no longer converts
  device failure into an explicit user Stop. Playing/Paused intent and the last
  delivered position remain; an explicit retry or output switch resumes from the
  preserved position/state, while an explicit stop still clears intent/position.
  Recovery-failed state disables preload/automatic engine loads until reopened.

### Cancellable long seeks

- Long seek skipping is isolated in `skip_decoder_frames`: it decodes in bounded
  chunks and checks cancellation before every chunk.
- Seek, invalidation-resume seeks, Stop, Load, newer Seek, reinitialization and
  shutdown advance the requested/cancellation session. An obsolete seek exits
  promptly instead of blocking the worker through an unbounded skip loop.
- Existing requested-session/generation checks remain authoritative, so stale
  seek targets or events cannot revive old playback state.

## Validation

Deterministic workspace tests cover all six units and the M36 regressions.
Physical audio output, real device unplug/reconnect, native Windows/macOS
filesystem failures and actual power-loss recovery are **not** validated by
these tests and remain manual backlog items in
[`release-readiness.md`](release-readiness.md).

## Remaining limitations

- Atomic journal publication means a malformed/truncated final journal can only
  arise from external damage, not a normal interrupted write; it is preserved
  fail-closed and requires inspection rather than automatic guessing.
- Portable acknowledgement intentionally replaces the corrupt primary with the
  validated backup only on explicit caller action; transient errors never
  trigger it.
- Backup retention is a count bound, not a byte budget. Large catalogues still
  retain up to five full generation snapshots plus `catalog.flux.bak`.
- Restoring an older catalogue does not garbage-collect newer entity resources;
  they remain unreferenced on disk.
- `EngineHandle::reinitialize` is tested with deterministic/null backends; real
  CPAL device loss/reopen behavior depends on the OS backend and remains manual.
- Seek cancellation is cooperative between bounded decode chunks; one decoder
  call is not preemptible inside the decoder crate.

## Next backend roadmap

1. **Import/UI consistency (completed in M38):** draft artwork provenance,
   shared baseline and preflight policy, TUI cache/event invalidation, uniform
   sidecar symlink policy, and library identity in queue/history are addressed
   in [`m38-import-integrity.md`](m38-import-integrity.md).
2. **Scale/performance (completed in M39):** reproducible 10k/50k/100k
   synthetic benchmarks, indexed lookup/search/import/reconciliation paths,
   incremental single-entity canonical updates and retained synchronous
   publication boundaries are documented in
   [`m39-performance.md`](m39-performance.md). Moving long import/GC work off
   the UI thread remains a next priority.
3. **Runtime background operations (completed in M40):** canonical import
   publication and backup restore run off the UI thread with shared status,
   pre-commit cancellation and bounded shutdown; see
   [`m40-responsiveness.md`](m40-responsiveness.md). Remaining hardening
   includes backup byte-budget/restore UX, optional pre-journal-safety
   diagnostics, and recovery issues reproduced by physical/native validation.
4. **Validation:** execute the M36/M37 manual checklist on real audio devices
   and Linux/Windows/macOS filesystems; convert reproducible platform failures
   into automated fixtures.
