# M38 — Import integrity and frontend consistency

M38 hardens the import lifecycle, sidecar discovery, frontend invalidation and
queue/history identity. It preserves M36/M37 transaction, recovery, decoder,
backup and audio-lifecycle guarantees.

## Import draft provenance and recovery

`flux_app::import_draft` schema 2 distinguishes artwork provenance:

- **Manual** — explicitly selected by the user; the durable source path and
  content fingerprint are stored. Restore rechecks both; a missing, unreadable
  or changed file is reported and never attached. No content substitution is
  possible without an explicit re-selection.
- **Sidecar** — automatically discovered beside the audio. The temporary/source
  path is **not** persisted as a dependency; only provenance + fingerprint are
  stored. Recovery re-runs discovery and accepts the suggestion only when the
  same discovered asset fingerprint is produced. A changed/missing asset is
  reported and a different automatic suggestion is cleared instead of silently
  substituted.
- **Embedded** — extracted from audio tags as a bounded suggestion. Like a
  sidecar, only provenance + fingerprint are persisted and recovery relies on
  re-extraction, never a temp path.
- **Cleared** — an explicit user removal of Track/Album artwork is recorded and
  re-applied after fresh analysis, so a re-discovered sidecar/embedded
  suggestion does not override the user's decision.

Declared source/candidate fields, reviewed metadata, stable Artist/Album
references, credits, participants, duplicate decisions and bulk checks remain
persisted. Reviewed lyrics are stored as text (bounded by the journal limit),
not as a live sidecar dependency. The journal still copies no audio bytes and
creates no library resources.

Schema-1 drafts remain readable for fail-closed migration. Their artwork paths
have no provenance/fingerprint, so they are not auto-attached; recovery reports
the attachment and clears ambiguous art for explicit re-selection. Next save
writes schema 2. Missing sources/artwork are explicit recovery warnings, not
silent failures.

### Duplicate-safe draft replay

Schema 2 records the existing TrackId match set at capture. A restored
`ImportNew` decision is preserved only when the fresh analysis has the exact
same match set (or no existing match). If a new existing match appears—most
commonly because the previous commit already published the draft before a crash
prevented journal clearing—the decision is reset to Skip with a warning instead
of importing the same audio twice. This also covers a draft that originally
chose "Import separately" for an existing duplicate: after publication creates
an additional match, replay is skipped. Repeated restoration is idempotent and
concurrent publication is still guarded by the Controller library/session and
canonical generation checks.

## Shared baseline and preflight contract

`flux_app::import::import_preflight_issues(controller, plan)` is the single
blocking contract consumed by both GUI and TUI. It checks:

- active library session/root and canonical reference-storage policy;
- fixed target Album snapshot (owner, title, release type, cover, track order);
- source existence/fingerprint freshness (frontend preflight);
- artwork file existence/fingerprint freshness (frontend preflight);
- candidate validation, update eligibility and existing-track existence;
- selected Artist, credit and Album-participant existence;
- ambiguous normalized Album titles.

The authoritative `apply_import_plan` re-enforces the plan-wide/identity/
decision subset and lets the backend itemize per-file source/artwork races, so
the same correctness rules apply even if a frontend forgets a check.

`rebase_import_baseline` replaces frontend-local generation widening. It may
advance a review's generation only after validating the active library identity
and fixed-target snapshot, and it returns an error instead of silently adopting
an unrelated library change. GUI Organize actions use this shared function; TUI
uses the shared preflight before copying.

TUI now consumes `ControllerEvent` notifications: `LibraryChanged` and
`HistoryChanged` invalidate the row cache, and `RowsCache` keys include
`history_generation` so Recently Played/Most Played and history-derived views
cannot serve stale rows after a play/import/recovery event.

## Sidecar filesystem policy

Automatic sidecar discovery is local to the audio file's canonical parent
directory:

- only regular files are considered;
- symbolic links (including broken links) are never followed or imported;
- the resolved sidecar canonical path must have the same canonical parent as
  the audio file;
- rejected image/LRC/TXT candidates produce explanatory sidecar notes instead
  of silent omission.

This applies to in-tree nested directories and case-insensitive stem/extension
matching. Explicit user-selected artwork remains an intentional user
authorization; it is fingerprint-checked at review and publication. Audio
source discovery continues to reject symlinks. Paths that change between
discovery and publication are rejected by shared preflight/fingerprint checks
and the canonical asset verifier.

## Queue and history library identity

Queue and playback-history schemas are now version 2 and record an optional
owning `library_id`; both still read version 1.

- Canonical and portable queue/history saves write the active library's ID.
- A bound file whose ID differs from the active library is never attached:
  the queue/history starts empty, the file is preserved byte-for-byte, and
  writes are disabled for that session with a user-visible error.
- Unbound legacy/schema-1 data (and compatibility files without an ID) is
  migrated only when its file modification time does not predate the current
  library's creation time (1-second tolerance for coarse filesystems). Otherwise
  it is preserved and reported as potentially belonging to an earlier/recreated
  library. On a safe legacy load, the next normal save writes schema 2 with the
  active ID.
- Canonical history is therefore no longer interpreted against arbitrary Track
  IDs after partial restore/recreation. Canonical queue loading uses the same
  identity gate before stale-Track filtering or playback restoration.
- Legacy `library-index.json` has no stable library identity in its old schema;
  its compatibility queue remains path-scoped and is documented as a legacy
  limitation. New canonical/portable libraries always use bound state.

## Validation

Regression coverage includes:

- draft provenance capture/restore for auto sidecars, manual fingerprinted
  artwork, changed/missing assets, cleared auto artwork and schema-1 fail-closed
  migration;
- duplicate-safe replay of both a new import and an explicit separate duplicate;
- shared preflight stale source/artwork and TUI preflight-before-copy;
- sidecar in-tree/case variants, symlinks, broken symlinks and external targets;
- TUI `HistoryChanged`/`LibraryChanged` cache invalidation;
- bound queue/history roundtrip, mismatch protection, time-bounded legacy
  migration and recreated-library rejection;
- existing M36/M37 transaction, recovery, backup, audio and UI suites.

Physical-device/native-platform import validation and interactive GUI/TUI
manual sweeps remain in [`release-readiness.md`](release-readiness.md).

## Remaining limitations

- Draft recovery remains a GUI surface; the journal format is shared, but the
  TUI import flow is still in-memory (no new TUI recovery UI was added).
- Schema-1 artwork paths cannot be verified without fingerprints and therefore
  require explicit re-selection rather than automatic restoration.
- Legacy compatibility queue data is path-scoped because the legacy index lacks
  a stable library identity; canonical/portable persistence is identity-bound.
- Automatic sidecar policy relies on canonical filesystem resolution and
  non-symlink checks; Windows reparse-point/junction behavior should be included
  in native manual validation.
- The import baseline time-based legacy migration is a safety heuristic for old
  files without IDs; any file lacking reliable mtime/evidence fails closed.

## Next roadmap

1. Add a small TUI draft restore/discard surface reusing the shared journal and
   provenance contract (no new persistence semantics).
2. Execute manual native-platform import/sidecar/draft recovery checks,
   especially Windows junctions/UNC and macOS case-insensitive volumes.
3. Consider moving long import publication off the UI thread while preserving
   the synchronous canonical commit record and draft retention rules.
4. Continue scale/performance work with measured large-library import and
   startup benchmarks.
