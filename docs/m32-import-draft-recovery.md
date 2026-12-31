# M32 — Crash-safe import draft recovery

> **M38 update:** draft schema 2 adds artwork provenance, fingerprints and
> explicit-cleared state, stores paths only for user-selected manual artwork,
> re-discovers sidecar/embedded suggestions without floating temporary paths,
> and prevents a replayed committed draft from duplicating a Track. See
> [`m38-import-integrity.md`](m38-import-integrity.md). The M32 description
> below is retained as historical implementation context; where it says
> embedded/sidecar paths are stored, schema 2 supersedes it.

This milestone continues the M31 import-reliability work. M31 kept a reviewed
import draft alive across preflight, preparation and commit failures, but the
draft still lived only in memory. A crash, forced shutdown or machine restart
lost every prepared decision. M32 adds an explicit, bounded and user-private
journal so a restart can offer the reviewed work back without silently
publishing anything.

## Problem

The import organizer can contain substantial user work: accumulated sources,
reviewed titles, stable Artists, ordered credits, physical owners, Album
membership and participants, artwork and lyrics attachments, duplicate
decisions and bulk checks. Losing that work after a crash is the same class of
product defect as the M31 stale-generation failure, even though no catalogue
data was written.

The recovery feature must not weaken any existing guarantee:

- the catalogue is still published only by the existing canonical batch;
- a recovery never imports or copies audio by itself;
- the journal never contains audio bytes or cloud/remote data;
- a recovered draft is re-analysed against the current library so stale
  sources, Artists, Albums and assets are reported before commit;
- corrupt, newer or unrelated journals are preserved, never silently
  overwritten.

## Journal model

`flux_app::import_draft` owns the versioned journal:

- `version` — currently `1`; other versions are reported and preserved.
- `library_root` — the canonical library root the draft belongs to.
- `saved_at_unix` — last successful save.
- `sources`, `recursive`, `copy_into_library` — the accumulated Source step.
- `target_album` — fixed-target Album snapshot, when applicable.
- `candidates` — one entry per reviewed source path containing:
  - reviewed title, display Artist, Album title, release type;
  - track and disc numbers;
  - stable owner Artist ID, ordered credits and owner index;
  - additional Album participants;
  - Track and Album artwork source paths;
  - reviewed lyrics text;
  - duplicate decision and bulk-check state;
- `selected_source` and `checked_sources` — stable-path equivalents of the
  in-memory selection indexes;
- `advanced_open`.

One journal exists per canonical library root. The file name is a stable hash
of the root, and the embedded root is rechecked on load, so a journal copied
under another library's name is rejected instead of being offered.

### What is intentionally not stored

- Audio bytes, decoded samples and fingerprints of audio contents.
- Cloud or account state; Flux remains offline-only.
- Derived candidate/duplicate analysis. The recovery pass re-runs the normal
  analysis against the current library, so changes made while Flux was closed
  are re-evaluated.
- Embedded artwork extraction results. Only explicit attachment paths are
  stored; extracted temporary suggestions are recreated by analysis.

## Storage and privacy

- Directory: `<config>/flux/import-drafts/` from the same `flux_platform`
  application-directory policy as settings.
- Directory mode `0700` and file mode `0600` on Unix (best effort).
- Writes use the shared `flux_library::write_atomic` primitive: unique sibling
  temporary file, flush, replacement and parent-directory sync on Unix.
- Journals are capped at 8 MiB. Larger or non-regular files are rejected as
  corrupt and left in place.
- Journals expire after seven days; an expired journal is removed when
  discovered. Opening Import also sweeps expired `.json` journals for libraries
  that are not currently open, using file modification time so contents do not
  need to be parsed. Unrelated files and links are left alone.
- Journal contents are paths and user-entered metadata only. No audio file
  contents are copied into the journal.

## Save timing

- Immediately after analysis completes (`ImportPlanReady`).
- When sources, recursion or the source list change.
- On a debounced UI tick (1.2 s) when the review signature changed. The
  signature covers every persisted field, so idle ticks do not rewrite the
  file.
- Not while the final batch is frozen (`Importing`), and never after a
  completed or cancelled import. This prevents a later tick from recreating a
  journal that completion deliberately removed.
- Save failures are non-blocking: the in-memory review continues and the
  non-blocking notice explains that automatic saving failed.

## Recovery flow

1. Opening Import with an empty Source step loads the journal for the active
   canonical library.
2. The Source step shows a card with the draft age, source count and reviewed
   Track count, plus **Restore draft** and **Discard**.
3. Restoring copies sources, recursion and storage policy, rebuilds a
   fixed-target Album snapshot with the current generation, and starts the
   normal analysis.
4. After analysis, persisted candidates are matched by source path and only
   fields that differ are applied. Untouched fields therefore keep their
   original filename/folder provenance instead of being marked as manual
   edits.
5. Missing source paths and missing artwork attachments are listed in the
   recovery notice. Missing Artists, Albums, artwork and ambiguous Album titles
   are still caught by the existing blocking preflight before any file work.
6. The user reviews and commits through the unchanged canonical transaction.

A recovered draft never skips review, preflight, preparation or the final
confirmation.

## Clearing semantics

- **Explicit Discard** removes the journal and the offer.
- **Reset / Choose again** removes the journal.
- Cancelling before publication abandons the journal.
- A clean commit removes the journal.
- A partial commit that published at least one Track removes the journal, so a
  later recovery cannot duplicate the published Tracks.
- A commit where nothing was published (all items failed) keeps the journal so
  the reviewed work remains recoverable.
- Closing the Import window without discarding keeps the journal for the next
  session.

## Corruption and version handling

- Invalid JSON, an oversized journal or a non-regular file is reported through
  the non-blocking notice and kept on disk for inspection.
- A journal with an unsupported/newer schema version is reported and kept.
- A journal for a different library is rejected.
- An expired or empty journal is ignored (and expired files are removed).

## Tests added

- Journal roundtrip preserves sources, candidate metadata, credits, owner,
  participants, lyrics, decision and bulk-check state.
- Applied recovery restores reviewed identity and decisions into a freshly
  analysed plan.
- Missing artwork is reported without failing recovery.
- Corrupt and newer journals are preserved and reported.
- Journals are library-scoped; a copied journal under another library's name
  is rejected.
- Expired journals are removed; oversized and empty drafts are rejected
  without touching existing files.
- GUI: an abrupt restart offers the journal, restore waits for re-analysis,
  restores the title and checks, and reports the recovery.
- GUI: discarding removes the journal; a clean commit removes it and a later
  tick does not recreate it.

Runtime validation used an isolated `XDG_CONFIG_HOME`/`XDG_DATA_HOME` and a
synthetic three-Track folder with a sidecar cover. The native Import window was
driven through Source → Analyze → Organize, the process was killed with
`SIGKILL`, and a fresh process offered and restored the draft. A subsequent
import completed with 3 new Tracks and 0 failures, and the journal directory was
empty afterwards.

## Known limitations

- The journal is a recovery aid, not a database. It is rewritten as a whole on
  change and is not merged between concurrent Flux instances. The canonical
  library lock already prevents two instances from owning the same library.
- Non-UTF-8 source paths cannot be represented by the default serde path
  serialization used in JSON. Such paths are handled correctly by the in-memory
  import, but automatic journal persistence reports an error instead of
  lossily rewriting the path.
- Temporary embedded-artwork suggestions are re-extracted on recovery. If the
  original extracted file disappeared before the user attached it explicitly,
  the suggestion is not restored.
- Draft recovery is GUI-only; the TUI import flow remains in-memory. The
  journal format is front-end independent, so a TUI recovery surface can reuse
  it later.
- Physical audio, Windows and macOS crash-recovery runtime validation were not
  performed.
